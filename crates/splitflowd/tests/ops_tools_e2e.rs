use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::routing::get;
use axum::{Json, Router};
use rmcp::handler::server::ServerHandler;
use serde_json::{json, Value};
use splitflow_core::{
    AuthGuardAdapter, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus, JobSupervisor,
    LocalVerifierAdapter, NotificationHookAdapter, SplitFlowError, SplitFlowResult,
    WorkspaceInspection, WorkspaceManagerAdapter, WorktreeContext,
};
use splitflowd::{
    run_doctor, CheckSeverity, DaemonConfig, GatewayAdapters, GatewayState, LiveKitCliOps,
    LiveKitOpsAdapter, LiveKitToolError, RailwayCliOps, RailwayOpsAdapter, RailwayToolError,
    SplitFlowMcpHandler, LIVEKIT_TOOL_NAMES, RAILWAY_TOOL_NAMES,
};
use tempfile::TempDir;
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal Stub Adapters for SplitFlowMcpHandler Construction
// ---------------------------------------------------------------------------

struct StubAuthGuard;

#[async_trait]
impl AuthGuardAdapter for StubAuthGuard {
    async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String> {
        if token == "tok-ops" {
            Ok("ops-user".into())
        } else {
            Err(SplitFlowError::Unauthorized("invalid token".into()))
        }
    }

    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> Value {
        json!({ "resource": format!("{public_base_url}/mcp") })
    }
}

struct StubWorkspace;

#[async_trait]
impl WorkspaceManagerAdapter for StubWorkspace {
    async fn prepare(
        &self,
        repo_name: &str,
        issue_number: u64,
        branch_name: &str,
        _install_deps: bool,
    ) -> SplitFlowResult<WorktreeContext> {
        Ok(WorktreeContext {
            repo_name: repo_name.to_owned(),
            issue_number,
            branch_name: branch_name.to_owned(),
            worktree_path: PathBuf::from(format!("/tmp/{repo_name}-wt-{issue_number}")),
            base_commit: "0000000".into(),
            head_commit: "0000000".into(),
        })
    }

    async fn inspect(
        &self,
        repo_name: &str,
        issue_number: Option<u64>,
        _log_relpath: Option<&str>,
        _tail_lines: usize,
    ) -> SplitFlowResult<WorkspaceInspection> {
        Ok(WorkspaceInspection {
            repo_name: repo_name.to_owned(),
            issue_number,
            active_worktrees: vec![],
            head_commit: None,
            diff_stat: None,
            log_tail: vec![],
        })
    }

    async fn cleanup(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
    ) -> SplitFlowResult<Value> {
        Ok(json!({ "repo": repo_name, "issue_number": issue_number, "sync_main": sync_main }))
    }
}

struct StubVerifier;

#[async_trait]
impl LocalVerifierAdapter for StubVerifier {
    fn verifier_name(&self) -> &'static str {
        "stub"
    }

    async fn dispatch_probe(&self, _spec: IntegrationProbeSpec) -> SplitFlowResult<String> {
        Ok("probe-1".into())
    }

    async fn dispatch_gui_playbook(&self, _spec: GuiPlaybookSpec) -> SplitFlowResult<String> {
        Ok("gui-1".into())
    }
}

struct StubSupervisor;

#[async_trait]
impl JobSupervisor for StubSupervisor {
    async fn poll(&self, job_id: &str, _tail_lines: usize) -> SplitFlowResult<JobSnapshot> {
        Ok(JobSnapshot {
            job_id: job_id.to_owned(),
            channel: "stub".into(),
            engine: "stub".into(),
            status: JobStatus::Succeeded,
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: Some("2026-01-01T00:00:01Z".into()),
            exit_code: Some(0),
            log_tail: vec![],
            modified_files: vec![],
            screenshot_paths: vec![],
            uncaught_exceptions: vec![],
            console_errors: vec![],
            metadata: BTreeMap::new(),
        })
    }

    async fn stop(&self, job_id: &str, _reason: &str) -> SplitFlowResult<JobSnapshot> {
        self.poll(job_id, 10).await
    }
}

struct StubNotify;

#[async_trait]
impl NotificationHookAdapter for StubNotify {
    async fn notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Test Fixtures & Helpers
// ---------------------------------------------------------------------------

fn minimal_local_env(repo_root: &Path, state_dir: &Path) -> HashMap<String, String> {
    HashMap::from([
        ("SPLITFLOW_HOST".into(), "127.0.0.1".into()),
        ("SPLITFLOW_PORT".into(), "8765".into()),
        ("SPLITFLOW_MCP_PATH".into(), "/mcp".into()),
        ("SPLITFLOW_STATE_DIR".into(), state_dir.display().to_string()),
        ("SPLITFLOW_INGRESS_MODE".into(), "local".into()),
        (
            "SPLITFLOW_AUTH_PROVIDER".into(),
            "local_bearer_dev_only".into(),
        ),
        ("SPLITFLOW_DEV_BEARER_TOKEN".into(), "tok-ops".into()),
        ("SPLITFLOW_REPO_ROOTS".into(), repo_root.display().to_string()),
    ])
}

fn write_executable(path: &Path, script: &str) {
    fs::write(path, script).expect("write executable stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x stub");
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_temp_git_repo(roots_dir: &Path, repo_name: &str) -> (PathBuf, String) {
    let repo_dir = roots_dir.join(repo_name);
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    git_ok(&repo_dir, &["init", "--initial-branch=main"]);
    git_ok(&repo_dir, &["config", "user.email", "test@splitflow.local"]);
    git_ok(&repo_dir, &["config", "user.name", "SplitFlow Test"]);
    fs::write(repo_dir.join("README.md"), "# Demo App\n").expect("write README");
    git_ok(&repo_dir, &["add", "."]);
    git_ok(&repo_dir, &["commit", "-m", "initial commit"]);
    let sha = git_ok(&repo_dir, &["rev-parse", "HEAD"]);
    (repo_dir, sha)
}

fn read_logged_args(log_path: &Path) -> Vec<String> {
    fs::read_to_string(log_path)
        .expect("read stub args log")
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

fn build_stub_adapters(
    railway_ops: Option<Arc<dyn RailwayOpsAdapter>>,
    livekit_ops: Option<Arc<dyn LiveKitOpsAdapter>>,
) -> GatewayAdapters {
    GatewayAdapters {
        auth_guard: Arc::new(StubAuthGuard),
        workspace_manager: Arc::new(StubWorkspace),
        qa_workspace_manager: None,
        probe_verifier: Arc::new(StubVerifier),
        gui_verifier: Arc::new(StubVerifier),
        agy_qa_verifier: None,
        coder_engines: BTreeMap::new(),
        job_supervisor: Arc::new(StubSupervisor),
        notification_hook: Arc::new(StubNotify),
        shutdown_hook: None,
        github_control_plane: None,
        railway_ops,
        livekit_ops,
    }
}

// ---------------------------------------------------------------------------
// TC-45-01: Config Defaults & Validation (DD-45-1)
// ---------------------------------------------------------------------------

#[test]
fn tc_45_01_config_defaults_and_validation() {
    let tmp = TempDir::new().unwrap();
    let base_env = minimal_local_env(tmp.path(), &tmp.path().join("state"));

    let cfg = DaemonConfig::from_lookup(|k| base_env.get(k).cloned()).unwrap();
    assert!(!cfg.enable_railway_tools);
    assert_eq!(cfg.railway_bin, PathBuf::from("railway"));
    assert_eq!(cfg.railway_timeout_seconds, 120);
    assert!(!cfg.enable_livekit_tools);
    assert_eq!(cfg.livekit_bin, PathBuf::from("lk"));
    assert_eq!(cfg.livekit_timeout_seconds, 30);

    // Negative: railway timeout below minimum (5..=600)
    let mut bad_railway_timeout = base_env.clone();
    bad_railway_timeout.insert("SPLITFLOW_RAILWAY_TIMEOUT_SECONDS".into(), "1".into());
    let err = DaemonConfig::from_lookup(|k| bad_railway_timeout.get(k).cloned()).unwrap_err();
    assert!(
        matches!(err, SplitFlowError::ContractViolation(_)),
        "expected ContractViolation, got {err:?}"
    );

    // Negative: livekit boolean invalid
    let mut bad_livekit_bool = base_env.clone();
    bad_livekit_bool.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "maybe".into());
    let err = DaemonConfig::from_lookup(|k| bad_livekit_bool.get(k).cloned()).unwrap_err();
    assert!(
        matches!(err, SplitFlowError::ContractViolation(_)),
        "expected ContractViolation, got {err:?}"
    );

    // Negative: livekit timeout above maximum (5..=120)
    let mut bad_livekit_timeout = base_env;
    bad_livekit_timeout.insert("SPLITFLOW_LIVEKIT_TIMEOUT_SECONDS".into(), "121".into());
    let err = DaemonConfig::from_lookup(|k| bad_livekit_timeout.get(k).cloned()).unwrap_err();
    assert!(
        matches!(err, SplitFlowError::ContractViolation(_)),
        "expected ContractViolation, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// TC-45-02: MCP Tool Registration & Dispatch Gating (DD-45-4)
// ---------------------------------------------------------------------------

#[test]
fn tc_45_02_mcp_tool_registration_and_dispatch_gating() {
    let tmp = TempDir::new().unwrap();
    let base_env = minimal_local_env(tmp.path(), &tmp.path().join("state"));

    // Both disabled -> omits all 5 ops tools
    let disabled_cfg = DaemonConfig::from_lookup(|k| base_env.get(k).cloned()).unwrap();
    let disabled_state = Arc::new(GatewayState::new(
        disabled_cfg,
        build_stub_adapters(None, None),
    ));
    let disabled_handler = SplitFlowMcpHandler::new(disabled_state);
    for tool_name in RAILWAY_TOOL_NAMES
        .iter()
        .chain(LIVEKIT_TOOL_NAMES.iter())
    {
        assert!(
            disabled_handler.get_tool(tool_name).is_none(),
            "tool '{tool_name}' should not be registered when disabled"
        );
    }

    // Both enabled -> includes all 7 ops tools (4 Railway + 3 LiveKit)
    let mut enabled_env = base_env;
    enabled_env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    enabled_env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    let enabled_cfg = DaemonConfig::from_lookup(|k| enabled_env.get(k).cloned()).unwrap();
    let railway_ops: Arc<dyn RailwayOpsAdapter> = Arc::new(RailwayCliOps::new(&enabled_cfg));
    let livekit_ops: Arc<dyn LiveKitOpsAdapter> = Arc::new(LiveKitCliOps::new(&enabled_cfg));
    let enabled_state = Arc::new(GatewayState::new(
        enabled_cfg,
        build_stub_adapters(Some(railway_ops), Some(livekit_ops)),
    ));
    let enabled_handler = SplitFlowMcpHandler::new(enabled_state);

    for tool_name in [
        "railway_deploy",
        "railway_status",
        "railway_variables_list",
        "railway_variables",
        "livekit_project_list",
        "livekit_room_list",
        "livekit_room",
    ] {
        assert!(
            enabled_handler.get_tool(tool_name).is_some(),
            "tool '{tool_name}' should be registered when enabled"
        );
    }
}

// ---------------------------------------------------------------------------
// TC-45-03: Railway Repo Confinement & Dirty Worktree Fail-Closed (DD-45-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_03_railway_repo_confinement_and_dirty_worktree_fail_closed() {
    let tmp = TempDir::new().unwrap();
    let roots_dir = tmp.path().join("roots");
    fs::create_dir_all(&roots_dir).unwrap();
    let (repo_dir, _sha) = init_temp_git_repo(&roots_dir, "demo-app");

    // Dirty the repo with an uncommitted file
    fs::write(repo_dir.join("dirty.txt"), "uncommitted change\n").unwrap();

    let marker_file = tmp.path().join("railway_was_called.marker");
    let railway_stub = tmp.path().join("railway-stub");
    write_executable(
        &railway_stub,
        &format!(
            "#!/bin/sh\necho called > '{}'\nexit 0\n",
            marker_file.display()
        ),
    );

    let mut env = minimal_local_env(&roots_dir, &tmp.path().join("state"));
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        railway_stub.display().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let ops = RailwayCliOps::new(&cfg);

    // 1. Traversal repo name -> InvalidParams
    let err = ops
        .execute_railway_tool("railway_deploy", json!({ "repo": "../escape" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RailwayToolError::InvalidParams(_)),
        "expected InvalidParams for ../escape, got {err:?}"
    );

    // 2. Missing repo -> Domain(Worktree)
    let err = ops
        .execute_railway_tool("railway_deploy", json!({ "repo": "missing_repo" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err, RailwayToolError::Domain(SplitFlowError::Worktree(_))),
        "expected Domain(Worktree) for missing_repo, got {err:?}"
    );

    // 3. Dirty worktree with sync_main=true -> fails closed with Domain(Worktree) and never invokes railway
    let err = ops
        .execute_railway_tool(
            "railway_deploy",
            json!({ "repo": "demo-app", "sync_main": true }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, RailwayToolError::Domain(SplitFlowError::Worktree(_))),
        "expected Domain(Worktree) on dirty repo, got {err:?}"
    );
    assert!(
        !marker_file.exists(),
        "railway CLI must NOT be invoked when dirty worktree check fails closed"
    );
}

// ---------------------------------------------------------------------------
// TC-45-04: Railway Deploy Happy Path with Stub CLI (DD-45-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_04_railway_deploy_happy_path_with_stub_cli() {
    let tmp = TempDir::new().unwrap();
    let roots_dir = tmp.path().join("roots");
    fs::create_dir_all(&roots_dir).unwrap();
    let (_repo_dir, head_sha) = init_temp_git_repo(&roots_dir, "demo-app");
    assert_eq!(head_sha.len(), 40);

    let args_log = tmp.path().join("railway_args.log");
    let railway_stub = tmp.path().join("railway-stub");
    write_executable(
        &railway_stub,
        &format!(
            "#!/bin/sh\n: > '{}'\nfor arg in \"$@\"; do printf '%s\\n' \"$arg\" >> '{}'; done\necho 'Deployment queued'\n",
            args_log.display(),
            args_log.display()
        ),
    );

    let mut env = minimal_local_env(&roots_dir, &tmp.path().join("state"));
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        railway_stub.display().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let ops = RailwayCliOps::new(&cfg);

    // Local loopback /health endpoint verifying optional health_url + expected_git_sha polling
    let expected_sha_for_route = head_sha.clone();
    let health_app = Router::new().route(
        "/health",
        get(move || {
            let sha = expected_sha_for_route.clone();
            async move { Json(json!({ "ok": true, "gitSha": sha })) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, health_app).await;
    });

    let result = ops
        .execute_railway_tool(
            "railway_deploy",
            json!({
                "repo": "demo-app",
                "sync_main": false,
                "service": "api",
                "environment": "production",
                "health_url": format!("http://{addr}/health"),
                "expected_git_sha": &head_sha[..7],
                "health_timeout_seconds": 10
            }),
        )
        .await
        .expect("railway_deploy should succeed");

    server.abort();

    assert_eq!(result["repo"], "demo-app");
    assert_eq!(result["service"], "api");
    assert_eq!(result["environment"], "production");
    assert_eq!(result["synced_main"], false);
    assert_eq!(result["deployed_commit"], head_sha);
    assert!(
        result["stdout_tail"]
            .as_str()
            .unwrap()
            .contains("Deployment queued"),
        "stdout_tail should contain 'Deployment queued': {result}"
    );
    assert_eq!(result["health_verified"], true);
    assert_eq!(result["health"]["ok"], true);

    let received_args = read_logged_args(&args_log);
    assert_eq!(
        received_args,
        vec![
            "up",
            "--detach",
            "--service",
            "api",
            "--environment",
            "production"
        ]
    );
}

// ---------------------------------------------------------------------------
// TC-45-05: Railway Variables Zero-Leak Redaction (DD-45-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_05_railway_variables_zero_leak_redaction() {
    let tmp = TempDir::new().unwrap();
    let roots_dir = tmp.path().join("roots");
    fs::create_dir_all(&roots_dir).unwrap();
    init_temp_git_repo(&roots_dir, "demo-app");

    let railway_stub = tmp.path().join("railway-vars-stub");
    write_executable(
        &railway_stub,
        r#"#!/bin/sh
if [ "$1" = "variables" ]; then
  printf '%s\n' '{"LIVEKIT_API_SECRET":"super-secret-xyz","PORT":"3000"}'
  exit 0
fi
if [ "$1" = "variable" ] && [ "$2" = "set" ]; then
  printf 'stdout echo: %s\n' "$*"
  printf 'stderr echo: %s\n' "$*" >&2
  if printf '%s' "$*" | grep -q 'FAIL_TRIGGER='; then
    exit 1
  fi
  exit 0
fi
exit 2
"#,
    );

    let mut env = minimal_local_env(&roots_dir, &tmp.path().join("state"));
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        railway_stub.display().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let ops = RailwayCliOps::new(&cfg);

    // 1. list: returns keys only, zero secret values
    let list_res = ops
        .execute_railway_tool(
            "railway_variables",
            json!({ "repo": "demo-app", "action": "list" }),
        )
        .await
        .expect("railway_variables list should succeed");
    assert_eq!(list_res["keys"], json!(["LIVEKIT_API_SECRET", "PORT"]));
    assert_eq!(list_res["count"], 2);
    let list_serialized = serde_json::to_string(&list_res).unwrap();
    assert!(
        !list_serialized.contains("super-secret-xyz"),
        "secret value leaked in list response: {list_serialized}"
    );

    // 2. set: returns updated_keys only, zero secret values even when stub echoes args
    let set_res = ops
        .execute_railway_tool(
            "railway_variables",
            json!({
                "repo": "demo-app",
                "action": "set",
                "variables": { "LIVEKIT_API_SECRET": "top-secret-999" },
                "skip_deploys": true
            }),
        )
        .await
        .expect("railway_variables set should succeed");
    assert_eq!(set_res["updated_keys"], json!(["LIVEKIT_API_SECRET"]));
    assert_eq!(set_res["skip_deploys"], true);
    assert_eq!(set_res["success"], true);
    let set_serialized = serde_json::to_string(&set_res).unwrap();
    assert!(
        !set_serialized.contains("top-secret-999"),
        "secret value leaked in set response: {set_serialized}"
    );

    // 3. set failure: error message scrubs submitted secret value
    let fail_err = ops
        .execute_railway_tool(
            "railway_variables",
            json!({
                "repo": "demo-app",
                "action": "set",
                "variables": { "FAIL_TRIGGER": "ultra-secret-error-val" }
            }),
        )
        .await
        .unwrap_err();
    let fail_msg = format!("{fail_err:?}");
    assert!(
        !fail_msg.contains("ultra-secret-error-val"),
        "secret value leaked in error message: {fail_msg}"
    );

    // 4. Invalid keys return InvalidParams
    for bad_key in ["-bad", "A=B"] {
        let mut vars = serde_json::Map::new();
        vars.insert(bad_key.to_owned(), json!("value"));
        let err = ops
            .execute_railway_tool(
                "railway_variables",
                json!({
                    "repo": "demo-app",
                    "action": "set",
                    "variables": Value::Object(vars)
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, RailwayToolError::InvalidParams(_)),
            "expected InvalidParams for key '{bad_key}', got {err:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// TC-45-06: LiveKit Project List & Room Operations with Stub CLI (DD-45-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_06_livekit_project_list_and_room_operations() {
    let tmp = TempDir::new().unwrap();
    let args_log = tmp.path().join("lk_args.log");
    let lk_stub = tmp.path().join("lk-stub");
    write_executable(
        &lk_stub,
        &format!(
            r#"#!/bin/sh
: > '{}'
for arg in "$@"; do printf '%s\n' "$arg" >> '{}'; done
if [ "$1" = "project" ] && [ "$2" = "list" ]; then
  printf 'dropzone  wss://x.livekit.cloud  API123  secret_value_abc\n'
  exit 0
fi
printf 'ok: %s\n' "$*"
exit 0
"#,
            args_log.display(),
            args_log.display()
        ),
    );

    let mut env = minimal_local_env(tmp.path(), &tmp.path().join("state"));
    env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    env.insert("SPLITFLOW_LIVEKIT_BIN".into(), lk_stub.display().to_string());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();
    let ops = LiveKitCliOps::new(&cfg);

    // 1. livekit_project_list redacts secret column
    let proj_res = ops
        .execute_livekit_tool("livekit_project_list", json!({}))
        .await
        .expect("livekit_project_list should succeed");
    assert_eq!(proj_res["redacted"], true);
    let proj_serialized = serde_json::to_string(&proj_res).unwrap();
    assert!(
        !proj_serialized.contains("secret_value_abc"),
        "LiveKit API secret leaked: {proj_serialized}"
    );
    assert!(
        proj_res["output"].as_str().unwrap().contains("dropzone"),
        "project name should remain visible: {proj_res}"
    );
    assert!(
        proj_res["output"].as_str().unwrap().contains("[REDACTED]"),
        "redacted placeholder expected: {proj_res}"
    );

    // 2. livekit_room list with --project
    let list_res = ops
        .execute_livekit_tool(
            "livekit_room",
            json!({ "action": "list", "project": "dropzone" }),
        )
        .await
        .expect("livekit_room list should succeed");
    assert_eq!(list_res["action"], "list");
    assert_eq!(list_res["project"], "dropzone");
    assert_eq!(
        read_logged_args(&args_log),
        vec!["room", "list", "--project", "dropzone"]
    );

    // 3. livekit_room participants
    let part_res = ops
        .execute_livekit_tool(
            "livekit_room",
            json!({ "action": "participants", "room": "room-1" }),
        )
        .await
        .expect("livekit_room participants should succeed");
    assert_eq!(part_res["room"], "room-1");
    assert_eq!(
        read_logged_args(&args_log),
        vec!["room", "participants", "list", "room-1"]
    );

    // 4. livekit_room delete
    let del_res = ops
        .execute_livekit_tool(
            "livekit_room",
            json!({ "action": "delete", "room": "room-1" }),
        )
        .await
        .expect("livekit_room delete should succeed");
    assert_eq!(del_res["action"], "delete");
    assert_eq!(
        read_logged_args(&args_log),
        vec!["room", "delete", "room-1"]
    );

    // 5. Missing room or flag-like room returns InvalidParams
    let err_missing = ops
        .execute_livekit_tool("livekit_room", json!({ "action": "participants" }))
        .await
        .unwrap_err();
    assert!(
        matches!(err_missing, LiveKitToolError::InvalidParams(_)),
        "expected InvalidParams when room omitted, got {err_missing:?}"
    );

    let err_flag = ops
        .execute_livekit_tool(
            "livekit_room",
            json!({ "action": "participants", "room": "--evil" }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err_flag, LiveKitToolError::InvalidParams(_)),
        "expected InvalidParams for --evil room, got {err_flag:?}"
    );
}

// ---------------------------------------------------------------------------
// TC-45-07: Subprocess Timeout & Missing Binary Handling (DD-45-2, DD-45-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_07_subprocess_timeout_and_missing_binary_handling() {
    let tmp = TempDir::new().unwrap();
    let roots_dir = tmp.path().join("roots");
    fs::create_dir_all(&roots_dir).unwrap();
    init_temp_git_repo(&roots_dir, "demo-app");

    // 1. Missing binary -> ProcessSupervision for both Railway and LiveKit
    let missing_bin = tmp.path().join("definitely-missing-binary");
    let mut env = minimal_local_env(&roots_dir, &tmp.path().join("state"));
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        missing_bin.display().to_string(),
    );
    env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_LIVEKIT_BIN".into(),
        missing_bin.display().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();

    let railway_ops = RailwayCliOps::new(&cfg);
    let err = railway_ops
        .execute_railway_tool("railway_status", json!({ "repo": "demo-app" }))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            RailwayToolError::Domain(SplitFlowError::ProcessSupervision(_))
        ),
        "expected ProcessSupervision for missing railway binary, got {err:?}"
    );

    let livekit_ops = LiveKitCliOps::new(&cfg);
    let err = livekit_ops
        .execute_livekit_tool("livekit_project_list", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LiveKitToolError::Domain(SplitFlowError::ProcessSupervision(_))
        ),
        "expected ProcessSupervision for missing lk binary, got {err:?}"
    );

    // 2. Timeout -> ProcessSupervision for both Railway and LiveKit
    let slow_stub = tmp.path().join("slow-stub");
    write_executable(&slow_stub, "#!/bin/sh\nsleep 5\n");

    let mut slow_env = minimal_local_env(&roots_dir, &tmp.path().join("state"));
    slow_env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    slow_env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        slow_stub.display().to_string(),
    );
    slow_env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    slow_env.insert(
        "SPLITFLOW_LIVEKIT_BIN".into(),
        slow_stub.display().to_string(),
    );
    let slow_cfg = DaemonConfig::from_lookup(|k| slow_env.get(k).cloned()).unwrap();

    let slow_railway = RailwayCliOps::new(&slow_cfg).with_timeout(Duration::from_millis(200));
    let err = slow_railway
        .execute_railway_tool("railway_status", json!({ "repo": "demo-app" }))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            RailwayToolError::Domain(SplitFlowError::ProcessSupervision(_))
        ),
        "expected ProcessSupervision on railway timeout, got {err:?}"
    );

    let slow_livekit = LiveKitCliOps::new(&slow_cfg).with_timeout(Duration::from_millis(200));
    let err = slow_livekit
        .execute_livekit_tool("livekit_project_list", json!({}))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            LiveKitToolError::Domain(SplitFlowError::ProcessSupervision(_))
        ),
        "expected ProcessSupervision on lk timeout, got {err:?}"
    );
}

// ---------------------------------------------------------------------------
// TC-45-08: Doctor Check Integration (DD-45-1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_45_08_doctor_check_integration() {
    let tmp = TempDir::new().unwrap();
    let fake_agy = tmp.path().join("agy");
    write_executable(&fake_agy, "#!/bin/sh\nexit 0\n");

    let missing_railway = tmp.path().join("nonexistent-railway-bin");
    let mut env = minimal_local_env(tmp.path(), &tmp.path().join("state"));
    env.insert("SPLITFLOW_AGY_BIN".into(), fake_agy.display().to_string());
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        missing_railway.display().to_string(),
    );
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();

    let report = run_doctor(&cfg, true).await;
    assert!(!report.overall_ok());
    let toolchain_check = report
        .checks
        .iter()
        .find(|c| c.name == "local_toolchains")
        .expect("local_toolchains check must exist");
    assert_eq!(toolchain_check.severity, CheckSeverity::Fail);
    assert!(
        toolchain_check
            .detail
            .to_ascii_lowercase()
            .contains("railway"),
        "expected detail to mention railway, got: {}",
        toolchain_check.detail
    );

    // Also verify missing livekit_bin fails doctor when enabled
    let missing_lk = tmp.path().join("nonexistent-lk-bin");
    let mut lk_env = minimal_local_env(tmp.path(), &tmp.path().join("state"));
    lk_env.insert("SPLITFLOW_AGY_BIN".into(), fake_agy.display().to_string());
    lk_env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    lk_env.insert(
        "SPLITFLOW_LIVEKIT_BIN".into(),
        missing_lk.display().to_string(),
    );
    let lk_cfg = DaemonConfig::from_lookup(|k| lk_env.get(k).cloned()).unwrap();
    let lk_report = run_doctor(&lk_cfg, true).await;
    let lk_toolchain = lk_report
        .checks
        .iter()
        .find(|c| c.name == "local_toolchains")
        .expect("local_toolchains check must exist");
    assert_eq!(lk_toolchain.severity, CheckSeverity::Fail);
    assert!(
        lk_toolchain.detail.to_ascii_lowercase().contains("lk"),
        "expected detail to mention lk, got: {}",
        lk_toolchain.detail
    );
}

// ---------------------------------------------------------------------------
// TC-73-02: Decoupled Read-Only Ops Tools railway_variables_list & livekit_room_list
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tc_73_02_readonly_ops_tools_decoupled_and_redacted() {
    let tmp = TempDir::new().unwrap();
    let roots_dir = tmp.path().join("roots");
    fs::create_dir_all(&roots_dir).unwrap();
    init_temp_git_repo(&roots_dir, "demo-app");

    // 1. Disabled flags -> neither railway_variables_list nor livekit_room_list is registered
    let disabled_env = minimal_local_env(&roots_dir, &tmp.path().join("state-disabled"));
    let disabled_cfg = DaemonConfig::from_lookup(|k| disabled_env.get(k).cloned()).unwrap();
    let disabled_handler = SplitFlowMcpHandler::new(Arc::new(GatewayState::new(
        disabled_cfg,
        build_stub_adapters(None, None),
    )));
    assert!(disabled_handler.get_tool("railway_variables_list").is_none());
    assert!(disabled_handler.get_tool("livekit_room_list").is_none());

    // 2. railway_variables_list returns sorted keys only with zero secret values leaked
    let railway_args_log = tmp.path().join("railway_vars_list_args.log");
    let railway_stub = tmp.path().join("railway-vars-list-stub");
    write_executable(
        &railway_stub,
        &format!(
            r#"#!/bin/sh
: > '{}'
for arg in "$@"; do printf '%s\n' "$arg" >> '{}'; done
printf '%s\n' '{{"LIVEKIT_API_SECRET":"super-secret-val","PORT":"3000"}}'
exit 0
"#,
            railway_args_log.display(),
            railway_args_log.display()
        ),
    );

    let lk_args_log = tmp.path().join("lk_room_list_args.log");
    let lk_marker = tmp.path().join("lk_called.marker");
    let lk_stub = tmp.path().join("lk-room-list-stub");
    write_executable(
        &lk_stub,
        &format!(
            r#"#!/bin/sh
echo called >> '{}'
: > '{}'
for arg in "$@"; do printf '%s\n' "$arg" >> '{}'; done
printf 'room-1  api_secret: super_lk_secret_73\n'
exit 0
"#,
            lk_marker.display(),
            lk_args_log.display(),
            lk_args_log.display()
        ),
    );

    let mut env = minimal_local_env(&roots_dir, &tmp.path().join("state-enabled"));
    env.insert("SPLITFLOW_ENABLE_RAILWAY_TOOLS".into(), "true".into());
    env.insert(
        "SPLITFLOW_RAILWAY_BIN".into(),
        railway_stub.display().to_string(),
    );
    env.insert("SPLITFLOW_ENABLE_LIVEKIT_TOOLS".into(), "true".into());
    env.insert("SPLITFLOW_LIVEKIT_BIN".into(), lk_stub.display().to_string());
    let cfg = DaemonConfig::from_lookup(|k| env.get(k).cloned()).unwrap();

    let railway_ops = RailwayCliOps::new(&cfg);
    let vars_res = railway_ops
        .execute_railway_tool("railway_variables_list", json!({ "repo": "demo-app" }))
        .await
        .expect("railway_variables_list should succeed");
    assert_eq!(vars_res["repo"], "demo-app");
    assert_eq!(vars_res["keys"], json!(["LIVEKIT_API_SECRET", "PORT"]));
    assert_eq!(vars_res["count"], 2);
    assert_eq!(
        read_logged_args(&railway_args_log),
        vec!["variables", "--json"]
    );
    let vars_serialized = serde_json::to_string(&vars_res).unwrap();
    assert!(
        !vars_serialized.contains("super-secret-val"),
        "secret value leaked in railway_variables_list: {vars_serialized}"
    );

    // 3. livekit_room_list defaults action to "list" and supports "participants" with redaction
    let livekit_ops = LiveKitCliOps::new(&cfg);
    let list_res = livekit_ops
        .execute_livekit_tool("livekit_room_list", json!({}))
        .await
        .expect("livekit_room_list({}) should default to action=list");
    assert_eq!(list_res["action"], "list");
    assert_eq!(read_logged_args(&lk_args_log), vec!["room", "list"]);
    let list_serialized = serde_json::to_string(&list_res).unwrap();
    assert!(
        !list_serialized.contains("super_lk_secret_73"),
        "secret leaked in livekit_room_list(list): {list_serialized}"
    );

    let part_res = livekit_ops
        .execute_livekit_tool(
            "livekit_room_list",
            json!({ "action": "participants", "room": "room-1" }),
        )
        .await
        .expect("livekit_room_list(participants) should succeed");
    assert_eq!(part_res["action"], "participants");
    assert_eq!(part_res["room"], "room-1");
    assert_eq!(
        read_logged_args(&lk_args_log),
        vec!["room", "participants", "list", "room-1"]
    );
    let part_serialized = serde_json::to_string(&part_res).unwrap();
    assert!(
        !part_serialized.contains("super_lk_secret_73"),
        "secret leaked in livekit_room_list(participants): {part_serialized}"
    );

    // 4. livekit_room_list rejects "delete" with InvalidParams and 0 lk subprocess spawns
    let _ = fs::remove_file(&lk_marker);
    let del_err = livekit_ops
        .execute_livekit_tool(
            "livekit_room_list",
            json!({ "action": "delete", "room": "room-1" }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(del_err, LiveKitToolError::InvalidParams(_)),
        "livekit_room_list(delete) must fail with InvalidParams, got {del_err:?}"
    );
    assert!(
        !lk_marker.exists(),
        "livekit_room_list(delete) must spawn 0 lk subprocesses"
    );
}
