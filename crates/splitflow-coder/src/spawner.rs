use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{
    CoderEngineKind, JobSnapshot, JobStatus, JobSupervisor, SplitFlowError, SplitFlowResult,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, Mutex, RwLock};
use tokio::time::Instant;

use crate::qa::{AgyQaPostExitOutcome, AgyQaProcessSpawner, AgyQaSpawnRequest};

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

/// Callback invoked on natural attempt exit `(attempt_label, exit_code, captured_lines, is_quota)` (`DD-62-2`).
pub type CoderAttemptOutcomeHook =
    Arc<dyn Fn(&str, Option<i32>, &[String], bool) + Send + Sync>;

/// Result of the Post-Run Git Diff & Ignored-File Boundary Guard (`DD-4` / `DD-5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRunAuditOutcome {
    pub passed: bool,
    pub modified_files: Vec<String>,
    pub violations: Vec<String>,
}

/// Pure line condenser invoked for each stdout/stderr line produced by the coder CLI (`DD-5`).
pub type CoderLineFilter = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Asynchronous post-exit audit hook executed while the job remains `JobStatus::Running` (`DD-5`).
pub type CoderPostExitAudit = Box<
    dyn FnOnce(Option<i32>) -> Pin<Box<dyn Future<Output = PostRunAuditOutcome> + Send>> + Send,
>;

/// Terminal stream/status context supplied to [`CoderDiagnosticHook`] (`DD-44-05`).
#[derive(Debug, Clone)]
pub struct CoderPostExitContext {
    pub provisional_status: JobStatus,
    pub exit_code: Option<i32>,
    pub raw_output_bytes: u64,
    pub timeout_reason: Option<String>,
    pub captured_raw_lines: Vec<String>,
}

/// Pure terminal diagnostic classifier hook attached by [`crate::HeadlessCoderAdapter`] (`DD-44-05`).
pub type CoderDiagnosticHook =
    Box<dyn FnOnce(&CoderPostExitContext) -> Option<crate::diagnostics::CoderDiagnostic> + Send>;

/// Decoupled process spawn contract matching `splitflow-supervisor` 1-to-1 (`DD-5`, `DD-48-3`, `DD-62-3`, `DD-44-04`).
pub struct CoderSpawnRequest {
    pub engine: CoderEngineKind,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub max_runtime: Duration,
    pub idle_timeout: Option<Duration>,
    pub first_byte_timeout: Option<Duration>,
    pub initial_metadata: BTreeMap<String, serde_json::Value>,
    pub line_filter: CoderLineFilter,
    pub post_exit_audit: CoderPostExitAudit,
    pub diagnostic_hook: Option<CoderDiagnosticHook>,
    pub attempt_label: Option<String>,
    pub fallback_candidates: Vec<FallbackCommandCandidate>,
    pub retry_on_failure: Option<RetryOnFailurePredicate>,
    pub attempt_outcome_hook: Option<CoderAttemptOutcomeHook>,
}

/// Decoupled spawner port keeping `splitflow-coder` independent from `splitflow-supervisor` (`DD-5`).
#[async_trait]
pub trait CoderProcessSpawner: Send + Sync {
    async fn spawn_coder_process(&self, req: CoderSpawnRequest) -> SplitFlowResult<String>;
}

struct LocalJobState {
    snapshot: JobSnapshot,
    logs: Vec<String>,
    stop_tx: Option<oneshot::Sender<String>>,
}

/// Lightweight in-crate reference [`CoderProcessSpawner`] + [`AgyQaProcessSpawner`] + [`JobSupervisor`].
#[derive(Default, Clone)]
pub struct LocalTestSupervisor {
    counter: Arc<AtomicU64>,
    jobs: Arc<RwLock<BTreeMap<String, Arc<Mutex<LocalJobState>>>>>,
}

impl LocalTestSupervisor {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl CoderProcessSpawner for LocalTestSupervisor {
    async fn spawn_coder_process(&self, req: CoderSpawnRequest) -> SplitFlowResult<String> {
        let seq = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let job_id = format!("coder-job-{seq}");
        let engine_str = engine_kind_label(req.engine).to_string();

        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args)
            .current_dir(&req.cwd)
            .envs(&req.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "failed to spawn coder binary '{}': {err}",
                req.program.to_string_lossy()
            ))
        })?;

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();

        let (stop_tx, mut stop_rx) = oneshot::channel::<String>();

        let initial_snapshot = JobSnapshot {
            job_id: job_id.clone(),
            channel: "coder".into(),
            engine: engine_str.clone(),
            status: JobStatus::Running,
            started_at: now_unix_timestamp(),
            finished_at: None,
            exit_code: None,
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata: req.initial_metadata,
        };

        let state = Arc::new(Mutex::new(LocalJobState {
            snapshot: initial_snapshot,
            logs: Vec::new(),
            stop_tx: Some(stop_tx),
        }));

        self.jobs
            .write()
            .await
            .insert(job_id.clone(), Arc::clone(&state));

        let line_filter = req.line_filter;
        let post_exit_audit = req.post_exit_audit;
        let diagnostic_hook = req.diagnostic_hook;
        let max_runtime = req.max_runtime;
        let first_byte_timeout = req.first_byte_timeout;
        let cwd = req.cwd;
        let env = req.env;
        let mut current_label = req
            .attempt_label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(engine_str);
        let mut fallback_candidates = VecDeque::from(req.fallback_candidates);
        let retry_on_failure = req.retry_on_failure;
        let attempt_outcome_hook = req.attempt_outcome_hook;

        tokio::spawn(async move {
            let overall_deadline = Instant::now() + max_runtime;
            let mut stopped_reason: Option<String> = None;
            let mut timeout_reason: Option<&'static str>;
            let mut exit_code: Option<i32>;
            let mut final_raw_bytes: u64;
            let mut final_captured_lines: Vec<String>;

            loop {
                let attempt_raw_bytes = Arc::new(AtomicU64::new(0));
                let first_byte_notify = Arc::new(tokio::sync::Notify::new());
                let raw_capture = Arc::new(Mutex::new(VecDeque::with_capacity(
                    MAX_CAPTURED_ATTEMPT_LINES.min(64),
                )));

                let stdout_task = stdout.take().map(|out| {
                    let state = Arc::clone(&state);
                    let filter = Arc::clone(&line_filter);
                    let capture = Arc::clone(&raw_capture);
                    let bytes = Arc::clone(&attempt_raw_bytes);
                    let notify = Arc::clone(&first_byte_notify);
                    tokio::spawn(async move {
                        read_local_stream(out, state, filter, capture, bytes, notify).await;
                    })
                });

                let stderr_task = stderr.take().map(|err_stream| {
                    let state = Arc::clone(&state);
                    let filter = Arc::clone(&line_filter);
                    let capture = Arc::clone(&raw_capture);
                    let bytes = Arc::clone(&attempt_raw_bytes);
                    let notify = Arc::clone(&first_byte_notify);
                    tokio::spawn(async move {
                        read_local_stream(err_stream, state, filter, capture, bytes, notify).await;
                    })
                });

                exit_code = None;
                timeout_reason = None;

                let sleep = tokio::time::sleep_until(overall_deadline);
                tokio::pin!(sleep);

                let fb_deadline = first_byte_timeout.and_then(|fb| {
                    let dl = Instant::now() + fb;
                    if dl < overall_deadline {
                        Some((dl, fb))
                    } else {
                        None
                    }
                });
                let mut fb_armed = fb_deadline.is_some();

                loop {
                    let notified = first_byte_notify.notified();
                    if fb_armed && attempt_raw_bytes.load(Ordering::Acquire) > 0 {
                        fb_armed = false;
                    }
                    let active_fb = if fb_armed {
                        fb_deadline.map(|(dl, _)| dl)
                    } else {
                        None
                    };

                    tokio::select! {
                        wait_res = child.wait() => {
                            if let Ok(status) = wait_res {
                                exit_code = status.code();
                            }
                            break;
                        }
                        reason = &mut stop_rx => {
                            stopped_reason = Some(reason.unwrap_or_else(|_| "stopped".into()));
                            let _ = child.kill().await;
                            if let Ok(status) = child.wait().await {
                                exit_code = status.code();
                            }
                            break;
                        }
                        _ = async {
                            match active_fb {
                                Some(dl) => tokio::time::sleep_until(dl).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if attempt_raw_bytes.load(Ordering::Acquire) == 0 {
                                timeout_reason = Some("first_byte_timeout");
                                let _ = child.kill().await;
                                if let Ok(status) = child.wait().await {
                                    exit_code = status.code();
                                }
                                break;
                            }
                            fb_armed = false;
                        }
                        _ = notified, if fb_armed => {
                            fb_armed = false;
                        }
                        _ = &mut sleep => {
                            timeout_reason = Some("max_runtime");
                            let _ = child.kill().await;
                            if let Ok(status) = child.wait().await {
                                exit_code = status.code();
                            }
                            break;
                        }
                    }
                }

                let forced_termination = stopped_reason.is_some() || timeout_reason.is_some();
                if let Some(handle) = stdout_task {
                    if forced_termination {
                        let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
                    } else {
                        let _ = handle.await;
                    }
                }
                if let Some(handle) = stderr_task {
                    if forced_termination {
                        let _ = tokio::time::timeout(Duration::from_millis(100), handle).await;
                    } else {
                        let _ = handle.await;
                    }
                }

                final_raw_bytes = attempt_raw_bytes.load(Ordering::Acquire);
                final_captured_lines = raw_capture.lock().await.iter().cloned().collect();

                if !forced_termination {
                    if exit_code == Some(0) {
                        if let Some(ref hook) = attempt_outcome_hook {
                            hook(&current_label, exit_code, &final_captured_lines, false);
                        }
                    } else {
                        if let Ok(reason) = stop_rx.try_recv() {
                            stopped_reason = Some(reason);
                            break;
                        }

                        let is_quota = retry_on_failure
                            .as_ref()
                            .map(|pred| pred(exit_code, &final_captured_lines))
                            .unwrap_or(false);

                        if let Some(ref hook) = attempt_outcome_hook {
                            hook(&current_label, exit_code, &final_captured_lines, is_quota);
                        }

                        let should_retry = is_quota
                            && !fallback_candidates.is_empty()
                            && overall_deadline > Instant::now();

                        if should_retry {
                            if let Some(next_candidate) = fallback_candidates.pop_front() {
                                let prev_label = current_label.clone();
                                let transition_line = format!(
                                    "[splitflow] model '{prev_label}' exhausted quota (exit_code={exit_code:?}); falling back to '{}'",
                                    next_candidate.label
                                );
                                {
                                    let mut guard = state.lock().await;
                                    guard.logs.push(transition_line);
                                    record_local_fallback_metadata(
                                        &mut guard.snapshot.metadata,
                                        &prev_label,
                                        &next_candidate.label,
                                        exit_code,
                                    );
                                }

                                let mut next_cmd = Command::new(&next_candidate.program);
                                next_cmd
                                    .args(&next_candidate.args)
                                    .current_dir(&cwd)
                                    .envs(&env)
                                    .stdin(Stdio::null())
                                    .stdout(Stdio::piped())
                                    .stderr(Stdio::piped())
                                    .kill_on_drop(true);

                                match next_cmd.spawn() {
                                    Ok(mut next_child) => {
                                        stdout = next_child.stdout.take();
                                        stderr = next_child.stderr.take();
                                        child = next_child;
                                        current_label = next_candidate.label;
                                        continue;
                                    }
                                    Err(err) => {
                                        let mut guard = state.lock().await;
                                        guard
                                            .snapshot
                                            .metadata
                                            .insert("spawn_error".into(), json!(err.to_string()));
                                        exit_code = None;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }

                break;
            }

            let audit = (post_exit_audit)(exit_code).await;

            let mut guard = state.lock().await;
            guard.stop_tx = None;
            guard.snapshot.exit_code = exit_code;
            guard.snapshot.modified_files = audit.modified_files;
            guard.snapshot.finished_at = Some(now_unix_timestamp());

            if !audit.violations.is_empty() {
                guard.snapshot.metadata.insert(
                    "boundary_violations".into(),
                    json!(audit.violations),
                );
            }
            guard
                .snapshot
                .metadata
                .insert("raw_output_bytes".into(), json!(final_raw_bytes));
            if let Some(tr) = timeout_reason {
                guard
                    .snapshot
                    .metadata
                    .insert("timeout_reason".into(), json!(tr));
                if tr == "first_byte_timeout" {
                    if let Some(fb) = first_byte_timeout {
                        guard.snapshot.metadata.insert(
                            "first_byte_timeout_ms".into(),
                            json!(fb.as_millis() as u64),
                        );
                        guard.snapshot.metadata.insert(
                            "first_byte_timeout_seconds".into(),
                            json!(fb.as_secs()),
                        );
                    }
                }
            }

            if let Some(reason) = stopped_reason {
                guard
                    .snapshot
                    .metadata
                    .insert("stop_reason".into(), json!(reason));
                guard.snapshot.status = JobStatus::Stopped;
            } else if timeout_reason.is_some() {
                guard.snapshot.status = JobStatus::TimedOut;
            } else if !audit.passed {
                guard.snapshot.status = JobStatus::Failed;
            } else if exit_code == Some(0) {
                guard.snapshot.status = JobStatus::Succeeded;
            } else {
                guard.snapshot.status = JobStatus::Failed;
            }

            if let Some(hook) = diagnostic_hook {
                let ctx = CoderPostExitContext {
                    provisional_status: guard.snapshot.status,
                    exit_code,
                    raw_output_bytes: final_raw_bytes,
                    timeout_reason: timeout_reason.map(ToOwned::to_owned),
                    captured_raw_lines: final_captured_lines,
                };
                if let Some(diag) = hook(&ctx) {
                    if let Ok(val) = serde_json::to_value(&diag) {
                        guard.snapshot.metadata.insert("coder_diagnostic".into(), val);
                    }
                    guard.logs.push(diag.to_log_line());
                }
            }
        });

        Ok(job_id)
    }
}

#[async_trait]
impl AgyQaProcessSpawner for LocalTestSupervisor {
    async fn spawn_qa_process(&self, req: AgyQaSpawnRequest) -> SplitFlowResult<String> {
        let job_id = req.job_id.clone();
        std::fs::create_dir_all(&req.screenshots_dir)?;

        let mut cmd = Command::new(&req.program);
        cmd.args(&req.args)
            .current_dir(&req.cwd)
            .envs(&req.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "failed to spawn QA binary '{}': {err}",
                req.program.to_string_lossy()
            ))
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (stop_tx, mut stop_rx) = oneshot::channel::<String>();

        let initial_snapshot = JobSnapshot {
            job_id: job_id.clone(),
            channel: crate::qa::QA_CHANNEL_NAME.into(),
            engine: crate::qa::QA_ENGINE_NAME.into(),
            status: JobStatus::Running,
            started_at: now_unix_timestamp(),
            finished_at: None,
            exit_code: None,
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata: req.initial_metadata,
        };

        let state = Arc::new(Mutex::new(LocalJobState {
            snapshot: initial_snapshot,
            logs: Vec::new(),
            stop_tx: Some(stop_tx),
        }));

        self.jobs
            .write()
            .await
            .insert(job_id.clone(), Arc::clone(&state));

        let line_filter = req.line_filter;
        let post_exit = req.post_exit;
        let max_runtime = req.max_runtime;
        let attempt_label = req
            .attempt_label
            .unwrap_or_else(|| crate::qa::QA_ENGINE_NAME.to_owned());
        let attempt_outcome_hook = req.attempt_outcome_hook;
        let retry_on_failure = req.retry_on_failure;

        tokio::spawn(async move {
            let overall_deadline = Instant::now() + max_runtime;
            let raw_capture = Arc::new(Mutex::new(VecDeque::with_capacity(64)));

            let stdout_task = stdout.map(|out| {
                let state = Arc::clone(&state);
                let filter = Arc::clone(&line_filter);
                let cap = Arc::clone(&raw_capture);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(out).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        {
                            let mut buf = cap.lock().await;
                            if buf.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                                buf.pop_front();
                            }
                            buf.push_back(line.clone());
                        }
                        if let Some(condensed) = filter(&line) {
                            state.lock().await.logs.push(condensed);
                        }
                    }
                })
            });

            let stderr_task = stderr.map(|err_s| {
                let state = Arc::clone(&state);
                let filter = Arc::clone(&line_filter);
                let cap = Arc::clone(&raw_capture);
                tokio::spawn(async move {
                    let mut lines = BufReader::new(err_s).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        {
                            let mut buf = cap.lock().await;
                            if buf.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                                buf.pop_front();
                            }
                            buf.push_back(line.clone());
                        }
                        if let Some(condensed) = filter(&line) {
                            state.lock().await.logs.push(condensed);
                        }
                    }
                })
            });

            let mut stopped_reason: Option<String> = None;
            let mut timed_out = false;
            let mut exit_code: Option<i32> = None;
            let sleep = tokio::time::sleep_until(overall_deadline);
            tokio::pin!(sleep);

            tokio::select! {
                wait_res = child.wait() => {
                    if let Ok(status) = wait_res {
                        exit_code = status.code();
                    }
                }
                reason = &mut stop_rx => {
                    stopped_reason = Some(reason.unwrap_or_else(|_| "stopped".into()));
                    let _ = child.kill().await;
                    if let Ok(status) = child.wait().await {
                        exit_code = status.code();
                    }
                }
                _ = &mut sleep => {
                    timed_out = true;
                    let _ = child.kill().await;
                    if let Ok(status) = child.wait().await {
                        exit_code = status.code();
                    }
                }
            }

            if let Some(h) = stdout_task {
                let _ = tokio::time::timeout(Duration::from_millis(100), h).await;
            }
            if let Some(h) = stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(100), h).await;
            }

            let captured_lines: Vec<String> = raw_capture.lock().await.iter().cloned().collect();
            if stopped_reason.is_none() && !timed_out {
                let is_quota = exit_code != Some(0)
                    && retry_on_failure
                        .as_ref()
                        .map(|p| p(exit_code, &captured_lines))
                        .unwrap_or(false);
                if let Some(ref hook) = attempt_outcome_hook {
                    hook(&attempt_label, exit_code, &captured_lines, is_quota);
                }
            }

            let outcome: AgyQaPostExitOutcome = (post_exit)(exit_code).await;

            let mut guard = state.lock().await;
            guard.stop_tx = None;
            guard.snapshot.exit_code = exit_code;
            guard.snapshot.modified_files = outcome.modified_files;
            guard.snapshot.screenshot_paths = outcome.screenshot_paths;
            guard.snapshot.uncaught_exceptions = outcome.uncaught_exceptions;
            guard.snapshot.console_errors = outcome.console_errors;
            guard.snapshot.finished_at = Some(now_unix_timestamp());
            for (k, v) in outcome.extra_metadata {
                guard.snapshot.metadata.insert(k, v);
            }
            if let Some(reason) = outcome.failure_reason {
                guard
                    .snapshot
                    .metadata
                    .insert("failure_reason".into(), json!(reason));
            }

            if let Some(reason) = stopped_reason {
                guard
                    .snapshot
                    .metadata
                    .insert("stop_reason".into(), json!(reason));
                guard.snapshot.status = JobStatus::Stopped;
            } else if timed_out {
                guard.snapshot.status = JobStatus::TimedOut;
            } else if outcome.override_failed || exit_code != Some(0) {
                guard.snapshot.status = JobStatus::Failed;
            } else {
                guard.snapshot.status = JobStatus::Succeeded;
            }
        });

        Ok(job_id)
    }
}

#[async_trait]
impl JobSupervisor for LocalTestSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        let entry = {
            let jobs = self.jobs.read().await;
            jobs.get(job_id)
                .cloned()
                .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?
        };

        let guard = entry.lock().await;
        let mut snap = guard.snapshot.clone();
        let total = guard.logs.len();
        let start = total.saturating_sub(tail_lines);
        snap.log_tail = guard.logs[start..].to_vec();
        Ok(snap)
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        let entry = {
            let jobs = self.jobs.read().await;
            jobs.get(job_id)
                .cloned()
                .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_string()))?
        };

        {
            let mut guard = entry.lock().await;
            if let Some(tx) = guard.stop_tx.take() {
                let _ = tx.send(reason.to_string());
            }
        }

        for _ in 0..50 {
            let guard = entry.lock().await;
            if guard.snapshot.status != JobStatus::Running {
                let mut snap = guard.snapshot.clone();
                snap.log_tail = guard.logs.clone();
                return Ok(snap);
            }
            drop(guard);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        self.poll(job_id, 200).await
    }
}

fn record_local_fallback_metadata(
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

fn engine_kind_label(kind: CoderEngineKind) -> &'static str {
    match kind {
        CoderEngineKind::Agy => "agy",
        CoderEngineKind::Claude => "claude",
        CoderEngineKind::Codex => "codex",
        CoderEngineKind::Custom => "custom",
    }
}

fn now_unix_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("unix:{secs}")
}

async fn read_local_stream<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    state: Arc<Mutex<LocalJobState>>,
    filter: CoderLineFilter,
    capture: Arc<Mutex<VecDeque<String>>>,
    byte_counter: Arc<AtomicU64>,
    first_byte_notify: Arc<tokio::sync::Notify>,
) {
    const MAX_CHUNK: usize = 64 * 1024;
    let mut buf_reader = BufReader::new(reader);
    let mut chunk = Vec::with_capacity(4096);

    loop {
        chunk.clear();
        let mut saw_newline = false;
        let mut reached_eof = false;

        while chunk.len() < MAX_CHUNK {
            let available = match buf_reader.fill_buf().await {
                Ok([]) | Err(_) => {
                    reached_eof = true;
                    break;
                }
                Ok(buf) => buf,
            };
            let cap = MAX_CHUNK - chunk.len();
            let slice = &available[..available.len().min(cap)];
            let consumed = if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                chunk.extend_from_slice(&slice[..=pos]);
                let c = pos + 1;
                buf_reader.consume(c);
                saw_newline = true;
                c
            } else {
                let len = slice.len();
                chunk.extend_from_slice(slice);
                buf_reader.consume(len);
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
        let line = if saw_newline {
            let no_nl = decoded.strip_suffix('\n').unwrap_or(&decoded);
            no_nl.strip_suffix('\r').unwrap_or(no_nl)
        } else {
            decoded.strip_suffix('\r').unwrap_or(&decoded)
        };

        {
            let mut buf = capture.lock().await;
            if buf.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                buf.pop_front();
            }
            buf.push_back(line.to_owned());
        }

        if let Some(condensed) = filter(line) {
            let mut guard = state.lock().await;
            guard.logs.push(condensed);
        }

        if reached_eof {
            break;
        }
    }
}
