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
use tokio::sync::watch;
use tracing::warn;
use uuid::Uuid;

use crate::applescript::{
    build_osascript_invocation, compile_gui_playbook_prompt, OsascriptExecutor, OsascriptOutcome,
    SystemOsascriptExecutor,
};
use crate::config::{
    validate_gui_playbook_spec, validate_isolated_worktree, MacOsGuiVerifierConfig,
};
use crate::preflight::{run_preflight_gates, DesktopSessionProbe, SystemMacOsDesktopProbe};
use crate::report_watcher::{watch_for_report, GuiVerdict, ReportWatchOutcome};
use crate::supervisor::{
    now_rfc3339_ms, ActiveGuiSlot, ActiveGuiSlotGuard, GuiJobLayout, GuiJobSupervisor,
    WorktreePuritySnapshot,
};

pub const VERIFIER_NAME: &str = "macos_gemini_gui";
pub const CHANNEL_NAME: &str = "verifier_macos_gui";

/// Track B (`macos_gemini_gui`) optional Gemini for macOS native GUI bridge (`DD-1`..`DD-4`).
#[derive(Clone)]
pub struct MacOsGeminiGuiVerifier<
    P: DesktopSessionProbe = SystemMacOsDesktopProbe,
    E: OsascriptExecutor = SystemOsascriptExecutor,
> {
    config: MacOsGuiVerifierConfig,
    probe: Arc<P>,
    executor: Arc<E>,
    supervisor: Arc<GuiJobSupervisor>,
    active_slot: ActiveGuiSlot,
}

impl MacOsGeminiGuiVerifier<SystemMacOsDesktopProbe, SystemOsascriptExecutor> {
    /// Construct a production verifier using [`SystemMacOsDesktopProbe`] and [`SystemOsascriptExecutor`].
    pub fn new(config: MacOsGuiVerifierConfig) -> Self {
        Self::with_adapters(config, SystemMacOsDesktopProbe, SystemOsascriptExecutor)
    }

    /// Construct from environment variables (`MacOsGuiVerifierConfig::from_env`).
    pub fn from_env() -> SplitFlowResult<Self> {
        Ok(Self::new(MacOsGuiVerifierConfig::from_env()?))
    }
}

impl<P: DesktopSessionProbe + 'static, E: OsascriptExecutor + 'static>
    MacOsGeminiGuiVerifier<P, E>
{
    /// Construct a verifier with custom [`DesktopSessionProbe`] and [`OsascriptExecutor`] adapters.
    pub fn with_adapters(config: MacOsGuiVerifierConfig, probe: P, executor: E) -> Self {
        let supervisor = Arc::new(GuiJobSupervisor::new(config.canonical_state_dir.clone()));
        Self {
            config,
            probe: Arc::new(probe),
            executor: Arc::new(executor),
            supervisor,
            active_slot: ActiveGuiSlot::new(),
        }
    }

    /// Access the decoupled [`GuiJobSupervisor`] implementing `JobSupervisor`.
    pub fn supervisor(&self) -> Arc<GuiJobSupervisor> {
        Arc::clone(&self.supervisor)
    }

    pub fn config(&self) -> &MacOsGuiVerifierConfig {
        &self.config
    }

    pub fn is_gui_slot_occupied(&self) -> bool {
        self.active_slot.is_occupied()
    }
}

#[async_trait]
impl<P: DesktopSessionProbe + 'static, E: OsascriptExecutor + 'static> JobSupervisor
    for MacOsGeminiGuiVerifier<P, E>
{
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        self.supervisor.poll(job_id, tail_lines).await
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        self.supervisor.stop(job_id, reason).await
    }
}

#[async_trait]
impl<P: DesktopSessionProbe + 'static, E: OsascriptExecutor + 'static> LocalVerifierAdapter
    for MacOsGeminiGuiVerifier<P, E>
{
    fn verifier_name(&self) -> &'static str {
        VERIFIER_NAME
    }

    async fn dispatch_probe(&self, _spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        Err(SplitFlowError::Unsupported(
            "dispatch_probe is handled by splitflow-verifier-cdp (Track A)".into(),
        ))
    }

    async fn dispatch_gui_playbook(&self, spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        // 1. Synchronous Contract & Worktree Confinement Check (Before Preflight, DD-1):
        //    0 job directories and 0 processes created on failure.
        validate_gui_playbook_spec(&spec)?;
        let canonical_worktree = validate_isolated_worktree(&spec.worktree.worktree_path).await?;

        // 2. Sequential Fail-Closed Preflight Gates ①–③ (`DD-1`).
        run_preflight_gates(&self.config, self.probe.as_ref()).await?;

        // 3. Gate ④: Atomically claim single-active-GUI-session slot (`DD-1`, `DD-4`).
        let slot_guard = self.active_slot.try_acquire().ok_or_else(|| {
            SplitFlowError::Verifier(
                "another macOS Gemini GUI playbook is currently running; wait/stop it or fallback to Track A 'run_integration_probe'"
                    .into(),
            )
        })?;

        // 4. Capture pre-dispatch SHA-256 worktree purity baseline (`DD-4`).
        let purity_baseline = WorktreePuritySnapshot::capture(&canonical_worktree).await?;

        let job_id = format!("gui-{}", Uuid::new_v4().simple());
        let layout = self.supervisor.create_job_layout(&job_id)?;

        let started_at = now_rfc3339_ms();
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "worktree_path".into(),
            json!(canonical_worktree.to_string_lossy().to_string()),
        );
        metadata.insert(
            "report_path".into(),
            json!(layout.report_path.to_string_lossy().to_string()),
        );
        if !spec.report_relpath.trim().is_empty() {
            metadata.insert(
                "requested_report_relpath".into(),
                json!(spec.report_relpath.trim()),
            );
        }
        metadata.insert("app_name".into(), json!(self.config.app_name));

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

        let job_deadline =
            tokio::time::Instant::now() + Duration::from_secs(spec.timeout_seconds);
        let (cancel_rx, stop_reason_handle, snapshot_tx) =
            self.supervisor.register_job(running_snapshot.clone()).await;

        let config = self.config.clone();
        let executor = Arc::clone(&self.executor);
        let supervisor = Arc::clone(&self.supervisor);

        tokio::spawn(async move {
            execute_gui_playbook_session(
                config,
                executor,
                supervisor,
                spec,
                canonical_worktree,
                layout,
                purity_baseline,
                running_snapshot,
                job_deadline,
                cancel_rx,
                stop_reason_handle,
                snapshot_tx,
                slot_guard,
            )
            .await;
        });

        Ok(job_id)
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_gui_playbook_session<E: OsascriptExecutor>(
    config: MacOsGuiVerifierConfig,
    executor: Arc<E>,
    supervisor: Arc<GuiJobSupervisor>,
    spec: GuiPlaybookSpec,
    canonical_worktree: PathBuf,
    layout: GuiJobLayout,
    purity_baseline: WorktreePuritySnapshot,
    mut snapshot: JobSnapshot,
    job_deadline: tokio::time::Instant,
    cancel_rx: watch::Receiver<bool>,
    stop_reason_handle: Arc<std::sync::Mutex<Option<String>>>,
    snapshot_tx: watch::Sender<JobSnapshot>,
    slot_guard: ActiveGuiSlotGuard,
) {
    let compiled_prompt = compile_gui_playbook_prompt(
        &spec,
        &canonical_worktree,
        &layout.job_dir,
        &layout.report_path,
        &layout.screenshots_dir,
    );
    let invocation = build_osascript_invocation(
        &config.app_name,
        compiled_prompt,
        config.osascript_timeout,
        job_deadline,
    );

    // Step A: Execute cancellable & deadline-clamped `osascript` (`DD-2`, `DD-4`).
    let mut final_status = match executor.execute(invocation, cancel_rx.clone()).await {
        Ok(OsascriptOutcome::Cancelled) => {
            record_stop_reason(&mut snapshot, &stop_reason_handle);
            let _ = supervisor.append_log_line(
                &layout.output_log,
                "[osascript] cancelled before completion",
            );
            JobStatus::Stopped
        }
        Ok(OsascriptOutcome::TimedOut) => {
            if tokio::time::Instant::now() >= job_deadline {
                let _ = supervisor.append_log_line(
                    &layout.output_log,
                    "[osascript] job deadline expired during osascript execution",
                );
                JobStatus::TimedOut
            } else {
                let reason = "osascript execution timed out".to_string();
                snapshot
                    .metadata
                    .insert("failure_reason".into(), json!(reason));
                snapshot.uncaught_exceptions.push(reason.clone());
                let _ = supervisor
                    .append_log_line(&layout.output_log, &format!("[osascript] {reason}"));
                JobStatus::Failed
            }
        }
        Ok(OsascriptOutcome::Completed {
            exit_code,
            stdout,
            stderr,
        }) => {
            snapshot.exit_code = exit_code;
            if !stdout.trim().is_empty() {
                let _ = supervisor.append_log_line(
                    &layout.output_log,
                    &format!("[osascript:stdout] {}", stdout.trim()),
                );
            }
            if !stderr.trim().is_empty() {
                let _ = supervisor.append_log_line(
                    &layout.output_log,
                    &format!("[osascript:stderr] {}", stderr.trim()),
                );
            }

            if exit_code != Some(0) {
                let reason = format!(
                    "osascript exited with code {:?}: {}",
                    exit_code,
                    stderr.trim()
                );
                snapshot
                    .metadata
                    .insert("failure_reason".into(), json!(reason));
                snapshot.uncaught_exceptions.push(reason);
                JobStatus::Failed
            } else {
                // Step B: Watch for atomic `it-report.json` under the SAME `job_deadline` & `cancel_rx` (`DD-3`, `DD-4`).
                match watch_for_report(
                    &layout.job_dir,
                    config.report_poll_interval,
                    job_deadline,
                    cancel_rx.clone(),
                )
                .await
                {
                    ReportWatchOutcome::Cancelled => {
                        record_stop_reason(&mut snapshot, &stop_reason_handle);
                        let _ = supervisor.append_log_line(
                            &layout.output_log,
                            "[gui-report] cancelled while waiting for it-report.json",
                        );
                        JobStatus::Stopped
                    }
                    ReportWatchOutcome::TimedOut => {
                        let _ = supervisor.append_log_line(
                            &layout.output_log,
                            "[gui-report] timed out waiting for it-report.json",
                        );
                        JobStatus::TimedOut
                    }
                    ReportWatchOutcome::InvalidReport { reason } => {
                        snapshot
                            .metadata
                            .insert("failure_reason".into(), json!(reason));
                        snapshot.uncaught_exceptions.push(reason.clone());
                        let _ = supervisor.append_log_line(
                            &layout.output_log,
                            &format!("[gui-report] invalid report: {reason}"),
                        );
                        JobStatus::Failed
                    }
                    ReportWatchOutcome::Parsed {
                        report,
                        validated_screenshots,
                    } => {
                        let _ = supervisor.append_log_line(
                            &layout.output_log,
                            &format!(
                                "[gui-report] verdict={}: {}",
                                report.verdict.as_str(),
                                report.summary
                            ),
                        );
                        snapshot
                            .metadata
                            .insert("report_verdict".into(), json!(report.verdict.as_str()));
                        snapshot
                            .metadata
                            .insert("report_summary".into(), json!(report.summary));
                        snapshot.uncaught_exceptions = report.ui_exceptions;
                        snapshot.console_errors = report.console_errors;
                        snapshot.screenshot_paths = validated_screenshots;

                        if report.verdict == GuiVerdict::Passed
                            && snapshot.uncaught_exceptions.is_empty()
                            && snapshot.console_errors.is_empty()
                        {
                            JobStatus::Succeeded
                        } else {
                            JobStatus::Failed
                        }
                    }
                }
            }
        }
        Err(err) => {
            let reason = format!("osascript execution error: {err}");
            snapshot
                .metadata
                .insert("failure_reason".into(), json!(reason));
            snapshot.uncaught_exceptions.push(reason.clone());
            let _ = supervisor.append_log_line(&layout.output_log, &format!("[osascript] {reason}"));
            JobStatus::Failed
        }
    };

    // Step C: Content-Fingerprinted Worktree Purity Audit (`DD-4`).
    let polluted_files = purity_baseline.verify_unchanged(&canonical_worktree).await;
    if !polluted_files.is_empty() {
        snapshot
            .metadata
            .insert("worktree_polluted_files".into(), json!(polluted_files));
        if final_status == JobStatus::Succeeded {
            final_status = JobStatus::Failed;
        }
    }

    snapshot.status = final_status;
    snapshot.finished_at = Some(now_rfc3339_ms());

    if let Err(err) = supervisor.write_snapshot_atomic(&layout.job_dir, &snapshot) {
        warn!(
            job_id = %snapshot.job_id,
            error = %err,
            "failed to persist terminal gui snapshot.json"
        );
    }

    // Release the active GUI session slot ONLY AFTER `osascript`, watcher, purity audit, and
    // disk snapshot persistence have completely finished, and BEFORE publishing the terminal
    // snapshot so callers waking from `poll`/`stop` can immediately dispatch the next job.
    drop(slot_guard);
    let _ = snapshot_tx.send(snapshot);
}

fn record_stop_reason(
    snapshot: &mut JobSnapshot,
    stop_reason_handle: &Arc<std::sync::Mutex<Option<String>>>,
) {
    let reason = stop_reason_handle
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_else(|| "stopped".to_string());
    snapshot.metadata.insert("stop_reason".into(), json!(reason));
}
