use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{
    AuthGuardAdapter, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobSupervisor,
    LocalVerifierAdapter, NotificationHookAdapter, SplitFlowError, SplitFlowResult,
    WorkspaceInspection, WorkspaceManagerAdapter, WorktreeContext,
};
use splitflowd::{
    os_shutdown_signal, serve_gateway_with_shutdown, DaemonConfig, GatewayAdapters,
};
use tokio::net::TcpListener;
use tracing::info;

struct UnconfiguredAuthGuard;

#[async_trait]
impl AuthGuardAdapter for UnconfiguredAuthGuard {
    async fn verify_bearer_token(&self, _token: &str) -> SplitFlowResult<String> {
        Err(SplitFlowError::Unauthorized(
            "auth guard not wired; complete Phase 4 CLI assembly".into(),
        ))
    }

    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> serde_json::Value {
        let base = public_base_url.trim_end_matches('/');
        json!({
            "resource": format!("{base}/mcp"),
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"]
        })
    }
}

struct UnconfiguredWorkspaceManager;

#[async_trait]
impl WorkspaceManagerAdapter for UnconfiguredWorkspaceManager {
    async fn prepare(
        &self,
        _repo_name: &str,
        _issue_number: u64,
        _branch_name: &str,
        _install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext> {
        Err(SplitFlowError::Unsupported(
            "workspace manager not wired; complete Phase 4 CLI assembly".into(),
        ))
    }

    async fn inspect(
        &self,
        _repo_name: &str,
        _issue_number: Option<u64>,
        _log_relpath: Option<&str>,
        _tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection> {
        Err(SplitFlowError::Unsupported(
            "workspace manager not wired; complete Phase 4 CLI assembly".into(),
        ))
    }

    async fn cleanup(
        &self,
        _repo_name: &str,
        _issue_number: u64,
        _sync_main: bool,
    ) -> SplitFlowResult<serde_json::Value> {
        Err(SplitFlowError::Unsupported(
            "workspace manager not wired; complete Phase 4 CLI assembly".into(),
        ))
    }
}

struct UnconfiguredVerifier(&'static str);

#[async_trait]
impl LocalVerifierAdapter for UnconfiguredVerifier {
    fn verifier_name(&self) -> &'static str {
        self.0
    }

    async fn dispatch_probe(&self, _spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        Err(SplitFlowError::Unsupported(
            "local probe verifier not wired; complete Phase 4 CLI assembly".into(),
        ))
    }

    async fn dispatch_gui_playbook(&self, _spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        Err(SplitFlowError::Unsupported(
            "macos gemini gui verifier not wired; complete Phase 4 CLI assembly".into(),
        ))
    }
}

struct UnconfiguredJobSupervisor;

#[async_trait]
impl JobSupervisor for UnconfiguredJobSupervisor {
    async fn poll(&self, _job_id: &str, _tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        Err(SplitFlowError::Unsupported(
            "job supervisor not wired; complete Phase 4 CLI assembly".into(),
        ))
    }

    async fn stop(&self, _job_id: &str, _reason: &str) -> SplitFlowResult<JobSnapshot> {
        Err(SplitFlowError::Unsupported(
            "job supervisor not wired; complete Phase 4 CLI assembly".into(),
        ))
    }
}

struct UnconfiguredNotificationHook;

#[async_trait]
impl NotificationHookAdapter for UnconfiguredNotificationHook {
    async fn notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        Ok(())
    }
}

fn unconfigured_adapters() -> GatewayAdapters {
    GatewayAdapters {
        auth_guard: Arc::new(UnconfiguredAuthGuard),
        workspace_manager: Arc::new(UnconfiguredWorkspaceManager),
        probe_verifier: Arc::new(UnconfiguredVerifier("unconfigured_probe")),
        gui_verifier: Arc::new(UnconfiguredVerifier("unconfigured_gui")),
        coder_engines: BTreeMap::new(),
        job_supervisor: Arc::new(UnconfiguredJobSupervisor),
        notification_hook: Arc::new(UnconfiguredNotificationHook),
        shutdown_hook: None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "splitflowd=info,splitflow_core=info".into()),
        )
        .init();

    let config = DaemonConfig::from_env()?;
    let bind_addr = format!("{}:{}", config.bind_ip, config.port);
    let listener = TcpListener::bind((config.bind_ip, config.port)).await?;

    info!(
        bind_addr = %bind_addr,
        mcp_path = %config.mcp_path,
        ingress_mode = ?config.ingress_mode,
        "splitflowd Streamable HTTP gateway listening (Phase 1 skeleton with fail-closed adapters)"
    );

    serve_gateway_with_shutdown(listener, config, unconfigured_adapters(), os_shutdown_signal())
        .await?;

    info!("splitflowd exited cleanly");
    Ok(())
}
