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

/// Decoupled process spawn contract matching `#12` (`splitflow-supervisor`) 1-to-1 (`DD-5`, `DD-48-3`).
pub struct CoderSpawnRequest {
    pub engine: CoderEngineKind,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub max_runtime: Duration,
    pub initial_metadata: BTreeMap<String, serde_json::Value>,
    pub line_filter: CoderLineFilter,
    pub post_exit_audit: CoderPostExitAudit,
    pub attempt_label: Option<String>,
    pub fallback_candidates: Vec<FallbackCommandCandidate>,
    pub retry_on_failure: Option<RetryOnFailurePredicate>,
}

/// Decoupled spawner port keeping `splitflow-coder` independent from `#12` (`DD-5`).
#[async_trait]
pub trait CoderProcessSpawner: Send + Sync {
    async fn spawn_coder_process(&self, req: CoderSpawnRequest) -> SplitFlowResult<String>;
}

struct LocalJobState {
    snapshot: JobSnapshot,
    logs: Vec<String>,
    stop_tx: Option<oneshot::Sender<String>>,
}

/// Lightweight in-crate reference [`CoderProcessSpawner`] + [`JobSupervisor`] (`DD-5`).
///
/// Allows `splitflow-coder` to build and run full offline integration tests independently
/// of `splitflow-supervisor` (#12).
#[derive(Default)]
pub struct LocalTestSupervisor {
    counter: AtomicU64,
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
        let max_runtime = req.max_runtime;
        let cwd = req.cwd;
        let env = req.env;
        let mut current_label = req
            .attempt_label
            .filter(|label| !label.trim().is_empty())
            .unwrap_or(engine_str);
        let mut fallback_candidates = VecDeque::from(req.fallback_candidates);
        let retry_on_failure = req.retry_on_failure;

        tokio::spawn(async move {
            let overall_deadline = Instant::now() + max_runtime;
            let mut stopped_reason: Option<String> = None;
            let mut timed_out = false;
            let mut exit_code: Option<i32>;

            loop {
                let raw_capture = if retry_on_failure.is_some() && !fallback_candidates.is_empty() {
                    Some(Arc::new(Mutex::new(VecDeque::with_capacity(
                        MAX_CAPTURED_ATTEMPT_LINES.min(64),
                    ))))
                } else {
                    None
                };

                let stdout_task = stdout.take().map(|out| {
                    let state = Arc::clone(&state);
                    let filter = Arc::clone(&line_filter);
                    let capture = raw_capture.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(out).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if let Some(ref cap) = capture {
                                let mut buf = cap.lock().await;
                                if buf.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                                    buf.pop_front();
                                }
                                buf.push_back(line.clone());
                            }
                            if let Some(condensed) = filter(&line) {
                                let mut guard = state.lock().await;
                                guard.logs.push(condensed);
                            }
                        }
                    })
                });

                let stderr_task = stderr.take().map(|err_stream| {
                    let state = Arc::clone(&state);
                    let filter = Arc::clone(&line_filter);
                    let capture = raw_capture.clone();
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(err_stream).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if let Some(ref cap) = capture {
                                let mut buf = cap.lock().await;
                                if buf.len() >= MAX_CAPTURED_ATTEMPT_LINES {
                                    buf.pop_front();
                                }
                                buf.push_back(line.clone());
                            }
                            if let Some(condensed) = filter(&line) {
                                let mut guard = state.lock().await;
                                guard.logs.push(condensed);
                            }
                        }
                    })
                });

                exit_code = None;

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

                let forced_termination = stopped_reason.is_some() || timed_out;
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

                if !forced_termination && exit_code != Some(0) {
                    if let Ok(reason) = stop_rx.try_recv() {
                        stopped_reason = Some(reason);
                        break;
                    }

                    let should_retry = if let (Some(ref pred), Some(ref cap)) =
                        (&retry_on_failure, &raw_capture)
                    {
                        if !fallback_candidates.is_empty() && overall_deadline > Instant::now() {
                            let captured_lines: Vec<String> =
                                cap.lock().await.iter().cloned().collect();
                            pred(exit_code, &captured_lines)
                        } else {
                            false
                        }
                    } else {
                        false
                    };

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

                break;
            }

            // Hold JobStatus::Running until post-exit diff guard finishes (runs once after final attempt)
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
            if let Some(reason) = stopped_reason {
                guard
                    .snapshot
                    .metadata
                    .insert("stop_reason".into(), json!(reason));
                guard.snapshot.status = JobStatus::Stopped;
            } else if timed_out {
                guard.snapshot.status = JobStatus::TimedOut;
            } else if !audit.passed {
                guard.snapshot.status = JobStatus::Failed;
            } else if exit_code == Some(0) {
                guard.snapshot.status = JobStatus::Succeeded;
            } else {
                guard.snapshot.status = JobStatus::Failed;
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

        // Wait briefly for the background task to finish killing + auditing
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
