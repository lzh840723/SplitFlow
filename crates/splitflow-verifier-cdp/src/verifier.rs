use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{
    GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus, JobSupervisor,
    LocalVerifierAdapter, SplitFlowError, SplitFlowResult,
};
use tracing::warn;
use uuid::Uuid;

use crate::cdp_client::DEFAULT_BROWSER_CLOSE_TIMEOUT;
use crate::config::{
    resolve_effective_headless, resolve_effective_instances, validate_isolated_worktree,
    validate_target_and_routes, CdpVerifierConfig,
};
use crate::launcher::{load_exempt_ignored_paths, run_probe_for_runtime, ProbeRunOutput};
use crate::process_guard::{ProcessGroupGuard, WorktreePuritySnapshot};
use crate::supervisor::{now_rfc3339_ms, ProbeJobLayout, StandaloneProbeSupervisor};

pub const VERIFIER_NAME: &str = "cdp_probe";
pub const CHANNEL_NAME: &str = "verifier_cdp";

/// Track A (`cdp_probe`) native CDP & real-host integration verifier (`DD-1`..`DD-5`).
#[derive(Clone)]
pub struct CdpProbeVerifier {
    config: CdpVerifierConfig,
    supervisor: Arc<StandaloneProbeSupervisor>,
}

impl CdpProbeVerifier {
    /// Construct a new `CdpProbeVerifier` with a standalone decoupled [`StandaloneProbeSupervisor`].
    pub fn new(config: CdpVerifierConfig) -> Self {
        let supervisor = Arc::new(StandaloneProbeSupervisor::new(
            config.canonical_state_dir.clone(),
        ));
        Self { config, supervisor }
    }

    /// Construct from environment variables (`CdpVerifierConfig::from_env`).
    pub fn from_env() -> SplitFlowResult<Self> {
        Ok(Self::new(CdpVerifierConfig::from_env()?))
    }

    /// Access the decoupled [`StandaloneProbeSupervisor`] implementing `JobSupervisor`.
    pub fn supervisor(&self) -> Arc<StandaloneProbeSupervisor> {
        Arc::clone(&self.supervisor)
    }

    pub fn config(&self) -> &CdpVerifierConfig {
        &self.config
    }
}

#[async_trait]
impl JobSupervisor for CdpProbeVerifier {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        self.supervisor.poll(job_id, tail_lines).await
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        self.supervisor.stop(job_id, reason).await
    }
}

#[async_trait]
impl LocalVerifierAdapter for CdpProbeVerifier {
    fn verifier_name(&self) -> &'static str {
        VERIFIER_NAME
    }

    async fn dispatch_probe(&self, spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        // Synchronous Pre-Dispatch Validation (DD-1 Gates 1-3): 0 directories or processes created on failure.
        let canonical_worktree = validate_isolated_worktree(&spec.worktree.worktree_path).await?;
        validate_target_and_routes(&spec, &canonical_worktree)?;
        let effective_headless = resolve_effective_headless(spec.runtime_kind, spec.headless);
        let effective_instances = resolve_effective_instances(spec.instances)?;

        let job_id = format!("probe-{}", Uuid::new_v4().simple());
        let layout = self.supervisor.create_job_layout(&job_id)?;

        let started_at = now_rfc3339_ms();
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "runtime_kind".into(),
            serde_json::to_value(spec.runtime_kind).unwrap_or(json!("unknown")),
        );
        metadata.insert("headless".into(), json!(effective_headless));
        metadata.insert("instances".into(), json!(effective_instances));
        metadata.insert(
            "worktree_path".into(),
            json!(canonical_worktree.to_string_lossy().to_string()),
        );
        metadata.insert(
            "fail_on_console_error".into(),
            json!(spec.fail_on_console_error),
        );
        metadata.insert(
            "capture_screenshots".into(),
            json!(spec.capture_screenshots),
        );

        let queued_snapshot = JobSnapshot {
            job_id: job_id.clone(),
            channel: CHANNEL_NAME.into(),
            engine: VERIFIER_NAME.into(),
            status: JobStatus::Queued,
            started_at,
            finished_at: None,
            exit_code: None,
            modified_files: Vec::new(),
            screenshot_paths: Vec::new(),
            uncaught_exceptions: Vec::new(),
            console_errors: Vec::new(),
            log_tail: Vec::new(),
            metadata,
        };
        self.supervisor
            .write_snapshot_atomic(&layout.job_dir, &queued_snapshot)?;

        let mut running_snapshot = queued_snapshot;
        running_snapshot.status = JobStatus::Running;
        self.supervisor
            .write_snapshot_atomic(&layout.job_dir, &running_snapshot)?;

        let (cancel_rx, snapshot_tx) = self.supervisor.register_job(running_snapshot.clone()).await;

        let config = self.config.clone();
        let supervisor = Arc::clone(&self.supervisor);
        tokio::spawn(async move {
            execute_probe_session(
                config,
                supervisor,
                spec,
                canonical_worktree,
                layout,
                running_snapshot,
                cancel_rx,
                snapshot_tx,
            )
            .await;
        });

        Ok(job_id)
    }

    async fn dispatch_gui_playbook(&self, _spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        Err(SplitFlowError::Unsupported(
            "dispatch_gui_playbook is handled by splitflow-verifier-macos (Track B)".into(),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_probe_session(
    config: CdpVerifierConfig,
    supervisor: Arc<StandaloneProbeSupervisor>,
    spec: IntegrationProbeSpec,
    canonical_worktree: PathBuf,
    layout: ProbeJobLayout,
    mut snapshot: JobSnapshot,
    mut cancel_rx: tokio::sync::watch::Receiver<Option<String>>,
    snapshot_tx: tokio::sync::watch::Sender<JobSnapshot>,
) {
    let custom_exempt_paths =
        match load_exempt_ignored_paths(&canonical_worktree, spec.runtime_kind) {
            Ok(paths) => paths,
            Err(err) => {
                snapshot.status = JobStatus::Failed;
                snapshot.finished_at = Some(now_rfc3339_ms());
                snapshot
                    .metadata
                    .insert("failure_reason".into(), json!(err.to_string()));
                cleanup_job_scratch(&layout);
                let _ = supervisor.write_snapshot_atomic(&layout.job_dir, &snapshot);
                let _ = snapshot_tx.send(snapshot);
                return;
            }
        };

    let purity_baseline = match WorktreePuritySnapshot::capture_with_exemptions(
        &canonical_worktree,
        &custom_exempt_paths,
    )
    .await
    {
        Ok(b) => Some(b),
        Err(err) => {
            snapshot.status = JobStatus::Failed;
            snapshot.finished_at = Some(now_rfc3339_ms());
            snapshot.metadata.insert(
                "failure_reason".into(),
                json!(format!("failed to capture worktree purity baseline: {err}")),
            );
            cleanup_job_scratch(&layout);
            let _ = supervisor.write_snapshot_atomic(&layout.job_dir, &snapshot);
            let _ = snapshot_tx.send(snapshot);
            return;
        }
    };

    let mut guards: Vec<ProcessGroupGuard> = Vec::new();
    let overall_timeout = Duration::from_secs(spec.timeout_seconds);

    let mut stopped_reason: Option<String> = None;
    let mut timed_out = false;
    let mut run_output = ProbeRunOutput::default();

    // Race probe execution against overall timeout and stop_job cancellation token.
    {
        let probe_fut =
            run_probe_for_runtime(&config, &spec, &canonical_worktree, &layout, &mut guards);
        tokio::pin!(probe_fut);

        let sleep_fut = tokio::time::sleep(overall_timeout);
        tokio::pin!(sleep_fut);

        tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                stopped_reason = cancel_rx.borrow().clone().or_else(|| Some("stopped".into()));
            }
            _ = &mut sleep_fut => {
                timed_out = true;
            }
            res = &mut probe_fut => {
                match res {
                    Ok(out) => run_output = out,
                    Err(err) => {
                        run_output.failure_reason = Some(err.to_string());
                    }
                }
            }
        }
    }

    // Always tear down every spawned process group cleanly before worktree purity audit (`DD-4`, `DD-51-04`).
    // Reverse spawn order ensures browser clients attempt `Browser.close` before local web servers exit.
    for guard in guards.iter_mut().rev() {
        let res = if stopped_reason.is_none() && guard.has_cdp_graceful_shutdown() {
            guard
                .shutdown_with_cdp_grace(DEFAULT_BROWSER_CLOSE_TIMEOUT, config.kill_grace_period)
                .await
        } else {
            guard.shutdown(config.kill_grace_period).await
        };
        if let Err(err) = res {
            warn!(pgid = guard.pgid(), error = %err, "process group shutdown error");
        }
    }
    guards.clear();
    cleanup_job_scratch(&layout);

    // Post-teardown Worktree Purity Audit (`DD-4`, `AC-4`).
    let mut polluted_files = Vec::new();
    if let Some(baseline) = &purity_baseline {
        match baseline.detect_polluted_files(&canonical_worktree).await {
            Ok(files) => polluted_files = files,
            Err(err) => {
                polluted_files.push(format!("<purity audit failed: {err}>"));
            }
        }
    }

    if !polluted_files.is_empty() {
        snapshot
            .metadata
            .insert("worktree_polluted_files".into(), json!(polluted_files));
    }

    snapshot.exit_code = run_output.exit_code;
    snapshot.screenshot_paths = run_output.screenshot_paths;
    snapshot.uncaught_exceptions = run_output.uncaught_exceptions;
    snapshot.console_errors = run_output.console_errors;

    if let Some(reason) = &run_output.failure_reason {
        snapshot
            .metadata
            .insert("failure_reason".into(), json!(reason));
    }
    if let Some(failed_step_index) = run_output.failed_step_index {
        snapshot
            .metadata
            .insert("failed_step_index".into(), json!(failed_step_index));
    }
    if let Some(reason) = &stopped_reason {
        snapshot
            .metadata
            .insert("stop_reason".into(), json!(reason));
    }

    // Fail-Closed Terminal Verdict Precedence (`DD-4`, `AC-3`).
    let final_status = if stopped_reason.is_some() {
        JobStatus::Stopped
    } else if timed_out {
        JobStatus::TimedOut
    } else if run_output.failure_reason.is_some()
        || !snapshot.uncaught_exceptions.is_empty()
        || (spec.fail_on_console_error && !snapshot.console_errors.is_empty())
        || !polluted_files.is_empty()
    {
        JobStatus::Failed
    } else {
        JobStatus::Succeeded
    };

    snapshot.status = final_status;
    snapshot.finished_at = Some(now_rfc3339_ms());

    if let Err(err) = supervisor.write_snapshot_atomic(&layout.job_dir, &snapshot) {
        warn!(
            job_id = %snapshot.job_id,
            error = %err,
            "failed to persist terminal probe snapshot.json"
        );
    }

    let _ = snapshot_tx.send(snapshot);
}

async fn wait_for_cancel(cancel_rx: &mut tokio::sync::watch::Receiver<Option<String>>) {
    loop {
        if cancel_rx.borrow().is_some() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn cleanup_job_scratch(layout: &ProbeJobLayout) {
    layout.cleanup_scratch();
}
