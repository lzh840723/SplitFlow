use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use splitflow_auth::{
    AuthConfig, AuthProviderMode, IngressMode as AuthIngressMode, SplitFlowAuthGuard,
};
use splitflow_coder::{
    AgyLiveQaAdapter, AgyQaConfig, AgyQaProcessSpawner, AgyQaSpawnRequest, AgyQaSpec, CoderConfig,
    CoderProcessSpawner, CoderSpawnRequest, HeadlessCoderAdapter, MODEL_COOLDOWNS_FILENAME,
    QA_CHANNEL_NAME, QA_ENGINE_NAME, QA_VERIFIER_NAME,
};
use splitflow_core::{
    CoderEngineAdapter, CoderEngineKind, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot,
    JobStatus, JobSupervisor, LocalVerifierAdapter, NotificationHookAdapter, SplitFlowError,
    SplitFlowResult,
};
use splitflow_supervisor::{
    now_rfc3339_ms, validate_job_id, FallbackCommandCandidate, NoopNotificationHook,
    PostExitContext, PostExitOutcome, SpawnJobRequest, SupervisorConfig, UnixProcessSupervisor,
    WebhookNotificationConfig, WebhookNotificationHook, WebhookPayloadFormat, SNAPSHOT_FILENAME,
};
use splitflow_verifier_cdp::{CdpProbeVerifier, CdpVerifierConfig};
use splitflow_verifier_macos::{MacOsGeminiGuiVerifier, MacOsGuiVerifierConfig};
use splitflow_workspace::{GitWorkspaceManager, WorkspaceConfig};
use tracing::warn;
use url::Url;

use crate::config::{AuthProviderKind, DaemonConfig, IngressMode, NotifyProviderKind};
use crate::github_tools::{GhCliControlPlane, GitHubControlPlaneAdapter};
use crate::livekit_tools::{LiveKitCliOps, LiveKitOpsAdapter};
use crate::railway_tools::{RailwayCliOps, RailwayOpsAdapter};
use crate::shutdown::ShutdownHook;
use crate::state::{AgyQaVerifierAdapter, CoderEngineKey, GatewayAdapters};

/// Channel ownership tag for O(1) active-job routing in [`CompositeJobSupervisor`] (`DD-2`, `DD-62-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobChannelOwner {
    Coder,
    CdpProbe,
    MacOsGui,
    AgyQa,
}

/// Shared in-memory `job_id -> JobChannelOwner` registry (`DD-2`).
pub type JobOwnerRegistry = Arc<RwLock<HashMap<String, JobChannelOwner>>>;

/// Ensure `base_dir` and its isolated channel subdirectory `base_dir/<subdir>` exist as
/// real (non-symlink) `0o700` directories (`DD-2`).
pub fn ensure_channel_state_dir(base_dir: &Path, subdir: &str) -> SplitFlowResult<PathBuf> {
    ensure_secure_dir(base_dir)?;
    let child = base_dir.join(subdir);
    ensure_secure_dir(&child)?;
    fs::canonicalize(&child).map_err(SplitFlowError::Io)
}

fn ensure_secure_dir(dir: &Path) -> SplitFlowResult<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "state directory '{}' must not be a symlink",
                    dir.display()
                )));
            }
            if !meta.is_dir() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "state path '{}' exists and is not a directory",
                    dir.display()
                )));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(err) => return Err(SplitFlowError::Io(err)),
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

/// Map [`DaemonConfig`] into [`splitflow_auth::AuthConfig`] (`DD-2`).
pub fn build_auth_config(config: &DaemonConfig) -> SplitFlowResult<AuthConfig> {
    let ingress_mode = match config.ingress_mode {
        IngressMode::Tailscale => AuthIngressMode::Tailscale,
        IngressMode::Cloudflare => AuthIngressMode::Cloudflare,
        IngressMode::VpsRelay => AuthIngressMode::VpsRelay,
        IngressMode::Local => AuthIngressMode::Local,
    };

    let provider_mode = match config.auth_provider {
        AuthProviderKind::GitHubOAuth => AuthProviderMode::GitHubOAuth,
        AuthProviderKind::LocalBearerDevOnly => AuthProviderMode::LocalBearerDevOnly,
        AuthProviderKind::Oidc => {
            return Err(SplitFlowError::Unsupported(
                "SPLITFLOW_AUTH_PROVIDER=oidc is not yet implemented; use github_oauth or local_bearer_dev_only"
                    .into(),
            ));
        }
    };

    Ok(AuthConfig {
        ingress_mode,
        provider_mode,
        public_base_url: config.public_base_url.clone(),
        github_client_id: config.github_oauth_client_id.clone(),
        github_client_secret: config
            .github_oauth_client_secret
            .as_ref()
            .map(|s| s.expose().to_owned()),
        allowed_github_users: config.allowed_github_users.join(","),
        allowed_redirect_uris: config.allowed_redirect_uris.clone().unwrap_or_default(),
        allowed_client_ids: config.allowed_client_ids.clone(),
        jwt_signing_secret: config
            .jwt_signing_secret
            .as_ref()
            .map(|s| s.expose().to_owned()),
        jwt_ttl_secs: config.jwt_ttl_seconds,
        dev_bearer_token: config
            .dev_bearer_token
            .as_ref()
            .map(|s| s.expose().to_owned()),
    })
}

/// Build the configured [`NotificationHookAdapter`] (`DD-2`).
pub fn build_notification_hook(
    config: &DaemonConfig,
) -> SplitFlowResult<Arc<dyn NotificationHookAdapter>> {
    match config.notify_provider {
        NotifyProviderKind::None => Ok(Arc::new(NoopNotificationHook)),
        NotifyProviderKind::Webhook
        | NotifyProviderKind::LineMessagingApi
        | NotifyProviderKind::Telegram => {
            let raw_url = config.notify_webhook_url.as_deref().ok_or_else(|| {
                SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_NOTIFY_WEBHOOK_URL is required when SPLITFLOW_NOTIFY_PROVIDER={:?}",
                    config.notify_provider
                ))
            })?;
            let endpoint_url = Url::parse(raw_url).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "invalid SPLITFLOW_NOTIFY_WEBHOOK_URL: {err}"
                ))
            })?;

            let format = match config.notify_provider {
                NotifyProviderKind::Webhook => WebhookPayloadFormat::GenericJson,
                NotifyProviderKind::LineMessagingApi => {
                    let to = config.notify_line_to.clone().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "SPLITFLOW_NOTIFY_LINE_TO is required when SPLITFLOW_NOTIFY_PROVIDER=line_messaging_api"
                                .into(),
                        )
                    })?;
                    WebhookPayloadFormat::LineMessagingApi { to }
                }
                NotifyProviderKind::Telegram => {
                    let chat_id = config.notify_telegram_chat_id.clone().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "SPLITFLOW_NOTIFY_TELEGRAM_CHAT_ID is required when SPLITFLOW_NOTIFY_PROVIDER=telegram"
                                .into(),
                        )
                    })?;
                    WebhookPayloadFormat::TelegramBot { chat_id }
                }
                NotifyProviderKind::None => unreachable!(),
            };

            let hook = WebhookNotificationHook::new(WebhookNotificationConfig {
                endpoint_url,
                format,
                bearer_token: config
                    .notify_bearer_token
                    .as_ref()
                    .map(|s| s.expose().to_owned()),
                request_timeout: Duration::from_secs(5),
            })?;
            Ok(Arc::new(hook))
        }
    }
}

/// Bridge from `splitflow-coder`'s [`CoderProcessSpawner`] to `splitflow-supervisor`'s
/// [`UnixProcessSupervisor`], recording each spawned job under [`JobChannelOwner::Coder`] (`DD-2`).
#[derive(Clone)]
pub struct SupervisorCoderSpawner {
    supervisor: Arc<UnixProcessSupervisor>,
    job_owners: JobOwnerRegistry,
}

impl SupervisorCoderSpawner {
    pub fn new(supervisor: Arc<UnixProcessSupervisor>, job_owners: JobOwnerRegistry) -> Self {
        Self {
            supervisor,
            job_owners,
        }
    }
}

#[async_trait]
impl CoderProcessSpawner for SupervisorCoderSpawner {
    async fn spawn_coder_process(&self, req: CoderSpawnRequest) -> SplitFlowResult<String> {
        let engine_label = match req.engine {
            CoderEngineKind::Agy => "agy",
            CoderEngineKind::Claude => "claude",
            CoderEngineKind::Codex => "codex",
            CoderEngineKind::Custom => "custom",
        };

        let post_exit_audit = req.post_exit_audit;
        let diagnostic_hook = req.diagnostic_hook;
        let first_byte_timeout = req.first_byte_timeout;
        let post_exit_hook = Box::new(move |ctx: PostExitContext| {
            Box::pin(async move {
                let outcome = post_exit_audit(ctx.exit_code).await;
                let mut extra_metadata = BTreeMap::new();
                if !outcome.violations.is_empty() {
                    extra_metadata.insert(
                        "boundary_violations".to_owned(),
                        json!(outcome.violations),
                    );
                }
                let effective_status =
                    if ctx.provisional_status == JobStatus::Succeeded && !outcome.passed {
                        JobStatus::Failed
                    } else {
                        ctx.provisional_status
                    };
                let mut append_log_lines = Vec::new();
                if let Some(diag_hook) = diagnostic_hook {
                    let timeout_reason = ctx
                        .metadata
                        .get("timeout_reason")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    let coder_ctx = splitflow_coder::CoderPostExitContext {
                        provisional_status: effective_status,
                        exit_code: ctx.exit_code,
                        raw_output_bytes: ctx.raw_output_bytes,
                        timeout_reason,
                        captured_raw_lines: ctx.captured_raw_lines,
                    };
                    if let Some(diag) = diag_hook(&coder_ctx) {
                        if let Ok(val) = serde_json::to_value(&diag) {
                            extra_metadata.insert("coder_diagnostic".to_owned(), val);
                        }
                        append_log_lines.push(diag.to_log_line());
                    }
                }
                let failure_reason = if !outcome.passed {
                    Some(if outcome.violations.is_empty() {
                        "post-run boundary audit failed".to_owned()
                    } else {
                        format!(
                            "post-run boundary violation: {}",
                            outcome.violations.join("; ")
                        )
                    })
                } else {
                    None
                };
                PostExitOutcome {
                    override_failed: !outcome.passed,
                    failure_reason,
                    modified_files: outcome.modified_files,
                    screenshot_paths: Vec::new(),
                    uncaught_exceptions: Vec::new(),
                    console_errors: Vec::new(),
                    extra_metadata,
                    append_log_lines,
                }
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = PostExitOutcome> + Send>>
        });

        let fallback_candidates = req
            .fallback_candidates
            .into_iter()
            .map(|cand| FallbackCommandCandidate {
                label: cand.label,
                program: cand.program,
                args: cand.args,
            })
            .collect();

        let spawn_req = SpawnJobRequest {
            job_id: None,
            create_subdirs: Vec::new(),
            channel: "coder".to_owned(),
            engine: engine_label.to_owned(),
            program: req.program,
            args: req.args,
            cwd: req.cwd,
            env: req.env,
            clear_env: false,
            max_runtime: req.max_runtime,
            idle_timeout: req.idle_timeout,
            first_byte_timeout,
            initial_metadata: req.initial_metadata,
            line_transform: Some(req.line_filter),
            post_exit_hook: Some(post_exit_hook),
            attempt_label: req.attempt_label,
            fallback_candidates,
            retry_on_failure: req.retry_on_failure,
            attempt_outcome_hook: req.attempt_outcome_hook,
        };

        let job_id = self.supervisor.spawn_job(spawn_req).await?;
        {
            let mut guard = self
                .job_owners
                .write()
                .expect("job_owners lock poisoned");
            guard.insert(job_id.clone(), JobChannelOwner::Coder);
        }
        Ok(job_id)
    }
}

/// Bridge from `splitflow-coder`'s [`AgyQaProcessSpawner`] to `UnixProcessSupervisor`
/// backed by `<state_dir>/qa` under [`JobChannelOwner::AgyQa`] (`DD-62-1`).
#[derive(Clone)]
pub struct SupervisorQaSpawner {
    supervisor: Arc<UnixProcessSupervisor>,
    job_owners: JobOwnerRegistry,
}

impl SupervisorQaSpawner {
    pub fn new(supervisor: Arc<UnixProcessSupervisor>, job_owners: JobOwnerRegistry) -> Self {
        Self {
            supervisor,
            job_owners,
        }
    }
}

#[async_trait]
impl AgyQaProcessSpawner for SupervisorQaSpawner {
    async fn spawn_qa_process(&self, req: AgyQaSpawnRequest) -> SplitFlowResult<String> {
        let post_exit = req.post_exit;
        let post_exit_hook = Box::new(move |ctx: PostExitContext| {
            Box::pin(async move {
                let outcome = post_exit(ctx.exit_code).await;
                PostExitOutcome {
                    override_failed: outcome.override_failed,
                    failure_reason: outcome.failure_reason,
                    modified_files: outcome.modified_files,
                    screenshot_paths: outcome.screenshot_paths,
                    uncaught_exceptions: outcome.uncaught_exceptions,
                    console_errors: outcome.console_errors,
                    extra_metadata: outcome.extra_metadata,
                    append_log_lines: Vec::new(),
                }
            })
                as std::pin::Pin<Box<dyn std::future::Future<Output = PostExitOutcome> + Send>>
        });

        let fallback_candidates = req
            .fallback_candidates
            .into_iter()
            .map(|cand| FallbackCommandCandidate {
                label: cand.label,
                program: cand.program,
                args: cand.args,
            })
            .collect();

        let spawn_req = SpawnJobRequest {
            job_id: Some(req.job_id),
            create_subdirs: vec!["screenshots".to_owned()],
            channel: QA_CHANNEL_NAME.to_owned(),
            engine: QA_ENGINE_NAME.to_owned(),
            program: req.program,
            args: req.args,
            cwd: req.cwd,
            env: req.env,
            clear_env: false,
            max_runtime: req.max_runtime,
            idle_timeout: req.idle_timeout,
            first_byte_timeout: None,
            initial_metadata: req.initial_metadata,
            line_transform: Some(req.line_filter),
            post_exit_hook: Some(post_exit_hook),
            attempt_label: req.attempt_label,
            fallback_candidates,
            retry_on_failure: req.retry_on_failure,
            attempt_outcome_hook: req.attempt_outcome_hook,
        };

        let job_id = self.supervisor.spawn_job(spawn_req).await?;
        {
            let mut guard = self
                .job_owners
                .write()
                .expect("job_owners lock poisoned");
            guard.insert(job_id.clone(), JobChannelOwner::AgyQa);
        }
        Ok(job_id)
    }
}

#[async_trait]
impl<S: AgyQaProcessSpawner + 'static> AgyQaVerifierAdapter for AgyLiveQaAdapter<S> {
    fn verifier_name(&self) -> &'static str {
        QA_VERIFIER_NAME
    }

    async fn dispatch_agy_qa(&self, spec: AgyQaSpec) -> SplitFlowResult<String> {
        self.dispatch_qa(spec).await
    }
}

/// Wrapper around any [`LocalVerifierAdapter`] that records the dispatched `job_id`'s
/// [`JobChannelOwner`] in [`JobOwnerRegistry`] (`DD-2`).
pub struct OwnedVerifierWrapper<V> {
    inner: V,
    owner: JobChannelOwner,
    job_owners: JobOwnerRegistry,
}

impl<V> OwnedVerifierWrapper<V> {
    pub fn new(inner: V, owner: JobChannelOwner, job_owners: JobOwnerRegistry) -> Self {
        Self {
            inner,
            owner,
            job_owners,
        }
    }
}

#[async_trait]
impl<V: LocalVerifierAdapter + 'static> LocalVerifierAdapter for OwnedVerifierWrapper<V> {
    fn verifier_name(&self) -> &'static str {
        self.inner.verifier_name()
    }

    async fn dispatch_probe(&self, spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        let job_id = self.inner.dispatch_probe(spec).await?;
        let mut guard = self.job_owners.write().expect("job_owners lock poisoned");
        guard.insert(job_id.clone(), self.owner);
        Ok(job_id)
    }

    async fn dispatch_gui_playbook(&self, spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        let job_id = self.inner.dispatch_gui_playbook(spec).await?;
        let mut guard = self.job_owners.write().expect("job_owners lock poisoned");
        guard.insert(job_id.clone(), self.owner);
        Ok(job_id)
    }
}

/// Ownership-aware, per-channel-isolated [`JobSupervisor`] unifying Coder (`UnixProcessSupervisor`),
/// Track A CDP (`StandaloneProbeSupervisor`), Track B macOS GUI (`GuiJobSupervisor`),
/// and Local Antigravity Live QA (`qa_supervisor`) (`DD-2`, `DD-62-1`).
pub struct CompositeJobSupervisor {
    coder_supervisor: Arc<UnixProcessSupervisor>,
    cdp_supervisor: Arc<dyn JobSupervisor>,
    gui_supervisor: Arc<dyn JobSupervisor>,
    qa_supervisor: Option<Arc<UnixProcessSupervisor>>,
    coder_state_dir: PathBuf,
    cdp_state_dir: PathBuf,
    gui_state_dir: PathBuf,
    qa_state_dir: Option<PathBuf>,
    job_owners: JobOwnerRegistry,
    notification_hook: Arc<dyn NotificationHookAdapter>,
    notified_jobs: Arc<Mutex<HashSet<String>>>,
}

impl CompositeJobSupervisor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        coder_supervisor: Arc<UnixProcessSupervisor>,
        cdp_supervisor: Arc<dyn JobSupervisor>,
        gui_supervisor: Arc<dyn JobSupervisor>,
        coder_state_dir: PathBuf,
        cdp_state_dir: PathBuf,
        gui_state_dir: PathBuf,
        job_owners: JobOwnerRegistry,
        notification_hook: Arc<dyn NotificationHookAdapter>,
    ) -> Self {
        Self {
            coder_supervisor,
            cdp_supervisor,
            gui_supervisor,
            qa_supervisor: None,
            coder_state_dir,
            cdp_state_dir,
            gui_state_dir,
            qa_state_dir: None,
            job_owners,
            notification_hook,
            notified_jobs: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn with_qa_supervisor(
        mut self,
        qa_supervisor: Arc<UnixProcessSupervisor>,
        qa_state_dir: PathBuf,
    ) -> Self {
        self.qa_supervisor = Some(qa_supervisor);
        self.qa_state_dir = Some(qa_state_dir);
        self
    }

    fn lookup_owner(&self, job_id: &str) -> Option<JobChannelOwner> {
        let guard = self.job_owners.read().expect("job_owners lock poisoned");
        guard.get(job_id).copied()
    }

    fn maybe_notify_terminal(&self, owner: JobChannelOwner, snapshot: &JobSnapshot) {
        // Coder and AgyQa jobs are already notified by `UnixProcessSupervisor`.
        if matches!(owner, JobChannelOwner::Coder | JobChannelOwner::AgyQa) {
            return;
        }
        if !is_terminal(snapshot.status) {
            return;
        }
        let should_notify = {
            let mut guard = self
                .notified_jobs
                .lock()
                .expect("notified_jobs lock poisoned");
            guard.insert(snapshot.job_id.clone())
        };
        if should_notify {
            let hook = Arc::clone(&self.notification_hook);
            let snap_clone = snapshot.clone();
            tokio::spawn(async move {
                if let Err(err) = hook.notify_job_completed(&snap_clone).await {
                    warn!(
                        job_id = %snap_clone.job_id,
                        error = %err,
                        "async verifier completion notification failed"
                    );
                }
            });
        }
    }

    fn discover_disk_owner(&self, job_id: &str) -> SplitFlowResult<Option<JobChannelOwner>> {
        if has_non_symlink_snapshot(&self.coder_state_dir, job_id)? {
            return Ok(Some(JobChannelOwner::Coder));
        }
        if has_non_symlink_snapshot(&self.cdp_state_dir, job_id)? {
            return Ok(Some(JobChannelOwner::CdpProbe));
        }
        if has_non_symlink_snapshot(&self.gui_state_dir, job_id)? {
            return Ok(Some(JobChannelOwner::MacOsGui));
        }
        if let Some(ref qa_dir) = self.qa_state_dir {
            if has_non_symlink_snapshot(qa_dir, job_id)? {
                return Ok(Some(JobChannelOwner::AgyQa));
            }
        }
        Ok(None)
    }

    fn reconcile_stale_verifier_snapshot_if_needed(
        &self,
        channel_dir: &Path,
        job_id: &str,
    ) -> SplitFlowResult<()> {
        let job_dir = channel_dir.join(job_id);
        let snap_path = job_dir.join(SNAPSHOT_FILENAME);
        let bytes = fs::read(&snap_path)?;
        let mut snap: JobSnapshot = serde_json::from_slice(&bytes).map_err(|err| {
            SplitFlowError::ProcessSupervision(format!(
                "corrupt snapshot '{}': {err}",
                snap_path.display()
            ))
        })?;

        if matches!(snap.status, JobStatus::Queued | JobStatus::Running) {
            snap.status = JobStatus::Failed;
            if snap.finished_at.is_none() {
                snap.finished_at = Some(now_rfc3339_ms());
            }
            snap.metadata
                .insert("reconciled_after_restart".to_owned(), json!(true));
            write_snapshot_atomic(&job_dir, &snap)?;
        }
        Ok(())
    }
}

#[async_trait]
impl JobSupervisor for CompositeJobSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        if let Some(owner) = self.lookup_owner(job_id) {
            let snap = match owner {
                JobChannelOwner::Coder => self.coder_supervisor.poll(job_id, tail_lines).await?,
                JobChannelOwner::CdpProbe => self.cdp_supervisor.poll(job_id, tail_lines).await?,
                JobChannelOwner::MacOsGui => self.gui_supervisor.poll(job_id, tail_lines).await?,
                JobChannelOwner::AgyQa => {
                    let qa_sup = self.qa_supervisor.as_ref().ok_or_else(|| {
                        SplitFlowError::JobNotFound(job_id.to_owned())
                    })?;
                    qa_sup.poll(job_id, tail_lines).await?
                }
            };
            self.maybe_notify_terminal(owner, &snap);
            return Ok(snap);
        }

        match self.discover_disk_owner(job_id)? {
            Some(JobChannelOwner::Coder) => self.coder_supervisor.poll(job_id, tail_lines).await,
            Some(JobChannelOwner::CdpProbe) => {
                self.reconcile_stale_verifier_snapshot_if_needed(&self.cdp_state_dir, job_id)?;
                self.cdp_supervisor.poll(job_id, tail_lines).await
            }
            Some(JobChannelOwner::MacOsGui) => {
                self.reconcile_stale_verifier_snapshot_if_needed(&self.gui_state_dir, job_id)?;
                self.gui_supervisor.poll(job_id, tail_lines).await
            }
            Some(JobChannelOwner::AgyQa) => {
                let qa_sup = self.qa_supervisor.as_ref().ok_or_else(|| {
                    SplitFlowError::JobNotFound(job_id.to_owned())
                })?;
                qa_sup.poll(job_id, tail_lines).await
            }
            None => Err(SplitFlowError::JobNotFound(job_id.to_owned())),
        }
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        validate_job_id(job_id)?;

        if let Some(owner) = self.lookup_owner(job_id) {
            let snap = match owner {
                JobChannelOwner::Coder => self.coder_supervisor.stop(job_id, reason).await?,
                JobChannelOwner::CdpProbe => self.cdp_supervisor.stop(job_id, reason).await?,
                JobChannelOwner::MacOsGui => self.gui_supervisor.stop(job_id, reason).await?,
                JobChannelOwner::AgyQa => {
                    let qa_sup = self.qa_supervisor.as_ref().ok_or_else(|| {
                        SplitFlowError::JobNotFound(job_id.to_owned())
                    })?;
                    qa_sup.stop(job_id, reason).await?
                }
            };
            self.maybe_notify_terminal(owner, &snap);
            return Ok(snap);
        }

        match self.discover_disk_owner(job_id)? {
            Some(JobChannelOwner::Coder) => self.coder_supervisor.stop(job_id, reason).await,
            Some(JobChannelOwner::CdpProbe) => {
                self.reconcile_stale_verifier_snapshot_if_needed(&self.cdp_state_dir, job_id)?;
                self.cdp_supervisor.stop(job_id, reason).await
            }
            Some(JobChannelOwner::MacOsGui) => {
                self.reconcile_stale_verifier_snapshot_if_needed(&self.gui_state_dir, job_id)?;
                self.gui_supervisor.stop(job_id, reason).await
            }
            Some(JobChannelOwner::AgyQa) => {
                let qa_sup = self.qa_supervisor.as_ref().ok_or_else(|| {
                    SplitFlowError::JobNotFound(job_id.to_owned())
                })?;
                qa_sup.stop(job_id, reason).await
            }
            None => Err(SplitFlowError::JobNotFound(job_id.to_owned())),
        }
    }
}

/// Graceful shutdown hook draining any remaining tracked jobs across channels (`DD-2`).
pub struct CompositeShutdownHook {
    supervisor: Arc<CompositeJobSupervisor>,
    job_owners: JobOwnerRegistry,
}

impl CompositeShutdownHook {
    pub fn new(supervisor: Arc<CompositeJobSupervisor>, job_owners: JobOwnerRegistry) -> Self {
        Self {
            supervisor,
            job_owners,
        }
    }
}

#[async_trait]
impl ShutdownHook for CompositeShutdownHook {
    async fn on_shutdown(&self) -> SplitFlowResult<()> {
        let remaining_ids: Vec<String> = {
            let guard = self.job_owners.read().expect("job_owners lock poisoned");
            guard.keys().cloned().collect()
        };
        for job_id in remaining_ids {
            match self.supervisor.stop(&job_id, "daemon_shutdown").await {
                Ok(_) | Err(SplitFlowError::JobNotFound(_)) => {}
                Err(err) => {
                    warn!(
                        job_id = %job_id,
                        error = %err,
                        "CompositeShutdownHook failed to stop job during shutdown"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Assemble the full production adapter graph from [`DaemonConfig`] (`DD-2`, `DD-62-1`).
pub fn build_production_adapters(
    config: &DaemonConfig,
) -> SplitFlowResult<(GatewayAdapters, Option<Arc<SplitFlowAuthGuard>>)> {
    let auth_cfg = build_auth_config(config)?;
    let auth_guard = Arc::new(SplitFlowAuthGuard::new(auth_cfg)?);
    build_production_adapters_with_auth_guard(config, auth_guard)
}

pub fn build_production_adapters_with_auth_guard(
    config: &DaemonConfig,
    auth_guard: Arc<SplitFlowAuthGuard>,
) -> SplitFlowResult<(GatewayAdapters, Option<Arc<SplitFlowAuthGuard>>)> {
    // 1. Disjoint 0o700 per-channel state subdirectories (`DD-2`, `DD-62-1`).
    let coder_state_dir = ensure_channel_state_dir(&config.state_dir, "coder")?;
    let cdp_state_dir = ensure_channel_state_dir(&config.state_dir, "cdp")?;
    let gui_state_dir = ensure_channel_state_dir(&config.state_dir, "gui")?;
    let qa_state_dir = ensure_channel_state_dir(&config.state_dir, "qa")?;
    let canonical_base_state = fs::canonicalize(&config.state_dir)?;
    let cooldown_ledger_path = canonical_base_state.join(MODEL_COOLDOWNS_FILENAME);

    let idle_timeout = if config.coder_idle_timeout_seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(config.coder_idle_timeout_seconds))
    };

    // 2. Notification hook.
    let notification_hook = build_notification_hook(config)?;

    // 3. Channel 1: Git workspace manager (+ QA-dedicated manager with workflow_checker_bin=None per DD-62-1).
    let ws_cfg = WorkspaceConfig {
        repo_roots: config.repo_roots.clone(),
        worktree_prefix: config.worktree_prefix.clone(),
        workflow_checker_bin: config.workflow_checker_bin.clone(),
        command_timeout: Duration::from_secs(300),
    };
    let qa_ws_cfg = WorkspaceConfig {
        repo_roots: config.repo_roots.clone(),
        worktree_prefix: config.worktree_prefix.clone(),
        workflow_checker_bin: None,
        command_timeout: Duration::from_secs(300),
    };
    let workspace_manager: Arc<dyn splitflow_core::WorkspaceManagerAdapter> =
        Arc::new(GitWorkspaceManager::new(ws_cfg)?);
    let qa_workspace_manager: Arc<dyn splitflow_core::WorkspaceManagerAdapter> =
        Arc::new(GitWorkspaceManager::new(qa_ws_cfg)?);

    // 4. Shared job ownership table + UnixProcessSupervisors + Channel 3 Coder adapters.
    let job_owners: JobOwnerRegistry = Arc::new(RwLock::new(HashMap::new()));
    let process_supervisor = Arc::new(UnixProcessSupervisor::new(
        SupervisorConfig::with_state_dir(&coder_state_dir),
        Arc::clone(&notification_hook),
    )?);
    let qa_process_supervisor = Arc::new(UnixProcessSupervisor::new(
        SupervisorConfig::with_state_dir(&qa_state_dir),
        Arc::clone(&notification_hook),
    )?);

    let coder_spawner =
        SupervisorCoderSpawner::new(Arc::clone(&process_supervisor), Arc::clone(&job_owners));

    let first_byte_timeout = if config.coder_first_byte_timeout_seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(config.coder_first_byte_timeout_seconds))
    };

    let mut coder_engines: BTreeMap<CoderEngineKey, Arc<dyn CoderEngineAdapter>> = BTreeMap::new();
    let mut enabled_engines = vec![CoderEngineKind::Agy, CoderEngineKind::Claude];
    if config.enable_codex_engine {
        enabled_engines.push(CoderEngineKind::Codex);
    }
    for engine in enabled_engines {
        let coder_cfg = CoderConfig {
            engine,
            agy_bin: config.agy_bin.clone(),
            claude_bin: config.claude_bin.clone(),
            codex_bin: config.codex_bin.clone(),
            custom_bin: config.custom_coder_bin.clone(),
            custom_args: Vec::new(),
            require_frozen_spec: config.require_frozen_spec,
            agy_model_chain: config.agy_model_chain.clone(),
            agy_usage_preflight: config.agy_usage_preflight,
            idle_timeout,
            first_byte_timeout,
            cooldown_ledger_path: Some(cooldown_ledger_path.clone()),
            model_cooldown_base_secs: config.model_cooldown_base_secs,
            enable_codex_engine: config.enable_codex_engine,
            ..CoderConfig::default()
        };
        coder_engines.insert(
            CoderEngineKey(engine),
            Arc::new(HeadlessCoderAdapter::new(coder_cfg, coder_spawner.clone())),
        );
    }
    if config.custom_coder_bin.is_some() {
        let custom_cfg = CoderConfig {
            engine: CoderEngineKind::Custom,
            agy_bin: config.agy_bin.clone(),
            claude_bin: config.claude_bin.clone(),
            codex_bin: config.codex_bin.clone(),
            custom_bin: config.custom_coder_bin.clone(),
            custom_args: Vec::new(),
            require_frozen_spec: config.require_frozen_spec,
            agy_model_chain: config.agy_model_chain.clone(),
            agy_usage_preflight: config.agy_usage_preflight,
            idle_timeout,
            first_byte_timeout,
            cooldown_ledger_path: Some(cooldown_ledger_path.clone()),
            model_cooldown_base_secs: config.model_cooldown_base_secs,
            enable_codex_engine: config.enable_codex_engine,
            ..CoderConfig::default()
        };
        coder_engines.insert(
            CoderEngineKey(CoderEngineKind::Custom),
            Arc::new(HeadlessCoderAdapter::new(custom_cfg, coder_spawner)),
        );
    }

    // 5. Channel 2: Track A CDP Verifier, Track B macOS Gemini GUI Verifier & Local Antigravity Live QA Verifier.
    let mut cdp_cfg = CdpVerifierConfig::with_state_dir(cdp_state_dir.clone())?;
    cdp_cfg.default_timeout = Duration::from_secs(config.probe_timeout_seconds);
    let cdp_verifier = CdpProbeVerifier::new(cdp_cfg);
    let cdp_supervisor: Arc<dyn JobSupervisor> = cdp_verifier.supervisor();
    let probe_verifier: Arc<dyn LocalVerifierAdapter> = Arc::new(OwnedVerifierWrapper::new(
        cdp_verifier,
        JobChannelOwner::CdpProbe,
        Arc::clone(&job_owners),
    ));

    let gui_cfg = MacOsGuiVerifierConfig::new(
        config.enable_macos_gemini_bridge,
        &config.macos_gemini_app_name,
        gui_state_dir.clone(),
    )?;
    let macos_gui_verifier = MacOsGeminiGuiVerifier::new(gui_cfg);
    let gui_supervisor: Arc<dyn JobSupervisor> = macos_gui_verifier.supervisor();
    let gui_verifier: Arc<dyn LocalVerifierAdapter> = Arc::new(OwnedVerifierWrapper::new(
        macos_gui_verifier,
        JobChannelOwner::MacOsGui,
        Arc::clone(&job_owners),
    ));

    let qa_spawner =
        SupervisorQaSpawner::new(Arc::clone(&qa_process_supervisor), Arc::clone(&job_owners));
    let mut qa_cfg = AgyQaConfig::with_state_dir(qa_state_dir.clone());
    qa_cfg.agy_bin = config.agy_bin.clone();
    qa_cfg.agy_model_chain = config.agy_model_chain.clone();
    qa_cfg.agy_usage_preflight = config.agy_usage_preflight;
    qa_cfg.idle_timeout = idle_timeout;
    qa_cfg.cooldown_ledger_path = Some(cooldown_ledger_path);
    qa_cfg.model_cooldown_base_secs = config.model_cooldown_base_secs;
    qa_cfg.require_unlocked_desktop = config.qa_require_unlocked_desktop;
    let agy_qa_verifier: Arc<dyn AgyQaVerifierAdapter> =
        Arc::new(AgyLiveQaAdapter::new(qa_cfg, qa_spawner));

    // 6. Ownership-aware CompositeJobSupervisor + CompositeShutdownHook.
    let composite_supervisor = Arc::new(
        CompositeJobSupervisor::new(
            process_supervisor,
            cdp_supervisor,
            gui_supervisor,
            coder_state_dir,
            cdp_state_dir,
            gui_state_dir,
            Arc::clone(&job_owners),
            Arc::clone(&notification_hook),
        )
        .with_qa_supervisor(qa_process_supervisor, qa_state_dir),
    );
    let shutdown_hook: Arc<dyn ShutdownHook> = Arc::new(CompositeShutdownHook::new(
        Arc::clone(&composite_supervisor),
        job_owners,
    ));

    let oauth_guard_for_http = if config.auth_provider == AuthProviderKind::GitHubOAuth {
        Some(Arc::clone(&auth_guard))
    } else {
        None
    };

    let github_control_plane: Option<Arc<dyn GitHubControlPlaneAdapter>> =
        if config.enable_builtin_github_tools {
            Some(Arc::new(GhCliControlPlane::new(config)))
        } else {
            None
        };

    let railway_ops: Option<Arc<dyn RailwayOpsAdapter>> = if config.enable_railway_tools {
        Some(Arc::new(RailwayCliOps::new(config)))
    } else {
        None
    };

    let livekit_ops: Option<Arc<dyn LiveKitOpsAdapter>> = if config.enable_livekit_tools {
        Some(Arc::new(LiveKitCliOps::new(config)))
    } else {
        None
    };

    let adapters = GatewayAdapters {
        auth_guard,
        workspace_manager,
        qa_workspace_manager: Some(qa_workspace_manager),
        probe_verifier,
        gui_verifier,
        agy_qa_verifier: Some(agy_qa_verifier),
        coder_engines,
        job_supervisor: composite_supervisor,
        notification_hook,
        shutdown_hook: Some(shutdown_hook),
        github_control_plane,
        railway_ops,
        livekit_ops,
    };

    Ok((adapters, oauth_guard_for_http))
}

fn is_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
    )
}

fn has_non_symlink_snapshot(channel_dir: &Path, job_id: &str) -> SplitFlowResult<bool> {
    let job_dir = channel_dir.join(job_id);
    match fs::symlink_metadata(&job_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "job directory '{}' must not be a symlink",
                    job_dir.display()
                )));
            }
            if !meta.is_dir() {
                return Ok(false);
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(SplitFlowError::Io(err)),
    }

    let snap_path = job_dir.join(SNAPSHOT_FILENAME);
    match fs::symlink_metadata(&snap_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "snapshot file '{}' must not be a symlink",
                    snap_path.display()
                )));
            }
            Ok(meta.is_file())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(SplitFlowError::Io(err)),
    }
}

fn write_snapshot_atomic(job_dir: &Path, snapshot: &JobSnapshot) -> SplitFlowResult<()> {
    let tmp_path = job_dir.join(format!("{SNAPSHOT_FILENAME}.reconcile.tmp"));
    let final_path = job_dir.join(SNAPSHOT_FILENAME);
    let payload = serde_json::to_vec_pretty(snapshot).map_err(|err| {
        SplitFlowError::ProcessSupervision(format!("failed to serialize snapshot: {err}"))
    })?;
    fs::write(&tmp_path, payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp_path, &final_path)?;
    Ok(())
}
