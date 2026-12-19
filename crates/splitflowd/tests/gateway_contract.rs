use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, ORIGIN};
use reqwest::{Client, Response};
use serde_json::{json, Value};
use splitflow_coder::AgyQaSpec;
use splitflow_core::{
    AppRuntimeKind, AuthGuardAdapter, CoderEngineAdapter, CoderEngineKind, CoderTaskSpec,
    GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus, JobSupervisor,
    LocalVerifierAdapter, NotificationHookAdapter, ProbeActionKind, SplitFlowError,
    SplitFlowResult, WorkspaceInspection, WorkspaceManagerAdapter, WorkspacePrepareOutcome,
    WorktreeContext,
};
use splitflowd::{
    serve_gateway_with_shutdown, AgyQaVerifierAdapter, CoderEngineKey, DaemonConfig,
    GatewayAdapters, ShutdownHook, DEFAULT_QA_BRANCH, DEFAULT_QA_WORKTREE_ISSUE_NUMBER,
};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

// ---------------------------------------------------------------------------
// Deterministic In-Memory Mock Adapters
// ---------------------------------------------------------------------------

struct MockAuthGuard {
    tokens: BTreeMap<String, String>,
    hardcoded_resource_url: Option<String>,
}

impl MockAuthGuard {
    fn default_users() -> Self {
        let mut tokens = BTreeMap::new();
        tokens.insert("tok-lzh".into(), "lzh840723".into());
        tokens.insert("tok-alice".into(), "alice".into());
        Self {
            tokens,
            hardcoded_resource_url: None,
        }
    }

    fn with_hardcoded_resource(mut self, resource: impl Into<String>) -> Self {
        self.hardcoded_resource_url = Some(resource.into());
        self
    }
}

#[async_trait]
impl AuthGuardAdapter for MockAuthGuard {
    async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String> {
        self.tokens
            .get(token)
            .cloned()
            .ok_or_else(|| SplitFlowError::Unauthorized("invalid bearer token".into()))
    }

    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> Value {
        let base = public_base_url.trim_end_matches('/');
        let resource = self
            .hardcoded_resource_url
            .clone()
            .unwrap_or_else(|| format!("{base}/mcp"));
        json!({
            "resource": resource,
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["mcp:tools"]
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrepareCall {
    repo: String,
    issue_number: u64,
    branch: String,
    install_deps: bool,
    update_lockfile: bool,
    push_lockfile: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InspectCall {
    repo: String,
    issue_number: Option<u64>,
    log_relpath: Option<String>,
    tail_lines: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CleanupCall {
    repo: String,
    issue_number: u64,
    sync_main: bool,
}

#[derive(Default)]
struct MockWorkspaceManager {
    prepare_calls: Mutex<Vec<PrepareCall>>,
    inspect_calls: Mutex<Vec<InspectCall>>,
    cleanup_calls: Mutex<Vec<CleanupCall>>,
}

#[async_trait]
impl WorkspaceManagerAdapter for MockWorkspaceManager {
    async fn prepare(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext> {
        let out = self
            .prepare_with_lockfile_sync(repo_name, issue_number, branch_name, install_deps, false, false)
            .await?;
        Ok(out.worktree)
    }

    async fn prepare_with_lockfile_sync(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        install_deps: bool,
        update_lockfile: bool,
        push_lockfile: bool,
    ) -> SplitFlowResult<WorkspacePrepareOutcome> {
        if push_lockfile && !update_lockfile {
            return Err(SplitFlowError::ContractViolation(
                "push_lockfile=true requires update_lockfile=true".into(),
            ));
        }
        self.prepare_calls.lock().unwrap().push(PrepareCall {
            repo: repo_name.to_owned(),
            issue_number,
            branch: branch_name.to_owned(),
            install_deps,
            update_lockfile,
            push_lockfile,
        });
        let head_commit = if update_lockfile {
            "4444444444444444444444444444444444444444".to_owned()
        } else {
            "07f5b07cb6d9ee5f77e0c2bacfb61613cdf1899d".to_owned()
        };
        let worktree = WorktreeContext {
            repo_name: repo_name.to_owned(),
            issue_number,
            branch_name: branch_name.to_owned(),
            worktree_path: PathBuf::from(format!("/tmp/{repo_name}-wt-{issue_number}")),
            base_commit: "07f5b07cb6d9ee5f77e0c2bacfb61613cdf1899d".into(),
            head_commit: head_commit.clone(),
        };
        if update_lockfile {
            Ok(WorkspacePrepareOutcome {
                worktree,
                updated_lockfiles: vec!["pnpm-lock.yaml".into()],
                lockfile_commit: Some(head_commit),
                lockfile_pushed: push_lockfile,
            })
        } else {
            Ok(WorkspacePrepareOutcome::from_worktree(worktree))
        }
    }

    async fn inspect(
        &self,
        repo_name: &str,
        issue_number: Option<u64>,
        log_relpath: Option<&str>,
        tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection> {
        self.inspect_calls.lock().unwrap().push(InspectCall {
            repo: repo_name.to_owned(),
            issue_number,
            log_relpath: log_relpath.map(ToOwned::to_owned),
            tail_lines,
        });
        Ok(WorkspaceInspection {
            repo_name: repo_name.to_owned(),
            issue_number,
            active_worktrees: vec![format!("/tmp/{repo_name}-wt-10")],
            head_commit: Some("07f5b07cb6d9ee5f77e0c2bacfb61613cdf1899d".into()),
            diff_stat: Some("0 files changed".into()),
            log_tail: vec!["ok".into()],
        })
    }

    async fn cleanup(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
    ) -> SplitFlowResult<Value> {
        self.cleanup_calls.lock().unwrap().push(CleanupCall {
            repo: repo_name.to_owned(),
            issue_number,
            sync_main,
        });
        Ok(json!({
            "cleaned": true,
            "repo": repo_name,
            "issue_number": issue_number,
            "sync_main": sync_main
        }))
    }
}

struct MockVerifier {
    name: &'static str,
    next_job_ids: Mutex<Vec<String>>,
    probe_calls: Mutex<Vec<IntegrationProbeSpec>>,
    gui_calls: Mutex<Vec<GuiPlaybookSpec>>,
}

impl MockVerifier {
    fn new(name: &'static str, job_ids: Vec<&str>) -> Self {
        let mut ids: Vec<String> = job_ids.into_iter().map(ToOwned::to_owned).collect();
        ids.reverse();
        Self {
            name,
            next_job_ids: Mutex::new(ids),
            probe_calls: Mutex::new(Vec::new()),
            gui_calls: Mutex::new(Vec::new()),
        }
    }

    fn next_id(&self, fallback: &str) -> String {
        self.next_job_ids
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| fallback.to_owned())
    }
}

#[async_trait]
impl LocalVerifierAdapter for MockVerifier {
    fn verifier_name(&self) -> &'static str {
        self.name
    }

    async fn dispatch_probe(&self, spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        self.probe_calls.lock().unwrap().push(spec);
        Ok(self.next_id("probe-job-1"))
    }

    async fn dispatch_gui_playbook(&self, spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        self.gui_calls.lock().unwrap().push(spec);
        Ok(self.next_id("gui-job-1"))
    }
}

struct MockAgyQaVerifier {
    next_job_ids: Mutex<Vec<String>>,
    qa_calls: Mutex<Vec<AgyQaSpec>>,
}

impl MockAgyQaVerifier {
    fn new(job_ids: Vec<&str>) -> Self {
        let mut ids: Vec<String> = job_ids.into_iter().map(ToOwned::to_owned).collect();
        ids.reverse();
        Self {
            next_job_ids: Mutex::new(ids),
            qa_calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl AgyQaVerifierAdapter for MockAgyQaVerifier {
    fn verifier_name(&self) -> &'static str {
        "agy_live_qa"
    }

    async fn dispatch_agy_qa(&self, spec: AgyQaSpec) -> SplitFlowResult<String> {
        self.qa_calls.lock().unwrap().push(spec);
        Ok(self
            .next_job_ids
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| "job-qa-1".into()))
    }
}

struct MockCoderEngine {
    kind: CoderEngineKind,
    calls: Mutex<Vec<CoderTaskSpec>>,
    next_job_ids: Mutex<Vec<String>>,
}

impl MockCoderEngine {
    fn new(kind: CoderEngineKind, job_ids: Vec<&str>) -> Self {
        let mut ids: Vec<String> = job_ids.into_iter().map(ToOwned::to_owned).collect();
        ids.reverse();
        Self {
            kind,
            calls: Mutex::new(Vec::new()),
            next_job_ids: Mutex::new(ids),
        }
    }
}

#[async_trait]
impl CoderEngineAdapter for MockCoderEngine {
    fn engine_kind(&self) -> CoderEngineKind {
        self.kind
    }

    async fn dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String> {
        self.calls.lock().unwrap().push(spec);
        Ok(self
            .next_job_ids
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| "coder-job-1".into()))
    }
}

struct MockJobSupervisor {
    statuses: Mutex<BTreeMap<String, JobStatus>>,
    status_sequences: Mutex<BTreeMap<String, VecDeque<JobStatus>>>,
    custom_snapshots: Mutex<BTreeMap<String, JobSnapshot>>,
    poll_calls: Mutex<Vec<(String, usize)>>,
    stop_calls: Mutex<Vec<(String, String)>>,
}

impl MockJobSupervisor {
    fn new() -> Self {
        Self {
            statuses: Mutex::new(BTreeMap::new()),
            status_sequences: Mutex::new(BTreeMap::new()),
            custom_snapshots: Mutex::new(BTreeMap::new()),
            poll_calls: Mutex::new(Vec::new()),
            stop_calls: Mutex::new(Vec::new()),
        }
    }

    fn set_status(&self, job_id: &str, status: JobStatus) {
        self.statuses
            .lock()
            .unwrap()
            .insert(job_id.to_owned(), status);
    }

    fn set_snapshot(&self, snapshot: JobSnapshot) {
        self.custom_snapshots
            .lock()
            .unwrap()
            .insert(snapshot.job_id.clone(), snapshot);
    }

    fn set_status_sequence(&self, job_id: &str, seq: Vec<JobStatus>) {
        self.status_sequences
            .lock()
            .unwrap()
            .insert(job_id.to_owned(), VecDeque::from(seq));
    }

    fn snapshot(job_id: &str, status: JobStatus) -> JobSnapshot {
        JobSnapshot {
            job_id: job_id.to_owned(),
            channel: "focused_coding".into(),
            engine: "agy".into(),
            status,
            started_at: "2026-12-10T00:00:00Z".into(),
            finished_at: None,
            exit_code: None,
            modified_files: vec![],
            screenshot_paths: vec![],
            uncaught_exceptions: vec![],
            console_errors: vec![],
            log_tail: vec!["line1".into()],
            metadata: BTreeMap::new(),
        }
    }
}

#[async_trait]
impl JobSupervisor for MockJobSupervisor {
    async fn poll(&self, job_id: &str, tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        self.poll_calls
            .lock()
            .unwrap()
            .push((job_id.to_owned(), tail_lines));
        if let Some(seq) = self.status_sequences.lock().unwrap().get_mut(job_id) {
            if let Some(next) = if seq.len() > 1 {
                seq.pop_front()
            } else {
                seq.front().copied()
            } {
                return Ok(Self::snapshot(job_id, next));
            }
        }
        if let Some(custom) = self.custom_snapshots.lock().unwrap().get(job_id).cloned() {
            return Ok(custom);
        }
        let status = self
            .statuses
            .lock()
            .unwrap()
            .get(job_id)
            .copied()
            .ok_or_else(|| SplitFlowError::JobNotFound(job_id.to_owned()))?;
        Ok(Self::snapshot(job_id, status))
    }

    async fn stop(&self, job_id: &str, reason: &str) -> SplitFlowResult<JobSnapshot> {
        self.stop_calls
            .lock()
            .unwrap()
            .push((job_id.to_owned(), reason.to_owned()));
        let mut statuses = self.statuses.lock().unwrap();
        if !statuses.contains_key(job_id) {
            return Err(SplitFlowError::JobNotFound(job_id.to_owned()));
        }
        statuses.insert(job_id.to_owned(), JobStatus::Stopped);
        Ok(Self::snapshot(job_id, JobStatus::Stopped))
    }
}

struct MockNotificationHook;

#[async_trait]
impl NotificationHookAdapter for MockNotificationHook {
    async fn notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        Ok(())
    }
}

struct MockShutdownHook {
    invocations: AtomicUsize,
}

impl MockShutdownHook {
    fn new() -> Self {
        Self {
            invocations: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.invocations.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ShutdownHook for MockShutdownHook {
    async fn on_shutdown(&self) -> SplitFlowResult<()> {
        self.invocations.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test Harness Helpers
// ---------------------------------------------------------------------------

fn full_env_map() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("HOME".into(), "/Users/tester".into()),
        ("SPLITFLOW_HOST".into(), "127.0.0.1".into()),
        ("SPLITFLOW_PORT".into(), "8765".into()),
        ("SPLITFLOW_MCP_PATH".into(), "/mcp".into()),
        ("SPLITFLOW_STATE_DIR".into(), "~/.splitflow/jobs".into()),
        ("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into()),
        (
            "SPLITFLOW_PUBLIC_BASE_URL".into(),
            "https://mac-mini.tail99.ts.net/".into(),
        ),
        ("SPLITFLOW_AUTH_PROVIDER".into(), "github_oauth".into()),
        ("GITHUB_OAUTH_CLIENT_ID".into(), "gh-client-123".into()),
        (
            "GITHUB_OAUTH_CLIENT_SECRET".into(),
            "super-secret-gh-oauth-value".into(),
        ),
        (
            "SPLITFLOW_ALLOWED_GITHUB_USERS".into(),
            "lzh840723, alice".into(),
        ),
        (
            "SPLITFLOW_JWT_SIGNING_SECRET".into(),
            "super-secret-jwt-signing-key".into(),
        ),
        (
            "SPLITFLOW_REPO_ROOTS".into(),
            "~/Projects, ~/Workspace".into(),
        ),
        (
            "SPLITFLOW_WORKTREE_PREFIX".into(),
            "../{repo}-wt-{issue}".into(),
        ),
        ("SPLITFLOW_WORKFLOW_CHECKER_BIN".into(), "".into()),
        ("SPLITFLOW_DEFAULT_VERIFIER".into(), "cdp_probe".into()),
        ("SPLITFLOW_PROBE_TIMEOUT_SECONDS".into(), "180".into()),
        (
            "SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE".into(),
            "false".into(),
        ),
        ("SPLITFLOW_MACOS_GEMINI_APP_NAME".into(), "Gemini".into()),
        ("SPLITFLOW_CODER_ENGINE".into(), "agy".into()),
        ("SPLITFLOW_AGY_BIN".into(), "/usr/local/bin/agy".into()),
        ("SPLITFLOW_CODER_MAX_RUNTIME_SECONDS".into(), "900".into()),
        ("SPLITFLOW_REQUIRE_FROZEN_SPEC".into(), "true".into()),
        ("SPLITFLOW_NOTIFY_PROVIDER".into(), "none".into()),
        ("SPLITFLOW_NOTIFY_WEBHOOK_URL".into(), "".into()),
    ])
}

struct TestServer {
    base_url: String,
    mcp_path: String,
    client: Client,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: tokio::task::JoinHandle<SplitFlowResult<()>>,
    workspace: Arc<MockWorkspaceManager>,
    probe_verifier: Arc<MockVerifier>,
    gui_verifier: Arc<MockVerifier>,
    agy_qa_verifier: Arc<MockAgyQaVerifier>,
    agy_coder: Arc<MockCoderEngine>,
    supervisor: Arc<MockJobSupervisor>,
    shutdown_hook: Arc<MockShutdownHook>,
}

impl TestServer {
    async fn spawn(config: DaemonConfig, auth_guard: Arc<dyn AuthGuardAdapter>) -> Self {
        let workspace = Arc::new(MockWorkspaceManager::default());
        let probe_verifier = Arc::new(MockVerifier::new(
            "cdp_probe",
            vec!["job-probe-1", "job-probe-2"],
        ));
        let gui_verifier = Arc::new(MockVerifier::new(
            "macos_gemini_gui",
            vec!["job-gui-1"],
        ));
        let agy_qa_verifier = Arc::new(MockAgyQaVerifier::new(vec!["job-qa-1", "job-qa-2"]));
        let agy_coder = Arc::new(MockCoderEngine::new(
            CoderEngineKind::Agy,
            vec!["job-running", "job-done"],
        ));
        let supervisor = Arc::new(MockJobSupervisor::new());
        let shutdown_hook = Arc::new(MockShutdownHook::new());

        let mut coder_engines: BTreeMap<CoderEngineKey, Arc<dyn CoderEngineAdapter>> =
            BTreeMap::new();
        coder_engines.insert(
            CoderEngineKey(CoderEngineKind::Agy),
            Arc::clone(&agy_coder) as Arc<dyn CoderEngineAdapter>,
        );

        let adapters = GatewayAdapters {
            auth_guard,
            workspace_manager: Arc::clone(&workspace) as Arc<dyn WorkspaceManagerAdapter>,
            qa_workspace_manager: None,
            probe_verifier: Arc::clone(&probe_verifier) as Arc<dyn LocalVerifierAdapter>,
            gui_verifier: Arc::clone(&gui_verifier) as Arc<dyn LocalVerifierAdapter>,
            agy_qa_verifier: Some(Arc::clone(&agy_qa_verifier) as Arc<dyn AgyQaVerifierAdapter>),
            coder_engines,
            job_supervisor: Arc::clone(&supervisor) as Arc<dyn JobSupervisor>,
            notification_hook: Arc::new(MockNotificationHook),
            shutdown_hook: Some(Arc::clone(&shutdown_hook) as Arc<dyn ShutdownHook>),
            github_control_plane: None,
            railway_ops: None,
            livekit_ops: None,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mcp_path = config.mcp_path.clone();
        let (tx, rx) = oneshot::channel::<()>();

        let server_task = tokio::spawn(async move {
            serve_gateway_with_shutdown(listener, config, adapters, async move {
                let _ = rx.await;
            })
            .await
        });

        Self {
            base_url: format!("http://{addr}"),
            mcp_path,
            client: Client::new(),
            shutdown_tx: Some(tx),
            server_task,
            workspace,
            probe_verifier,
            gui_verifier,
            agy_qa_verifier,
            agy_coder,
            supervisor,
            shutdown_hook,
        }
    }

    fn mcp_url(&self) -> String {
        format!("{}{}", self.base_url, self.mcp_path)
    }

    async fn mcp_initialize(&self, token: &str) -> (String, Value) {
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "splitflow-test", "version": "0.1.0" }
            }
        });
        let resp = self
            .client
            .post(self.mcp_url())
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "initialize should succeed");
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let init_json = parse_mcp_response_body(resp).await;

        let notif_body = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        let mut notif_req = self
            .client
            .post(self.mcp_url())
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if !session_id.is_empty() {
            notif_req = notif_req.header("mcp-session-id", &session_id);
        }
        let notif_resp = notif_req.json(&notif_body).send().await.unwrap();
        assert!(
            notif_resp.status().is_success(),
            "notifications/initialized returned {}",
            notif_resp.status()
        );
        (session_id, init_json)
    }

    async fn mcp_rpc(&self, token: &str, session_id: &str, body: Value) -> (u16, Value) {
        let mut req = self
            .client
            .post(self.mcp_url())
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        if !session_id.is_empty() {
            req = req.header("mcp-session-id", session_id);
        }
        let resp = req.json(&body).send().await.unwrap();
        let status = resp.status().as_u16();
        let parsed = parse_mcp_response_body(resp).await;
        (status, parsed)
    }

    async fn shutdown(mut self) -> SplitFlowResult<()> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(2), self.server_task)
            .await
            .expect("server must exit cleanly within timeout")
            .expect("server task panicked")
    }
}

async fn parse_mcp_response_body(resp: Response) -> Value {
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let text = resp.text().await.unwrap();
    if ct.contains("text/event-stream") {
        // Extract the last `data: { ... }` JSON-RPC payload from the SSE stream.
        let mut last_json = None;
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let trimmed = data.trim();
                if !trimmed.is_empty() {
                    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                        last_json = Some(val);
                    }
                }
            }
        }
        last_json.unwrap_or_else(|| panic!("no JSON-RPC data found in SSE body: {text}"))
    } else {
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("failed to parse JSON body ({e}): {text}"))
    }
}

// ---------------------------------------------------------------------------
// TC-01: Full .env.example Parsing, Tilde Expansion & Secret Redaction
// ---------------------------------------------------------------------------
#[test]
fn tc_01_config_parses_env_example_and_redacts_secrets() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();

    assert_eq!(cfg.bind_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(cfg.port, 8765);
    assert_eq!(cfg.mcp_path, "/mcp");
    assert_eq!(cfg.state_dir, PathBuf::from("/Users/tester/.splitflow/jobs"));
    assert_eq!(cfg.public_base_url, "https://mac-mini.tail99.ts.net");
    assert_eq!(
        cfg.repo_roots,
        vec![
            PathBuf::from("/Users/tester/Projects"),
            PathBuf::from("/Users/tester/Workspace"),
        ]
    );
    assert_eq!(cfg.github_oauth_client_id.as_deref(), Some("gh-client-123"));
    assert_eq!(cfg.allowed_github_users, vec!["lzh840723", "alice"]);
    assert_eq!(
        cfg.github_oauth_client_secret.as_ref().unwrap().expose(),
        "super-secret-gh-oauth-value"
    );
    assert_eq!(
        cfg.jwt_signing_secret.as_ref().unwrap().expose(),
        "super-secret-jwt-signing-key"
    );

    let debug_str = format!("{cfg:?}");
    assert!(debug_str.contains("[REDACTED]"));
    assert!(!debug_str.contains("super-secret-gh-oauth-value"));
    assert!(!debug_str.contains("super-secret-jwt-signing-key"));

    // IPv6 loopback `::1` is also allowed.
    let mut ipv6_env = env;
    ipv6_env.insert("SPLITFLOW_HOST".into(), "::1".into());
    let cfg_v6 = DaemonConfig::from_lookup(|k| ipv6_env.get(k).cloned()).unwrap();
    assert_eq!(cfg_v6.bind_ip, IpAddr::V6(Ipv6Addr::LOCALHOST));
}

// ---------------------------------------------------------------------------
// TC-02: Fail-Closed Security Guardrails on Config Load
// ---------------------------------------------------------------------------
#[test]
fn tc_02_config_rejects_non_loopback_and_unsafe_public_settings() {
    // (a) Non-loopback IPs and hostnames -> NonLoopbackBindForbidden
    for bad_host in ["0.0.0.0", "::", "192.168.1.5", "localhost"] {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_HOST".into(), bad_host.into());
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(
            matches!(err, SplitFlowError::NonLoopbackBindForbidden(_)),
            "expected NonLoopbackBindForbidden for host='{bad_host}', got {err:?}"
        );
    }

    // (b1) Non-local ingress with http:// public_base_url -> ContractViolation
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into());
        env.insert(
            "SPLITFLOW_PUBLIC_BASE_URL".into(),
            "http://mac-mini.tail99.ts.net".into(),
        );
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
    }

    // (b2) Non-local ingress with local_bearer_dev_only -> ContractViolation
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into());
        env.insert(
            "SPLITFLOW_AUTH_PROVIDER".into(),
            "local_bearer_dev_only".into(),
        );
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
    }

    // (c) Non-local ingress with require_frozen_spec=false -> ContractViolation
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into());
        env.insert("SPLITFLOW_REQUIRE_FROZEN_SPEC".into(), "false".into());
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
    }

    // (d) Invalid SPLITFLOW_MCP_PATH -> ContractViolation
    for bad_path in ["/", "mcp", "/.well-known/x", "/mcp/"] {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_MCP_PATH".into(), bad_path.into());
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(
            matches!(err, SplitFlowError::ContractViolation(_)),
            "expected ContractViolation for mcp_path='{bad_path}', got {err:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// TC-03: RFC 9728 Protected Resource Metadata Endpoints (Default /mcp)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_03_rfc9728_metadata_endpoints_default_mcp_path() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let resp = server
            .client
            .get(format!("{}{}", server.base_url, path))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert!(ct.contains("application/json"), "unexpected content-type: {ct}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(
            body,
            json!({
                "resource": "https://mac-mini.tail99.ts.net/mcp",
                "authorization_servers": ["https://mac-mini.tail99.ts.net"],
                "bearer_methods_supported": ["header"],
                "scopes_supported": ["mcp:tools"]
            })
        );
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-04: 401 Unauthorized + WWW-Authenticate Challenge & Zero Token Echo
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_04_unauthenticated_and_invalid_bearer_rejected_with_401() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let expected_challenge =
        "Bearer resource_metadata=\"https://mac-mini.tail99.ts.net/.well-known/oauth-protected-resource/mcp\"";

    let auth_cases: [Option<&str>; 4] = [
        None,
        Some("Basic abc"),
        Some("Bearer "),
        Some("Bearer bad-secret-token"),
    ];

    for method in ["POST", "GET", "DELETE"] {
        for auth_header in auth_cases {
            let mut req = match method {
                "POST" => server
                    .client
                    .post(server.mcp_url())
                    .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})),
                "GET" => server.client.get(server.mcp_url()),
                "DELETE" => server.client.delete(server.mcp_url()),
                _ => unreachable!(),
            };
            if let Some(h) = auth_header {
                req = req.header(AUTHORIZATION, h);
            }
            let resp = req.send().await.unwrap();
            assert_eq!(
                resp.status(),
                401,
                "method={method} auth={auth_header:?} should be 401"
            );
            let www_auth = resp
                .headers()
                .get("www-authenticate")
                .expect("401 must include WWW-Authenticate")
                .to_str()
                .unwrap()
                .to_owned();
            assert_eq!(www_auth, expected_challenge);
            for (_, v) in resp.headers() {
                assert!(
                    !v.to_str().unwrap_or("").contains("bad-secret-token"),
                    "header must never echo invalid token"
                );
            }
            let body = resp.text().await.unwrap();
            assert!(
                !body.contains("bad-secret-token"),
                "body must never echo invalid token"
            );
        }
    }

    assert!(server.workspace.prepare_calls.lock().unwrap().is_empty());
    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-05: Origin Anti-Rebinding & Mcp-Session-Id Principal Binding (403)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_05_origin_rebinding_and_session_hijack_rejected_with_403() {
    let mut env = full_env_map();
    env.insert("SPLITFLOW_MCP_STATEFUL_SESSIONS".into(), "true".into());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    // (a) Evil and null Origins rejected with 403 even with valid Bearer token
    for bad_origin in ["https://evil.example", "null"] {
        let resp = server
            .client
            .post(server.mcp_url())
            .header(AUTHORIZATION, "Bearer tok-lzh")
            .header(ORIGIN, bad_origin)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "evil", "version": "1.0" }
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            403,
            "Origin '{bad_origin}' must be rejected with 403"
        );
    }

    // (b) Session initialized by lzh840723 cannot be reused by alice
    let (session_id, _init) = server.mcp_initialize("tok-lzh").await;
    assert!(
        !session_id.is_empty(),
        "stateful mode initialize must return Mcp-Session-Id header"
    );
    let hijack_resp = server
        .client
        .post(server.mcp_url())
        .header(AUTHORIZATION, "Bearer tok-alice")
        .header("mcp-session-id", &session_id)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        hijack_resp.status(),
        403,
        "cross-principal Mcp-Session-Id reuse must return 403"
    );

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-06: MCP tools/list Exact Parity Against Frozen contracts/mcp-tools.schema.json
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_06_tools_list_matches_frozen_contract_schema_1_to_1() {
    let schema_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp-tools.schema.json");
    let contract_raw = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", schema_path.display()));
    let contract_json: Value = serde_json::from_str(&contract_raw).unwrap();
    let expected_tools = contract_json["tools"].as_array().unwrap();
    assert_eq!(expected_tools.len(), 9);

    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let (session_id, _) = server.mcp_initialize("tok-lzh").await;
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);
    let actual_tools = resp["result"]["tools"]
        .as_array()
        .expect("tools/list must return result.tools array");
    assert_eq!(actual_tools.len(), 9);

    let expected_names: BTreeSet<&str> = expected_tools
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let actual_names: BTreeSet<&str> = actual_tools
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(actual_names, expected_names);

    let actual_by_name: BTreeMap<&str, &Value> = actual_tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    for expected in expected_tools {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name[name];

        let exp_req: BTreeSet<&str> = expected["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let act_req: BTreeSet<&str> = actual["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(act_req, exp_req, "required mismatch for tool '{name}'");

        let exp_props: BTreeSet<&str> = expected["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let act_props: BTreeSet<&str> = actual["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(act_props, exp_props, "properties mismatch for tool '{name}'");
        assert_eq!(
            actual["annotations"], expected["annotations"],
            "annotations mismatch for tool '{name}'"
        );
    }

    // Explicitly verify dispatch_coder_job.properties.engine.enum == ["agy", "claude", "codex"]
    let actual_engine_enum =
        &actual_by_name["dispatch_coder_job"]["inputSchema"]["properties"]["engine"]["enum"];
    assert_eq!(actual_engine_enum, &json!(["agy", "claude", "codex"]));

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-07: Channel 1 Tools (workspace_prepare, workspace_inspect, workspace_cleanup)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_07_channel1_workspace_tools_and_cache_lifecycle() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // 1. workspace_prepare (omitting install_deps -> default true)
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "branch": "feat/10"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_ne!(resp["result"]["isError"], json!(true));

    // 2. workspace_inspect (omitting tail_lines -> default 50)
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "workspace_inspect",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_ne!(resp["result"]["isError"], json!(true));

    // 3. workspace_cleanup (omitting sync_main -> default true)
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 12,
                "method": "tools/call",
                "params": {
                    "name": "workspace_cleanup",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_ne!(resp["result"]["isError"], json!(true));

    assert_eq!(
        *server.workspace.prepare_calls.lock().unwrap(),
        vec![PrepareCall {
            repo: "SplitFlow".into(),
            issue_number: 10,
            branch: "feat/10".into(),
            install_deps: true,
            update_lockfile: false,
            push_lockfile: false,
        }]
    );
    assert_eq!(
        *server.workspace.inspect_calls.lock().unwrap(),
        vec![InspectCall {
            repo: "SplitFlow".into(),
            issue_number: Some(10),
            log_relpath: None,
            tail_lines: 50,
        }]
    );
    assert_eq!(
        *server.workspace.cleanup_calls.lock().unwrap(),
        vec![CleanupCall {
            repo: "SplitFlow".into(),
            issue_number: 10,
            sync_main: true,
        }]
    );

    // After cleanup, cached worktree is evicted -> run_integration_probe must fail closed (isError: true).
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "runtime_kind": "electron"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(resp["result"]["isError"], json!(true));

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-08: Channel 2 Tools (Track A probe_verifier & Track B gui_verifier)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_08_channel2_verifiers_and_bridge_guardrail() {
    // Part 1: enable_macos_gemini_bridge = false
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // (a) Before workspace_prepare -> isError: true
    let (_, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "runtime_kind": "electron"
                    }
                }
            }),
        )
        .await;
    assert_eq!(resp["result"]["isError"], json!(true));
    assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());

    // Prepare worktree
    let (_, prep) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "branch": "feat/10"
                    }
                }
            }),
        )
        .await;
    assert_ne!(prep["result"]["isError"], json!(true));

    // (b) After workspace_prepare -> dispatches to probe_verifier
    let (_, probe_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "runtime_kind": "electron",
                        "routes_or_scenarios": ["/home"]
                    }
                }
            }),
        )
        .await;
    assert_ne!(probe_resp["result"]["isError"], json!(true));
    let probe_calls = server.probe_verifier.probe_calls.lock().unwrap();
    assert_eq!(probe_calls.len(), 1);
    assert_eq!(probe_calls[0].runtime_kind, AppRuntimeKind::Electron);
    assert!(probe_calls[0].capture_screenshots);
    drop(probe_calls);
    assert!(server.gui_verifier.gui_calls.lock().unwrap().is_empty());

    // (c1) dispatch_local_gemini_gui with bridge disabled -> isError: true
    let (_, gui_disabled) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 23,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_local_gemini_gui",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "test_playbook": "Verify login button"
                    }
                }
            }),
        )
        .await;
    assert_eq!(gui_disabled["result"]["isError"], json!(true));
    assert!(server.gui_verifier.gui_calls.lock().unwrap().is_empty());
    server.shutdown().await.unwrap();

    // (c2) dispatch_local_gemini_gui with bridge enabled -> dispatches to gui_verifier
    let mut env_gui = full_env_map();
    env_gui.insert("SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE".into(), "true".into());
    let cfg_gui = DaemonConfig::from_lookup(|k| env_gui.get(k).cloned()).unwrap();
    let server_gui = TestServer::spawn(cfg_gui, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id2, _) = server_gui.mcp_initialize("tok-lzh").await;

    let _ = server_gui
        .mcp_rpc(
            "tok-lzh",
            &session_id2,
            json!({
                "jsonrpc": "2.0",
                "id": 24,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "branch": "feat/10"
                    }
                }
            }),
        )
        .await;

    let (_, gui_ok) = server_gui
        .mcp_rpc(
            "tok-lzh",
            &session_id2,
            json!({
                "jsonrpc": "2.0",
                "id": 25,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_local_gemini_gui",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "test_playbook": "Verify login button"
                    }
                }
            }),
        )
        .await;
    assert_ne!(gui_ok["result"]["isError"], json!(true));
    assert_eq!(server_gui.gui_verifier.gui_calls.lock().unwrap().len(), 1);
    assert!(server_gui.probe_verifier.probe_calls.lock().unwrap().is_empty());
    server_gui.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-09: Channel 3 + CoderTaskSpec::validate_contract() (-32602) & Job Control
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_09_channel3_contract_validation_and_job_control() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // (a) Invalid parameters and frozen spec violations -> JSON-RPC -32602 & 0 calls
    let bad_calls = vec![
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 10,
                "spec_path": "docs/design/issue-10/design.md",
                "allowed_paths": ["../outside"],
                "instruction": "fix"
            }
        }),
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 10,
                "spec_path": "docs/design/issue-10/design.md",
                "allowed_paths": ["docs/design/issue-10"],
                "instruction": "fix"
            }
        }),
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 10,
                "spec_path": "docs/design/issue-10/design.md",
                "allowed_paths": [],
                "instruction": "fix"
            }
        }),
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 0,
                "spec_path": "docs/design/issue-10/design.md",
                "allowed_paths": ["crates/splitflowd"],
                "instruction": "fix"
            }
        }),
        json!({
            "name": "poll_job",
            "arguments": {
                "job_id": "job-running",
                "tail_lines": 201
            }
        }),
    ];

    for (idx, params) in bad_calls.into_iter().enumerate() {
        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 30 + idx,
                    "method": "tools/call",
                    "params": params
                }),
            )
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "bad call #{idx} must return JSON-RPC -32602, got {resp}"
        );
    }
    assert!(server.agy_coder.calls.lock().unwrap().is_empty());

    // (b) Valid dispatch after workspace_prepare, then poll_job and stop_job with defaults
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 40,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 9,
                        "branch": "codex/9-splitflow-auth"
                    }
                }
            }),
        )
        .await;

    server.supervisor.set_status("job-running", JobStatus::Running);

    let (_, dispatch_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 41,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 9,
                        "spec_path": "docs/design/issue-9/design.md",
                        "allowed_paths": ["crates/splitflow-auth"],
                        "instruction": "Implement DD-1"
                    }
                }
            }),
        )
        .await;
    assert_ne!(dispatch_resp["result"]["isError"], json!(true));
    {
        let calls = server.agy_coder.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].engine, CoderEngineKind::Agy);
    }

    let (_, poll_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 42,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-running" }
                }
            }),
        )
        .await;
    assert_ne!(poll_resp["result"]["isError"], json!(true));
    assert_eq!(
        *server.supervisor.poll_calls.lock().unwrap(),
        vec![("job-running".into(), 40)]
    );

    let (_, stop_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 43,
                "method": "tools/call",
                "params": {
                    "name": "stop_job",
                    "arguments": { "job_id": "job-running" }
                }
            }),
        )
        .await;
    assert_ne!(stop_resp["result"]["isError"], json!(true));
    assert_eq!(
        *server.supervisor.stop_calls.lock().unwrap(),
        vec![("job-running".into(), "user_requested".into())]
    );

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-10: Graceful Shutdown & Active Job Reclamation
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_10_graceful_shutdown_reclaims_only_running_jobs_and_runs_hook() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 50,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 10,
                        "branch": "codex/10-splitflowd-gateway"
                    }
                }
            }),
        )
        .await;

    server.supervisor.set_status("job-running", JobStatus::Running);
    server.supervisor.set_status("job-done", JobStatus::Succeeded);

    // Dispatch job-running and job-done (MockCoderEngine yields "job-running", then "job-done").
    for id in [51, 52] {
        let (_, r) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "tools/call",
                    "params": {
                        "name": "dispatch_coder_job",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 10,
                            "spec_path": "docs/design/issue-10/design.md",
                            "allowed_paths": ["crates/splitflowd"],
                            "instruction": "Run unit"
                        }
                    }
                }),
            )
            .await;
        assert_ne!(r["result"]["isError"], json!(true));
    }

    // Poll job-done -> Succeeded -> evicted from active_jobs.
    let (_, poll_done) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 53,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-done" }
                }
            }),
        )
        .await;
    assert_ne!(poll_done["result"]["isError"], json!(true));

    let supervisor = Arc::clone(&server.supervisor);
    let shutdown_hook = Arc::clone(&server.shutdown_hook);

    let start = std::time::Instant::now();
    server.shutdown().await.unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "shutdown took {:?}, expected < 1s",
        start.elapsed()
    );

    assert_eq!(
        *supervisor.stop_calls.lock().unwrap(),
        vec![("job-running".into(), "daemon_shutdown".into())]
    );
    assert_eq!(shutdown_hook.count(), 1);
}

// ---------------------------------------------------------------------------
// TC-11: Custom SPLITFLOW_MCP_PATH RFC 9728 Canonical Resource & Wire Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_11_custom_mcp_path_canonicalizes_rfc9728_resource_and_challenge() {
    let mut env = full_env_map();
    env.insert("SPLITFLOW_MCP_PATH".into(), "/v1/mcp".into());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();

    // MockAuthGuard intentionally returns hardcoded ".../mcp" to prove gateway canonicalization.
    let auth_guard = Arc::new(
        MockAuthGuard::default_users()
            .with_hardcoded_resource("https://mac-mini.tail99.ts.net/mcp"),
    );
    let server = TestServer::spawn(cfg, auth_guard).await;

    // 1. Both active discovery endpoints overwrite "resource" to ".../v1/mcp".
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/v1/mcp",
    ] {
        let resp = server
            .client
            .get(format!("{}{}", server.base_url, path))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["resource"], json!("https://mac-mini.tail99.ts.net/v1/mcp"));
    }

    // 2. Old default discovery path returns 404 Not Found.
    let old_resp = server
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource/mcp",
            server.base_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(old_resp.status(), 404);

    // 3. Unauthenticated POST /v1/mcp returns 401 pointing to /v1/mcp metadata URL.
    let unauth = server
        .client
        .post(format!("{}/v1/mcp", server.base_url))
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);
    assert_eq!(
        unauth
            .headers()
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer resource_metadata=\"https://mac-mini.tail99.ts.net/.well-known/oauth-protected-resource/v1/mcp\""
    );

    // 4. Authenticated POST /v1/mcp initialize succeeds.
    let (_session_id, init_json) = server.mcp_initialize("tok-lzh").await;
    assert_eq!(init_json["result"]["serverInfo"]["name"], "splitflowd");

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-34-01: MCP initialize Returns Workflow instructions (DD-34-1)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_01_initialize_returns_workflow_instructions() {
    assert!(
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200,
        "SPLITFLOW_MCP_INSTRUCTIONS must be <= 1200 bytes, got {}",
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len()
    );

    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let (_session_id, init_resp) = server.mcp_initialize("tok-lzh").await;
    let instructions = init_resp["result"]["instructions"]
        .as_str()
        .expect("initialize result.instructions must be a non-empty string");

    assert!(!instructions.is_empty());
    assert!(
        instructions.len() <= 1500,
        "instructions byte length {} exceeds 1500",
        instructions.len()
    );
    for required_token in [
        "dplan",
        "dtask",
        "DAccept",
        "dclose",
        "allowed_paths",
        "wait_seconds",
        "gh_*",
        "gh_pr_merge",
        "close_issue=true",
    ] {
        assert!(
            instructions.contains(required_token),
            "instructions missing required token '{required_token}': {instructions}"
        );
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-34-02 / TC-62-08: 9 Core Tools + poll_job.wait_seconds Schema
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_02_default_config_exposes_8_core_tools_with_wait_seconds() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    assert!(!cfg.enable_builtin_github_tools);
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let (session_id, _) = server.mcp_initialize("tok-lzh").await;
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 3402,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);

    let tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 9);

    let poll_tool = tools
        .iter()
        .find(|t| t["name"] == "poll_job")
        .expect("poll_job tool present");
    let props = poll_tool["inputSchema"]["properties"].as_object().unwrap();
    assert!(props.contains_key("job_id"));
    assert!(props.contains_key("tail_lines"));
    let wait_prop = props
        .get("wait_seconds")
        .expect("poll_job must expose wait_seconds property");
    assert_eq!(wait_prop["default"], json!(0));
    assert_eq!(wait_prop["minimum"], json!(0));
    assert_eq!(wait_prop["maximum"], json!(180));

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-34-03: poll_job Server-Side Long-Polling (wait_seconds)
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_34_03_poll_job_long_poll_wakes_early_and_bounds_timeout() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // Prepare and dispatch a coder job ("job-running") so it is tracked as active.
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 34030,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 34,
                        "branch": "feat/34"
                    }
                }
            }),
        )
        .await;
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 34031,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 34,
                        "spec_path": "docs/design/issue-34/design.md",
                        "allowed_paths": ["crates/splitflowd"],
                        "instruction": "Implement long poll"
                    }
                }
            }),
        )
        .await;

    // (a) Transitions RUNNING -> RUNNING -> SUCCEEDED; wait_seconds=5 exits early (< 2.5s) and evicts job.
    server.supervisor.set_status_sequence(
        "job-running",
        vec![JobStatus::Running, JobStatus::Running, JobStatus::Succeeded],
    );
    let start_a = std::time::Instant::now();
    let (status_a, resp_a) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 34032,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": "job-running",
                        "wait_seconds": 5
                    }
                }
            }),
        )
        .await;
    let elapsed_a = start_a.elapsed();
    assert_eq!(status_a, 200);
    assert_ne!(resp_a["result"]["isError"], json!(true));
    let snap_a: Value =
        serde_json::from_str(resp_a["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(snap_a["status"], json!("SUCCEEDED"));
    assert!(
        elapsed_a < Duration::from_millis(2500),
        "expected early wakeup < 2.5s, took {elapsed_a:?}"
    );

    // (b) Stays RUNNING; wait_seconds=1 returns RUNNING after >= 0.9s and < 2.5s.
    server.supervisor.set_status("job-still-running", JobStatus::Running);
    let start_b = std::time::Instant::now();
    let (status_b, resp_b) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 34033,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": "job-still-running",
                        "wait_seconds": 1
                    }
                }
            }),
        )
        .await;
    let elapsed_b = start_b.elapsed();
    assert_eq!(status_b, 200);
    assert_ne!(resp_b["result"]["isError"], json!(true));
    let snap_b: Value =
        serde_json::from_str(resp_b["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(snap_b["status"], json!("RUNNING"));
    assert!(
        elapsed_b >= Duration::from_millis(900) && elapsed_b < Duration::from_millis(2500),
        "expected 0.9s <= elapsed < 2.5s for wait_seconds=1, got {elapsed_b:?}"
    );

    // (c) wait_seconds=181 -> JSON-RPC -32602 Invalid params
    let (_, resp_c) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 34034,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": "job-still-running",
                        "wait_seconds": 181
                    }
                }
            }),
        )
        .await;
    assert_eq!(resp_c["error"]["code"], json!(-32602));

    // Verify "job-running" was evicted upon SUCCEEDED so shutdown does not stop it.
    let supervisor = Arc::clone(&server.supervisor);
    server.shutdown().await.unwrap();
    assert!(
        supervisor.stop_calls.lock().unwrap().is_empty(),
        "completed job should have been evicted from active_jobs: {:?}",
        supervisor.stop_calls.lock().unwrap()
    );
}

// ---------------------------------------------------------------------------
// TC-34-04: Built-in GitHub Config Parsing & Fail-Closed Allowlist Invariants
// ---------------------------------------------------------------------------
#[test]
fn tc_34_04_builtin_github_config_fail_closed_and_owner_resolution() {
    // (a) enable_builtin_github_tools=true on tailscale with empty owners & users -> ContractViolation
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_INGRESS_MODE".into(), "tailscale".into());
        env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
        env.insert("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "".into());
        env.insert("SPLITFLOW_ALLOWED_GITHUB_OWNERS".into(), "".into());
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(
            matches!(err, SplitFlowError::ContractViolation(_)),
            "expected ContractViolation for empty allowlist on non-local ingress, got {err:?}"
        );
    }

    // (b) SPLITFLOW_GITHUB_DEFAULT_OWNER=mallory when allowed users=lzh840723 -> ContractViolation
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
        env.insert("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "lzh840723".into());
        env.insert("SPLITFLOW_GITHUB_DEFAULT_OWNER".into(), "mallory".into());
        let err = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap_err();
        assert!(
            matches!(
                err,
                SplitFlowError::ContractViolation(_) | SplitFlowError::Unauthorized(_)
            ),
            "expected fail-closed error for default owner outside allowlist, got {err:?}"
        );
    }

    // (c) Single allowed user lzh840723 with owner omitted -> resolves deterministically to "lzh840723"
    {
        let mut env = full_env_map();
        env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
        env.insert("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "lzh840723".into());
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        assert_eq!(cfg.effective_allowed_github_owners(), vec!["lzh840723"]);
        assert_eq!(cfg.resolve_github_owner(None).unwrap(), "lzh840723");
        assert_eq!(
            cfg.resolve_github_owner(Some("LZH840723")).unwrap(),
            "LZH840723"
        );
        let unauth = cfg.resolve_github_owner(Some("evil-org")).unwrap_err();
        assert!(matches!(unauth, SplitFlowError::Unauthorized(_)));
    }
}

// ---------------------------------------------------------------------------
// TC-38-05 / TC-62-08: SPLITFLOW_MCP_INSTRUCTIONS Budget, Stage 4a/4b & 9-Tool Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_38_05_mcp_instructions_budget_tokens_and_tool_description_parity() {
    assert!(
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200,
        "SPLITFLOW_MCP_INSTRUCTIONS must be <= 1200 UTF-8 bytes, got {}",
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len()
    );

    let schema_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp-tools.schema.json");
    let contract_raw = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", schema_path.display()));
    let contract_json: Value = serde_json::from_str(&contract_raw).unwrap();
    let expected_tools = contract_json["tools"].as_array().unwrap();
    assert_eq!(expected_tools.len(), 9);

    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let (session_id, init_resp) = server.mcp_initialize("tok-lzh").await;
    let instructions = init_resp["result"]["instructions"]
        .as_str()
        .expect("initialize result.instructions must be present");
    assert_eq!(instructions, splitflowd::SPLITFLOW_MCP_INSTRUCTIONS);

    for token in [
        "Stage 4a",
        "Stage 4b",
        "dispatch_agy_qa",
        "wait_seconds=25",
        "gh_pr_wait_review",
        "dplan",
        "dtask",
        "DAccept",
        "dclose",
        "allowed_paths",
        "gh_*",
    ] {
        assert!(
            instructions.contains(token),
            "SPLITFLOW_MCP_INSTRUCTIONS missing required token '{token}': {instructions}"
        );
    }

    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 3805,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);

    let actual_tools = resp["result"]["tools"]
        .as_array()
        .expect("tools/list must return tools array");
    assert_eq!(actual_tools.len(), 9);

    let actual_by_name: BTreeMap<&str, &Value> = actual_tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    for expected in expected_tools {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name[name];
        assert_eq!(
            actual["description"], expected["description"],
            "description mismatch for tool '{name}' between tools.rs and contracts/mcp-tools.schema.json"
        );
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-38-06 / TC-62-08: Repository SKILL.md & .splitflow/probe.json Contract Assertions
// ---------------------------------------------------------------------------
#[test]
fn tc_38_06_skill_md_and_probe_json_contract_assertions() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");

    let skill_path = repo_root.join("skills/splitflow-orchestrator/SKILL.md");
    let skill_md = std::fs::read_to_string(&skill_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", skill_path.display()));
    for required in [
        "@Splitflowd",
        "splitflow",
        "/splitflow",
        "DropZone#",
        "SplitFlow#",
        "开单",
        "dplan",
        "dtask",
        "DAccept",
        "dclose",
        "dispatch_coder_job",
        "dispatch_agy_qa",
        "pnpm verify:release",
        "cargo test --workspace",
        "Stage 4a",
        "Stage 4b",
        "runtime_kind=\"cli\"",
        "wait_seconds=25",
        "tail_lines=10",
        "invoke_subagent",
    ] {
        assert!(
            skill_md.contains(required),
            "SKILL.md missing required contract token '{required}'"
        );
    }

    let probe_path = repo_root.join(".splitflow/probe.json");
    let probe_raw = std::fs::read_to_string(&probe_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", probe_path.display()));
    let probe_json: Value =
        serde_json::from_str(&probe_raw).expect(".splitflow/probe.json must be valid JSON");

    let start_cmd = probe_json["cli"]["start_command"]
        .as_array()
        .expect("cli.start_command must be an array");
    assert!(!start_cmd.is_empty());

    let test_scenario = probe_json["cli"]["scenarios"]["test"]
        .as_array()
        .expect("cli.scenarios.test must be an array");
    assert!(!test_scenario.is_empty());
    let joined = test_scenario
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        joined.contains("cargo test --workspace"),
        "cli.scenarios.test must invoke 'cargo test --workspace', got '{joined}'"
    );
}

const VALID_PNG_BYTES: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
    b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
    0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
    b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
];

// ---------------------------------------------------------------------------
// TC-39-03 (MCP Boundary): Invalid steps rejected with JSON-RPC -32602
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_39_03_mcp_boundary_rejects_invalid_probe_steps_with_invalid_params() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    let bad_step_calls = vec![
        json!({
            "repo": "SplitFlow",
            "issue_number": 39,
            "runtime_kind": "cli",
            "steps": [{ "action": "screenshot" }]
        }),
        json!({
            "repo": "SplitFlow",
            "issue_number": 39,
            "runtime_kind": "web",
            "steps": [{ "action": "click", "selector": "" }]
        }),
        json!({
            "repo": "SplitFlow",
            "issue_number": 39,
            "runtime_kind": "web",
            "steps": [{ "action": "navigate", "route": "https://evil.example.com" }]
        }),
        json!({
            "repo": "SplitFlow",
            "issue_number": 39,
            "runtime_kind": "web",
            "steps": [{ "action": "screenshot", "label": "../x" }]
        }),
        json!({
            "repo": "SplitFlow",
            "issue_number": 39,
            "runtime_kind": "web",
            "steps": [{ "action": "sleep_ms", "timeout_ms": 99999 }]
        }),
    ];

    for (idx, arguments) in bad_step_calls.into_iter().enumerate() {
        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 39030 + idx,
                    "method": "tools/call",
                    "params": {
                        "name": "run_integration_probe",
                        "arguments": arguments
                    }
                }),
            )
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "invalid steps case #{idx} must return -32602 before worktree lookup, got {resp}"
        );
    }
    assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-39-04: poll_job(include_screenshots=true) ImageContent Delivery & Guards
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_39_04_poll_job_attaches_png_image_content_only_on_terminal_snapshots() {
    let state_tmp = tempfile::tempdir().unwrap();
    let job_id = "probe-tc3904";
    let shots_dir = state_tmp
        .path()
        .join("cdp")
        .join(job_id)
        .join("screenshots");
    std::fs::create_dir_all(&shots_dir).unwrap();
    let shot0 = shots_dir.join("step-00.png");
    let shot1 = shots_dir.join("step-01.png");
    std::fs::write(&shot0, VALID_PNG_BYTES).unwrap();
    std::fs::write(&shot1, VALID_PNG_BYTES).unwrap();

    let mut env = full_env_map();
    env.insert(
        "SPLITFLOW_STATE_DIR".into(),
        state_tmp.path().to_string_lossy().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    let make_probe_snapshot = |status: JobStatus| JobSnapshot {
        job_id: job_id.to_string(),
        channel: "verifier_cdp".into(),
        engine: "cdp_probe".into(),
        status,
        started_at: "2026-12-15T00:00:00Z".into(),
        finished_at: if status == JobStatus::Running {
            None
        } else {
            Some("2026-12-15T00:00:02Z".into())
        },
        exit_code: None,
        modified_files: vec![],
        screenshot_paths: vec![
            shot0.to_string_lossy().to_string(),
            shot1.to_string_lossy().to_string(),
        ],
        uncaught_exceptions: vec![],
        console_errors: vec![],
        log_tail: vec![],
        metadata: BTreeMap::new(),
    };

    // (a) RUNNING job with include_screenshots: true -> 1 text block only (0 image blocks)
    server
        .supervisor
        .set_snapshot(make_probe_snapshot(JobStatus::Running));
    let (status_a, resp_a) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 39040,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": job_id,
                        "include_screenshots": true
                    }
                }
            }),
        )
        .await;
    assert_eq!(status_a, 200);
    assert_ne!(resp_a["result"]["isError"], json!(true));
    let content_a = resp_a["result"]["content"].as_array().unwrap();
    assert_eq!(content_a.len(), 1, "RUNNING job must not attach images");
    assert_eq!(content_a[0]["type"], json!("text"));

    // (b) SUCCEEDED job with include_screenshots: true, max_screenshots: 1 -> 1 text + 1 image
    server
        .supervisor
        .set_snapshot(make_probe_snapshot(JobStatus::Succeeded));
    let (status_b, resp_b) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 39041,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": job_id,
                        "include_screenshots": true,
                        "max_screenshots": 1
                    }
                }
            }),
        )
        .await;
    assert_eq!(status_b, 200);
    assert_ne!(resp_b["result"]["isError"], json!(true));
    let content_b = resp_b["result"]["content"].as_array().unwrap();
    assert_eq!(content_b.len(), 2, "expected 1 text + 1 image block");
    assert_eq!(content_b[0]["type"], json!("text"));
    let snap_b: Value = serde_json::from_str(content_b[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(snap_b["metadata"]["attached_screenshot_count"], json!(1));
    assert_eq!(snap_b["metadata"]["omitted_screenshot_count"], json!(1));

    assert_eq!(content_b[1]["type"], json!("image"));
    assert_eq!(content_b[1]["mimeType"], json!("image/png"));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(content_b[1]["data"].as_str().unwrap())
        .expect("decode base64 PNG");
    assert_eq!(decoded, VALID_PNG_BYTES);

    // (c) max_screenshots: 0 and 11 -> JSON-RPC -32602
    for (idx, bad_max) in [0usize, 11usize].into_iter().enumerate() {
        let (_, resp_c) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 39042 + idx,
                    "method": "tools/call",
                    "params": {
                        "name": "poll_job",
                        "arguments": {
                            "job_id": job_id,
                            "include_screenshots": true,
                            "max_screenshots": bad_max
                        }
                    }
                }),
            )
            .await;
        assert_eq!(
            resp_c["error"]["code"],
            json!(-32602),
            "max_screenshots={bad_max} must return -32602, got {resp_c}"
        );
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-39-05: poll_job Blocks Symlink Escapes, Cross-Job Paths & Non-PNG Files
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_39_05_poll_job_blocks_symlink_cross_job_and_non_png_screenshots() {
    let state_tmp = tempfile::tempdir().unwrap();
    let job_id = "probe-tc3905";
    let shots_dir = state_tmp
        .path()
        .join("cdp")
        .join(job_id)
        .join("screenshots");
    let other_shots_dir = state_tmp
        .path()
        .join("cdp")
        .join("other-job")
        .join("screenshots");
    std::fs::create_dir_all(&shots_dir).unwrap();
    std::fs::create_dir_all(&other_shots_dir).unwrap();

    // (1) Cross-job real PNG file
    let other_shot = other_shots_dir.join("step-00.png");
    std::fs::write(&other_shot, VALID_PNG_BYTES).unwrap();

    // (2) Symlink inside screenshots/ pointing outside
    let symlink_shot = shots_dir.join("symlink-escape.png");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other_shot, &symlink_shot).unwrap();

    // (3) Corrupt non-PNG file inside screenshots/
    let corrupt_shot = shots_dir.join("corrupt.png");
    std::fs::write(&corrupt_shot, b"NOT_A_PNG_PAYLOAD_123456").unwrap();

    let mut env = full_env_map();
    env.insert(
        "SPLITFLOW_STATE_DIR".into(),
        state_tmp.path().to_string_lossy().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    server.supervisor.set_snapshot(JobSnapshot {
        job_id: job_id.to_string(),
        channel: "verifier_cdp".into(),
        engine: "cdp_probe".into(),
        status: JobStatus::Succeeded,
        started_at: "2026-12-15T00:00:00Z".into(),
        finished_at: Some("2026-12-15T00:00:02Z".into()),
        exit_code: None,
        modified_files: vec![],
        screenshot_paths: vec![
            "../other-job/screenshots/step-00.png".into(),
            symlink_shot.to_string_lossy().to_string(),
            corrupt_shot.to_string_lossy().to_string(),
        ],
        uncaught_exceptions: vec![],
        console_errors: vec![],
        log_tail: vec![],
        metadata: BTreeMap::new(),
    });

    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 39050,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": job_id,
                        "include_screenshots": true
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_ne!(resp["result"]["isError"], json!(true));
    let content = resp["result"]["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        1,
        "must only return 1 text block and 0 leaked image blocks"
    );
    assert_eq!(content[0]["type"], json!("text"));
    let snap: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(snap["metadata"]["attached_screenshot_count"], json!(0));
    assert_eq!(snap["metadata"]["skipped_screenshot_count"], json!(3));

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-39-06 / TC-62-08: 1:1 Schema Parity, Instructions Budget & SKILL.md Sync
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_39_06_schema_parity_instructions_and_skill_md_stage4b_visual_contract() {
    assert!(
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200,
        "SPLITFLOW_MCP_INSTRUCTIONS must be <= 1200 bytes, got {}",
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len()
    );
    for token in [
        "Stage 4a",
        "Stage 4b",
        "dispatch_agy_qa",
        "include_screenshots",
        "wait_seconds=25",
        "gh_pr_wait_review",
        "allowed_paths",
        "gh_*",
    ] {
        assert!(
            splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.contains(token),
            "SPLITFLOW_MCP_INSTRUCTIONS missing '{token}'"
        );
    }

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let contract_raw =
        std::fs::read_to_string(repo_root.join("contracts/mcp-tools.schema.json")).unwrap();
    let contract_json: Value = serde_json::from_str(&contract_raw).unwrap();
    let expected_tools = contract_json["tools"].as_array().unwrap();

    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 39060,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);
    let actual_tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(actual_tools.len(), expected_tools.len());

    let actual_by_name: BTreeMap<&str, &Value> = actual_tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    for expected in expected_tools {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name[name];
        assert_eq!(
            actual["description"], expected["description"],
            "description mismatch for '{name}'"
        );
        assert_eq!(
            actual["inputSchema"], expected["inputSchema"],
            "inputSchema mismatch for '{name}'"
        );
    }

    let probe_steps = &actual_by_name["run_integration_probe"]["inputSchema"]["properties"]["steps"];
    assert_eq!(probe_steps["maxItems"], json!(64));
    assert_eq!(
        probe_steps["items"]["properties"]["action"]["enum"],
        json!([
            "navigate",
            "wait_for",
            "click",
            "dblclick",
            "hover",
            "drag",
            "fill",
            "press_key",
            "assert_visible",
            "assert_text",
            "assert_eval",
            "switch_window",
            "sleep_ms",
            "screenshot"
        ])
    );

    let poll_props = &actual_by_name["poll_job"]["inputSchema"]["properties"];
    assert_eq!(poll_props["include_screenshots"]["default"], json!(false));
    assert_eq!(poll_props["max_screenshots"]["default"], json!(4));
    assert_eq!(poll_props["max_screenshots"]["minimum"], json!(1));
    assert_eq!(poll_props["max_screenshots"]["maximum"], json!(10));

    let skill_md =
        std::fs::read_to_string(repo_root.join("skills/splitflow-orchestrator/SKILL.md")).unwrap();
    for token in [
        "steps",
        "dispatch_agy_qa",
        "include_screenshots=true",
        "ImageContent",
        "Stage 4b",
    ] {
        assert!(
            skill_md.contains(token),
            "SKILL.md missing required token '{token}'"
        );
    }

    let readme_md = std::fs::read_to_string(repo_root.join("README.md")).unwrap();
    for token in [
        "steps",
        "dispatch_agy_qa",
        "include_screenshots=true",
        "ImageContent",
        "Stage 4b",
    ] {
        assert!(
            readme_md.contains(token),
            "README.md missing required token '{token}'"
        );
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-48-06: Gateway dispatch_coder_job.model_hint Validation, Forwarding & Schema Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_48_06_dispatch_coder_job_model_hint_validation_forwarding_and_config() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    assert_eq!(
        cfg.agy_model_chain,
        vec![
            "claude-opus-5-5-high".to_string(),
            "gemini-4-neon-high".to_string()
        ]
    );
    assert!(cfg.agy_usage_preflight);

    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // 1. Flag-injection model_hint returns JSON-RPC -32602 synchronously BEFORE worktree lookup.
    let (status, bad_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 48061,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 48,
                        "spec_path": "docs/design/issue-48/design.md",
                        "allowed_paths": ["crates/splitflow-coder"],
                        "instruction": "Implement issue 48",
                        "model_hint": "--dangerously-skip-permissions"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        bad_resp["error"]["code"],
        json!(-32602),
        "malicious model_hint must fail with JSON-RPC -32602 before worktree lookup: {bad_resp}"
    );
    assert!(server.agy_coder.calls.lock().unwrap().is_empty());

    // 2. Prepare worktree and dispatch with valid model_hint -> forwarded to registered coder adapter.
    let (_, prep) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 48062,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 48,
                        "branch": "feat/48-agy-model-chain-quota-fallback"
                    }
                }
            }),
        )
        .await;
    assert_ne!(prep["result"]["isError"], json!(true));

    let (status, ok_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 48063,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 48,
                        "spec_path": "docs/design/issue-48/design.md",
                        "allowed_paths": ["crates/splitflow-coder"],
                        "instruction": "Implement issue 48",
                        "model_hint": "gemini-4-neon-high"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status, 200);
    assert_ne!(ok_resp["result"]["isError"], json!(true));

    let calls = server.agy_coder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model_hint.as_deref(), Some("gemini-4-neon-high"));
    drop(calls);

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-56-01: poll_job 180s Cap, <200ms Early Wakeup & Progress Token Handling
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_01_poll_job_180s_cap_fast_wakeup_and_progress_token() {
    for stateful in [false, true] {
        let mut env = full_env_map();
        env.insert(
            "SPLITFLOW_MCP_STATEFUL_SESSIONS".into(),
            if stateful { "true" } else { "false" }.into(),
        );
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
        let (session_id, _) = server.mcp_initialize("tok-lzh").await;

        // 1. tools/list reports poll_job.inputSchema.properties.wait_seconds.maximum == 180
        let (list_status, list_resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56010,
                    "method": "tools/list",
                    "params": {}
                }),
            )
            .await;
        assert_eq!(list_status, 200);
        let poll_tool = list_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "poll_job")
            .expect("poll_job present");
        assert_eq!(
            poll_tool["inputSchema"]["properties"]["wait_seconds"]["maximum"],
            json!(180)
        );

        // 2. wait_seconds: 181 returns JSON-RPC -32602
        let (_, bad_resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56011,
                    "method": "tools/call",
                    "params": {
                        "name": "poll_job",
                        "arguments": {
                            "job_id": "job-fast-56",
                            "wait_seconds": 181
                        }
                    }
                }),
            )
            .await;
        assert_eq!(bad_resp["error"]["code"], json!(-32602));

        // 3. wait_seconds: 180 with _meta.progressToken wakes up in < 500ms on RUNNING -> SUCCEEDED
        server
            .supervisor
            .set_status_sequence("job-fast-56", vec![JobStatus::Running, JobStatus::Succeeded]);
        let start = std::time::Instant::now();
        let (ok_status, ok_resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56012,
                    "method": "tools/call",
                    "params": {
                        "name": "poll_job",
                        "arguments": {
                            "job_id": "job-fast-56",
                            "wait_seconds": 180
                        },
                        "_meta": {
                            "progressToken": "progress-tc-56-01"
                        }
                    }
                }),
            )
            .await;
        let elapsed = start.elapsed();
        assert_eq!(ok_status, 200);
        assert!(ok_resp.get("error").is_none(), "unexpected error: {ok_resp}");
        assert_ne!(ok_resp["result"]["isError"], json!(true));
        let snap: Value =
            serde_json::from_str(ok_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(snap["status"], json!("SUCCEEDED"));
        assert!(
            elapsed < Duration::from_millis(500),
            "expected fast wakeup < 500ms (stateful={stateful}), took {elapsed:?}"
        );

        server.shutdown().await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// TC-56-02: dispatch_coder_job & run_integration_probe Inline wait_seconds
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_02_dispatch_and_probe_inline_wait_seconds() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // 1. wait_seconds: 181 or tail_lines: 201 returns -32602 with 0 adapter calls (before worktree lookup)
    let bad_calls = vec![
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 56,
                "spec_path": "docs/design/issue-56/design.md",
                "allowed_paths": ["crates/splitflowd"],
                "instruction": "Implement",
                "wait_seconds": 181
            }
        }),
        json!({
            "name": "dispatch_coder_job",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 56,
                "spec_path": "docs/design/issue-56/design.md",
                "allowed_paths": ["crates/splitflowd"],
                "instruction": "Implement",
                "tail_lines": 201
            }
        }),
        json!({
            "name": "run_integration_probe",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 56,
                "runtime_kind": "cli",
                "wait_seconds": 181
            }
        }),
        json!({
            "name": "run_integration_probe",
            "arguments": {
                "repo": "SplitFlow",
                "issue_number": 56,
                "runtime_kind": "cli",
                "tail_lines": 201
            }
        }),
    ];
    for (idx, params) in bad_calls.into_iter().enumerate() {
        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56020 + idx,
                    "method": "tools/call",
                    "params": params
                }),
            )
            .await;
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "bad call #{idx} must return -32602, got {resp}"
        );
    }
    assert!(server.agy_coder.calls.lock().unwrap().is_empty());
    assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());

    // Prepare worktree for issue #56
    let (_, prep) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56025,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 56,
                        "branch": "feat/56-mcp-progress-longpoll-compound-tools"
                    }
                }
            }),
        )
        .await;
    assert_ne!(prep["result"]["isError"], json!(true));

    // 2. Legacy immediate JSON when wait_seconds is omitted or 0
    // MockCoderEngine yields "job-running" first, then "job-done".
    // MockVerifier yields "job-probe-1" first, then "job-probe-2".
    server.supervisor.set_status("job-running", JobStatus::Succeeded);
    let (_, legacy_coder) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56026,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 56,
                        "spec_path": "docs/design/issue-56/design.md",
                        "allowed_paths": ["crates/splitflowd"],
                        "instruction": "Legacy immediate",
                        "wait_seconds": 0
                    }
                }
            }),
        )
        .await;
    let legacy_coder_val: Value =
        serde_json::from_str(legacy_coder["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(
        legacy_coder_val,
        json!({
            "job_id": "job-running",
            "engine": "agy",
            "status": "QUEUED"
        })
    );
    // Poll job-running so it is evicted before shutdown check
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56027,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-running" }
                }
            }),
        )
        .await;

    server.supervisor.set_status("job-probe-1", JobStatus::Succeeded);
    let (_, legacy_probe) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56028,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 56,
                        "runtime_kind": "cli"
                    }
                }
            }),
        )
        .await;
    let legacy_probe_val: Value =
        serde_json::from_str(legacy_probe["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(
        legacy_probe_val,
        json!({
            "job_id": "job-probe-1",
            "verifier": "cdp_probe",
            "status": "QUEUED"
        })
    );
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56029,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-probe-1" }
                }
            }),
        )
        .await;

    // 3. dispatch_coder_job(wait_seconds=5) transitions RUNNING -> SUCCEEDED and returns full JobSnapshot
    server
        .supervisor
        .set_status_sequence("job-done", vec![JobStatus::Running, JobStatus::Succeeded]);
    let (_, inline_coder) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56030,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 56,
                        "spec_path": "docs/design/issue-56/design.md",
                        "allowed_paths": ["crates/splitflowd"],
                        "instruction": "Inline wait coder",
                        "wait_seconds": 5,
                        "tail_lines": 15
                    }
                }
            }),
        )
        .await;
    assert_ne!(inline_coder["result"]["isError"], json!(true));
    let coder_snap: Value =
        serde_json::from_str(inline_coder["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(coder_snap["job_id"], json!("job-done"));
    assert_eq!(coder_snap["status"], json!("SUCCEEDED"));
    assert!(coder_snap.get("log_tail").is_some());

    // 4. run_integration_probe(runtime_kind="cli", wait_seconds=5) transitions RUNNING -> SUCCEEDED
    server
        .supervisor
        .set_status_sequence("job-probe-2", vec![JobStatus::Running, JobStatus::Succeeded]);
    let (_, inline_probe) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 56031,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 56,
                        "runtime_kind": "cli",
                        "wait_seconds": 5,
                        "tail_lines": 12
                    }
                }
            }),
        )
        .await;
    assert_ne!(inline_probe["result"]["isError"], json!(true));
    let probe_snap: Value =
        serde_json::from_str(inline_probe["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(probe_snap["job_id"], json!("job-probe-2"));
    assert_eq!(probe_snap["status"], json!("SUCCEEDED"));

    // Verify completed inline-wait jobs were evicted from active_jobs (shutdown issues 0 stop calls)
    let supervisor = Arc::clone(&server.supervisor);
    server.shutdown().await.unwrap();
    assert!(
        supervisor.stop_calls.lock().unwrap().is_empty(),
        "inline-waited terminal jobs must be evicted from active_jobs: {:?}",
        supervisor.stop_calls.lock().unwrap()
    );
}

// ---------------------------------------------------------------------------
// TC-56-03: dispatch_coder_job(auto_run_cli_probe=true) Chaining & Isolation
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_56_03_dispatch_coder_auto_run_cli_probe() {
    // Subcase A: auto_run_cli_probe=true with wait_seconds=0 or omitted -> -32602, 0 adapter calls
    {
        let env = full_env_map();
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
        let (session_id, _) = server.mcp_initialize("tok-lzh").await;

        for (idx, args) in [
            json!({
                "repo": "SplitFlow",
                "issue_number": 56,
                "spec_path": "docs/design/issue-56/design.md",
                "allowed_paths": ["crates/splitflowd"],
                "instruction": "Test",
                "auto_run_cli_probe": true
            }),
            json!({
                "repo": "SplitFlow",
                "issue_number": 56,
                "spec_path": "docs/design/issue-56/design.md",
                "allowed_paths": ["crates/splitflowd"],
                "instruction": "Test",
                "wait_seconds": 0,
                "auto_run_cli_probe": true
            }),
        ]
        .into_iter()
        .enumerate()
        {
            let (_, resp) = server
                .mcp_rpc(
                    "tok-lzh",
                    &session_id,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 56040 + idx,
                        "method": "tools/call",
                        "params": {
                            "name": "dispatch_coder_job",
                            "arguments": args
                        }
                    }),
                )
                .await;
            assert_eq!(resp["error"]["code"], json!(-32602));
        }
        assert!(server.agy_coder.calls.lock().unwrap().is_empty());
        assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());
        server.shutdown().await.unwrap();
    }

    // Subcase B: Coder finishes SUCCEEDED -> chains Stage 4a CLI probe and returns metadata
    {
        let env = full_env_map();
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
        let (session_id, _) = server.mcp_initialize("tok-lzh").await;

        let _ = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56045,
                    "method": "tools/call",
                    "params": {
                        "name": "workspace_prepare",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "branch": "feat/56"
                        }
                    }
                }),
            )
            .await;

        server
            .supervisor
            .set_status_sequence("job-running", vec![JobStatus::Running, JobStatus::Succeeded]);
        server
            .supervisor
            .set_status_sequence("job-probe-1", vec![JobStatus::Running, JobStatus::Succeeded]);

        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56046,
                    "method": "tools/call",
                    "params": {
                        "name": "dispatch_coder_job",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "spec_path": "docs/design/issue-56/design.md",
                            "allowed_paths": ["crates/splitflowd"],
                            "instruction": "Implement and verify",
                            "wait_seconds": 5,
                            "auto_run_cli_probe": true,
                            "cli_probe_scenarios": ["test", "clippy"]
                        }
                    }
                }),
            )
            .await;
        assert_ne!(resp["result"]["isError"], json!(true));
        let snap: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(snap["status"], json!("SUCCEEDED"));
        assert_eq!(snap["metadata"]["cli_probe_triggered"], json!(true));
        assert_eq!(snap["metadata"]["cli_probe_job_id"], json!("job-probe-1"));
        assert_eq!(
            snap["metadata"]["cli_probe_snapshot"]["status"],
            json!("SUCCEEDED")
        );

        let probe_calls = server.probe_verifier.probe_calls.lock().unwrap();
        assert_eq!(probe_calls.len(), 1);
        assert_eq!(probe_calls[0].runtime_kind, AppRuntimeKind::Cli);
        assert_eq!(probe_calls[0].routes_or_scenarios, vec!["test", "clippy"]);
        assert!(!probe_calls[0].capture_screenshots);
        drop(probe_calls);

        server.shutdown().await.unwrap();
    }

    // Subcase C: Coder finishes FAILED -> probe NOT invoked, cli_probe_skipped_reason == "coder_job_not_succeeded"
    {
        let env = full_env_map();
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
        let (session_id, _) = server.mcp_initialize("tok-lzh").await;

        let _ = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56047,
                    "method": "tools/call",
                    "params": {
                        "name": "workspace_prepare",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "branch": "feat/56"
                        }
                    }
                }),
            )
            .await;

        server
            .supervisor
            .set_status_sequence("job-running", vec![JobStatus::Running, JobStatus::Failed]);

        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56048,
                    "method": "tools/call",
                    "params": {
                        "name": "dispatch_coder_job",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "spec_path": "docs/design/issue-56/design.md",
                            "allowed_paths": ["crates/splitflowd"],
                            "instruction": "Fails",
                            "wait_seconds": 5,
                            "auto_run_cli_probe": true
                        }
                    }
                }),
            )
            .await;
        assert_ne!(resp["result"]["isError"], json!(true));
        let snap: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(snap["status"], json!("FAILED"));
        assert_eq!(snap["metadata"]["cli_probe_triggered"], json!(false));
        assert_eq!(
            snap["metadata"]["cli_probe_skipped_reason"],
            json!("coder_job_not_succeeded")
        );
        assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());

        server.shutdown().await.unwrap();
    }

    // Subcase D: Coder stays RUNNING past wait_seconds -> probe NOT invoked, cli_probe_skipped_reason == "wait_budget_exhausted"
    {
        let env = full_env_map();
        let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
        let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
        let (session_id, _) = server.mcp_initialize("tok-lzh").await;

        let _ = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56049,
                    "method": "tools/call",
                    "params": {
                        "name": "workspace_prepare",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "branch": "feat/56"
                        }
                    }
                }),
            )
            .await;

        server.supervisor.set_status("job-running", JobStatus::Running);

        let (_, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 56050,
                    "method": "tools/call",
                    "params": {
                        "name": "dispatch_coder_job",
                        "arguments": {
                            "repo": "SplitFlow",
                            "issue_number": 56,
                            "spec_path": "docs/design/issue-56/design.md",
                            "allowed_paths": ["crates/splitflowd"],
                            "instruction": "Still running",
                            "wait_seconds": 1,
                            "auto_run_cli_probe": true
                        }
                    }
                }),
            )
            .await;
        assert_ne!(resp["result"]["isError"], json!(true));
        let snap: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(snap["status"], json!("RUNNING"));
        assert_eq!(snap["metadata"]["cli_probe_triggered"], json!(false));
        assert_eq!(
            snap["metadata"]["cli_probe_skipped_reason"],
            json!("wait_budget_exhausted")
        );
        assert!(server.probe_verifier.probe_calls.lock().unwrap().is_empty());

        server.shutdown().await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// TC-59-05 (MCP Boundary): Invalid gestures & instances rejected with -32602
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_59_05_mcp_rejects_invalid_gestures_and_instances_before_worktree_lookup() {
    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // Note: workspace_prepare is intentionally NOT called to prove all cases fail
    // synchronously with JSON-RPC -32602 BEFORE worktree lookup.
    let invalid_cases = vec![
        // 1. instances: 0
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "instances": 0
        }),
        // 2. instances: 3
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "instances": 3
        }),
        // 3. instances: 2 on cli
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "cli",
            "instances": 2
        }),
        // 4. step.instance: 1 when instances: 1
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "instances": 1,
            "steps": [{ "action": "screenshot", "instance": 1 }]
        }),
        // 5. drag missing both dx & dy
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "drag", "selector": "#platter" }]
        }),
        // 6. drag steps_count: 0
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "drag", "selector": "#platter", "dx": 40.0, "steps_count": 0 }]
        }),
        // 7. drag steps_count: 121
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "drag", "selector": "#platter", "dx": 40.0, "steps_count": 121 }]
        }),
        // 8. drag dx: 99999.0
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "drag", "selector": "#platter", "dx": 99999.0 }]
        }),
        // 9. assert_eval empty value: ""
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "assert_eval", "value": "" }]
        }),
        // 10. switch_window empty value: ""
        json!({
            "repo": "SplitFlow",
            "issue_number": 59,
            "runtime_kind": "tauri",
            "steps": [{ "action": "switch_window", "value": "" }]
        }),
    ];

    for (idx, arguments) in invalid_cases.into_iter().enumerate() {
        let (status, resp) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 59050 + idx,
                    "method": "tools/call",
                    "params": {
                        "name": "run_integration_probe",
                        "arguments": arguments
                    }
                }),
            )
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            resp["error"]["code"],
            json!(-32602),
            "invalid case #{idx} must return JSON-RPC -32602 before worktree lookup, got {resp}"
        );
    }

    assert!(
        server.probe_verifier.probe_calls.lock().unwrap().is_empty(),
        "0 verifier calls must occur for invalid probe inputs"
    );

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-59-07: MCP Tauri, headless, instances, Rich Steps Forwarding & Schema Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_59_07_mcp_tauri_headless_instances_forwarding_and_schema_parity() {
    assert!(
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200,
        "SPLITFLOW_MCP_INSTRUCTIONS must be <= 1200 bytes, got {}",
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.len()
    );
    assert!(
        splitflowd::SPLITFLOW_MCP_INSTRUCTIONS.contains("tauri"),
        "SPLITFLOW_MCP_INSTRUCTIONS must mention 'tauri'"
    );

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let contract_raw =
        std::fs::read_to_string(repo_root.join("contracts/mcp-tools.schema.json")).unwrap();
    let contract_json: Value = serde_json::from_str(&contract_raw).unwrap();
    let expected_tools = contract_json["tools"].as_array().unwrap();

    let env = full_env_map();
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, init_resp) = server.mcp_initialize("tok-lzh").await;
    assert_eq!(
        init_resp["result"]["instructions"].as_str(),
        Some(splitflowd::SPLITFLOW_MCP_INSTRUCTIONS)
    );

    // 1. Verify tools/list 1:1 parity with contracts/mcp-tools.schema.json
    let (list_status, list_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 59070,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(list_status, 200);
    let actual_tools = list_resp["result"]["tools"].as_array().unwrap();
    let actual_by_name: BTreeMap<&str, &Value> = actual_tools
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();
    for expected in expected_tools {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name[name];
        assert_eq!(actual["description"], expected["description"]);
        assert_eq!(actual["inputSchema"], expected["inputSchema"]);
    }

    let probe_props = &actual_by_name["run_integration_probe"]["inputSchema"]["properties"];
    assert_eq!(
        probe_props["runtime_kind"]["enum"],
        json!(["tauri", "electron", "web", "backend_service", "cli"])
    );
    assert_eq!(probe_props["headless"]["type"], json!("boolean"));
    assert_eq!(probe_props["instances"]["minimum"], json!(1));
    assert_eq!(probe_props["instances"]["maximum"], json!(2));
    assert_eq!(probe_props["instances"]["default"], json!(1));
    let step_props = &probe_props["steps"]["items"]["properties"];
    assert_eq!(step_props["dx"]["minimum"], json!(-10000));
    assert_eq!(step_props["dx"]["maximum"], json!(10000));
    assert_eq!(step_props["dy"]["minimum"], json!(-10000));
    assert_eq!(step_props["dy"]["maximum"], json!(10000));
    assert_eq!(step_props["steps_count"]["minimum"], json!(1));
    assert_eq!(step_props["steps_count"]["maximum"], json!(120));
    assert_eq!(step_props["duration_ms"]["maximum"], json!(10000));
    assert_eq!(step_props["instance"]["minimum"], json!(0));
    assert_eq!(step_props["instance"]["maximum"], json!(1));

    // 2. Prepare worktree and dispatch a Tauri visible dual-instance probe with rich steps
    let (_, prep) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 59071,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 59,
                        "branch": "feat/59-tauri-visible-probe-gestures-multi-instance"
                    }
                }
            }),
        )
        .await;
    assert_ne!(prep["result"]["isError"], json!(true));

    let (call_status, call_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 59072,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 59,
                        "runtime_kind": "tauri",
                        "headless": false,
                        "instances": 2,
                        "steps": [
                            { "action": "switch_window", "value": "splash", "instance": 0 },
                            { "action": "assert_eval", "selector": "#deck", "value": "window.__SPLASH_PLAYING__ === true", "instance": 0 },
                            { "action": "drag", "selector": "#platter", "dx": 120.5, "dy": -15.0, "steps_count": 6, "duration_ms": 180, "instance": 0 },
                            { "action": "dblclick", "selector": "#eq-hi", "instance": 1 },
                            { "action": "hover", "selector": "#cover", "duration_ms": 250, "instance": 1 },
                            { "action": "screenshot", "label": "guest", "instance": 1 }
                        ]
                    }
                }
            }),
        )
        .await;
    assert_eq!(call_status, 200);
    assert!(call_resp.get("error").is_none(), "unexpected RPC error: {call_resp}");
    assert_ne!(call_resp["result"]["isError"], json!(true));

    // 3. Assert MockVerifier received exact IntegrationProbeSpec intact
    let calls = server.probe_verifier.probe_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let forwarded = &calls[0];
    assert_eq!(forwarded.runtime_kind, AppRuntimeKind::Tauri);
    assert_eq!(forwarded.headless, Some(false));
    assert_eq!(forwarded.instances, Some(2));
    assert_eq!(forwarded.steps.len(), 6);

    assert_eq!(forwarded.steps[0].action, ProbeActionKind::SwitchWindow);
    assert_eq!(forwarded.steps[0].value.as_deref(), Some("splash"));
    assert_eq!(forwarded.steps[0].instance, Some(0));

    assert_eq!(forwarded.steps[1].action, ProbeActionKind::AssertEval);
    assert_eq!(forwarded.steps[1].selector.as_deref(), Some("#deck"));
    assert_eq!(
        forwarded.steps[1].value.as_deref(),
        Some("window.__SPLASH_PLAYING__ === true")
    );
    assert_eq!(forwarded.steps[1].instance, Some(0));

    assert_eq!(forwarded.steps[2].action, ProbeActionKind::Drag);
    assert_eq!(forwarded.steps[2].selector.as_deref(), Some("#platter"));
    assert_eq!(forwarded.steps[2].dx, Some(120.5));
    assert_eq!(forwarded.steps[2].dy, Some(-15.0));
    assert_eq!(forwarded.steps[2].steps_count, Some(6));
    assert_eq!(forwarded.steps[2].duration_ms, Some(180));
    assert_eq!(forwarded.steps[2].instance, Some(0));

    assert_eq!(forwarded.steps[3].action, ProbeActionKind::DblClick);
    assert_eq!(forwarded.steps[3].selector.as_deref(), Some("#eq-hi"));
    assert_eq!(forwarded.steps[3].instance, Some(1));

    assert_eq!(forwarded.steps[4].action, ProbeActionKind::Hover);
    assert_eq!(forwarded.steps[4].selector.as_deref(), Some("#cover"));
    assert_eq!(forwarded.steps[4].duration_ms, Some(250));
    assert_eq!(forwarded.steps[4].instance, Some(1));

    assert_eq!(forwarded.steps[5].action, ProbeActionKind::Screenshot);
    assert_eq!(forwarded.steps[5].label.as_deref(), Some("guest"));
    assert_eq!(forwarded.steps[5].instance, Some(1));
    drop(calls);

    // Mark job succeeded and poll so shutdown has 0 active jobs
    server.supervisor.set_status("job-probe-1", JobStatus::Succeeded);
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 59073,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-probe-1" }
                }
            }),
        )
        .await;

    server.shutdown().await.unwrap();
}


// ---------------------------------------------------------------------------
// TC-62-07: Server-Side Inline Wait Clamp, Codex Disablement & dispatch_agy_qa Contract
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_62_07_mcp_inline_wait_clamp_codex_disabled_and_dispatch_agy_qa_contract() {
    let mut env = full_env_map();
    env.insert("SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS".into(), "1".into());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    assert_eq!(cfg.mcp_max_inline_wait_seconds, 1);
    assert!(!cfg.enable_codex_engine);

    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // 1. poll_job(wait_seconds=120) is clamped server-side to 1s without wire error
    server
        .supervisor
        .set_status("job-long-62", JobStatus::Running);
    let started = std::time::Instant::now();
    let (status_clamp, resp_clamp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62070,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": {
                        "job_id": "job-long-62",
                        "wait_seconds": 120
                    }
                }
            }),
        )
        .await;
    let elapsed = started.elapsed();
    assert_eq!(status_clamp, 200);
    assert_ne!(resp_clamp["result"]["isError"], json!(true));
    assert!(
        elapsed < Duration::from_millis(2500),
        "clamped poll_job(120 -> 1s) must return within 2.5s, took {elapsed:?}"
    );
    let snap_clamp: Value =
        serde_json::from_str(resp_clamp["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(snap_clamp["status"], json!("RUNNING"));
    assert_eq!(
        snap_clamp["metadata"]["wait_clamped_to_seconds"],
        json!(1)
    );

    // 2. engine="codex" is rejected by default with structured Unsupported domain error
    let (status_codex, resp_codex) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62071,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 62,
                        "engine": "codex",
                        "spec_path": "docs/design/issue-62/design.md",
                        "allowed_paths": ["crates/splitflowd"],
                        "instruction": "Should be blocked"
                    }
                }
            }),
        )
        .await;
    assert_eq!(status_codex, 200);
    assert_eq!(resp_codex["result"]["isError"], json!(true));
    let codex_err: Value =
        serde_json::from_str(resp_codex["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(codex_err["error"], json!("unsupported"));
    assert!(server.agy_coder.calls.lock().unwrap().is_empty());

    // 3. dispatch_agy_qa rejects flag-injection model_hint / invalid branch with -32602
    for (idx, bad_args) in [
        json!({
            "repo": "SplitFlow",
            "test_playbook": "Launch app",
            "model_hint": "--evil-flag"
        }),
        json!({
            "repo": "SplitFlow",
            "test_playbook": "Launch app",
            "branch": "-bad-branch"
        }),
        json!({
            "repo": "SplitFlow",
            "test_playbook": "   "
        }),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, bad_qa) = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 62072 + idx,
                    "method": "tools/call",
                    "params": {
                        "name": "dispatch_agy_qa",
                        "arguments": bad_args
                    }
                }),
            )
            .await;
        assert_eq!(
            bad_qa["error"]["code"],
            json!(-32602),
            "bad dispatch_agy_qa case #{idx} must return -32602: {bad_qa}"
        );
    }
    assert!(server.agy_qa_verifier.qa_calls.lock().unwrap().is_empty());

    // 4. dispatch_agy_qa without issue_number auto-prepares slot 999999 & forwards AgyQaSpec
    server
        .supervisor
        .set_status("job-qa-1", JobStatus::Succeeded);
    let (_, ok_qa) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62079,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_agy_qa",
                    "arguments": {
                        "repo": "SplitFlow",
                        "test_playbook": "Launch real Tauri app and verify audio deck",
                        "model_hint": "gemini-4-neon-high"
                    }
                }
            }),
        )
        .await;
    assert_ne!(ok_qa["result"]["isError"], json!(true));
    let qa_payload: Value =
        serde_json::from_str(ok_qa["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        qa_payload,
        json!({
            "job_id": "job-qa-1",
            "verifier": "agy_live_qa",
            "status": "QUEUED"
        })
    );

    assert_eq!(
        *server.workspace.prepare_calls.lock().unwrap(),
        vec![PrepareCall {
            repo: "SplitFlow".into(),
            issue_number: DEFAULT_QA_WORKTREE_ISSUE_NUMBER,
            branch: DEFAULT_QA_BRANCH.into(),
            install_deps: true,
            update_lockfile: false,
            push_lockfile: false,
        }]
    );
    let qa_calls = server.agy_qa_verifier.qa_calls.lock().unwrap();
    assert_eq!(qa_calls.len(), 1);
    assert_eq!(
        qa_calls[0].worktree.issue_number,
        DEFAULT_QA_WORKTREE_ISSUE_NUMBER
    );
    assert_eq!(qa_calls[0].worktree.branch_name, DEFAULT_QA_BRANCH);
    assert_eq!(
        qa_calls[0].model_hint.as_deref(),
        Some("gemini-4-neon-high")
    );
    drop(qa_calls);

    // Poll job-qa-1 to evict before shutdown
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62080,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-qa-1" }
                }
            }),
        )
        .await;

    // 5. Verify wait_seconds=181 still returns -32602 and inline wait clamping works across
    //    dispatch_agy_qa, run_integration_probe, and dispatch_coder_job (`TC-62-07` / `DR-62-04`)
    let (_, bad_wait) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62081,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-long-62", "wait_seconds": 181 }
                }
            }),
        )
        .await;
    assert_eq!(bad_wait["error"]["code"], json!(-32602));

    // Prepare issue 62 worktree once for inline-wait clamp checks on probe & coder
    let (_, _) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62082,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": { "repo": "SplitFlow", "issue_number": 62, "branch": "feat/62-clamp" }
                }
            }),
        )
        .await;

    server.supervisor.set_status("job-qa-2", JobStatus::Running);
    let t_qa = std::time::Instant::now();
    let (_, qa_clamped) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62083,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_agy_qa",
                    "arguments": {
                        "repo": "SplitFlow",
                        "test_playbook": "Clamp test",
                        "wait_seconds": 120
                    }
                }
            }),
        )
        .await;
    assert!(t_qa.elapsed() < Duration::from_millis(2500));
    let qa_snap: Value =
        serde_json::from_str(qa_clamped["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(qa_snap["metadata"]["wait_clamped_to_seconds"], json!(1));

    server
        .supervisor
        .set_status("job-probe-1", JobStatus::Running);
    let t_probe = std::time::Instant::now();
    let (_, probe_clamped) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62084,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 62,
                        "runtime_kind": "cli",
                        "wait_seconds": 120
                    }
                }
            }),
        )
        .await;
    assert!(t_probe.elapsed() < Duration::from_millis(2500));
    let probe_snap: Value = serde_json::from_str(
        probe_clamped["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(probe_snap["metadata"]["wait_clamped_to_seconds"], json!(1));

    server
        .supervisor
        .set_status("job-running", JobStatus::Running);
    let t_coder = std::time::Instant::now();
    let (_, coder_clamped) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 62085,
                "method": "tools/call",
                "params": {
                    "name": "dispatch_coder_job",
                    "arguments": {
                        "repo": "SplitFlow",
                        "issue_number": 62,
                        "spec_path": "docs/design/issue-62/design.md",
                        "allowed_paths": ["crates/splitflowd"],
                        "instruction": "Clamp test",
                        "wait_seconds": 120
                    }
                }
            }),
        )
        .await;
    assert!(t_coder.elapsed() < Duration::from_millis(2500));
    let coder_snap: Value = serde_json::from_str(
        coder_clamped["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(coder_snap["metadata"]["wait_clamped_to_seconds"], json!(1));

    // Mark clamped mock jobs terminal & poll so shutdown sees 0 active jobs
    for (idx, jid) in ["job-qa-2", "job-probe-1", "job-running"]
        .into_iter()
        .enumerate()
    {
        server.supervisor.set_status(jid, JobStatus::Succeeded);
        let _ = server
            .mcp_rpc(
                "tok-lzh",
                &session_id,
                json!({
                    "jsonrpc": "2.0",
                    "id": 62086 + idx,
                    "method": "tools/call",
                    "params": { "name": "poll_job", "arguments": { "job_id": jid } }
                }),
            )
            .await;
    }

    server.shutdown().await.unwrap();
}

// ---------------------------------------------------------------------------
// TC-44-07: workspace_prepare Lockfile Sync Wire Contract, Cache Coherence &
//           SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS Production Assembly
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_44_07_workspace_prepare_lockfile_sync_wire_cache_and_first_byte_assembly() {
    // 1. DaemonConfig::from_lookup parsing & range validation for SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS
    let mut env = full_env_map();
    let default_cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    assert_eq!(default_cfg.coder_first_byte_timeout_seconds, 60);

    env.insert("SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS".into(), "0".into());
    let zero_cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    assert_eq!(zero_cfg.coder_first_byte_timeout_seconds, 0);

    for bad_val in ["-1", "7201", "abc"] {
        env.insert(
            "SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS".into(),
            bad_val.into(),
        );
        assert!(
            matches!(
                DaemonConfig::from_lookup(|k| env.get(k).cloned()),
                Err(SplitFlowError::ContractViolation(_))
            ),
            "expected ContractViolation for SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS='{bad_val}'"
        );
    }
    env.remove("SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS");

    // 2. MCP JSON-RPC wire validation, backward-compatible defaults, and GatewayState head_commit cache refresh
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;
    let (session_id, _) = server.mcp_initialize("tok-lzh").await;

    // 2a. push_lockfile=true with update_lockfile=false (or omitted) -> JSON-RPC -32602 invalid_params
    let (bad_status, bad_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 44071,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "DropZone",
                        "issue_number": 203,
                        "branch": "feat/203-livekit",
                        "push_lockfile": true
                    }
                }
            }),
        )
        .await;
    assert_eq!(bad_status, 200);
    assert_eq!(bad_resp["error"]["code"], json!(-32602));
    assert!(server.workspace.prepare_calls.lock().unwrap().is_empty());

    // 2b. Default call omitting update_lockfile/push_lockfile -> exact 6 WorktreeContext keys
    let (def_status, def_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 44072,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "DropZone",
                        "issue_number": 203,
                        "branch": "feat/203-livekit"
                    }
                }
            }),
        )
        .await;
    assert_eq!(def_status, 200);
    assert_ne!(def_resp["result"]["isError"], json!(true));
    let def_payload: Value =
        serde_json::from_str(def_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(def_payload.get("updated_lockfiles").is_none());
    assert!(def_payload.get("lockfile_commit").is_none());
    assert!(def_payload.get("lockfile_pushed").is_none());

    // 2c. Explicit opt-in update_lockfile=true, push_lockfile=true -> updates GatewayState cached head_commit
    let (sync_status, sync_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 44073,
                "method": "tools/call",
                "params": {
                    "name": "workspace_prepare",
                    "arguments": {
                        "repo": "DropZone",
                        "issue_number": 203,
                        "branch": "feat/203-livekit",
                        "install_deps": true,
                        "update_lockfile": true,
                        "push_lockfile": true
                    }
                }
            }),
        )
        .await;
    assert_eq!(sync_status, 200);
    assert_ne!(sync_resp["result"]["isError"], json!(true));
    let sync_payload: Value =
        serde_json::from_str(sync_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(sync_payload["updated_lockfiles"], json!(["pnpm-lock.yaml"]));
    assert_eq!(
        sync_payload["lockfile_commit"],
        json!("4444444444444444444444444444444444444444")
    );
    assert_eq!(
        sync_payload["head_commit"],
        json!("4444444444444444444444444444444444444444")
    );
    assert_eq!(sync_payload["lockfile_pushed"], json!(true));

    // Verify Stage 4a run_integration_probe immediately sees the updated lockfile head_commit
    let (probe_status, probe_resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 44074,
                "method": "tools/call",
                "params": {
                    "name": "run_integration_probe",
                    "arguments": {
                        "repo": "DropZone",
                        "issue_number": 203,
                        "runtime_kind": "cli"
                    }
                }
            }),
        )
        .await;
    assert_eq!(probe_status, 200);
    assert_ne!(probe_resp["result"]["isError"], json!(true));
    {
        let probe_calls = server.probe_verifier.probe_calls.lock().unwrap();
        assert_eq!(probe_calls.len(), 1);
        assert_eq!(
            probe_calls[0].worktree.head_commit,
            "4444444444444444444444444444444444444444"
        );
    }

    server.supervisor.set_status("job-probe-1", JobStatus::Succeeded);
    let _ = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 44075,
                "method": "tools/call",
                "params": {
                    "name": "poll_job",
                    "arguments": { "job_id": "job-probe-1" }
                }
            }),
        )
        .await;
    server.shutdown().await.unwrap();

    // 3. Production assembly check: SupervisorCoderSpawner wires first_byte_timeout + coder_diagnostic
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command as StdCmd;

        let tmp = tempfile::TempDir::new().unwrap();
        let roots = tmp.path().join("roots");
        let origin = tmp.path().join("origin");
        let origin_bare = origin.join("Demo.git");
        let repo_dir = roots.join("Demo");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&roots).unwrap();
        std::fs::create_dir_all(&origin).unwrap();

        let git = |cwd: &std::path::Path, args: &[&str]| {
            let st = StdCmd::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .status()
                .unwrap();
            assert!(st.success());
        };
        git(&origin, &["init", "--bare", "--initial-branch=main", "Demo.git"]);
        git(
            &roots,
            &[
                "clone",
                origin_bare.to_str().unwrap(),
                repo_dir.to_str().unwrap(),
            ],
        );
        git(&repo_dir, &["config", "user.email", "t@splitflow.local"]);
        git(&repo_dir, &["config", "user.name", "T"]);
        std::fs::create_dir_all(repo_dir.join("docs/design/issue-44")).unwrap();
        std::fs::create_dir_all(repo_dir.join("src")).unwrap();
        std::fs::write(repo_dir.join("docs/design/issue-44/design.md"), "# Frozen\n").unwrap();
        std::fs::write(repo_dir.join("src/lib.rs"), "// init\n").unwrap();
        git(&repo_dir, &["add", "."]);
        git(&repo_dir, &["commit", "-m", "init"]);
        git(&repo_dir, &["push", "-u", "origin", "main"]);
        git(&origin_bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        let silent_claude = tmp.path().join("silent-claude.sh");
        std::fs::write(&silent_claude, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let mut p = std::fs::metadata(&silent_claude).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&silent_claude, p).unwrap();

        let mut prod_env = full_env_map();
        prod_env.insert("SPLITFLOW_INGRESS_MODE".into(), "local".into());
        prod_env.insert(
            "SPLITFLOW_PUBLIC_BASE_URL".into(),
            "http://127.0.0.1:8765".into(),
        );
        prod_env.insert("SPLITFLOW_AUTH_PROVIDER".into(), "github_oauth".into());
        prod_env.insert("GITHUB_OAUTH_CLIENT_ID".into(), "gh-client-44".into());
        prod_env.insert("GITHUB_OAUTH_CLIENT_SECRET".into(), "gh-secret-44".into());
        prod_env.insert("SPLITFLOW_ALLOWED_GITHUB_USERS".into(), "lzh840723".into());
        prod_env.insert(
            "SPLITFLOW_ALLOWED_REDIRECT_URIS".into(),
            "https://client.example.com/oauth/callback".into(),
        );
        prod_env.insert(
            "SPLITFLOW_ALLOWED_CLIENT_IDS".into(),
            "gemini-mobile-mcp".into(),
        );
        prod_env.insert(
            "SPLITFLOW_JWT_SIGNING_SECRET".into(),
            "0123456789abcdef0123456789abcdef".into(),
        );
        prod_env.insert("SPLITFLOW_REPO_ROOTS".into(), roots.display().to_string());
        prod_env.insert("SPLITFLOW_STATE_DIR".into(), state_dir.display().to_string());
        prod_env.insert(
            "SPLITFLOW_CLAUDE_BIN".into(),
            silent_claude.display().to_string(),
        );
        prod_env.insert(
            "SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS".into(),
            "1".into(),
        );
        let prod_cfg = DaemonConfig::from_lookup(|k| prod_env.get(k).cloned()).unwrap();
        let auth_cfg = splitflowd::build_auth_config(&prod_cfg).unwrap();
        let auth_guard = Arc::new(splitflow_auth::SplitFlowAuthGuard::new(auth_cfg).unwrap());
        let (adapters, _) =
            splitflowd::build_production_adapters_with_auth_guard(&prod_cfg, auth_guard).unwrap();

        let wt = adapters
            .workspace_manager
            .prepare("Demo", 44, "feat/44-prod", false)
            .await
            .unwrap();
        let claude_engine = adapters.coder_engine(CoderEngineKind::Claude).unwrap();
        let job_id = claude_engine
            .dispatch_coding(CoderTaskSpec {
                worktree: wt,
                spec_path: "docs/design/issue-44/design.md".into(),
                allowed_paths: vec!["src".into()],
                instruction: "noop".into(),
                test_commands: Vec::new(),
                engine: CoderEngineKind::Claude,
                model_hint: None,
                effort_hint: None,
                max_runtime_seconds: 15,
            })
            .await
            .unwrap();

        let mut terminal: Option<JobSnapshot> = None;
        for _ in 0..80 {
            let snap = adapters.job_supervisor.poll(&job_id, 50).await.unwrap();
            if matches!(snap.status, JobStatus::TimedOut | JobStatus::Failed | JobStatus::Succeeded) {
                terminal = Some(snap);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let snap = terminal.expect("production supervisor must trigger 1s first_byte_timeout");
        assert_eq!(snap.status, JobStatus::TimedOut);
        assert_eq!(
            snap.metadata.get("timeout_reason"),
            Some(&json!("first_byte_timeout"))
        );
        assert_eq!(
            snap.metadata["coder_diagnostic"]["category"],
            json!("stdin_or_interactive_blocked")
        );
        assert!(snap
            .log_tail
            .iter()
            .any(|l| l.contains("[splitflow:diagnostic] stdin_or_interactive_blocked:")));
    }
}

// ---------------------------------------------------------------------------
// TC-73-01: All 26 MCP Tools Expose Explicit ToolAnnotations & 1:1 Contract Parity
// ---------------------------------------------------------------------------
#[tokio::test]
async fn tc_73_01_all_26_tools_expose_explicit_annotations_and_contract_parity() {
    let schema_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../contracts/mcp-tools.schema.json");
    let contract_raw = std::fs::read_to_string(&schema_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", schema_path.display()));
    let contract_json: Value = serde_json::from_str(&contract_raw).unwrap();

    let expected_core = contract_json["tools"].as_array().unwrap();
    let expected_gh = contract_json["optionalGithubTools"].as_array().unwrap();
    let expected_railway = contract_json["optionalRailwayTools"].as_array().unwrap();
    let expected_livekit = contract_json["optionalLivekitTools"].as_array().unwrap();
    assert_eq!(expected_core.len(), 9);
    assert_eq!(expected_gh.len(), 10);
    assert_eq!(expected_railway.len(), 4);
    assert_eq!(expected_livekit.len(), 3);

    let mut env = full_env_map();
    env.insert("SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS".into(), "true".into());
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let server = TestServer::spawn(cfg, Arc::new(MockAuthGuard::default_users())).await;

    let (session_id, _) = server.mcp_initialize("tok-lzh").await;
    let (status, resp) = server
        .mcp_rpc(
            "tok-lzh",
            &session_id,
            json!({
                "jsonrpc": "2.0",
                "id": 7301,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await;
    assert_eq!(status, 200);

    let actual_tools = resp["result"]["tools"]
        .as_array()
        .expect("tools/list must return result.tools array");
    assert_eq!(actual_tools.len(), 26, "expected 9+10+4+3=26 tools");

    let read_only_set: BTreeSet<&str> = BTreeSet::from([
        "workspace_inspect",
        "poll_job",
        "gh_issue_list",
        "gh_issue_read",
        "gh_repo_read",
        "gh_pr_read",
        "gh_pr_wait_review",
        "railway_status",
        "railway_variables_list",
        "livekit_project_list",
        "livekit_room_list",
    ]);
    let dev_workflow_set: BTreeSet<&str> = BTreeSet::from([
        "workspace_prepare",
        "workspace_cleanup",
        "run_integration_probe",
        "dispatch_agy_qa",
        "dispatch_local_gemini_gui",
        "dispatch_coder_job",
        "stop_job",
        "gh_issue_write",
        "gh_issue_comment",
        "gh_branch_push",
        "gh_pr_create",
        "gh_pr_merge",
    ]);
    let destructive_ops_set: BTreeSet<&str> =
        BTreeSet::from(["railway_deploy", "railway_variables", "livekit_room"]);

    assert_eq!(read_only_set.len(), 11);
    assert_eq!(dev_workflow_set.len(), 12);
    assert_eq!(destructive_ops_set.len(), 3);

    let mut actual_by_name: BTreeMap<&str, &Value> = BTreeMap::new();
    for tool in actual_tools {
        let name = tool["name"].as_str().expect("tool.name must be string");
        actual_by_name.insert(name, tool);

        let ann = tool["annotations"]
            .as_object()
            .unwrap_or_else(|| panic!("tool '{name}' missing annotations object: {tool}"));
        let title = ann
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("tool '{name}' missing annotations.title: {ann:?}"));
        assert!(
            !title.trim().is_empty(),
            "tool '{name}' annotations.title must be non-empty"
        );

        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                ann.get(hint).is_some_and(Value::is_boolean),
                "tool '{name}' must expose explicit boolean '{hint}': {ann:?}"
            );
        }

        let ro = ann["readOnlyHint"].as_bool().unwrap();
        let dest = ann["destructiveHint"].as_bool().unwrap();
        let idem = ann["idempotentHint"].as_bool().unwrap();
        let ow = ann["openWorldHint"].as_bool().unwrap();

        if read_only_set.contains(name) {
            assert!(
                ro && !dest && idem && !ow,
                "read-only tier mismatch for '{name}': {ann:?}"
            );
        } else if dev_workflow_set.contains(name) {
            assert!(
                !ro && !dest && !ow,
                "dev-workflow tier mismatch for '{name}': {ann:?}"
            );
        } else if destructive_ops_set.contains(name) {
            let expected_ow = name == "railway_deploy";
            assert!(
                !ro && dest && ow == expected_ow,
                "destructive-ops tier mismatch for '{name}': {ann:?}"
            );
        } else {
            panic!("unexpected tool '{name}' not classified in 3-tier matrix");
        }
    }

    let expected_all: Vec<&Value> = expected_core
        .iter()
        .chain(expected_gh.iter())
        .chain(expected_railway.iter())
        .chain(expected_livekit.iter())
        .collect();
    assert_eq!(expected_all.len(), 26);

    for expected in expected_all {
        let name = expected["name"].as_str().unwrap();
        let actual = actual_by_name
            .get(name)
            .unwrap_or_else(|| panic!("missing tool '{name}' in tools/list"));
        assert_eq!(
            actual["description"], expected["description"],
            "description mismatch for '{name}'"
        );
        assert_eq!(
            actual["inputSchema"], expected["inputSchema"],
            "inputSchema mismatch for '{name}'"
        );
        assert_eq!(
            actual["annotations"], expected["annotations"],
            "annotations mismatch for '{name}'"
        );
    }

    server.shutdown().await.unwrap();
}
