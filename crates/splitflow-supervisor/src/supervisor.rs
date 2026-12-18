use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;
use splitflow_core::{
    JobSnapshot, JobStatus, JobSupervisor, NotificationHookAdapter, SplitFlowError, SplitFlowResult,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Mutex, RwLock};
use tokio::time::Instant;
use tracing::warn;

use crate::config::{
    generate_job_id, now_rfc3339_ms, validate_job_id, SupervisorConfig, ValidatedSupervisorConfig,
};
use crate::notify::NoopNotificationHook;
use crate::store::{ensure_not_symlink, JobStore, MAX_LOG_TAIL_LINES};

const MIN_MAX_RUNTIME: Duration = Duration::from_millis(50);
const MIN_IDLE_TIMEOUT: Duration = Duration::from_millis(50);
const MIN_FIRST_BYTE_TIMEOUT: Duration = Duration::from_millis(10);
const MAX_LINE_CHUNK_BYTES: usize = 64 * 1024;
const PIPE_DRAIN_DEADLINE: Duration = Duration::from_millis(200);
const GRACE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const NOTIFY_DISPATCH_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFY_LOG_TAIL_LINES: usize = 20;
const MAX_CAPTURED_ATTEMPT_LINES: usize = 256;

/// Ordered fallback command candidate executed within the same `job_id` when
/// `retry_on_failure` returns `true` (`DD-48-3`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackCommandCandidate {
    pub label: String,
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// Pure predicate deciding whether a naturally failed attempt should transition to the
/// next fallback candidate (`DD-48-3`).
pub type RetryOnFailurePredicate = Arc<dyn Fn(Option<i32>, &[String]) -> bool + Send + Sync>;

/// Optional callback invoked after each natural attempt exit `(attempt_label, exit_code,
/// captured_raw_lines, is_quota_exhausted)` so persistent cooldown ledgers can record 429s
/// or clear cooldowns on `exit_code == Some(0)` (`DD-62-2`, `#54`).
pub type AttemptOutcomeHook =
    Arc<dyn Fn(&str, Option<i32>, &[String], bool) + Send + Sync>;

/// Optional per-line stream transformer invoked before writing complete lines to `output.log` (`DD-2`).
pub type LineTransform = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Optional asynchronous hook executed after process exit and pipe drain, before terminal visibility (`DD-2`).
pub type PostExitHook = Box<
    dyn FnOnce(PostExitContext) -> Pin<Box<dyn Future<Output = PostExitOutcome> + Send>> + Send,
>;

/// Context supplied to [`PostExitHook`] (`DD-2`, `DD-44-04`).
#[derive(Debug, Clone)]
pub struct PostExitContext {
    pub job_id: String,
    pub job_dir: PathBuf,
    pub provisional_status: JobStatus,
    pub exit_code: Option<i32>,
    pub metadata: BTreeMap<String, serde_json::Value>,
    pub raw_output_bytes: u64,
    pub captured_raw_lines: Vec<String>,
}

/// Enrichment and optional monotonic failure override returned by [`PostExitHook`] (`DD-2`, `DD-44-05`).
#[derive(Debug, Clone, Default)]
pub struct PostExitOutcome {
    /// Optional downgrade to `JobStatus::Failed` (monotonic: cannot upgrade Failed/Stopped/TimedOut to Succeeded).
    pub override_failed: bool,
    pub failure_reason: Option<String>,
    pub modified_files: Vec<String>,
    pub screenshot_paths: Vec<String>,
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub extra_metadata: BTreeMap<String, serde_json::Value>,
    pub append_log_lines: Vec<String>,
}

/// Generic process-group spawn request consumed by coder and verifier crates (`DD-2`, `DD-48-3`, `DD-62-3`, `DD-44-04`).
pub struct SpawnJobRequest {
    /// Optional caller-precomputed `job_id` (validated via [`validate_job_id`]); auto-generated when `None`.
    pub job_id: Option<String>,
    /// Optional `0o700` relative subdirectories created inside `<job_dir>/` prior to spawn (e.g. `["screenshots"]`).
    pub create_subdirs: Vec<String>,
    pub channel: String,
    pub engine: String,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub clear_env: bool,
    pub max_runtime: Duration,
    /// Optional sliding inactivity watchdog (`DD-62-3`, `#52`).
    pub idle_timeout: Option<Duration>,
    /// Optional zero-output first-byte startup watchdog (`DD-44-04`).
    pub first_byte_timeout: Option<Duration>,
    pub initial_metadata: BTreeMap<String, serde_json::Value>,
    pub line_transform: Option<LineTransform>,
    pub post_exit_hook: Option<PostExitHook>,
    pub attempt_label: Option<String>,
    pub fallback_candidates: Vec<FallbackCommandCandidate>,
    pub retry_on_failure: Option<RetryOnFailurePredicate>,
    pub attempt_outcome_hook: Option<AttemptOutcomeHook>,
}

impl SpawnJobRequest {
    fn validate(&self) -> SplitFlowResult<()> {
        if let Some(ref id) = self.job_id {
            validate_job_id(id)?;
        }
        for sub in &self.create_subdirs {
            let trimmed = sub.trim();
            if trimmed.is_empty()
                || trimmed.contains('/')
                || trimmed.contains('\\')
                || trimmed == "."
                || trimmed == ".."
            {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SpawnJobRequest.create_subdirs entry '{sub}' must be a single safe directory name"
                )));
            }
        }
        if self.channel.trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SpawnJobRequest.channel must not be empty".into(),
            ));
        }
        if self.engine.trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SpawnJobRequest.engine must not be empty".into(),
            ));
        }
        if self.program.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SpawnJobRequest.program must not be empty".into(),
            ));
        }
        if self.max_runtime < MIN_MAX_RUNTIME {
            return Err(SplitFlowError::ContractViolation(format!(
                "SpawnJobRequest.max_runtime ({:?}) must be >= {:?}",
                self.max_runtime, MIN_MAX_RUNTIME
            )));
        }
        if let Some(idle) = self.idle_timeout {
            if idle < MIN_IDLE_TIMEOUT {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SpawnJobRequest.idle_timeout ({:?}) must be >= {:?}",
                    idle, MIN_IDLE_TIMEOUT
                )));
            }
        }
        if let Some(fb) = self.first_byte_timeout {
            if fb < MIN_FIRST_BYTE_TIMEOUT {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SpawnJobRequest.first_byte_timeout ({fb:?}) must be >= {MIN_FIRST_BYTE_TIMEOUT:?}"
                )));
            }
        }
        if !self.cwd.is_dir() {
            return Err(SplitFlowError::ContractViolation(format!(
                "SpawnJobRequest.cwd '{}' does not exist or is not a directory",
                self.cwd.display()
            )));
        }
        for (idx, candidate) in self.fallback_candidates.iter().enumerate() {
            if candidate.label.trim().is_empty() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SpawnJobRequest.fallback_candidates[{idx}].label must not be empty"
                )));
            }
            if candidate.program.is_empty() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SpawnJobRequest.fallback_candidates[{idx}].program must not be empty"
                )));
            }
        }
        Ok(())
    }
}

struct ActivityTracker {
    started_instant: Instant,
    raw_output_bytes: AtomicU64,
    last_activity_offset_ms: AtomicU64,
    last_activity_epoch_ms: AtomicU64,
}

impl ActivityTracker {
    fn new() -> Self {
        let now_ms = Utc::now().timestamp_millis().max(0) as u64;
        Self {
            started_instant: Instant::now(),
            raw_output_bytes: AtomicU64::new(0),
            last_activity_offset_ms: AtomicU64::new(0),
            last_activity_epoch_ms: AtomicU64::new(now_ms),
        }
    }

    fn record_bytes(&self, bytes: usize) {
        if bytes > 0 {
            self.raw_output_bytes
                .fetch_add(bytes as u64, Ordering::Relaxed);
            self.touch();
        }
    }

    fn touch(&self) {
        let offset_ms = self.started_instant.elapsed().as_millis() as u64;
        let epoch_ms = Utc::now().timestamp_millis().max(0) as u64;
        self.last_activity_offset_ms
            .store(offset_ms, Ordering::Release);
        self.last_activity_epoch_ms
            .store(epoch_ms, Ordering::Release);
    }

    fn inject_into_metadata(&self, metadata: &mut BTreeMap<String, serde_json::Value>) {
        let bytes = self.raw_output_bytes.load(Ordering::Relaxed);
        let epoch_ms = self.last_activity_epoch_ms.load(Ordering::Acquire) as i64;
        metadata.insert("raw_output_bytes".into(), json!(bytes));
        if let Some(dt) = DateTime::<Utc>::from_timestamp_millis(epoch_ms) {
            metadata.insert(
                "last_activity_at".into(),
                json!(dt.to_rfc3339_opts(SecondsFormat::Millis, true)),
            );
        }
    }
}

async fn wait_for_idle_timeout(tracker: &ActivityTracker, idle_timeout: Duration) -> u64 {
    loop {
        let last_offset_ms = tracker.last_activity_offset_ms.load(Ordering::Acquire);
        let last_instant = tracker.started_instant + Duration::from_millis(last_offset_ms);
        let idle_deadline = last_instant + idle_timeout;
        let now = Instant::now();
        if now >= idle_deadline {
            return now.saturating_duration_since(last_instant).as_secs();
        }
        tokio::time::sleep_until(idle_deadline).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LifecycleState {
    Active { pgid: i32 },
    Reaped,
}

struct JobHandle {
    lifecycle: Mutex<LifecycleState>,
    activity: Arc<ActivityTracker>,
    stop_tx: mpsc::Sender<String>,
    watch_rx: watch::Receiver<JobSnapshot>,
}

/// Asynchronous Unix process-group (`pgid`) supervisor with atomic disk snapshots and notification hooks (`DD-3`).
pub struct UnixProcessSupervisor {
    config: ValidatedSupervisorConfig,
    store: Arc<JobStore>,
    notifier: Arc<dyn NotificationHookAdapter>,
    jobs: Arc<RwLock<HashMap<String, Arc<JobHandle>>>>,
}

impl UnixProcessSupervisor {
    /// Validate configuration and construct a supervisor with a custom notification hook.
    pub fn new(
        config: SupervisorConfig,
        notifier: Arc<dyn NotificationHookAdapter>,
    ) -> SplitFlowResult<Self> {
        let validated = config.validate()?;
        let store = Arc::new(JobStore::new(validated.state_dir().to_path_buf()));
        Ok(Self {
            config: validated,
            store,
            notifier,
            jobs: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Validate configuration and construct a supervisor with [`NoopNotificationHook`].
    pub fn with_noop_notifier(config: SupervisorConfig) -> SplitFlowResult<Self> {
        Self::new(config, Arc::new(NoopNotificationHook))
    }

    /// Return the canonicalized `state_dir` used by this supervisor.
    pub fn state_dir(&self) -> &std::path::Path {
        self.config.state_dir()
    }

    /// Non-blocking process-group spawn: creates `<state_dir>/<job_id>/`, transitions `QUEUED -> RUNNING`,
    /// spawns background supervision, and returns `job_id` immediately (`DD-2`, `DD-3`).
    pub async fn spawn_job(&self, req: SpawnJobRequest) -> SplitFlowResult<String> {
        req.validate()?;

        let job_id = req.job_id.clone().unwrap_or_else(generate_job_id);
        let (job_dir, output_log_path) = self.store.create_job_dir(&job_id)?;

        for sub in &req.create_subdirs {
            let subdir = job_dir.join(sub.trim());
            ensure_not_symlink(&subdir)?;
            std::fs::create_dir_all(&subdir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o700))?;
            }
        }

        let activity = Arc::new(ActivityTracker::new());

        let mut snapshot = JobSnapshot {
            job_id: job_id.clone(),
            channel: req.channel.trim().to_string(),
            engine: req.engine.trim().to_string(),
            status: JobStatus::Queued,
            started_at: now_rfc3339_ms(),
            finished_at: None,
            exit_code: None,
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata: req.initial_metadata,
        };
        activity.inject_into_metadata(&mut snapshot.metadata);

        self.store.write_snapshot_atomic(&job_dir, &snapshot)?;

        let mut command = Command::new(&req.program);
        command
            .args(&req.args)
            .current_dir(&req.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if req.clear_env {
            command.env_clear();
        }
        command.envs(&req.env);

        #[cfg(unix)]
        {
            command.process_group(0);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                snapshot.status = JobStatus::Failed;
                snapshot.finished_at = Some(now_rfc3339_ms());
                snapshot
                    .metadata
                    .insert("spawn_error".into(), json!(err.to_string()));
                let _ = self.store.write_snapshot_atomic(&job_dir, &snapshot);
                dispatch_notification(
                    Arc::clone(&self.notifier),
                    Arc::clone(&self.store),
                    snapshot,
                );
                return Err(SplitFlowError::ProcessSupervision(format!(
                    "failed to spawn job '{job_id}': {err}"
                )));
            }
        };

        let child_pid = child.id().ok_or_else(|| {
            SplitFlowError::ProcessSupervision(format!(
                "spawned child for job '{job_id}' had no OS PID"
            ))
        })?;
        let pgid = i32::try_from(child_pid).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "child PID {child_pid} exceeds i32 range: {err}"
            ))
        })?;

        snapshot.status = JobStatus::Running;
        snapshot.metadata.insert("pgid".into(), json!(pgid));
        if let Err(err) = self.store.write_snapshot_atomic(&job_dir, &snapshot) {
            send_pgid_signal(pgid, libc::SIGKILL);
            let _ = child.wait().await;
            return Err(err);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (watch_tx, watch_rx) = watch::channel(snapshot.clone());
        let (stop_tx, stop_rx) = mpsc::channel::<String>(1);

        let handle = Arc::new(JobHandle {
            lifecycle: Mutex::new(LifecycleState::Active { pgid }),
            activity: Arc::clone(&activity),
            stop_tx,
            watch_rx,
        });

        self.jobs
            .write()
            .await
            .insert(job_id.clone(), Arc::clone(&handle));

        let store = Arc::clone(&self.store);
        let notifier = Arc::clone(&self.notifier);
        let grace_period = self.config.kill_grace_period();
        let hook_timeout = self.config.post_exit_hook_timeout();
        let max_runtime = req.max_runtime;
        let idle_timeout = req.idle_timeout;
        let first_byte_timeout = req.first_byte_timeout;
        let line_transform = req.line_transform;
        let post_exit_hook = req.post_exit_hook;
        let cwd = req.cwd;
        let env = req.env;
        let clear_env = req.clear_env;
        let current_attempt_label = req
            .attempt_label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or_else(|| snapshot.engine.clone());
        let fallback_candidates = VecDeque::from(req.fallback_candidates);
        let retry_on_failure = req.retry_on_failure;
        let attempt_outcome_hook = req.attempt_outcome_hook;

        tokio::spawn(async move {
            supervise_job(SuperviseArgs {
                job_dir,
                output_log_path,
                child,
                pgid,
                stdout,
                stderr,
                handle,
                activity,
                watch_tx,
                stop_rx,
                snapshot,
                store,
                notifier,
                max_runtime,
                idle_timeout,
                first_byte_timeout,
                grace_period,
                hook_timeout,
                line_transform,
                post_exit_hook,
                cwd,
                env,
                clear_env,
                current_attempt_label,
                fallback_candidates,
                retry_on_failure,
                attempt_outcome_hook,
            })
            .await;
        });

        Ok(job_id)
    }

    fn reconcile_stale_disk_snapshot(
        &self,
        job_id: &str,
        mut snapshot: JobSnapshot,
    ) -> SplitFlowResult<JobSnapshot> {
        if !is_terminal(snapshot.status) {
            snapshot.status = JobStatus::Failed;
            snapshot.finished_at = Some(now_rfc3339_ms());
            snapshot
                .metadata
                .insert("reconciled_after_restart".into(), json!(true));
            let dir = self.store.job_dir(job_id)?;
            self.store.write_snapshot_atomic(&dir, &snapshot)?;
        }
        Ok(snapshot)
    }
}

#[async_trait]
impl JobSupervisor for UnixProcessSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;
        let limit = tail_lines.min(MAX_LOG_TAIL_LINES);

        let maybe_handle = self.jobs.read().await.get(job_id).cloned();
        let mut snapshot = if let Some(handle) = maybe_handle {
            let mut snap = handle.watch_rx.borrow().clone();
            if !is_terminal(snap.status) {
                handle.activity.inject_into_metadata(&mut snap.metadata);
            }
            snap
        } else {
            let disk = self
                .store
                .read_snapshot(job_id)?
                .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
            self.reconcile_stale_disk_snapshot(job_id, disk)?
        };

        snapshot.log_tail = self.store.read_log_tail(job_id, limit)?;
        Ok(snapshot)
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        let maybe_handle = self.jobs.read().await.get(job_id).cloned();
        let mut snapshot = if let Some(handle) = maybe_handle {
            let current = handle.watch_rx.borrow().clone();
            if is_terminal(current.status) {
                current
            } else {
                let _ = handle.stop_tx.try_send(reason.trim().to_string());
                let mut rx = handle.watch_rx.clone();
                let waited = rx
                    .wait_for(|snap| is_terminal(snap.status))
                    .await
                    .ok()
                    .map(|snap| snap.clone());
                waited.unwrap_or_else(|| rx.borrow().clone())
            }
        } else {
            let disk = self
                .store
                .read_snapshot(job_id)?
                .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?;
            self.reconcile_stale_disk_snapshot(job_id, disk)?
        };

        snapshot.log_tail = self.store.read_log_tail(job_id, MAX_LOG_TAIL_LINES)?;
        Ok(snapshot)
    }
}

struct SuperviseArgs {
    job_dir: PathBuf,
    output_log_path: PathBuf,
    child: tokio::process::Child,
    pgid: i32,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    handle: Arc<JobHandle>,
    activity: Arc<ActivityTracker>,
    watch_tx: watch::Sender<JobSnapshot>,
    stop_rx: mpsc::Receiver<String>,
    snapshot: JobSnapshot,
    store: Arc<JobStore>,
    notifier: Arc<dyn NotificationHookAdapter>,
    max_runtime: Duration,
    idle_timeout: Option<Duration>,
    first_byte_timeout: Option<Duration>,
    grace_period: Duration,
    hook_timeout: Duration,
    line_transform: Option<LineTransform>,
    post_exit_hook: Option<PostExitHook>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
    clear_env: bool,
    current_attempt_label: String,
    fallback_candidates: VecDeque<FallbackCommandCandidate>,
    retry_on_failure: Option<RetryOnFailurePredicate>,
    attempt_outcome_hook: Option<AttemptOutcomeHook>,
}

async fn supervise_job(mut args: SuperviseArgs) {
    let overall_deadline = Instant::now() + args.max_runtime;

    let log_writer = match tokio::fs::OpenOptions::new()
        .append(true)
        .open(&args.output_log_path)
        .await
    {
        Ok(file) => Some(Arc::new(Mutex::new(file))),
        Err(err) => {
            warn!(
                job_id = %args.snapshot.job_id,
                error = %err,
                "failed to open output.log for streaming"
            );
            None
        }
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TimeoutKind {
        FirstByte,
        Idle(u64),
        MaxRuntime,
    }

    enum TerminationTrigger {
        NaturalExit,
        Stopped(String),
        TimedOut(TimeoutKind),
    }

    let mut child = args.child;
    let mut pgid = args.pgid;
    let mut stdout = args.stdout;
    let mut stderr = args.stderr;
    let mut current_label = args.current_attempt_label;
    let mut fallback_candidates = args.fallback_candidates;
    let retry_on_failure = args.retry_on_failure;
    let attempt_outcome_hook = args.attempt_outcome_hook;

    let (provisional_status, exit_code, final_raw_bytes, final_captured_lines) = loop {
        let attempt_raw_bytes = Arc::new(AtomicU64::new(0));
        let first_byte_notify = Arc::new(tokio::sync::Notify::new());
        let raw_capture = Arc::new(Mutex::new(VecDeque::with_capacity(
            MAX_CAPTURED_ATTEMPT_LINES.min(64),
        )));

        let mut stdout_task = stdout.take().map(|pipe| {
            let writer = log_writer.clone();
            let transform = args.line_transform.clone();
            let capture = Some(Arc::clone(&raw_capture));
            let tracker = Arc::clone(&args.activity);
            let byte_counter = Arc::clone(&attempt_raw_bytes);
            let notify = Arc::clone(&first_byte_notify);
            tokio::spawn(async move {
                pump_stream(pipe, writer, transform, capture, tracker, byte_counter, notify).await
            })
        });
        let mut stderr_task = stderr.take().map(|pipe| {
            let writer = log_writer.clone();
            let transform = args.line_transform.clone();
            let capture = Some(Arc::clone(&raw_capture));
            let tracker = Arc::clone(&args.activity);
            let byte_counter = Arc::clone(&attempt_raw_bytes);
            let notify = Arc::clone(&first_byte_notify);
            tokio::spawn(async move {
                pump_stream(pipe, writer, transform, capture, tracker, byte_counter, notify).await
            })
        });

        let leader_rx = spawn_leader_wnowait_waiter(pgid);
        tokio::pin!(leader_rx);

        let timeout_sleep = tokio::time::sleep_until(overall_deadline);
        tokio::pin!(timeout_sleep);

        let idle_fut = async {
            match args.idle_timeout {
                Some(idle_dur) => wait_for_idle_timeout(&args.activity, idle_dur).await,
                None => std::future::pending::<u64>().await,
            }
        };
        tokio::pin!(idle_fut);

        let first_byte_deadline = args.first_byte_timeout.and_then(|fb| {
            let dl = Instant::now() + fb;
            if dl < overall_deadline {
                Some((dl, fb))
            } else {
                None
            }
        });
        let mut first_byte_armed = first_byte_deadline.is_some();

        let mut leader_exited = false;

        let trigger = loop {
            let notified = first_byte_notify.notified();
            if first_byte_armed && attempt_raw_bytes.load(Ordering::Acquire) > 0 {
                first_byte_armed = false;
            }
            let active_fb = if first_byte_armed {
                first_byte_deadline.map(|(dl, _)| dl)
            } else {
                None
            };

            tokio::select! {
                _ = &mut leader_rx => {
                    leader_exited = true;
                    break TerminationTrigger::NaturalExit;
                }
                _ = &mut timeout_sleep => {
                    break TerminationTrigger::TimedOut(TimeoutKind::MaxRuntime);
                }
                idle_secs = &mut idle_fut => {
                    break TerminationTrigger::TimedOut(TimeoutKind::Idle(idle_secs));
                }
                _ = async {
                    match active_fb {
                        Some(dl) => tokio::time::sleep_until(dl).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if attempt_raw_bytes.load(Ordering::Acquire) == 0 {
                        break TerminationTrigger::TimedOut(TimeoutKind::FirstByte);
                    }
                    first_byte_armed = false;
                }
                _ = notified, if first_byte_armed => {
                    first_byte_armed = false;
                }
                maybe_reason = args.stop_rx.recv() => {
                    break TerminationTrigger::Stopped(maybe_reason.unwrap_or_default());
                }
            }
        };

        let is_natural_exit = matches!(trigger, TerminationTrigger::NaturalExit);
        let timeout_kind = match &trigger {
            TerminationTrigger::TimedOut(kind) => Some(*kind),
            _ => None,
        };

        let mut provisional_status = match trigger {
            TerminationTrigger::NaturalExit => {
                {
                    let mut state = args.handle.lifecycle.lock().await;
                    if let LifecycleState::Active { pgid } = *state {
                        send_pgid_signal(pgid, libc::SIGKILL);
                        *state = LifecycleState::Reaped;
                    }
                }
                JobStatus::Succeeded
            }
            TerminationTrigger::Stopped(reason) => {
                if !reason.is_empty() {
                    args.snapshot
                        .metadata
                        .insert("stop_reason".into(), json!(reason));
                }
                terminate_process_group(
                    &args.handle.lifecycle,
                    pgid,
                    args.grace_period,
                    &mut leader_exited,
                    leader_rx.as_mut(),
                )
                .await;
                JobStatus::Stopped
            }
            TerminationTrigger::TimedOut(_) => {
                terminate_process_group(
                    &args.handle.lifecycle,
                    pgid,
                    args.grace_period,
                    &mut leader_exited,
                    leader_rx.as_mut(),
                )
                .await;
                JobStatus::TimedOut
            }
        };

        let exit_code = match child.wait().await {
            Ok(status) => {
                if provisional_status == JobStatus::Succeeded && !status.success() {
                    provisional_status = JobStatus::Failed;
                }
                status.code()
            }
            Err(err) => {
                warn!(
                    job_id = %args.snapshot.job_id,
                    error = %err,
                    "child.wait() returned error during reap"
                );
                if provisional_status == JobStatus::Succeeded {
                    provisional_status = JobStatus::Failed;
                }
                None
            }
        };

        let drain_fut = async {
            if let Some(task) = stdout_task.as_mut() {
                let _ = task.await;
            }
            if let Some(task) = stderr_task.as_mut() {
                let _ = task.await;
            }
        };
        if tokio::time::timeout(PIPE_DRAIN_DEADLINE, drain_fut)
            .await
            .is_err()
        {
            if let Some(task) = stdout_task {
                task.abort();
            }
            if let Some(task) = stderr_task {
                task.abort();
            }
        }

        if let Some(ref writer) = log_writer {
            let mut guard = writer.lock().await;
            let _ = guard.flush().await;
        }

        let attempt_bytes = attempt_raw_bytes.load(Ordering::Acquire);
        let captured_lines: Vec<String> = raw_capture.lock().await.iter().cloned().collect();

        if is_natural_exit {
            if provisional_status == JobStatus::Succeeded {
                if let Some(ref outcome_hook) = attempt_outcome_hook {
                    outcome_hook(&current_label, exit_code, &captured_lines, false);
                }
            } else if provisional_status == JobStatus::Failed {
                if let Ok(reason) = args.stop_rx.try_recv() {
                    if !reason.is_empty() {
                        args.snapshot
                            .metadata
                            .insert("stop_reason".into(), json!(reason));
                    }
                    break (JobStatus::Stopped, exit_code, attempt_bytes, captured_lines);
                }

                let is_quota = retry_on_failure
                    .as_ref()
                    .map(|pred| pred(exit_code, &captured_lines))
                    .unwrap_or(false);

                if let Some(ref outcome_hook) = attempt_outcome_hook {
                    outcome_hook(&current_label, exit_code, &captured_lines, is_quota);
                }

                let should_retry =
                    is_quota && !fallback_candidates.is_empty() && overall_deadline > Instant::now();

                if should_retry {
                    if let Some(next_candidate) = fallback_candidates.pop_front() {
                        let prev_label = current_label.clone();
                        let transition_line = format!(
                            "[splitflow] model '{prev_label}' exhausted quota (exit_code={exit_code:?}); falling back to '{}'\n",
                            next_candidate.label
                        );
                        if let Some(ref writer) = log_writer {
                            let mut guard = writer.lock().await;
                            let _ = guard.write_all(transition_line.as_bytes()).await;
                            let _ = guard.flush().await;
                        }

                        record_fallback_metadata(
                            &mut args.snapshot.metadata,
                            &prev_label,
                            &next_candidate.label,
                            exit_code,
                        );

                        let mut cmd = Command::new(&next_candidate.program);
                        cmd.args(&next_candidate.args)
                            .current_dir(&args.cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::piped())
                            .kill_on_drop(true);
                        if args.clear_env {
                            cmd.env_clear();
                        }
                        cmd.envs(&args.env);

                        #[cfg(unix)]
                        {
                            cmd.process_group(0);
                        }

                        match cmd.spawn() {
                            Ok(mut next_child) => {
                                let new_pgid = next_child
                                    .id()
                                    .and_then(|pid| i32::try_from(pid).ok());
                                if let Some(new_pgid) = new_pgid {
                                    args.activity.touch();
                                    {
                                        let mut state = args.handle.lifecycle.lock().await;
                                        *state = LifecycleState::Active { pgid: new_pgid };
                                    }
                                    args.snapshot
                                        .metadata
                                        .insert("pgid".into(), json!(new_pgid));
                                    args.activity
                                        .inject_into_metadata(&mut args.snapshot.metadata);
                                    args.snapshot.status = JobStatus::Running;
                                    if let Err(err) = args
                                        .store
                                        .write_snapshot_atomic(&args.job_dir, &args.snapshot)
                                    {
                                        warn!(
                                            job_id = %args.snapshot.job_id,
                                            error = %err,
                                            "failed to persist fallback RUNNING snapshot.json"
                                        );
                                    }
                                    let _ = args.watch_tx.send(args.snapshot.clone());

                                    stdout = next_child.stdout.take();
                                    stderr = next_child.stderr.take();
                                    child = next_child;
                                    pgid = new_pgid;
                                    current_label = next_candidate.label;
                                    continue;
                                } else {
                                    let _ = next_child.kill().await;
                                    let _ = next_child.wait().await;
                                    args.snapshot.metadata.insert(
                                        "spawn_error".into(),
                                        json!("fallback child had no valid i32 OS PID"),
                                    );
                                    break (JobStatus::Failed, None, attempt_bytes, captured_lines);
                                }
                            }
                            Err(err) => {
                                args.snapshot
                                    .metadata
                                    .insert("spawn_error".into(), json!(err.to_string()));
                                break (JobStatus::Failed, None, attempt_bytes, captured_lines);
                            }
                        }
                    }
                }
            }
        }

        if let Some(kind) = timeout_kind {
            match kind {
                TimeoutKind::FirstByte => {
                    args.snapshot
                        .metadata
                        .insert("timeout_reason".into(), json!("first_byte_timeout"));
                    if let Some((_, fb)) = first_byte_deadline {
                        args.snapshot.metadata.insert(
                            "first_byte_timeout_ms".into(),
                            json!(fb.as_millis() as u64),
                        );
                        args.snapshot
                            .metadata
                            .insert("first_byte_timeout_seconds".into(), json!(fb.as_secs()));
                    }
                }
                TimeoutKind::Idle(idle_secs) => {
                    args.snapshot
                        .metadata
                        .insert("timeout_reason".into(), json!("idle_timeout"));
                    args.snapshot
                        .metadata
                        .insert("idle_elapsed_seconds".into(), json!(idle_secs));
                    if let Some(idle_cfg) = args.idle_timeout {
                        args.snapshot
                            .metadata
                            .insert("idle_timeout_seconds".into(), json!(idle_cfg.as_secs()));
                    }
                }
                TimeoutKind::MaxRuntime => {
                    args.snapshot
                        .metadata
                        .insert("timeout_reason".into(), json!("max_runtime"));
                }
            }
        }

        break (provisional_status, exit_code, attempt_bytes, captured_lines);
    };

    if let Some(ref writer) = log_writer {
        let mut guard = writer.lock().await;
        let _ = guard.flush().await;
    }

    args.activity
        .inject_into_metadata(&mut args.snapshot.metadata);

    // Run optional PostExitHook while job status remains JobStatus::Running (DD-2, DD-44-05).
    let mut final_status = provisional_status;
    if let Some(hook) = args.post_exit_hook {
        let ctx = PostExitContext {
            job_id: args.snapshot.job_id.clone(),
            job_dir: args.job_dir.clone(),
            provisional_status,
            exit_code,
            metadata: args.snapshot.metadata.clone(),
            raw_output_bytes: final_raw_bytes,
            captured_raw_lines: final_captured_lines,
        };

        let outcome = match tokio::time::timeout(args.hook_timeout, hook(ctx)).await {
            Ok(outcome) => outcome,
            Err(_) => {
                let mut extra = BTreeMap::new();
                extra.insert("post_exit_hook_timeout".into(), json!(true));
                PostExitOutcome {
                    override_failed: true,
                    failure_reason: Some("post_exit_hook timed out".into()),
                    extra_metadata: extra,
                    ..PostExitOutcome::default()
                }
            }
        };

        if !outcome.append_log_lines.is_empty() {
            if let Some(ref writer) = log_writer {
                let mut guard = writer.lock().await;
                for line in &outcome.append_log_lines {
                    let mut buf = line.trim_end_matches(['\r', '\n']).to_owned();
                    buf.push('\n');
                    let _ = guard.write_all(buf.as_bytes()).await;
                }
                let _ = guard.flush().await;
            }
        }

        // Monotonic status rule: PostExitHook can only downgrade Succeeded -> Failed.
        if provisional_status == JobStatus::Succeeded && outcome.override_failed {
            final_status = JobStatus::Failed;
        }
        if let Some(reason) = outcome.failure_reason {
            args.snapshot
                .metadata
                .insert("failure_reason".into(), json!(reason));
        }
        args.snapshot.modified_files = outcome.modified_files;
        args.snapshot.screenshot_paths = outcome.screenshot_paths;
        args.snapshot.uncaught_exceptions = outcome.uncaught_exceptions;
        args.snapshot.console_errors = outcome.console_errors;
        for (k, v) in outcome.extra_metadata {
            args.snapshot.metadata.insert(k, v);
        }
    }

    if let Some(writer) = log_writer {
        let mut guard = writer.lock().await;
        let _ = guard.flush().await;
    }

    args.snapshot.status = final_status;
    args.snapshot.exit_code = exit_code;
    args.snapshot.finished_at = Some(now_rfc3339_ms());

    if let Err(err) = args
        .store
        .write_snapshot_atomic(&args.job_dir, &args.snapshot)
    {
        warn!(
            job_id = %args.snapshot.job_id,
            error = %err,
            "failed to persist terminal snapshot.json"
        );
    }

    let _ = args.watch_tx.send(args.snapshot.clone());

    dispatch_notification(args.notifier, args.store, args.snapshot);
}

async fn terminate_process_group(
    lifecycle: &Mutex<LifecycleState>,
    pgid: i32,
    grace_period: Duration,
    leader_exited: &mut bool,
    mut leader_rx: Pin<&mut oneshot::Receiver<Result<(), i32>>>,
) {
    {
        let state = lifecycle.lock().await;
        if let LifecycleState::Active { pgid } = *state {
            send_pgid_signal(pgid, libc::SIGTERM);
        } else {
            return;
        }
    }

    let deadline = Instant::now() + grace_period;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let step = remaining.min(GRACE_POLL_INTERVAL);

        if !*leader_exited {
            tokio::select! {
                _ = &mut leader_rx => {
                    *leader_exited = true;
                }
                _ = tokio::time::sleep(step) => {}
            }
        } else if !has_live_non_zombie_members(pgid) {
            break;
        } else {
            tokio::time::sleep(step).await;
        }

        if *leader_exited && !has_live_non_zombie_members(pgid) {
            break;
        }
    }

    let needs_sigkill = !*leader_exited || has_live_non_zombie_members(pgid);
    if needs_sigkill {
        let state = lifecycle.lock().await;
        if let LifecycleState::Active { pgid } = *state {
            send_pgid_signal(pgid, libc::SIGKILL);
        }
    }

    if !*leader_exited {
        let _ = leader_rx.await;
        *leader_exited = true;
    }

    let mut state = lifecycle.lock().await;
    *state = LifecycleState::Reaped;
}

fn spawn_leader_wnowait_waiter(pgid: i32) -> oneshot::Receiver<Result<(), i32>> {
    let (tx, rx) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        {
            let mut siginfo: libc::siginfo_t = unsafe { std::mem::zeroed() };
            loop {
                let rc = unsafe {
                    libc::waitid(
                        libc::P_PID,
                        pgid as libc::id_t,
                        &mut siginfo,
                        libc::WEXITED | libc::WNOWAIT,
                    )
                };
                if rc == 0 {
                    let _ = tx.send(Ok(()));
                    return;
                }
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
                if errno == libc::EINTR {
                    continue;
                }
                let _ = tx.send(Err(errno));
                return;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = pgid;
            let _ = tx.send(Ok(()));
        }
    });
    rx
}

#[cfg(unix)]
fn send_pgid_signal(pgid: i32, signal: libc::c_int) {
    if pgid <= 0 {
        return;
    }
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        if errno != Some(libc::ESRCH) {
            warn!(pgid, signal, ?errno, "kill(-pgid, signal) returned error");
        }
    }
}

#[cfg(not(unix))]
fn send_pgid_signal(_pgid: i32, _signal: i32) {}

#[cfg(target_os = "macos")]
fn has_live_non_zombie_members(pgid: i32) -> bool {
    const KINFO_PROC_SIZE: usize = 648;
    const KINFO_PROC_P_STAT_OFFSET: usize = 36;
    const SZOMB: u8 = 5;

    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, pgid];
    let mut size: libc::size_t = 0;

    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return false;
    }

    let mut alloc_size = size + 4 * KINFO_PROC_SIZE;
    let mut buf: Vec<u8> = vec![0u8; alloc_size];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut alloc_size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error();
        return errno == Some(libc::ENOMEM);
    }
    if alloc_size == 0 {
        return false;
    }

    let count = alloc_size / KINFO_PROC_SIZE;
    for i in 0..count {
        let p_stat = buf[i * KINFO_PROC_SIZE + KINFO_PROC_P_STAT_OFFSET];
        if p_stat != SZOMB {
            return true;
        }
    }

    false
}

#[cfg(target_os = "linux")]
fn has_live_non_zombie_members(pgid: i32) -> bool {
    let entries = match std::fs::read_dir("/proc") {
        Ok(entries) => entries,
        Err(_) => return true,
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let stat_path = entry.path().join("stat");
        let Ok(stat) = std::fs::read_to_string(stat_path) else {
            continue;
        };
        if let Some((state, pgrp)) = parse_linux_proc_stat(&stat) {
            if pgrp == pgid && state != 'Z' && state != 'X' {
                return true;
            }
        }
    }

    false
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "linux")))]
fn has_live_non_zombie_members(_pgid: i32) -> bool {
    true
}

#[cfg(not(unix))]
fn has_live_non_zombie_members(_pgid: i32) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn parse_linux_proc_stat(stat: &str) -> Option<(char, i32)> {
    let rparen = stat.rfind(')')?;
    let rest = stat.get(rparen + 2..)?;
    let mut parts = rest.split_whitespace();
    let state = parts.next()?.chars().next()?;
    let _ppid = parts.next()?;
    let pgrp: i32 = parts.next()?.parse().ok()?;
    Some((state, pgrp))
}

fn record_fallback_metadata(
    metadata: &mut BTreeMap<String, serde_json::Value>,
    prev_label: &str,
    next_label: &str,
    exit_code: Option<i32>,
) {
    metadata.insert("selected_model".into(), json!(next_label));

    match metadata.get_mut("attempted_models") {
        Some(serde_json::Value::Array(arr)) => {
            arr.push(json!(next_label));
        }
        _ => {
            metadata.insert("attempted_models".into(), json!([prev_label, next_label]));
        }
    }

    let event = json!({
        "from": prev_label,
        "to": next_label,
        "exit_code": exit_code,
        "reason": "quota_exhausted",
    });
    match metadata.get_mut("fallback_events") {
        Some(serde_json::Value::Array(arr)) => {
            arr.push(event);
        }
        _ => {
            metadata.insert("fallback_events".into(), json!([event]));
        }
    }
}

/// Chunk-bounded (`64 KiB`) pipe reader with atomic raw-byte activity tracking (`DD-62-3`),
/// per-attempt first-byte accounting (`DD-44-04`), lossy UTF-8 decoding, bounded raw-line capture,
/// and optional `line_transform` (`DD-4`, `DD-48-3`).
async fn pump_stream<R: AsyncRead + Unpin>(
    reader: R,
    writer: Option<Arc<Mutex<tokio::fs::File>>>,
    transform: Option<LineTransform>,
    raw_capture: Option<Arc<Mutex<VecDeque<String>>>>,
    activity: Arc<ActivityTracker>,
    byte_counter: Arc<AtomicU64>,
    first_byte_notify: Arc<tokio::sync::Notify>,
) {
    let mut buf_reader = BufReader::new(reader);
    let mut chunk = Vec::with_capacity(4096);

    loop {
        chunk.clear();
        let mut saw_newline = false;
        let mut reached_eof = false;

        while chunk.len() < MAX_LINE_CHUNK_BYTES {
            let available = match buf_reader.fill_buf().await {
                Ok([]) => {
                    reached_eof = true;
                    break;
                }
                Ok(buf) => buf,
                Err(_) => {
                    reached_eof = true;
                    break;
                }
            };

            let remaining_cap = MAX_LINE_CHUNK_BYTES - chunk.len();
            let slice = &available[..available.len().min(remaining_cap)];

            let consumed = if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                chunk.extend_from_slice(&slice[..=pos]);
                let consume = pos + 1;
                buf_reader.consume(consume);
                activity.record_bytes(consume);
                saw_newline = true;
                consume
            } else {
                let len = slice.len();
                chunk.extend_from_slice(slice);
                buf_reader.consume(len);
                activity.record_bytes(len);
                len
            };

            if consumed > 0 {
                let prev = byte_counter.fetch_add(consumed as u64, Ordering::AcqRel);
                if prev == 0 {
                    first_byte_notify.notify_one();
                }
            }

            if saw_newline {
                break;
            }
        }

        if chunk.is_empty() && reached_eof {
            break;
        }

        let decoded = String::from_utf8_lossy(&chunk);

        if let Some(ref capture) = raw_capture {
            let raw_line = if saw_newline {
                let without_nl = decoded.strip_suffix('\n').unwrap_or(&decoded);
                without_nl.strip_suffix('\r').unwrap_or(without_nl)
            } else {
                decoded.strip_suffix('\r').unwrap_or(&decoded)
            };
            let mut guard = capture.lock().await;
            if guard.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                guard.pop_front();
            }
            guard.push_back(raw_line.to_owned());
        }

        if let Some(ref writer) = writer {
            let to_write: Option<String> = if saw_newline {
                let line = decoded
                    .strip_suffix('\n')
                    .unwrap_or(&decoded)
                    .strip_suffix('\r')
                    .unwrap_or_else(|| decoded.strip_suffix('\n').unwrap_or(&decoded));
                if let Some(ref tf) = transform {
                    tf(line).map(|mut s| {
                        s.push('\n');
                        s
                    })
                } else {
                    Some(decoded.into_owned())
                }
            } else if reached_eof {
                let line = decoded.strip_suffix('\r').unwrap_or(&decoded);
                if let Some(ref tf) = transform {
                    tf(line)
                } else {
                    Some(decoded.into_owned())
                }
            } else {
                Some(decoded.into_owned())
            };

            if let Some(text) = to_write {
                let mut guard = writer.lock().await;
                let _ = guard.write_all(text.as_bytes()).await;
            }
        }

        if reached_eof {
            break;
        }
    }
}

fn dispatch_notification(
    notifier: Arc<dyn NotificationHookAdapter>,
    store: Arc<JobStore>,
    mut terminal_snapshot: JobSnapshot,
) {
    tokio::spawn(async move {
        if let Ok(tail) = store.read_log_tail(&terminal_snapshot.job_id, NOTIFY_LOG_TAIL_LINES) {
            terminal_snapshot.log_tail = tail;
        }

        match tokio::time::timeout(
            NOTIFY_DISPATCH_TIMEOUT,
            notifier.notify_job_completed(&terminal_snapshot),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    job_id = %terminal_snapshot.job_id,
                    error = %err,
                    "completion notification hook failed (isolated from job outcome)"
                );
            }
            Err(_) => {
                warn!(
                    job_id = %terminal_snapshot.job_id,
                    "completion notification hook timed out after 10s (isolated from job outcome)"
                );
            }
        }
    });
}

fn is_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
    )
}
