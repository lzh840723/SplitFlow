pub mod cdp_client;
pub mod config;
pub mod launcher;
pub mod process_guard;
pub mod supervisor;
pub mod tauri_driver;
pub mod verifier;

pub use cdp_client::{
    send_browser_close_to_endpoint, verify_cdp_ws_loopback_url, verify_cdp_ws_loopback_url_str,
    BrowserCloseOutcome, CdpSession, CdpTelemetry, DEFAULT_BROWSER_CLOSE_TIMEOUT,
};
pub use config::{
    parse_ioreg_screen_locked, resolve_effective_headless, resolve_effective_instances,
    validate_desktop_start_command, validate_electron_start_command, validate_isolated_worktree,
    validate_job_id, validate_probe_steps, validate_probe_steps_with_instances,
    validate_route_entry, validate_target_and_routes, verify_loopback_url, CdpVerifierConfig,
    DesktopLockChecker, DEFAULT_DRAG_DURATION_MS, DEFAULT_DRAG_STEPS_COUNT,
    DEFAULT_HOVER_DURATION_MS, DEFAULT_STEP_TIMEOUT_MS, MAX_DRAG_DELTA, MAX_DRAG_STEPS_COUNT,
    MAX_GESTURE_DURATION_MS, MAX_PROBE_INSTANCES, MAX_PROBE_STEPS, MAX_SELECTOR_CHARS,
    MAX_SLEEP_MS, MAX_STEP_LABEL_CHARS, MAX_STEP_TIMEOUT_MS, MAX_STEP_VALUE_BYTES,
    MAX_WINDOW_LABEL_CHARS,
};
pub use launcher::{
    allocate_ephemeral_loopback_port, build_web_chromium_args, load_exempt_ignored_paths,
    parse_devtools_active_port, prepare_electron_launch_plan, prepare_isolated_cdp_profile_dir,
    read_devtools_active_port, resolve_and_verify_navigation_url, validate_exempt_ignored_path,
    verify_active_location_url, CdpPortNegotiation, DevToolsActivePortEndpoint, ElectronLaunchPlan,
    DEVTOOLS_ACTIVE_PORT_FILENAME, MAX_DEVTOOLS_ACTIVE_PORT_BYTES,
};
pub use process_guard::{
    is_exempt_ignored_path, CdpGracefulShutdown, ProcessGroupGuard, WorktreePuritySnapshot,
    EXEMPT_IGNORED_BUILD_DIRS,
};
pub use supervisor::{ProbeJobLayout, ProbeSessionSupervisor, StandaloneProbeSupervisor};
pub use tauri_driver::{
    TauriDriverSession, TauriExecResponse, TauriHealthResponse, TauriWindowDescriptor,
};
pub use verifier::{CdpProbeVerifier, CHANNEL_NAME, VERIFIER_NAME};

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::process::Command as StdCommand;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
    use axum::extract::{Query, State};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use base64::Engine;
    use serde_json::{json, Value};
    use splitflow_core::{
        AppRuntimeKind, GuiPlaybookSpec, IntegrationProbeSpec, JobSnapshot, JobStatus,
        JobSupervisor, LocalVerifierAdapter, ProbeActionKind, ProbeActionStep, SplitFlowError,
        WorktreeContext,
    };
    use tempfile::TempDir;

    use super::*;

    /// Valid minimal 1x1 PNG bytes with authentic `\x89PNG\r\n\x1a\n` magic header.
    const TINY_PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ];

    struct GitWorktreeFixture {
        _root: TempDir,
        primary_repo: PathBuf,
        linked_worktree: PathBuf,
        head_commit: String,
    }

    impl GitWorktreeFixture {
        fn new() -> Self {
            let root = TempDir::new().expect("create tempdir");
            let primary_repo = root.path().join("repo");
            let linked_worktree = root.path().join("repo-wt-14");
            fs::create_dir_all(&primary_repo).expect("create primary repo dir");

            run_git(&primary_repo, &["init", "-b", "main"]);
            run_git(&primary_repo, &["config", "user.email", "test@splitflow.local"]);
            run_git(&primary_repo, &["config", "user.name", "SplitFlow Test"]);

            fs::create_dir_all(primary_repo.join("dist")).expect("create dist dir");
            fs::write(
                primary_repo.join("dist/index.html"),
                "<html><body>SplitFlow</body></html>\n",
            )
            .expect("write index.html");
            run_git(&primary_repo, &["add", "."]);
            run_git(&primary_repo, &["commit", "-m", "initial"]);

            let head_commit = run_git_stdout(&primary_repo, &["rev-parse", "HEAD"]);
            run_git(
                &primary_repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    "feat/14-test",
                    linked_worktree.to_str().unwrap(),
                    "main",
                ],
            );

            let primary_repo = fs::canonicalize(primary_repo).expect("canonicalize primary");
            let linked_worktree = fs::canonicalize(linked_worktree).expect("canonicalize worktree");

            Self {
                _root: root,
                primary_repo,
                linked_worktree,
                head_commit,
            }
        }

        fn worktree_context(&self) -> WorktreeContext {
            WorktreeContext {
                repo_name: "SplitFlow".into(),
                issue_number: 14,
                branch_name: "feat/14-test".into(),
                worktree_path: self.linked_worktree.clone(),
                base_commit: self.head_commit.clone(),
                head_commit: self.head_commit.clone(),
            }
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn assert_worktree_git_clean(worktree: &Path) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(worktree)
            .args(["status", "--porcelain=v1", "-z", "-uall", "--ignored=matching"])
            .output()
            .expect("git status");
        assert!(out.status.success());
        assert!(
            out.stdout.is_empty(),
            "expected 100% clean worktree, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    fn test_verifier(state_dir: PathBuf) -> CdpProbeVerifier {
        let mut cfg = CdpVerifierConfig::with_state_dir(state_dir).expect("config");
        cfg.post_load_settle = Duration::from_millis(30);
        cfg.kill_grace_period = Duration::from_millis(100);
        cfg.readiness_timeout = Duration::from_secs(5);
        CdpProbeVerifier::new(cfg)
    }

    async fn wait_for_terminal(
        verifier: &CdpProbeVerifier,
        job_id: &str,
        max_wait: Duration,
    ) -> JobSnapshot {
        let deadline = Instant::now() + max_wait;
        loop {
            let snap = verifier.poll(job_id, 200).await.expect("poll job");
            if supervisor::is_terminal(snap.status) {
                return snap;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for job '{job_id}' to reach terminal state (last={:?})",
                snap.status
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[derive(Clone)]
    struct MockCdpConfig {
        browser: String,
        initial_href: String,
        emit_exception: Option<String>,
        emit_console_error: Option<String>,
        emit_log_error: Option<String>,
        nav_error_text: Option<String>,
    }

    impl Default for MockCdpConfig {
        fn default() -> Self {
            Self {
                browser: "HeadlessChrome/131.0.0.0".into(),
                initial_href: "http://127.0.0.1:80/".into(),
                emit_exception: None,
                emit_console_error: None,
                emit_log_error: None,
                nav_error_text: None,
            }
        }
    }

    #[derive(Clone)]
    struct MockCdpState {
        cfg: MockCdpConfig,
        port: u16,
        recorded_methods: Arc<Mutex<Vec<String>>>,
        last_doc_base: Arc<Mutex<Option<String>>>,
    }

    async fn start_mock_cdp_server(
        cfg: MockCdpConfig,
    ) -> (u16, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock cdp");
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let state = MockCdpState {
            cfg: cfg.clone(),
            port,
            recorded_methods: Arc::clone(&recorded),
            last_doc_base: Arc::new(Mutex::new(Some(
                cfg.initial_href.split('#').next().unwrap_or("").to_string(),
            ))),
        };

        let app = Router::new()
            .route("/json/version", get(mock_json_version))
            .route("/json/list", get(mock_json_list))
            .route("/devtools/page/1", get(mock_cdp_ws_handler))
            .with_state(state);

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (port, recorded, handle)
    }

    async fn mock_json_version(State(state): State<MockCdpState>) -> Json<Value> {
        Json(json!({
            "Browser": state.cfg.browser,
            "User-Agent": format!("Mozilla/5.0 {}", state.cfg.browser),
            "Protocol-Version": "1.3"
        }))
    }

    async fn mock_json_list(State(state): State<MockCdpState>) -> Json<Value> {
        Json(json!([
            {
                "id": "1",
                "type": "page",
                "title": "SplitFlow Mock",
                "url": state.cfg.initial_href,
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/1", state.port)
            }
        ]))
    }

    async fn mock_cdp_ws_handler(
        ws: WebSocketUpgrade,
        State(state): State<MockCdpState>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_mock_cdp_socket(socket, state))
    }

    async fn handle_mock_cdp_socket(mut socket: WebSocket, state: MockCdpState) {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);

        while let Some(Ok(msg)) = socket.recv().await {
            let WsMessage::Text(text) = msg else {
                continue;
            };
            let Ok(req) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
            let method = req
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

            state.recorded_methods.lock().unwrap().push(method.clone());

            match method.as_str() {
                "Runtime.enable" | "Log.enable" | "Page.enable" | "Network.enable" => {
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                }
                "Page.reload" => {
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Runtime.evaluate" => {
                    let expr = params
                        .get("expression")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let value = if expr.contains("window.location.href") {
                        Value::String(state.cfg.initial_href.clone())
                    } else if expr.contains("navigator.userAgent") {
                        Value::Bool(state.cfg.browser.contains("Electron/"))
                    } else {
                        Value::Null
                    };
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "result": { "value": value } } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Page.navigate" => {
                    let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                    if let Some(err_text) = &state.cfg.nav_error_text {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "id": id,
                                    "result": { "frameId": "F1", "errorText": err_text }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        continue;
                    }

                    let doc_part = url.split('#').next().unwrap_or(url).to_string();
                    let is_same_doc = {
                        let mut guard = state.last_doc_base.lock().unwrap();
                        let same = url.contains('#') && guard.as_deref() == Some(doc_part.as_str());
                        *guard = Some(doc_part);
                        same
                    };

                    if is_same_doc {
                        // Same-document hash navigation: OMIT loaderId, emit navigatedWithinDocument,
                        // and NEVER emit Page.loadEventFired (DD-3 / TC-02 / TC-03).
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "frameId": "F1" } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "method": "Page.navigatedWithinDocument",
                                    "params": { "frameId": "F1", "url": url }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "frameId": "F1", "loaderId": "L1" } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "method": "Page.loadEventFired", "params": { "timestamp": 2.0 } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }

                    if let Some(exc) = &state.cfg.emit_exception {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "method": "Runtime.exceptionThrown",
                                    "params": {
                                        "exceptionDetails": {
                                            "text": "Uncaught",
                                            "exception": { "description": exc },
                                            "url": url,
                                            "lineNumber": 10,
                                            "columnNumber": 4
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                    if let Some(ce) = &state.cfg.emit_console_error {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "method": "Runtime.consoleAPICalled",
                                    "params": {
                                        "type": "error",
                                        "args": [{ "type": "string", "value": ce }]
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                    if let Some(le) = &state.cfg.emit_log_error {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "method": "Log.entryAdded",
                                    "params": {
                                        "entry": {
                                            "source": "javascript",
                                            "level": "error",
                                            "text": le,
                                            "url": url
                                        }
                                    }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    }
                }
                "Page.captureScreenshot" => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "data": png_b64 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                }
            }
        }
    }

    #[tokio::test]
    async fn tc01_security_pre_dispatch_ssrf_mixed_slash_worktree_and_unsupported() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        assert_eq!(verifier.verifier_name(), "cdp_probe");

        let gui_err = verifier
            .dispatch_gui_playbook(GuiPlaybookSpec {
                worktree: fixture.worktree_context(),
                test_playbook: "click login".into(),
                report_relpath: "report.md".into(),
                timeout_seconds: 30,
            })
            .await
            .unwrap_err();
        assert!(matches!(gui_err, SplitFlowError::Unsupported(_)));

        let base_spec = || IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Web,
            start_command: None,
            target_url_or_entry: Some("http://127.0.0.1:8080".into()),
            routes_or_scenarios: vec!["/".into()],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: false,
            fail_on_console_error: true,
            timeout_seconds: 30,
        };

        // Primary git repo (not a linked worktree)
        let mut s = base_spec();
        s.worktree.worktree_path = fixture.primary_repo.clone();
        assert!(matches!(
            verifier.dispatch_probe(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // $HOME
        if let Some(home) = std::env::var_os("HOME") {
            let mut s = base_spec();
            s.worktree.worktree_path = PathBuf::from(home);
            assert!(matches!(
                verifier.dispatch_probe(s).await,
                Err(SplitFlowError::ContractViolation(_))
            ));
        }

        // timeout_seconds = 0
        let mut s = base_spec();
        s.timeout_seconds = 0;
        assert!(matches!(
            verifier.dispatch_probe(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // External target URL
        let mut s = base_spec();
        s.target_url_or_entry = Some("https://evil.com".into());
        assert!(matches!(
            verifier.dispatch_probe(s).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // Forbidden routes: scheme-relative, mixed-slash WHATWG coercion, userinfo, file://
        for bad_route in [
            "//evil.com/p",
            "/\\evil.com/p",
            "\\evil.com/p",
            "http://127.0.0.1@evil.com/p",
            "file:///etc/passwd",
        ] {
            let mut s = base_spec();
            s.routes_or_scenarios = vec![bad_route.into()];
            let res = verifier.dispatch_probe(s).await;
            assert!(
                matches!(res, Err(SplitFlowError::ContractViolation(_))),
                "expected ContractViolation for route '{bad_route}', got {res:?}"
            );
        }

        // Zero job directories created on rejected specs
        let entries: Vec<_> = fs::read_dir(state_tmp.path()).unwrap().collect();
        assert!(entries.is_empty(), "rejected specs must create 0 job dirs");
    }

    #[tokio::test]
    async fn tc02_web_cross_and_same_document_routes_logs_screenshots_and_clean_worktree() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());
        let (port, methods, _srv) = start_mock_cdp_server(MockCdpConfig::default()).await;

        assert_worktree_git_clean(&fixture.linked_worktree);

        let spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Web,
            start_command: Some(vec![
                "sh".into(),
                "-c".into(),
                "echo server-ready; sleep 60".into(),
            ]),
            target_url_or_entry: Some(format!("ws://127.0.0.1:{port}/devtools/page/1")),
            routes_or_scenarios: vec!["/login".into(), "/login#step2".into()],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: true,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };

        let job_id = verifier.dispatch_probe(spec).await.expect("dispatch web");
        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;

        assert_eq!(snap.status, JobStatus::Succeeded, "metadata={:?}", snap.metadata);
        assert!(snap.uncaught_exceptions.is_empty());
        assert!(snap.console_errors.is_empty());
        assert_eq!(snap.screenshot_paths.len(), 2);

        let recorded = methods.lock().unwrap().clone();
        let runtime_pos = recorded.iter().position(|m| m == "Runtime.enable").unwrap();
        let log_pos = recorded.iter().position(|m| m == "Log.enable").unwrap();
        let first_nav_pos = recorded.iter().position(|m| m == "Page.navigate").unwrap();
        assert!(runtime_pos < first_nav_pos);
        assert!(log_pos < first_nav_pos);

        let canonical_state = fs::canonicalize(state_tmp.path()).unwrap();
        for png_path in &snap.screenshot_paths {
            let p = Path::new(png_path);
            assert!(p.starts_with(&canonical_state));
            let bytes = fs::read(p).expect("read png");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }

        assert!(
            snap.log_tail.iter().any(|line| line.contains("server-ready")),
            "expected 'server-ready' in log_tail: {:?}",
            snap.log_tail
        );

        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc03_electron_anti_spoofing_hash_route_and_file_root_escape() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // 1. Plain browser binary rejected upfront
        let bad_cmd_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Electron,
            start_command: Some(vec!["google-chrome".into()]),
            target_url_or_entry: None,
            routes_or_scenarios: vec![],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: false,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        assert!(matches!(
            verifier.dispatch_probe(bad_cmd_spec).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        // 2. Spoofed Chrome/131.0.0.0 CDP endpoint fails closed
        let (spoof_port, _, _srv1) = start_mock_cdp_server(MockCdpConfig {
            browser: "Chrome/131.0.0.0".into(),
            ..Default::default()
        })
        .await;
        let spoof_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Electron,
            start_command: None,
            target_url_or_entry: Some(format!("http://127.0.0.1:{spoof_port}")),
            routes_or_scenarios: vec![],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: false,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        let job_id = verifier.dispatch_probe(spoof_spec).await.unwrap();
        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(snap.status, JobStatus::Failed);
        assert!(snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("anti-spoofing"));

        // 3. Real Electron/33.2.0 host with file://<worktree>/dist/index.html and #/deck hash route
        let index_file = fixture.linked_worktree.join("dist/index.html");
        let file_url = url::Url::from_file_path(&index_file).unwrap().to_string();
        let (elec_port, _, _srv2) = start_mock_cdp_server(MockCdpConfig {
            browser: "Electron/33.2.0".into(),
            initial_href: file_url.clone(),
            ..Default::default()
        })
        .await;

        let ok_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Electron,
            start_command: None,
            target_url_or_entry: Some(format!("http://127.0.0.1:{elec_port}")),
            routes_or_scenarios: vec!["#/deck".into()],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: true,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        let ok_job = verifier.dispatch_probe(ok_spec).await.unwrap();
        let ok_snap = wait_for_terminal(&verifier, &ok_job, Duration::from_secs(10)).await;
        assert_eq!(ok_snap.status, JobStatus::Succeeded, "metadata={:?}", ok_snap.metadata);
        assert_eq!(ok_snap.screenshot_paths.len(), 1);
        assert!(fs::read(&ok_snap.screenshot_paths[0])
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));

        // 4. Root-relative "/etc/passwd" on file:// Electron origin fails closed
        let escape_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Electron,
            start_command: None,
            target_url_or_entry: Some(format!("http://127.0.0.1:{elec_port}")),
            routes_or_scenarios: vec!["/etc/passwd".into()],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: false,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        let esc_job = verifier.dispatch_probe(escape_spec).await.unwrap();
        let esc_snap = wait_for_terminal(&verifier, &esc_job, Duration::from_secs(10)).await;
        assert_eq!(esc_snap.status, JobStatus::Failed);
        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc04_cdp_fail_closed_exceptions_console_errors_log_and_nav_error() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // (a) Runtime.exceptionThrown
        let (p_a, _, _s_a) = start_mock_cdp_server(MockCdpConfig {
            emit_exception: Some("TypeError: x is null".into()),
            ..Default::default()
        })
        .await;
        let job_a = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{p_a}/devtools/page/1")),
                routes_or_scenarios: vec!["/a".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_a = wait_for_terminal(&verifier, &job_a, Duration::from_secs(10)).await;
        assert_eq!(snap_a.status, JobStatus::Failed);
        assert!(snap_a
            .uncaught_exceptions
            .iter()
            .any(|e| e.contains("TypeError: x is null")));

        // (b) console.error + Log.entryAdded with fail_on_console_error = true
        let (p_b, _, _s_b) = start_mock_cdp_server(MockCdpConfig {
            emit_console_error: Some("boom console error".into()),
            emit_log_error: Some("boom log error".into()),
            ..Default::default()
        })
        .await;
        let job_b = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{p_b}/devtools/page/1")),
                routes_or_scenarios: vec!["/b".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_b = wait_for_terminal(&verifier, &job_b, Duration::from_secs(10)).await;
        assert_eq!(snap_b.status, JobStatus::Failed);
        assert!(snap_b
            .console_errors
            .iter()
            .any(|e| e.contains("boom console error")));
        assert!(snap_b
            .console_errors
            .iter()
            .any(|e| e.contains("boom log error")));

        // (c) console.error with fail_on_console_error = false -> Succeeded, still recorded
        let job_c = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{p_b}/devtools/page/1")),
                routes_or_scenarios: vec!["/c".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: false,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_c = wait_for_terminal(&verifier, &job_c, Duration::from_secs(10)).await;
        assert_eq!(snap_c.status, JobStatus::Succeeded);
        assert!(snap_c
            .console_errors
            .iter()
            .any(|e| e.contains("boom console error")));

        // (d) Page.navigate errorText
        let (p_d, _, _s_d) = start_mock_cdp_server(MockCdpConfig {
            nav_error_text: Some("net::ERR_CONNECTION_REFUSED".into()),
            ..Default::default()
        })
        .await;
        let job_d = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{p_d}/devtools/page/1")),
                routes_or_scenarios: vec!["/d".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_d = wait_for_terminal(&verifier, &job_d, Duration::from_secs(10)).await;
        assert_eq!(snap_d.status, JobStatus::Failed);
        assert!(snap_d
            .uncaught_exceptions
            .iter()
            .any(|e| e.contains("net::ERR_CONNECTION_REFUSED")));
    }

    #[tokio::test]
    async fn tc05_backend_service_http_smoke_and_cli_multi_scenario() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // Write a tiny Python HTTP server script outside the worktree that also spawns a `sleep 60` grandchild.
        let server_script = witness_tmp.path().join("mock_backend.py");
        let gc_pid_file = witness_tmp.path().join("grandchild.pid");
        fs::write(
            &server_script,
            format!(
                r#"import http.server, os, subprocess, sys
port = int(sys.argv[1])
gc = subprocess.Popen(["sleep", "60"])
with open({gc_pid_file:?}, "w") as f:
    f.write(str(gc.pid))
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path in ("/health", "/api/rooms"):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b"ok")
        else:
            self.send_response(500)
            self.end_headers()
            self.wfile.write(b"err")
    def log_message(self, *args):
        pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
"#
            ),
        )
        .unwrap();

        // 1a. BackendService 200 scenario -> Succeeded, grandchild killed, port re-bindable
        let port_ok = allocate_ephemeral_loopback_port().unwrap();
        let job_ok = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::BackendService,
                start_command: Some(vec![
                    "python3".into(),
                    server_script.to_string_lossy().to_string(),
                    port_ok.to_string(),
                ]),
                target_url_or_entry: Some(format!("http://127.0.0.1:{port_ok}/health")),
                routes_or_scenarios: vec!["/health".into(), "/api/rooms".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_ok = wait_for_terminal(&verifier, &job_ok, Duration::from_secs(10)).await;
        assert_eq!(snap_ok.status, JobStatus::Succeeded, "metadata={:?}", snap_ok.metadata);
        let gc_pid: i32 = fs::read_to_string(&gc_pid_file).unwrap().trim().parse().unwrap();
        assert_process_dead(gc_pid);
        assert!(TcpListener::bind(("127.0.0.1", port_ok)).is_ok(), "port should be released");

        // 1b. BackendService 500 scenario -> Failed, grandchild killed, port re-bindable
        let port_err = allocate_ephemeral_loopback_port().unwrap();
        let job_err = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::BackendService,
                start_command: Some(vec![
                    "python3".into(),
                    server_script.to_string_lossy().to_string(),
                    port_err.to_string(),
                ]),
                target_url_or_entry: Some(format!("http://127.0.0.1:{port_err}/health")),
                routes_or_scenarios: vec!["/api/fail".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_err = wait_for_terminal(&verifier, &job_err, Duration::from_secs(10)).await;
        assert_eq!(snap_err.status, JobStatus::Failed);
        let gc_pid2: i32 = fs::read_to_string(&gc_pid_file).unwrap().trim().parse().unwrap();
        assert_process_dead(gc_pid2);
        assert!(TcpListener::bind(("127.0.0.1", port_err)).is_ok());

        // 2. Cli multi-scenario: exit 0 vs exit 2
        let cli_script = witness_tmp.path().join("mock_cli.sh");
        fs::write(
            &cli_script,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'v1.0.0'; exit 0; else echo 'bad arg' >&2; exit 2; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cli_script, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cli_ok = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![cli_script.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec!["--version".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let cli_ok_snap = wait_for_terminal(&verifier, &cli_ok, Duration::from_secs(10)).await;
        assert_eq!(cli_ok_snap.status, JobStatus::Succeeded);
        assert_eq!(cli_ok_snap.exit_code, Some(0));

        let cli_bad = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![cli_script.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec!["--bad".into()],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let cli_bad_snap = wait_for_terminal(&verifier, &cli_bad, Duration::from_secs(10)).await;
        assert_eq!(cli_bad_snap.status, JobStatus::Failed);
        assert_eq!(cli_bad_snap.exit_code, Some(2));

        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc06_timeout_watchdog_stop_job_and_worktree_pollution() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // 1a. Hanging SIGTERM-ignoring host script + grandchild -> TimedOut + SIGKILL + scratch cleanup
        let hang_script = witness_tmp.path().join("hang.sh");
        let pid_file_1 = witness_tmp.path().join("hang1.pid");
        fs::write(
            &hang_script,
            "#!/bin/sh\ntrap '' TERM\nsleep 60 &\necho $! > \"$1\"\nwait\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hang_script, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let start_t = Instant::now();
        let job_to = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![
                    hang_script.to_string_lossy().to_string(),
                    pid_file_1.to_string_lossy().to_string(),
                ]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 1,
            })
            .await
            .unwrap();
        let snap_to = wait_for_terminal(&verifier, &job_to, Duration::from_secs(6)).await;
        assert_eq!(snap_to.status, JobStatus::TimedOut);
        assert!(start_t.elapsed() < Duration::from_secs(5));
        if let Ok(raw) = fs::read_to_string(&pid_file_1) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                assert_process_dead(pid);
            }
        }
        let job_dir_to = state_tmp.path().join(&job_to);
        assert!(!job_dir_to.join("profile").exists());
        assert!(!job_dir_to.join("tmp").exists());

        // 1b. stop_job kill-switch on 60s probe -> Stopped + SIGKILL + scratch cleanup
        let pid_file_2 = witness_tmp.path().join("hang2.pid");
        let job_stop = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![
                    hang_script.to_string_lossy().to_string(),
                    pid_file_2.to_string_lossy().to_string(),
                ]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 60,
            })
            .await
            .unwrap();
        // Wait briefly for grandchild PID witness file to appear
        for _ in 0..40 {
            if pid_file_2.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let snap_stop = verifier
            .supervisor()
            .stop(&job_stop, "abort_probe")
            .await
            .unwrap();
        assert_eq!(snap_stop.status, JobStatus::Stopped);
        if let Ok(raw) = fs::read_to_string(&pid_file_2) {
            if let Ok(pid) = raw.trim().parse::<i32>() {
                assert_process_dead(pid);
            }
        }
        let job_dir_stop = state_tmp.path().join(&job_stop);
        assert!(!job_dir_stop.join("profile").exists());
        assert!(!job_dir_stop.join("tmp").exists());

        // 2. Worktree pollution detection: script writes leaked.txt and exits 0 -> Failed
        let polluter = witness_tmp.path().join("pollute.sh");
        fs::write(&polluter, "#!/bin/sh\necho leak > leaked.txt\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&polluter, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let job_pol = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![polluter.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_pol = wait_for_terminal(&verifier, &job_pol, Duration::from_secs(10)).await;
        assert_eq!(snap_pol.status, JobStatus::Failed);
        let polluted = snap_pol
            .metadata
            .get("worktree_polluted_files")
            .and_then(Value::as_array)
            .expect("worktree_polluted_files metadata");
        assert!(
            polluted.iter().any(|v| v.as_str() == Some("leaked.txt")),
            "expected leaked.txt in worktree_polluted_files: {polluted:?}"
        );
    }

    #[cfg(unix)]
    fn assert_process_dead(pid: i32) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let rc = unsafe { libc::kill(pid, 0) };
            if rc != 0 {
                let errno = std::io::Error::last_os_error().raw_os_error();
                if errno == Some(libc::ESRCH) {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("process {pid} is still alive after teardown");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn write_executable_script(path: &Path, body: &str) {
        fs::write(path, body).expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        }
    }

    #[tokio::test]
    async fn tc38_01_monorepo_nested_gitignored_build_outputs_exempt() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        fs::write(
            fixture.linked_worktree.join(".gitignore"),
            "out/\ndist/\nnode_modules/\n*.tsbuildinfo\n",
        )
        .unwrap();
        fs::create_dir_all(fixture.linked_worktree.join("packages/core")).unwrap();
        fs::write(
            fixture.linked_worktree.join("packages/core/package.json"),
            r#"{"name":"@repo/core"}"#,
        )
        .unwrap();
        run_git(
            &fixture.linked_worktree,
            &["add", ".gitignore", "packages/core/package.json"],
        );
        run_git(&fixture.linked_worktree, &["commit", "-m", "add gitignore"]);

        // Pre-populate realistic pnpm/npm worktree-internal symlinks inside exempt node_modules/.
        fs::create_dir_all(fixture.linked_worktree.join("node_modules/pkg")).unwrap();
        fs::write(
            fixture.linked_worktree.join("node_modules/pkg/cli.js"),
            "console.log('pkg');\n",
        )
        .unwrap();
        fs::create_dir_all(fixture.linked_worktree.join("node_modules/.bin")).unwrap();
        fs::create_dir_all(fixture.linked_worktree.join("apps/desktop/node_modules")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                "../pkg/cli.js",
                fixture.linked_worktree.join("node_modules/.bin/pkg"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                "../../../packages/core",
                fixture
                    .linked_worktree
                    .join("apps/desktop/node_modules/core"),
            )
            .unwrap();
        }

        let build_script = witness_tmp.path().join("emit_monorepo_artifacts.sh");
        write_executable_script(
            &build_script,
            "#!/bin/sh\nset -e\nmkdir -p apps/desktop/out packages/core/dist\necho 'console.log(1);' > apps/desktop/out/main.js\necho 'export const x = 1;' > packages/core/dist/index.js\necho '{}' > apps/desktop/tsconfig.web.tsbuildinfo\nexit 0\n",
        );

        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![build_script.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;

        assert_eq!(snap.status, JobStatus::Succeeded, "metadata={:?}", snap.metadata);
        assert_eq!(snap.exit_code, Some(0));
        assert!(
            !snap.metadata.contains_key("worktree_polluted_files"),
            "unexpected pollution metadata: {:?}",
            snap.metadata
        );
        assert!(fixture
            .linked_worktree
            .join("apps/desktop/out/main.js")
            .is_file());
        assert!(fixture
            .linked_worktree
            .join("packages/core/dist/index.js")
            .is_file());
        assert!(fixture
            .linked_worktree
            .join("apps/desktop/tsconfig.web.tsbuildinfo")
            .is_file());
    }

    #[tokio::test]
    async fn tc38_02_custom_probe_json_exempt_ignored_paths_and_invalid_rejection() {
        // Direct validator assertions
        assert_eq!(
            validate_exempt_ignored_path(".cache-bundle").unwrap(),
            ".cache-bundle"
        );
        assert_eq!(
            validate_exempt_ignored_path(".cache-bundle/").unwrap(),
            ".cache-bundle"
        );
        assert_eq!(
            validate_exempt_ignored_path("apps/desktop/.cache").unwrap(),
            "apps/desktop/.cache"
        );
        for bad in [
            "",
            "   ",
            " .cache",
            ".cache ",
            "/abs/path",
            "../escape",
            "a/../b",
            "./a",
            ".git",
            "sub/.git",
            "a\\b",
            "a//b",
            "a\nb",
        ] {
            assert!(
                matches!(
                    validate_exempt_ignored_path(bad),
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "expected ContractViolation for '{bad}'"
            );
        }

        // (a) Valid custom exempt_ignored_paths allows gitignored .cache-bundle/out.bin
        let fixture_ok = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        fs::write(fixture_ok.linked_worktree.join(".gitignore"), ".cache-bundle/\n").unwrap();
        fs::create_dir_all(fixture_ok.linked_worktree.join(".splitflow")).unwrap();
        fs::write(
            fixture_ok.linked_worktree.join(".splitflow/probe.json"),
            r#"{ "cli": { "exempt_ignored_paths": [".cache-bundle"] } }"#,
        )
        .unwrap();
        run_git(
            &fixture_ok.linked_worktree,
            &["add", ".gitignore", ".splitflow/probe.json"],
        );
        run_git(
            &fixture_ok.linked_worktree,
            &["commit", "-m", "configure custom exempt path"],
        );

        let emit_custom = witness_tmp.path().join("emit_custom.sh");
        write_executable_script(
            &emit_custom,
            "#!/bin/sh\nset -e\nmkdir -p .cache-bundle\nprintf 'bin' > .cache-bundle/out.bin\nexit 0\n",
        );

        let job_ok = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture_ok.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![emit_custom.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_ok = wait_for_terminal(&verifier, &job_ok, Duration::from_secs(10)).await;
        assert_eq!(
            snap_ok.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            snap_ok.metadata
        );
        assert!(!snap_ok.metadata.contains_key("worktree_polluted_files"));
        assert!(fixture_ok
            .linked_worktree
            .join(".cache-bundle/out.bin")
            .is_file());

        // (b) Invalid exempt_ignored_paths ["../escape"] fails closed with 0 child processes spawned
        let fixture_bad = GitWorktreeFixture::new();
        fs::create_dir_all(fixture_bad.linked_worktree.join(".splitflow")).unwrap();
        fs::write(
            fixture_bad.linked_worktree.join(".splitflow/probe.json"),
            r#"{ "cli": { "exempt_ignored_paths": ["../escape"] } }"#,
        )
        .unwrap();
        run_git(
            &fixture_bad.linked_worktree,
            &["add", ".splitflow/probe.json"],
        );
        run_git(
            &fixture_bad.linked_worktree,
            &["commit", "-m", "add invalid exempt path"],
        );

        let spawned_witness = witness_tmp.path().join("should_not_spawn.witness");
        let spawn_script = witness_tmp.path().join("spawn_witness.sh");
        write_executable_script(
            &spawn_script,
            &format!("#!/bin/sh\ntouch '{}'\nexit 0\n", spawned_witness.display()),
        );

        let job_bad = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture_bad.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: Some(vec![spawn_script.to_string_lossy().to_string()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_bad = wait_for_terminal(&verifier, &job_bad, Duration::from_secs(10)).await;
        assert_eq!(snap_bad.status, JobStatus::Failed);
        let reason = snap_bad
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            reason.contains("frozen spec contract rejected") && reason.contains(".."),
            "expected ContractViolation failure_reason, got '{reason}'"
        );
        assert!(
            !spawned_witness.exists(),
            "child process must NOT have been spawned when exempt_ignored_paths validation fails"
        );
    }

    #[tokio::test]
    async fn tc38_03_fail_closed_tamper_detection_tracked_unignored_head_symlink() {
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // (1) Tracked file mutation: src/lib.rs
        {
            let fixture = GitWorktreeFixture::new();
            fs::create_dir_all(fixture.linked_worktree.join("src")).unwrap();
            fs::write(fixture.linked_worktree.join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
            run_git(&fixture.linked_worktree, &["add", "src/lib.rs"]);
            run_git(&fixture.linked_worktree, &["commit", "-m", "add src/lib.rs"]);

            let script = witness_tmp.path().join("mutate_tracked.sh");
            write_executable_script(
                &script,
                "#!/bin/sh\necho '// tampered' >> src/lib.rs\nexit 0\n",
            );
            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: Some(vec![script.to_string_lossy().to_string()]),
                    target_url_or_entry: None,
                    routes_or_scenarios: vec![],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            let polluted = snap
                .metadata
                .get("worktree_polluted_files")
                .and_then(Value::as_array)
                .expect("worktree_polluted_files for tracked edit");
            assert!(
                polluted.iter().any(|v| v.as_str() == Some("src/lib.rs")),
                "expected src/lib.rs in {polluted:?}"
            );
        }

        // (2) Non-ignored untracked file: apps/unignored.txt
        {
            let fixture = GitWorktreeFixture::new();
            let script = witness_tmp.path().join("write_unignored.sh");
            write_executable_script(
                &script,
                "#!/bin/sh\nmkdir -p apps\necho nope > apps/unignored.txt\nexit 0\n",
            );
            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: Some(vec![script.to_string_lossy().to_string()]),
                    target_url_or_entry: None,
                    routes_or_scenarios: vec![],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            let polluted = snap
                .metadata
                .get("worktree_polluted_files")
                .and_then(Value::as_array)
                .expect("worktree_polluted_files for unignored file");
            assert!(
                polluted
                    .iter()
                    .any(|v| v.as_str() == Some("apps/unignored.txt")),
                "expected apps/unignored.txt in {polluted:?}"
            );
        }

        // (3) Rogue git commit advancing HEAD
        {
            let fixture = GitWorktreeFixture::new();
            let script = witness_tmp.path().join("rogue_commit.sh");
            write_executable_script(
                &script,
                "#!/bin/sh\nset -e\necho rogue > rogue.txt\ngit add rogue.txt\ngit commit -q -m 'rogue commit'\nexit 0\n",
            );
            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: Some(vec![script.to_string_lossy().to_string()]),
                    target_url_or_entry: None,
                    routes_or_scenarios: vec![],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            let polluted = snap
                .metadata
                .get("worktree_polluted_files")
                .and_then(Value::as_array)
                .expect("worktree_polluted_files for HEAD shift");
            assert!(
                polluted.iter().any(|v| {
                    v.as_str()
                        .map(|s| s.starts_with("HEAD (") && s.contains(" -> "))
                        .unwrap_or(false)
                }),
                "expected HEAD shift entry in {polluted:?}"
            );
        }

        // (4a) Absolute escaping symlink inside ignored out/: apps/desktop/out/escape -> /etc/hosts
        #[cfg(unix)]
        {
            let fixture = GitWorktreeFixture::new();
            fs::write(fixture.linked_worktree.join(".gitignore"), "out/\n").unwrap();
            run_git(&fixture.linked_worktree, &["add", ".gitignore"]);
            run_git(&fixture.linked_worktree, &["commit", "-m", "ignore out/"]);

            let script = witness_tmp.path().join("symlink_in_out.sh");
            write_executable_script(
                &script,
                "#!/bin/sh\nset -e\nmkdir -p apps/desktop/out\nln -s /etc/hosts apps/desktop/out/escape\nexit 0\n",
            );
            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: Some(vec![script.to_string_lossy().to_string()]),
                    target_url_or_entry: None,
                    routes_or_scenarios: vec![],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            let polluted = snap
                .metadata
                .get("worktree_polluted_files")
                .and_then(Value::as_array)
                .expect("worktree_polluted_files for symlink escape");
            assert!(
                polluted
                    .iter()
                    .any(|v| v.as_str() == Some("apps/desktop/out/escape")),
                "expected apps/desktop/out/escape in {polluted:?}"
            );
        }

        // (4b) Relative escaping symlink inside ignored out/: apps/desktop/out/rel_escape -> ../../../../etc/hosts
        #[cfg(unix)]
        {
            let fixture = GitWorktreeFixture::new();
            fs::write(fixture.linked_worktree.join(".gitignore"), "out/\n").unwrap();
            run_git(&fixture.linked_worktree, &["add", ".gitignore"]);
            run_git(&fixture.linked_worktree, &["commit", "-m", "ignore out/"]);

            let script = witness_tmp.path().join("rel_symlink_in_out.sh");
            write_executable_script(
                &script,
                "#!/bin/sh\nset -e\nmkdir -p apps/desktop/out\nln -s ../../../../etc/hosts apps/desktop/out/rel_escape\nexit 0\n",
            );
            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: Some(vec![script.to_string_lossy().to_string()]),
                    target_url_or_entry: None,
                    routes_or_scenarios: vec![],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Failed);
            let polluted = snap
                .metadata
                .get("worktree_polluted_files")
                .and_then(Value::as_array)
                .expect("worktree_polluted_files for relative symlink escape");
            assert!(
                polluted
                    .iter()
                    .any(|v| v.as_str() == Some("apps/desktop/out/rel_escape")),
                "expected apps/desktop/out/rel_escape in {polluted:?}"
            );
        }
    }

    #[tokio::test]
    async fn tc38_04_named_cli_scenarios_and_node_package_json_fallback() {
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // (a) Named scenario + fallback start_command flag in .splitflow/probe.json
        {
            let fixture = GitWorktreeFixture::new();
            fs::create_dir_all(fixture.linked_worktree.join(".splitflow")).unwrap();
            fs::write(
                fixture.linked_worktree.join(".splitflow/probe.json"),
                r#"{
  "cli": {
    "start_command": ["/bin/sh", "-c", "printf 'BASE_OK %s\\n' \"$1\"", "sh"],
    "scenarios": {
      "verify": ["/bin/sh", "-c", "printf 'VERIFY_OK\\n'"]
    }
  }
}"#,
            )
            .unwrap();
            run_git(&fixture.linked_worktree, &["add", ".splitflow/probe.json"]);
            run_git(
                &fixture.linked_worktree,
                &["commit", "-m", "add probe scenarios"],
            );

            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: None,
                    target_url_or_entry: None,
                    routes_or_scenarios: vec!["verify".into(), "--flag".into()],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(
                snap.status,
                JobStatus::Succeeded,
                "metadata={:?} log={:?}",
                snap.metadata,
                snap.log_tail
            );
            assert_eq!(snap.exit_code, Some(0));
            assert!(
                snap.log_tail.iter().any(|l| l.contains("VERIFY_OK")),
                "expected VERIFY_OK in {:?}",
                snap.log_tail
            );
            assert!(
                snap.log_tail.iter().any(|l| l.contains("BASE_OK --flag")),
                "expected BASE_OK --flag in {:?}",
                snap.log_tail
            );
        }

        // (a2) Named scenario works even when cli.start_command is absent
        {
            let fixture = GitWorktreeFixture::new();
            fs::create_dir_all(fixture.linked_worktree.join(".splitflow")).unwrap();
            fs::write(
                fixture.linked_worktree.join(".splitflow/probe.json"),
                r#"{
  "cli": {
    "scenarios": {
      "only_named": ["/bin/sh", "-c", "printf 'NAMED_ONLY_OK\\n'"]
    }
  }
}"#,
            )
            .unwrap();
            run_git(&fixture.linked_worktree, &["add", ".splitflow/probe.json"]);
            run_git(
                &fixture.linked_worktree,
                &["commit", "-m", "add named-only scenario"],
            );

            let job_id = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: AppRuntimeKind::Cli,
                    start_command: None,
                    target_url_or_entry: None,
                    routes_or_scenarios: vec!["only_named".into()],
                    steps: vec![],
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await
                .unwrap();
            let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
            assert_eq!(snap.status, JobStatus::Succeeded, "metadata={:?}", snap.metadata);
            assert!(snap.log_tail.iter().any(|l| l.contains("NAMED_ONLY_OK")));
        }

        // (b) Node/monorepo package.json lockfile fallback when Cargo.toml is absent
        {
            let fixture = GitWorktreeFixture::new();
            let spec = IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Cli,
                start_command: None,
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            };
            let empty_probe = launcher::ProbeJsonEntry::default();

            fs::write(
                fixture.linked_worktree.join("package.json"),
                r#"{"scripts":{"verify:release":"echo rel","verify":"echo ver","test":"echo tst"}}"#,
            )
            .unwrap();
            fs::write(fixture.linked_worktree.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")
                .unwrap();
            let resolved =
                launcher::resolve_start_command(&spec, &empty_probe, &fixture.linked_worktree)
                    .unwrap();
            assert_eq!(
                resolved,
                Some(vec!["pnpm".into(), "run".into(), "verify:release".into()])
            );

            fs::remove_file(fixture.linked_worktree.join("pnpm-lock.yaml")).unwrap();
            fs::write(fixture.linked_worktree.join("yarn.lock"), "# yarn\n").unwrap();
            fs::write(
                fixture.linked_worktree.join("package.json"),
                r#"{"scripts":{"verify":"echo ver","test":"echo tst"}}"#,
            )
            .unwrap();
            let resolved_yarn =
                launcher::resolve_start_command(&spec, &empty_probe, &fixture.linked_worktree)
                    .unwrap();
            assert_eq!(
                resolved_yarn,
                Some(vec!["yarn".into(), "run".into(), "verify".into()])
            );

            fs::remove_file(fixture.linked_worktree.join("yarn.lock")).unwrap();
            fs::write(fixture.linked_worktree.join("bun.lock"), "{}\n").unwrap();
            fs::write(
                fixture.linked_worktree.join("package.json"),
                r#"{"scripts":{"test":"echo tst"}}"#,
            )
            .unwrap();
            let resolved_bun =
                launcher::resolve_start_command(&spec, &empty_probe, &fixture.linked_worktree)
                    .unwrap();
            assert_eq!(
                resolved_bun,
                Some(vec!["bun".into(), "run".into(), "test".into()])
            );

            fs::remove_file(fixture.linked_worktree.join("bun.lock")).unwrap();
            let resolved_npm =
                launcher::resolve_start_command(&spec, &empty_probe, &fixture.linked_worktree)
                    .unwrap();
            assert_eq!(
                resolved_npm,
                Some(vec!["npm".into(), "run".into(), "test".into()])
            );
        }
    }

    #[derive(Clone, Default)]
    struct InteractiveMockCdpBehavior {
        assert_text_actual: Option<String>,
        assert_text_matches: bool,
        click_redirects_to: Option<String>,
        emit_frame_navigated_on_click: Option<String>,
        focus_fail_reason: Option<String>,
    }

    #[derive(Clone)]
    struct InteractiveMockCdpState {
        behavior: InteractiveMockCdpBehavior,
        current_href: Arc<Mutex<String>>,
        call_function_calls: Arc<Mutex<Vec<Value>>>,
        key_event_calls: Arc<Mutex<Vec<Value>>>,
        released_objects: Arc<Mutex<Vec<String>>>,
    }

    async fn start_interactive_mock_cdp_server(
        behavior: InteractiveMockCdpBehavior,
    ) -> (
        u16,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind interactive mock cdp");
        let port = listener.local_addr().unwrap().port();
        let call_function_calls = Arc::new(Mutex::new(Vec::new()));
        let key_event_calls = Arc::new(Mutex::new(Vec::new()));
        let released_objects = Arc::new(Mutex::new(Vec::new()));
        let state = InteractiveMockCdpState {
            behavior,
            current_href: Arc::new(Mutex::new(format!("http://127.0.0.1:{port}/"))),
            call_function_calls: Arc::clone(&call_function_calls),
            key_event_calls: Arc::clone(&key_event_calls),
            released_objects: Arc::clone(&released_objects),
        };

        let app = Router::new()
            .route("/devtools/page/1", get(interactive_mock_cdp_ws_handler))
            .with_state(state);

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (
            port,
            call_function_calls,
            key_event_calls,
            released_objects,
            handle,
        )
    }

    async fn interactive_mock_cdp_ws_handler(
        ws: WebSocketUpgrade,
        State(state): State<InteractiveMockCdpState>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_interactive_mock_cdp_socket(socket, state))
    }

    async fn handle_interactive_mock_cdp_socket(
        mut socket: WebSocket,
        state: InteractiveMockCdpState,
    ) {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);

        while let Some(Ok(msg)) = socket.recv().await {
            let WsMessage::Text(text) = msg else {
                continue;
            };
            let Ok(req) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
            let method = req
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

            match method.as_str() {
                "Runtime.enable" | "Log.enable" | "Page.enable" | "Network.enable" => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": {} }).to_string().into(),
                        ))
                        .await;
                }
                "Page.navigate" => {
                    let url = params.get("url").and_then(Value::as_str).unwrap_or("");
                    *state.current_href.lock().unwrap() = url.to_string();
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "frameId": "F1", "loaderId": "L1" } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({
                                "method": "Page.frameNavigated",
                                "params": { "frame": { "id": "F1", "url": url } }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Runtime.evaluate" => {
                    let expr = params
                        .get("expression")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let return_by_value = params
                        .get("returnByValue")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if expr == "globalThis" && !return_by_value {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "id": id,
                                    "result": { "result": { "type": "object", "objectId": "obj-global-1" } }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if expr.contains("window.location.href") {
                        let href = state.current_href.lock().unwrap().clone();
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "result": { "value": href } } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "result": { "value": true } } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
                "Runtime.callFunctionOn" => {
                    state.call_function_calls.lock().unwrap().push(params.clone());
                    let decl = params
                        .get("functionDeclaration")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let result_value = if decl.contains("actual.includes(expected)") {
                        let expected = params
                            .get("arguments")
                            .and_then(Value::as_array)
                            .and_then(|a| a.get(1))
                            .and_then(|v| v.get("value"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let actual = state
                            .behavior
                            .assert_text_actual
                            .clone()
                            .unwrap_or_else(|| expected.to_string());
                        let matched = state.behavior.assert_text_matches && actual.contains(expected);
                        json!({ "found": true, "matched": matched, "actual": actual })
                    } else if decl.contains("MouseEvent('click'") {
                        if let Some(redirect) = &state.behavior.click_redirects_to {
                            *state.current_href.lock().unwrap() = redirect.clone();
                        }
                        if let Some(nav_url) = &state.behavior.emit_frame_navigated_on_click {
                            let _ = socket
                                .send(WsMessage::Text(
                                    json!({
                                        "method": "Page.frameNavigated",
                                        "params": { "frame": { "id": "F1", "url": nav_url } }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await;
                        }
                        json!({ "ok": true })
                    } else if decl.contains("HTMLInputElement.prototype") {
                        json!({ "ok": true })
                    } else if decl.contains("el.focus()") {
                        if let Some(reason) = &state.behavior.focus_fail_reason {
                            json!({ "ok": false, "reason": reason })
                        } else {
                            json!({ "ok": true })
                        }
                    } else {
                        json!({ "found": true, "visible": true })
                    };

                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "result": { "value": result_value } } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Runtime.releaseObject" => {
                    if let Some(oid) = params.get("objectId").and_then(Value::as_str) {
                        state.released_objects.lock().unwrap().push(oid.to_string());
                    }
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": {} }).to_string().into(),
                        ))
                        .await;
                }
                "Input.dispatchKeyEvent" => {
                    state.key_event_calls.lock().unwrap().push(params);
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": {} }).to_string().into(),
                        ))
                        .await;
                }
                "Page.captureScreenshot" => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "data": png_b64 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": {} }).to_string().into(),
                        ))
                        .await;
                }
            }
        }
    }

    fn make_step(action: ProbeActionKind) -> ProbeActionStep {
        ProbeActionStep::new(action)
    }

    #[tokio::test]
    async fn tc39_01_interactive_steps_playbook_zero_interpolation_and_labeled_screenshot() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        let (port, call_fn_calls, key_calls, released_objs, _srv) =
            start_interactive_mock_cdp_server(InteractiveMockCdpBehavior {
                assert_text_actual: Some("Submitted ok".into()),
                assert_text_matches: true,
                ..Default::default()
            })
            .await;

        let special_value = "it's \"quoted\" $var `backtick`";
        let steps = vec![
            ProbeActionStep {
                selector: Some("#email".into()),
                ..make_step(ProbeActionKind::WaitFor)
            },
            ProbeActionStep {
                selector: Some("#email".into()),
                value: Some(special_value.into()),
                ..make_step(ProbeActionKind::Fill)
            },
            ProbeActionStep {
                selector: Some("button[type='submit']".into()),
                ..make_step(ProbeActionKind::Click)
            },
            ProbeActionStep {
                selector: Some("#email".into()),
                value: Some("Enter".into()),
                ..make_step(ProbeActionKind::PressKey)
            },
            ProbeActionStep {
                selector: Some(".toast-success".into()),
                ..make_step(ProbeActionKind::AssertVisible)
            },
            ProbeActionStep {
                selector: Some(".toast-success".into()),
                value: Some("Submitted".into()),
                ..make_step(ProbeActionKind::AssertText)
            },
            ProbeActionStep {
                label: Some("after_submit".into()),
                ..make_step(ProbeActionKind::Screenshot)
            },
        ];

        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{port}/devtools/page/1")),
                routes_or_scenarios: vec![],
                steps,
                headless: None,
                instances: None,
                capture_screenshots: true,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .expect("dispatch interactive web probe");

        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(
            snap.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            snap.metadata
        );

        // Verify Runtime.callFunctionOn received literal arguments without JS interpolation.
        let calls = call_fn_calls.lock().unwrap().clone();
        assert!(
            calls.len() >= 6,
            "expected at least 6 callFunctionOn invocations, got {}",
            calls.len()
        );
        let mut saw_fill_literal = false;
        for call in &calls {
            let decl = call["functionDeclaration"].as_str().unwrap_or("");
            assert!(
                !decl.contains(special_value),
                "functionDeclaration must NEVER interpolate fill value"
            );
            assert!(
                !decl.contains("#email"),
                "functionDeclaration must NEVER interpolate selector"
            );
            if let Some(args) = call["arguments"].as_array() {
                if args.len() == 2
                    && args[0]["value"] == json!("#email")
                    && args[1]["value"] == json!(special_value)
                {
                    saw_fill_literal = true;
                }
            }
        }
        assert!(
            saw_fill_literal,
            "expected literal fill arguments in Runtime.callFunctionOn arguments array"
        );
        assert!(
            !released_objs.lock().unwrap().is_empty(),
            "expected Runtime.releaseObject to release globalThis objectIds"
        );

        // Verify Input.dispatchKeyEvent received keyDown + keyUp.
        let keys = key_calls.lock().unwrap().clone();
        assert_eq!(keys.len(), 2, "expected keyDown + keyUp, got {keys:?}");
        assert_eq!(keys[0]["type"], json!("keyDown"));
        assert_eq!(keys[0]["key"], json!("Enter"));
        assert_eq!(keys[0]["windowsVirtualKeyCode"], json!(13));
        assert_eq!(keys[1]["type"], json!("keyUp"));
        assert_eq!(keys[1]["key"], json!("Enter"));

        // Verify labeled screenshot step-00-after_submit.png with valid PNG header.
        assert_eq!(snap.screenshot_paths.len(), 1);
        assert!(
            snap.screenshot_paths[0].ends_with("/step-00-after_submit.png"),
            "unexpected screenshot path: {}",
            snap.screenshot_paths[0]
        );
        let png_bytes = fs::read(&snap.screenshot_paths[0]).expect("read screenshot");
        assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc39_02_step_assertion_timeout_captures_failure_screenshot_and_index() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        let (port, _, _, _, _srv) =
            start_interactive_mock_cdp_server(InteractiveMockCdpBehavior {
                assert_text_actual: Some("Pending Sync".into()),
                assert_text_matches: false,
                ..Default::default()
            })
            .await;

        let steps = vec![
            ProbeActionStep {
                selector: Some("#status".into()),
                ..make_step(ProbeActionKind::WaitFor)
            },
            ProbeActionStep {
                selector: Some("#status".into()),
                value: Some("Completed".into()),
                timeout_ms: Some(200),
                ..make_step(ProbeActionKind::AssertText)
            },
        ];

        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{port}/devtools/page/1")),
                routes_or_scenarios: vec![],
                steps,
                headless: None,
                instances: None,
                capture_screenshots: true,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .expect("dispatch failing step probe");

        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(snap.status, JobStatus::Failed);
        assert_eq!(snap.metadata.get("failed_step_index"), Some(&json!(1)));

        let reason = snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            reason.contains("step #1"),
            "failure_reason must identify step #1: {reason}"
        );
        assert!(
            reason.contains("Completed") && reason.contains("Pending Sync"),
            "failure_reason must report expected and observed text: {reason}"
        );
        assert!(
            snap.screenshot_paths
                .iter()
                .any(|p| p.ends_with("/step-01-failed.png")),
            "expected step-01-failed.png in {:?}",
            snap.screenshot_paths
        );
        let failed_shot = snap
            .screenshot_paths
            .iter()
            .find(|p| p.ends_with("/step-01-failed.png"))
            .unwrap();
        assert!(fs::read(failed_shot)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[tokio::test]
    async fn tc39_03_pre_dispatch_step_validation_and_post_click_external_url_escape() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // (a) Invalid steps rejected synchronously with ContractViolation & 0 job dirs created
        let invalid_cases: Vec<(AppRuntimeKind, Vec<ProbeActionStep>)> = vec![
            (
                AppRuntimeKind::Cli,
                vec![ProbeActionStep {
                    label: Some("ok".into()),
                    ..make_step(ProbeActionKind::Screenshot)
                }],
            ),
            (
                AppRuntimeKind::Web,
                vec![ProbeActionStep {
                    selector: Some("   ".into()),
                    ..make_step(ProbeActionKind::Click)
                }],
            ),
            (
                AppRuntimeKind::Web,
                vec![ProbeActionStep {
                    route: Some("https://evil.example.com".into()),
                    ..make_step(ProbeActionKind::Navigate)
                }],
            ),
            (
                AppRuntimeKind::Web,
                vec![ProbeActionStep {
                    label: Some("../x".into()),
                    ..make_step(ProbeActionKind::Screenshot)
                }],
            ),
            (
                AppRuntimeKind::Web,
                vec![ProbeActionStep {
                    timeout_ms: Some(99_999),
                    ..make_step(ProbeActionKind::SleepMs)
                }],
            ),
        ];

        for (idx, (rt, steps)) in invalid_cases.into_iter().enumerate() {
            let res = verifier
                .dispatch_probe(IntegrationProbeSpec {
                    worktree: fixture.worktree_context(),
                    runtime_kind: rt,
                    start_command: None,
                    target_url_or_entry: Some("http://127.0.0.1:8080".into()),
                    routes_or_scenarios: vec![],
                    steps,
                    headless: None,
                    instances: None,
                    capture_screenshots: false,
                    fail_on_console_error: true,
                    timeout_seconds: 15,
                })
                .await;
            assert!(
                matches!(res, Err(SplitFlowError::ContractViolation(_))),
                "invalid step case #{idx} must fail with ContractViolation, got {res:?}"
            );
        }
        assert!(
            fs::read_dir(state_tmp.path()).unwrap().next().is_none(),
            "rejected step specs must create 0 job dirs"
        );

        // (b) Post-click external URL escape intercepted via window.location.href & Page.frameNavigated
        let (port, _, _, _, _srv) =
            start_interactive_mock_cdp_server(InteractiveMockCdpBehavior {
                assert_text_actual: None,
                assert_text_matches: true,
                click_redirects_to: Some("https://evil.example.com/phish".into()),
                emit_frame_navigated_on_click: Some("https://evil.example.com/phish".into()),
                ..Default::default()
            })
            .await;

        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{port}/devtools/page/1")),
                routes_or_scenarios: vec![],
                steps: vec![ProbeActionStep {
                    selector: Some("a.phish".into()),
                    ..make_step(ProbeActionKind::Click)
                }],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .expect("dispatch click escape probe");

        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(snap.status, JobStatus::Failed);
        assert_eq!(snap.metadata.get("failed_step_index"), Some(&json!(0)));
        let reason = snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            reason.contains("non-loopback") || reason.contains("evil.example.com"),
            "expected loopback/origin violation in failure_reason, got '{reason}'"
        );
    }

    fn run_node_js_json(script: &str) -> Option<Value> {
        match StdCommand::new("node").arg("-e").arg(script).output() {
            Ok(out) => {
                assert!(
                    out.status.success(),
                    "node helper check failed: stdout={}, stderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let parsed: Value = serde_json::from_slice(&out.stdout)
                    .expect("parse JSON output from node helper check");
                Some(parsed)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => panic!("failed to execute node: {err}"),
        }
    }

    #[tokio::test]
    async fn tc39_04_focus_element_rejects_disabled_unfocused_and_press_key_times_out_with_reason() {
        let js = cdp_client::JS_FOCUS_ELEMENT;
        let disabled_pos = js
            .find("if (isDisabled) return { ok: false, reason: 'disabled' };")
            .expect("JS_FOCUS_ELEMENT must reject disabled elements");
        assert!(
            js.contains("el.matches(':disabled')"),
            "JS_FOCUS_ELEMENT must check inherited :disabled via matches(':disabled')"
        );
        let focus_pos = js
            .find("if (typeof el.focus === 'function')")
            .expect("JS_FOCUS_ELEMENT must invoke el.focus()");
        let root_pos = js
            .find("getRootNode")
            .expect("JS_FOCUS_ELEMENT must check getRootNode()");
        let active_pos = js
            .find("activeElement")
            .expect("JS_FOCUS_ELEMENT must check activeElement");
        let not_focused_pos = js
            .find("reason: 'not_focused'")
            .expect("JS_FOCUS_ELEMENT must return reason 'not_focused'");
        let ok_pos = js
            .find("return { ok: true };")
            .expect("JS_FOCUS_ELEMENT must return ok: true");
        assert!(
            disabled_pos < focus_pos,
            "disabled check must happen before el.focus()"
        );
        assert!(
            focus_pos < root_pos && root_pos < active_pos && active_pos < not_focused_pos && not_focused_pos < ok_pos,
            "focus verification must occur after el.focus() and before returning ok: true"
        );

        // Execute JS_FOCUS_ELEMENT in Node when available to verify runtime DOM semantics.
        let harness = format!(
            r#"
const focusFn = ({js});
globalThis.window = {{
  getComputedStyle: () => ({{ display: 'block', visibility: 'visible', opacity: '1' }})
}};
const visibleMetrics = {{
  getBoundingClientRect: () => ({{ width: 100, height: 24 }}),
  getClientRects: () => [{{ width: 100, height: 24 }}],
}};

let disabledFocusCalled = false;
const disabledEl = {{
  ...visibleMetrics,
  disabled: true,
  focus() {{ disabledFocusCalled = true; document.activeElement = disabledEl; }},
  getRootNode() {{ return document; }},
}};

const nonFocusableDiv = {{
  ...visibleMetrics,
  disabled: false,
  focus() {{ /* non-focusable element does not become activeElement */ }},
  getRootNode() {{ return document; }},
}};

const focusableInput = {{
  ...visibleMetrics,
  disabled: false,
  focus() {{ document.activeElement = focusableInput; }},
  getRootNode() {{ return document; }},
}};

const shadowRoot = {{ activeElement: null }};
const shadowHost = {{}};
const shadowInput = {{
  ...visibleMetrics,
  disabled: false,
  focus() {{ shadowRoot.activeElement = shadowInput; document.activeElement = shadowHost; }},
  getRootNode() {{ return shadowRoot; }},
}};

const elements = {{
  '#disabled': disabledEl,
  '#non-focusable': nonFocusableDiv,
  '#focusable': focusableInput,
  '#shadow': shadowInput,
}};
globalThis.document = {{
  activeElement: null,
  querySelector: (sel) => elements[sel] ?? null,
}};

const out = {{
  disabled: focusFn('#disabled'),
  disabledFocusCalled,
  unfocused: focusFn('#non-focusable'),
  focusedLight: focusFn('#focusable'),
  focusedShadow: focusFn('#shadow'),
}};
process.stdout.write(JSON.stringify(out));
"#
        );
        if let Some(out) = run_node_js_json(&harness) {
            assert_eq!(out["disabled"], json!({ "ok": false, "reason": "disabled" }));
            assert_eq!(out["disabledFocusCalled"], json!(false));
            assert_eq!(
                out["unfocused"],
                json!({ "ok": false, "reason": "not_focused" })
            );
            assert_eq!(out["focusedLight"], json!({ "ok": true }));
            assert_eq!(out["focusedShadow"], json!({ "ok": true }));
        }

        // Verify CdpSession::press_key fails with timeout + last_reason and never dispatches key events.
        for expected_reason in ["disabled", "not_focused"] {
            let (port, call_fn_calls, key_calls, _released, _srv) =
                start_interactive_mock_cdp_server(InteractiveMockCdpBehavior {
                    focus_fail_reason: Some(expected_reason.into()),
                    ..Default::default()
                })
                .await;

            let ws_url = url::Url::parse(&format!("ws://127.0.0.1:{port}/devtools/page/1")).unwrap();
            let session = CdpSession::connect(&ws_url, Duration::from_secs(2))
                .await
                .expect("connect mock cdp session");

            let err = session
                .press_key(Some("#target"), "Enter", Duration::from_millis(120))
                .await
                .expect_err("press_key must fail when focus is not acquired");
            let msg = err.to_string();
            assert!(
                msg.contains("press_key focus failed on '#target'")
                    && msg.contains(&format!("last_reason={expected_reason}")),
                "unexpected press_key error message: {msg}"
            );
            assert!(
                key_calls.lock().unwrap().is_empty(),
                "Input.dispatchKeyEvent must not be sent when focus fails ({expected_reason})"
            );

            let calls = call_fn_calls.lock().unwrap().clone();
            assert!(!calls.is_empty(), "expected JS_FOCUS_ELEMENT call");
            assert_eq!(
                calls[0]["functionDeclaration"].as_str(),
                Some(cdp_client::JS_FOCUS_ELEMENT)
            );
            assert_eq!(calls[0]["arguments"][0]["value"], json!("#target"));
        }
    }

    #[tokio::test]
    async fn tc39_05_assert_text_prefers_form_control_value_over_inner_text() {
        let js = cdp_client::JS_ASSERT_TEXT;
        assert!(
            js.contains("typeof HTMLInputElement !== 'undefined' && el instanceof HTMLInputElement"),
            "JS_ASSERT_TEXT must guard HTMLInputElement instanceof"
        );
        assert!(
            js.contains("typeof HTMLTextAreaElement !== 'undefined' && el instanceof HTMLTextAreaElement"),
            "JS_ASSERT_TEXT must guard HTMLTextAreaElement instanceof"
        );
        assert!(
            js.contains("typeof HTMLSelectElement !== 'undefined' && el instanceof HTMLSelectElement"),
            "JS_ASSERT_TEXT must guard HTMLSelectElement instanceof"
        );
        let value_pos = js
            .find("el.value ?? ''")
            .expect("JS_ASSERT_TEXT must read el.value ?? '' for form controls");
        let text_pos = js
            .find("el.innerText ?? el.textContent ?? ''")
            .expect("JS_ASSERT_TEXT must fall back to innerText ?? textContent ?? ''");
        assert!(
            value_pos < text_pos,
            "JS_ASSERT_TEXT must check form control .value before innerText/textContent"
        );
        assert!(
            js.contains("actual.includes(expected)"),
            "JS_ASSERT_TEXT must keep actual.includes(expected)"
        );

        // Execute JS_ASSERT_TEXT in Node when available to verify form control vs non-form behavior.
        let harness = format!(
            r#"
const assertTextFn = ({js});
class HTMLInputElement {{
  constructor(value, innerText, textContent) {{
    this.value = value;
    this.innerText = innerText;
    this.textContent = textContent;
  }}
}}
class HTMLTextAreaElement {{
  constructor(value, innerText, textContent) {{
    this.value = value;
    this.innerText = innerText;
    this.textContent = textContent;
  }}
}}
class HTMLSelectElement {{
  constructor(value, innerText, textContent) {{
    this.value = value;
    this.innerText = innerText;
    this.textContent = textContent;
  }}
}}
globalThis.HTMLInputElement = HTMLInputElement;
globalThis.HTMLTextAreaElement = HTMLTextAreaElement;
globalThis.HTMLSelectElement = HTMLSelectElement;

const elements = {{
  '#email': new HTMLInputElement('alice@example.com', '', ''),
  '#notes': new HTMLTextAreaElement('updated-body', '', 'stale-default'),
  '#plan': new HTMLSelectElement('pro_tier', 'Free\nPro Tier', 'Free Pro Tier'),
  '#badge': {{ innerText: 'Visible label', textContent: 'Fallback label', value: 'ignored-prop' }},
  '#svg-text': {{ innerText: undefined, textContent: 'SVG content' }},
}};
globalThis.document = {{
  querySelector: (sel) => elements[sel] ?? null,
}};

const out = {{
  inputMatch: assertTextFn('#email', 'alice@example.com'),
  textareaMatch: assertTextFn('#notes', 'updated-body'),
  textareaNoStale: assertTextFn('#notes', 'stale-default'),
  selectMatch: assertTextFn('#plan', 'pro_tier'),
  selectNoOptionText: assertTextFn('#plan', 'Free'),
  divInnerText: assertTextFn('#badge', 'Visible label'),
  svgTextContent: assertTextFn('#svg-text', 'SVG content'),
  missing: assertTextFn('#nope', 'anything'),
}};
process.stdout.write(JSON.stringify(out));
"#
        );
        if let Some(out) = run_node_js_json(&harness) {
            assert_eq!(
                out["inputMatch"],
                json!({ "found": true, "matched": true, "actual": "alice@example.com" })
            );
            assert_eq!(
                out["textareaMatch"],
                json!({ "found": true, "matched": true, "actual": "updated-body" })
            );
            assert_eq!(
                out["textareaNoStale"],
                json!({ "found": true, "matched": false, "actual": "updated-body" })
            );
            assert_eq!(
                out["selectMatch"],
                json!({ "found": true, "matched": true, "actual": "pro_tier" })
            );
            assert_eq!(
                out["selectNoOptionText"],
                json!({ "found": true, "matched": false, "actual": "pro_tier" })
            );
            assert_eq!(
                out["divInnerText"],
                json!({ "found": true, "matched": true, "actual": "Visible label" })
            );
            assert_eq!(
                out["svgTextContent"],
                json!({ "found": true, "matched": true, "actual": "SVG content" })
            );
            assert_eq!(
                out["missing"],
                json!({ "found": false, "matched": false, "actual": "" })
            );
        }

        // Verify CdpSession::assert_text sends JS_ASSERT_TEXT via Runtime.callFunctionOn.
        let (port, call_fn_calls, _key_calls, _released, _srv) =
            start_interactive_mock_cdp_server(InteractiveMockCdpBehavior {
                assert_text_actual: Some("alice@example.com".into()),
                assert_text_matches: true,
                ..Default::default()
            })
            .await;

        let ws_url = url::Url::parse(&format!("ws://127.0.0.1:{port}/devtools/page/1")).unwrap();
        let session = CdpSession::connect(&ws_url, Duration::from_secs(2))
            .await
            .expect("connect mock cdp session");

        session
            .assert_text("#email", "alice@example.com", Duration::from_millis(200))
            .await
            .expect("assert_text should succeed");

        let calls = call_fn_calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]["functionDeclaration"].as_str(),
            Some(cdp_client::JS_ASSERT_TEXT)
        );
        assert_eq!(calls[0]["arguments"][0]["value"], json!("#email"));
        assert_eq!(calls[0]["arguments"][1]["value"], json!("alice@example.com"));
    }

    #[test]
    fn tc39_06_fill_element_rejects_non_editable_targets() {
        let js = cdp_client::JS_FILL_ELEMENT;
        assert!(
            js.contains("el.isContentEditable === true"),
            "JS_FILL_ELEMENT must strictly check el.isContentEditable === true"
        );
        assert!(
            !js.contains("hasAttribute('contenteditable')")
                && !js.contains("hasAttribute(\"contenteditable\")"),
            "JS_FILL_ELEMENT must NOT treat hasAttribute('contenteditable') blindly as editable"
        );
        assert!(
            js.contains("reason: 'not_editable'"),
            "JS_FILL_ELEMENT must reject non-editable targets with reason 'not_editable'"
        );
        assert!(
            js.contains("typeof HTMLInputElement !== 'undefined' && el instanceof HTMLInputElement"),
            "JS_FILL_ELEMENT must guard HTMLInputElement instanceof"
        );
        assert!(
            js.contains("typeof HTMLTextAreaElement !== 'undefined' && el instanceof HTMLTextAreaElement"),
            "JS_FILL_ELEMENT must guard HTMLTextAreaElement instanceof"
        );
        assert!(
            js.contains("typeof HTMLSelectElement !== 'undefined' && el instanceof HTMLSelectElement"),
            "JS_FILL_ELEMENT must guard HTMLSelectElement instanceof"
        );

        let harness = format!(
            r#"
const fillFn = ({js});
globalThis.window = {{
  getComputedStyle: () => ({{ display: 'block', visibility: 'visible', opacity: '1' }}),
}};
const visibleMetrics = {{
  getBoundingClientRect: () => ({{ width: 120, height: 28 }}),
  getClientRects: () => [{{ width: 120, height: 28 }}],
}};

let inputProtoSetterCalled = false;
class HTMLInputElement {{
  constructor(initial) {{
    Object.assign(this, visibleMetrics);
    this._val = initial;
    this.events = [];
    this.focused = false;
  }}
  focus() {{ this.focused = true; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
  get value() {{ return this._val; }}
  set value(v) {{ inputProtoSetterCalled = true; this._val = v; }}
}}

class HTMLTextAreaElement {{
  constructor(initial) {{
    Object.assign(this, visibleMetrics);
    this.value = initial;
    this.events = [];
    this.focused = false;
  }}
  focus() {{ this.focused = true; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
}}

class HTMLSelectElement {{
  constructor(initial) {{
    Object.assign(this, visibleMetrics);
    this._val = initial;
    this.events = [];
    this.focused = false;
  }}
  focus() {{ this.focused = true; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
  get value() {{ return this._val; }}
  set value(v) {{ this._val = v; }}
}}

globalThis.HTMLInputElement = HTMLInputElement;
globalThis.HTMLTextAreaElement = HTMLTextAreaElement;
globalThis.HTMLSelectElement = HTMLSelectElement;

const plainDiv = {{
  ...visibleMetrics,
  isContentEditable: false,
  textContent: 'original-div',
  events: [],
  focused: false,
  hasAttribute: () => false,
  focus() {{ this.focused = true; }},
  dispatchEvent(ev) {{ this.events.push(ev.type); }},
}};

const contentEditableFalseDiv = {{
  ...visibleMetrics,
  isContentEditable: false,
  textContent: 'readonly-ce',
  events: [],
  focused: false,
  hasAttribute: (attr) => attr === 'contenteditable',
  focus() {{ this.focused = true; }},
  dispatchEvent(ev) {{ this.events.push(ev.type); }},
}};

const contentEditableTrueDiv = {{
  ...visibleMetrics,
  isContentEditable: true,
  textContent: 'old-ce',
  events: [],
  focused: false,
  hasAttribute: (attr) => attr === 'contenteditable',
  focus() {{ this.focused = true; }},
  dispatchEvent(ev) {{ this.events.push(ev.type); }},
}};

const inputEl = new HTMLInputElement('old-in');
const textareaEl = new HTMLTextAreaElement('old-ta');
const selectEl = new HTMLSelectElement('a');

const elements = {{
  '#plain': plainDiv,
  '#ce-false': contentEditableFalseDiv,
  '#ce-true': contentEditableTrueDiv,
  '#input': inputEl,
  '#textarea': textareaEl,
  '#select': selectEl,
}};
globalThis.document = {{
  querySelector: (sel) => elements[sel] ?? null,
}};

const out = {{
  plainRes: fillFn('#plain', 'mutated'),
  plainState: {{
    textContent: plainDiv.textContent,
    hasValue: 'value' in plainDiv,
    focused: plainDiv.focused,
    events: plainDiv.events,
  }},
  ceFalseRes: fillFn('#ce-false', 'mutated'),
  ceFalseState: {{
    textContent: contentEditableFalseDiv.textContent,
    hasValue: 'value' in contentEditableFalseDiv,
    focused: contentEditableFalseDiv.focused,
    events: contentEditableFalseDiv.events,
  }},
  ceTrueRes: fillFn('#ce-true', 'new-ce'),
  ceTrueState: {{
    textContent: contentEditableTrueDiv.textContent,
    focused: contentEditableTrueDiv.focused,
    events: contentEditableTrueDiv.events,
  }},
  inputRes: fillFn('#input', 'new-in'),
  inputState: {{
    value: inputEl.value,
    protoSetterCalled: inputProtoSetterCalled,
    focused: inputEl.focused,
    events: inputEl.events,
  }},
  textareaRes: fillFn('#textarea', 'new-ta'),
  textareaState: {{
    value: textareaEl.value,
    focused: textareaEl.focused,
    events: textareaEl.events,
  }},
  selectRes: fillFn('#select', 'b'),
  selectState: {{
    value: selectEl.value,
    focused: selectEl.focused,
    events: selectEl.events,
  }},
}};
process.stdout.write(JSON.stringify(out));
"#
        );

        if let Some(out) = run_node_js_json(&harness) {
            assert_eq!(
                out["plainRes"],
                json!({ "ok": false, "reason": "not_editable" })
            );
            assert_eq!(
                out["plainState"],
                json!({ "textContent": "original-div", "hasValue": false, "focused": false, "events": [] })
            );
            assert_eq!(
                out["ceFalseRes"],
                json!({ "ok": false, "reason": "not_editable" })
            );
            assert_eq!(
                out["ceFalseState"],
                json!({ "textContent": "readonly-ce", "hasValue": false, "focused": false, "events": [] })
            );
            assert_eq!(out["ceTrueRes"], json!({ "ok": true }));
            assert_eq!(
                out["ceTrueState"],
                json!({ "textContent": "new-ce", "focused": true, "events": ["input", "change"] })
            );
            assert_eq!(out["inputRes"], json!({ "ok": true }));
            assert_eq!(
                out["inputState"],
                json!({ "value": "new-in", "protoSetterCalled": true, "focused": true, "events": ["input", "change"] })
            );
            assert_eq!(out["textareaRes"], json!({ "ok": true }));
            assert_eq!(
                out["textareaState"],
                json!({ "value": "new-ta", "focused": true, "events": ["input", "change"] })
            );
            assert_eq!(out["selectRes"], json!({ "ok": true }));
            assert_eq!(
                out["selectState"],
                json!({ "value": "b", "focused": true, "events": ["input", "change"] })
            );
        }
    }

    #[test]
    fn tc39_07_dom_helpers_check_ancestor_visibility_and_inherited_disabled() {
        let all_visibility_helpers = [
            ("JS_CHECK_VISIBLE", cdp_client::JS_CHECK_VISIBLE),
            ("JS_CLICK_ELEMENT", cdp_client::JS_CLICK_ELEMENT),
            ("JS_FILL_ELEMENT", cdp_client::JS_FILL_ELEMENT),
            ("JS_FOCUS_ELEMENT", cdp_client::JS_FOCUS_ELEMENT),
        ];

        for (name, js) in all_visibility_helpers {
            assert!(
                js.contains("for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement)"),
                "{name} must walk every ancestor via cur.parentElement"
            );
            assert!(
                js.contains("curStyle.display !== 'none' && parseFloat(curStyle.opacity) > 0"),
                "{name} must reject any ancestor with display: none or opacity <= 0"
            );
            assert!(
                js.contains("style.visibility !== 'hidden'"),
                "{name} must check el's own visibility !== 'hidden'"
            );
            assert!(
                js.contains("(rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0)"),
                "{name} must check non-empty bounding/client rects"
            );
        }

        let interactive_helpers = [
            ("JS_CLICK_ELEMENT", cdp_client::JS_CLICK_ELEMENT),
            ("JS_FILL_ELEMENT", cdp_client::JS_FILL_ELEMENT),
            ("JS_FOCUS_ELEMENT", cdp_client::JS_FOCUS_ELEMENT),
        ];

        for (name, js) in interactive_helpers {
            assert!(
                js.contains("Boolean(el.disabled) || (typeof el.matches === 'function' && el.matches(':disabled'))"),
                "{name} must check inherited disabled state via matches(':disabled')"
            );
            assert!(
                js.contains("if (isDisabled) return { ok: false, reason: 'disabled' };"),
                "{name} must return reason 'disabled' when isDisabled is true"
            );
        }

        // Execute all four JS helpers in Node when available to verify ancestor opacity/display
        // and inherited <fieldset disabled> semantics end-to-end.
        let harness = format!(
            r#"
const checkVisibleFn = ({check_visible});
const clickFn = ({click_el});
const fillFn = ({fill_el});
const focusFn = ({focus_el});

const styles = new Map();
globalThis.window = {{
  getComputedStyle: (node) => styles.get(node) ?? ({{ display: 'block', visibility: 'visible', opacity: '1' }}),
}};

class HTMLInputElement {{
  constructor(opts) {{
    this.nodeType = 1;
    this.parentElement = opts.parentElement ?? null;
    this.disabled = opts.disabled ?? false;
    this._matchesDisabled = opts.matchesDisabled ?? false;
    this._val = opts.value ?? '';
    this.clicked = false;
    this.focused = false;
    this.events = [];
  }}
  getBoundingClientRect() {{ return {{ width: 120, height: 28 }}; }}
  getClientRects() {{ return [{{ width: 120, height: 28 }}]; }}
  matches(sel) {{ return sel === ':disabled' ? this._matchesDisabled : false; }}
  scrollIntoView() {{}}
  focus() {{ this.focused = true; document.activeElement = this; }}
  click() {{ this.clicked = true; }}
  getRootNode() {{ return document; }}
  dispatchEvent(ev) {{ this.events.push(ev.type); }}
  get value() {{ return this._val; }}
  set value(v) {{ this._val = v; }}
}}
globalThis.HTMLInputElement = HTMLInputElement;

const visibleAncestor = {{ nodeType: 1, parentElement: null }};
styles.set(visibleAncestor, {{ display: 'block', visibility: 'visible', opacity: '1' }});

const zeroOpacityAncestor = {{ nodeType: 1, parentElement: visibleAncestor }};
styles.set(zeroOpacityAncestor, {{ display: 'block', visibility: 'visible', opacity: '0' }});

const displayNoneAncestor = {{ nodeType: 1, parentElement: visibleAncestor }};
styles.set(displayNoneAncestor, {{ display: 'none', visibility: 'visible', opacity: '1' }});

const underZeroOpacity = new HTMLInputElement({{ parentElement: zeroOpacityAncestor }});
const underDisplayNone = new HTMLInputElement({{ parentElement: displayNoneAncestor }});
const underDisabledFieldset = new HTMLInputElement({{
  parentElement: visibleAncestor,
  disabled: false,
  matchesDisabled: true,
  value: 'initial',
}});
const healthyInput = new HTMLInputElement({{
  parentElement: visibleAncestor,
  disabled: false,
  matchesDisabled: false,
  value: 'initial',
}});

const elements = {{
  '#zero-opacity-child': underZeroOpacity,
  '#display-none-child': underDisplayNone,
  '#fieldset-disabled-child': underDisabledFieldset,
  '#healthy-input': healthyInput,
}};
globalThis.document = {{
  activeElement: null,
  querySelector: (sel) => elements[sel] ?? null,
}};

const out = {{
  visZeroOpacity: checkVisibleFn('#zero-opacity-child'),
  clickZeroOpacity: clickFn('#zero-opacity-child'),
  fillZeroOpacity: fillFn('#zero-opacity-child', 'x'),
  focusZeroOpacity: focusFn('#zero-opacity-child'),
  visDisplayNone: checkVisibleFn('#display-none-child'),
  clickDisplayNone: clickFn('#display-none-child'),
  fillDisplayNone: fillFn('#display-none-child', 'x'),
  focusDisplayNone: focusFn('#display-none-child'),
  clickFieldsetDisabled: clickFn('#fieldset-disabled-child'),
  fillFieldsetDisabled: fillFn('#fieldset-disabled-child', 'mutated'),
  focusFieldsetDisabled: focusFn('#fieldset-disabled-child'),
  fieldsetSideEffects: {{
    clicked: underDisabledFieldset.clicked,
    focused: underDisabledFieldset.focused,
    value: underDisabledFieldset.value,
    events: underDisabledFieldset.events,
  }},
  visHealthy: checkVisibleFn('#healthy-input'),
  clickHealthy: clickFn('#healthy-input'),
  fillHealthy: fillFn('#healthy-input', 'updated'),
  focusHealthy: focusFn('#healthy-input'),
}};
process.stdout.write(JSON.stringify(out));
"#,
            check_visible = cdp_client::JS_CHECK_VISIBLE,
            click_el = cdp_client::JS_CLICK_ELEMENT,
            fill_el = cdp_client::JS_FILL_ELEMENT,
            focus_el = cdp_client::JS_FOCUS_ELEMENT,
        );

        if let Some(out) = run_node_js_json(&harness) {
            assert_eq!(out["visZeroOpacity"], json!({ "found": true, "visible": false }));
            assert_eq!(out["clickZeroOpacity"], json!({ "ok": false, "reason": "not_visible" }));
            assert_eq!(out["fillZeroOpacity"], json!({ "ok": false, "reason": "not_visible" }));
            assert_eq!(out["focusZeroOpacity"], json!({ "ok": false, "reason": "not_visible" }));

            assert_eq!(out["visDisplayNone"], json!({ "found": true, "visible": false }));
            assert_eq!(out["clickDisplayNone"], json!({ "ok": false, "reason": "not_visible" }));
            assert_eq!(out["fillDisplayNone"], json!({ "ok": false, "reason": "not_visible" }));
            assert_eq!(out["focusDisplayNone"], json!({ "ok": false, "reason": "not_visible" }));

            assert_eq!(out["clickFieldsetDisabled"], json!({ "ok": false, "reason": "disabled" }));
            assert_eq!(out["fillFieldsetDisabled"], json!({ "ok": false, "reason": "disabled" }));
            assert_eq!(out["focusFieldsetDisabled"], json!({ "ok": false, "reason": "disabled" }));
            assert_eq!(
                out["fieldsetSideEffects"],
                json!({ "clicked": false, "focused": false, "value": "initial", "events": [] })
            );

            assert_eq!(out["visHealthy"], json!({ "found": true, "visible": true }));
            assert_eq!(out["clickHealthy"], json!({ "ok": true }));
            assert_eq!(out["fillHealthy"], json!({ "ok": true }));
            assert_eq!(out["focusHealthy"], json!({ "ok": true }));
        }
    }

    #[derive(Clone)]
    struct MockTauriDriverState {
        health_payload: Value,
        active_window: Arc<Mutex<String>>,
        exec_calls: Arc<Mutex<Vec<Value>>>,
        screenshot_windows: Arc<Mutex<Vec<String>>>,
        return_raw_png: bool,
    }

    async fn start_mock_tauri_driver(
        health_payload: Value,
        initial_window: &str,
        return_raw_png: bool,
    ) -> (
        u16,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock tauri driver");
        let port = listener.local_addr().unwrap().port();
        let exec_calls = Arc::new(Mutex::new(Vec::new()));
        let screenshot_windows = Arc::new(Mutex::new(Vec::new()));
        let state = MockTauriDriverState {
            health_payload,
            active_window: Arc::new(Mutex::new(initial_window.to_string())),
            exec_calls: Arc::clone(&exec_calls),
            screenshot_windows: Arc::clone(&screenshot_windows),
            return_raw_png,
        };

        let app = Router::new()
            .route("/__splitflow/v1/health", get(mock_tauri_health))
            .route("/__splitflow/v1/exec", post(mock_tauri_exec))
            .route("/__splitflow/v1/screenshot", get(mock_tauri_screenshot))
            .with_state(state);

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (port, exec_calls, screenshot_windows, handle)
    }

    async fn mock_tauri_health(State(state): State<MockTauriDriverState>) -> Json<Value> {
        Json(state.health_payload.clone())
    }

    async fn mock_tauri_exec(
        State(state): State<MockTauriDriverState>,
        Json(payload): Json<Value>,
    ) -> Json<Value> {
        state.exec_calls.lock().unwrap().push(payload.clone());
        let op = payload.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "switch_window" => {
                let target = payload
                    .get("target")
                    .and_then(Value::as_str)
                    .unwrap_or("main")
                    .to_string();
                *state.active_window.lock().unwrap() = target.clone();
                let href = if target == "splash" {
                    "tauri://localhost/splash.html"
                } else {
                    "tauri://localhost/index.html"
                };
                Json(json!({
                    "ok": true,
                    "value": true,
                    "active_window": target,
                    "location_href": href,
                    "uncaught_exceptions": [],
                    "console_errors": []
                }))
            }
            "call_fn" => {
                let fn_decl = payload.get("fn_decl").and_then(Value::as_str).unwrap_or("");
                let active = state.active_window.lock().unwrap().clone();
                let value = if fn_decl == cdp_client::JS_ASSERT_EVAL {
                    json!({ "ok": true, "actual": "true" })
                } else if fn_decl == cdp_client::JS_DRAG_ELEMENT {
                    let args = payload.get("args").and_then(Value::as_array);
                    let dx = args
                        .and_then(|a| a.get(1))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let dy = args
                        .and_then(|a| a.get(2))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0);
                    let steps = args
                        .and_then(|a| a.get(3))
                        .and_then(Value::as_u64)
                        .unwrap_or(1);
                    json!({
                        "ok": true,
                        "startX": 100.0,
                        "startY": 100.0,
                        "endX": 100.0 + dx,
                        "endY": 100.0 + dy,
                        "steps": steps
                    })
                } else if fn_decl == cdp_client::JS_CHECK_VISIBLE {
                    json!({ "found": true, "visible": true })
                } else {
                    json!({ "ok": true, "cx": 50.0, "cy": 50.0 })
                };
                Json(json!({
                    "ok": true,
                    "value": value,
                    "active_window": active,
                    "location_href": "tauri://localhost/index.html",
                    "uncaught_exceptions": [],
                    "console_errors": []
                }))
            }
            _ => {
                let active = state.active_window.lock().unwrap().clone();
                Json(json!({
                    "ok": true,
                    "value": true,
                    "active_window": active,
                    "location_href": "tauri://localhost/index.html",
                    "uncaught_exceptions": [],
                    "console_errors": []
                }))
            }
        }
    }

    async fn mock_tauri_screenshot(
        State(state): State<MockTauriDriverState>,
        Query(params): Query<std::collections::HashMap<String, String>>,
    ) -> impl IntoResponse {
        let win = params
            .get("window")
            .cloned()
            .unwrap_or_else(|| state.active_window.lock().unwrap().clone());
        state.screenshot_windows.lock().unwrap().push(win);
        if state.return_raw_png {
            (
                [(axum::http::header::CONTENT_TYPE, "image/png")],
                TINY_PNG_BYTES.to_vec(),
            )
                .into_response()
        } else {
            let b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);
            Json(json!({ "data": b64 })).into_response()
        }
    }

    #[tokio::test]
    async fn tc59_01_tauri_loopback_driver_anti_spoofing_multi_window_and_screenshots() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        // 1) Plain browser binary rejected synchronously on AppRuntimeKind::Tauri with 0 job dirs.
        let bad_cmd_res = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: Some(vec!["google-chrome".into()]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: None,
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await;
        assert!(matches!(bad_cmd_res, Err(SplitFlowError::ContractViolation(_))));
        assert!(
            fs::read_dir(state_tmp.path()).unwrap().next().is_none(),
            "rejected Tauri plain-browser command must create 0 job dirs"
        );

        // 2a) Spoofed loopback server returning {"runtime": "web"} fails closed with anti-spoofing.
        let (spoof_port, _, _, _srv_spoof) = start_mock_tauri_driver(
            json!({
                "runtime": "web",
                "windows": [{ "label": "main", "visible": true }]
            }),
            "main",
            true,
        )
        .await;
        let spoof_job = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{spoof_port}")),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let spoof_snap = wait_for_terminal(&verifier, &spoof_job, Duration::from_secs(10)).await;
        assert_eq!(spoof_snap.status, JobStatus::Failed);
        let spoof_reason = spoof_snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            spoof_reason.contains("anti-spoofing"),
            "expected anti-spoofing in failure_reason, got '{spoof_reason}'"
        );

        // 2b) Inactive bridge (is_tauri_bridge_active: false) fails closed.
        let (inactive_port, _, _, _srv_inactive) = start_mock_tauri_driver(
            json!({
                "runtime": "tauri",
                "is_tauri_bridge_active": false,
                "windows": [{ "label": "main", "visible": true }]
            }),
            "main",
            true,
        )
        .await;
        let inactive_job = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{inactive_port}")),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let inactive_snap =
            wait_for_terminal(&verifier, &inactive_job, Duration::from_secs(10)).await;
        assert_eq!(inactive_snap.status, JobStatus::Failed);
        assert!(inactive_snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("anti-spoofing"));

        // 3) Authentic mock Tauri driver: multi-window switch, assert_eval, drag, dblclick, hover, screenshots.
        let (tauri_port, exec_calls, shot_windows, _srv_ok) = start_mock_tauri_driver(
            json!({
                "runtime": "tauri",
                "is_tauri_bridge_active": true,
                "active_window": "splash",
                "windows": [
                    { "label": "splash", "visible": true, "url": "tauri://localhost/splash.html" },
                    { "label": "main", "visible": false, "url": "tauri://localhost/index.html" }
                ]
            }),
            "splash",
            false,
        )
        .await;

        let steps = vec![
            ProbeActionStep {
                value: Some("splash".into()),
                ..make_step(ProbeActionKind::SwitchWindow)
            },
            ProbeActionStep {
                value: Some("window.__SPLASH_PLAYING__ === true".into()),
                ..make_step(ProbeActionKind::AssertEval)
            },
            ProbeActionStep {
                label: Some("splash".into()),
                ..make_step(ProbeActionKind::Screenshot)
            },
            ProbeActionStep {
                value: Some("main".into()),
                ..make_step(ProbeActionKind::SwitchWindow)
            },
            ProbeActionStep {
                selector: Some("#platter".into()),
                dx: Some(120.0),
                dy: Some(-15.0),
                steps_count: Some(6),
                duration_ms: Some(60),
                ..make_step(ProbeActionKind::Drag)
            },
            ProbeActionStep {
                selector: Some("#eq-hi".into()),
                ..make_step(ProbeActionKind::DblClick)
            },
            ProbeActionStep {
                selector: Some("#cover".into()),
                duration_ms: Some(50),
                ..make_step(ProbeActionKind::Hover)
            },
            ProbeActionStep {
                label: Some("main".into()),
                ..make_step(ProbeActionKind::Screenshot)
            },
        ];

        let ok_job = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{tauri_port}")),
                routes_or_scenarios: vec![],
                steps,
                headless: None,
                instances: None,
                capture_screenshots: true,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();

        let ok_snap = wait_for_terminal(&verifier, &ok_job, Duration::from_secs(10)).await;
        assert_eq!(
            ok_snap.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            ok_snap.metadata
        );
        assert_eq!(ok_snap.metadata.get("headless"), Some(&json!(false)));
        assert_eq!(ok_snap.metadata.get("instances"), Some(&json!(1)));

        // Inspect recorded driver calls.
        let calls = exec_calls.lock().unwrap().clone();
        let switch_targets: Vec<&str> = calls
            .iter()
            .filter(|c| c.get("op").and_then(Value::as_str) == Some("switch_window"))
            .filter_map(|c| c.get("target").and_then(Value::as_str))
            .collect();
        assert_eq!(switch_targets, vec!["splash", "main"]);

        let drag_call = calls
            .iter()
            .find(|c| c.get("fn_decl").and_then(Value::as_str) == Some(cdp_client::JS_DRAG_ELEMENT))
            .expect("recorded drag call");
        assert_eq!(drag_call["window"], json!("main"));
        assert_eq!(drag_call["args"][0], json!("#platter"));
        assert_eq!(drag_call["args"][1], json!(120.0));
        assert_eq!(drag_call["args"][2], json!(-15.0));
        assert_eq!(drag_call["args"][3], json!(6));
        assert_eq!(drag_call["args"][4], json!(60));

        assert!(calls.iter().any(|c| {
            c.get("fn_decl").and_then(Value::as_str) == Some(cdp_client::JS_DBLCLICK_ELEMENT)
                && c["args"][0] == json!("#eq-hi")
        }));
        assert!(calls.iter().any(|c| {
            c.get("fn_decl").and_then(Value::as_str) == Some(cdp_client::JS_HOVER_ELEMENT)
                && c["args"][0] == json!("#cover")
        }));

        // Verify 2 validated 0o600 PNG screenshots targeting splash then main.
        assert_eq!(
            shot_windows.lock().unwrap().clone(),
            vec!["splash".to_string(), "main".to_string()]
        );
        assert_eq!(ok_snap.screenshot_paths.len(), 2);
        assert!(ok_snap.screenshot_paths[0].ends_with("/step-00-splash.png"));
        assert!(ok_snap.screenshot_paths[1].ends_with("/step-01-main.png"));
        for png_path in &ok_snap.screenshot_paths {
            let bytes = fs::read(png_path).expect("read screenshot png");
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(png_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }

        // Verify Tauri origin containment rules.
        let tauri_base = url::Url::parse("tauri://localhost/").unwrap();
        for ok_origin in [
            "tauri://localhost/index.html",
            "http://tauri.localhost/index.html",
            "https://tauri.localhost/index.html",
            "http://127.0.0.1:1420/",
            "http://localhost:1420/",
            "about:blank",
        ] {
            assert!(
                verify_active_location_url(
                    AppRuntimeKind::Tauri,
                    ok_origin,
                    &tauri_base,
                    &fixture.linked_worktree,
                )
                .is_ok(),
                "expected allowed Tauri origin '{ok_origin}'"
            );
        }
        assert!(matches!(
            verify_active_location_url(
                AppRuntimeKind::Tauri,
                "https://evil.example.com/phish",
                &tauri_base,
                &fixture.linked_worktree,
            ),
            Err(SplitFlowError::ContractViolation(_))
        ));

        // Verify default Tauri start_command resolution (`src-tauri/Cargo.toml` and `apps/<pkg>/src-tauri/Cargo.toml`).
        let tauri_resolve_tmp = TempDir::new().unwrap();
        let tauri_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Tauri,
            start_command: None,
            target_url_or_entry: None,
            routes_or_scenarios: vec![],
            steps: vec![],
            headless: None,
            instances: None,
            capture_screenshots: false,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        let empty_probe = launcher::ProbeJsonEntry::default();
        assert_eq!(
            launcher::resolve_start_command(&tauri_spec, &empty_probe, tauri_resolve_tmp.path())
                .unwrap(),
            None
        );
        fs::create_dir_all(tauri_resolve_tmp.path().join("apps/desktop/src-tauri")).unwrap();
        fs::write(
            tauri_resolve_tmp
                .path()
                .join("apps/desktop/src-tauri/Cargo.toml"),
            "[package]\nname = \"desktop\"\n",
        )
        .unwrap();
        assert_eq!(
            launcher::resolve_start_command(&tauri_spec, &empty_probe, tauri_resolve_tmp.path())
                .unwrap(),
            Some(vec![
                "cargo".into(),
                "run".into(),
                "--manifest-path".into(),
                "apps/desktop/src-tauri/Cargo.toml".into(),
            ])
        );
        fs::create_dir_all(tauri_resolve_tmp.path().join("src-tauri")).unwrap();
        fs::write(
            tauri_resolve_tmp.path().join("src-tauri/Cargo.toml"),
            "[package]\nname = \"root-tauri\"\n",
        )
        .unwrap();
        assert_eq!(
            launcher::resolve_start_command(&tauri_spec, &empty_probe, tauri_resolve_tmp.path())
                .unwrap(),
            Some(vec![
                "cargo".into(),
                "run".into(),
                "--manifest-path".into(),
                "src-tauri/Cargo.toml".into(),
            ])
        );

        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc59_02_headless_resolution_gpu_flags_and_macos_lock_preflight() {
        // 1) resolve_effective_headless truth table.
        assert!(!resolve_effective_headless(AppRuntimeKind::Tauri, None));
        assert!(!resolve_effective_headless(AppRuntimeKind::Electron, None));
        assert!(resolve_effective_headless(AppRuntimeKind::Web, None));
        assert!(resolve_effective_headless(AppRuntimeKind::BackendService, None));
        assert!(resolve_effective_headless(AppRuntimeKind::Cli, None));

        assert!(resolve_effective_headless(AppRuntimeKind::Tauri, Some(true)));
        assert!(!resolve_effective_headless(AppRuntimeKind::Tauri, Some(false)));
        assert!(resolve_effective_headless(AppRuntimeKind::Electron, Some(true)));
        assert!(!resolve_effective_headless(AppRuntimeKind::Web, Some(false)));
        assert!(resolve_effective_headless(AppRuntimeKind::Web, Some(true)));
        assert!(resolve_effective_headless(AppRuntimeKind::Cli, Some(false)));
        assert!(resolve_effective_headless(
            AppRuntimeKind::BackendService,
            Some(false)
        ));

        // 2) build_web_chromium_args omits --headless=new and --disable-gpu when headless=false.
        let visible_args = build_web_chromium_args(false, 9222, Path::new("/tmp/sf-profile"));
        assert!(
            !visible_args.iter().any(|a| a.contains("--headless")),
            "visible args must not contain --headless: {visible_args:?}"
        );
        assert!(
            !visible_args.iter().any(|a| a == "--disable-gpu"),
            "visible args must not contain --disable-gpu: {visible_args:?}"
        );
        assert!(
            visible_args.iter().any(|a| a == "--new-window"),
            "visible args must include --new-window: {visible_args:?}"
        );

        let headless_args = build_web_chromium_args(true, 9222, Path::new("/tmp/sf-profile"));
        assert!(headless_args.iter().any(|a| a == "--headless=new"));
        assert!(headless_args.iter().any(|a| a == "--disable-gpu"));
        assert!(!headless_args.iter().any(|a| a == "--new-window"));

        // Verify ioreg plist parser helper.
        assert!(parse_ioreg_screen_locked(
            "<dict><key>CGSSessionScreenIsLocked</key>\n<true/></dict>"
        ));
        assert!(parse_ioreg_screen_locked(
            "<dict><key>IOConsoleLocked</key><true/></dict>"
        ));
        assert!(!parse_ioreg_screen_locked(
            "<dict><key>CGSSessionScreenIsLocked</key><false/></dict>"
        ));

        // 3) Locked desktop with headless=false fails closed immediately; headless=true succeeds.
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let mut cfg =
            CdpVerifierConfig::with_state_dir(state_tmp.path().to_path_buf()).expect("config");
        assert!(
            cfg.desktop_lock_checker.is_none(),
            "with_state_dir MUST leave desktop_lock_checker = None for deterministic tests"
        );
        cfg.post_load_settle = Duration::from_millis(20);
        cfg.kill_grace_period = Duration::from_millis(100);
        cfg.readiness_timeout = Duration::from_secs(5);
        let cfg = cfg.with_desktop_lock_checker(|| Ok(true));
        let verifier = CdpProbeVerifier::new(cfg);

        let (tauri_port, _, _, _srv) = start_mock_tauri_driver(
            json!({
                "runtime": "tauri",
                "is_tauri_bridge_active": true,
                "windows": [{ "label": "main", "visible": true, "url": "tauri://localhost/" }]
            }),
            "main",
            true,
        )
        .await;

        let locked_job = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{tauri_port}")),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(false),
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let locked_snap = wait_for_terminal(&verifier, &locked_job, Duration::from_secs(10)).await;
        assert_eq!(locked_snap.status, JobStatus::Failed);
        let locked_reason = locked_snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            locked_reason.contains("locked"),
            "expected 'locked' in failure_reason, got '{locked_reason}'"
        );

        let headless_job = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{tauri_port}")),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let headless_snap =
            wait_for_terminal(&verifier, &headless_job, Duration::from_secs(10)).await;
        assert_eq!(
            headless_snap.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            headless_snap.metadata
        );
        assert_eq!(headless_snap.metadata.get("headless"), Some(&json!(true)));
    }

    #[derive(Clone)]
    struct MultiWindowMockCdpState {
        port: u16,
        assert_eval_ok: bool,
        assert_eval_observed: String,
        target1_calls: Arc<Mutex<Vec<Value>>>,
        target2_calls: Arc<Mutex<Vec<Value>>>,
        mouse_events: Arc<Mutex<Vec<Value>>>,
    }

    async fn start_multi_window_mock_cdp_server(
        assert_eval_ok: bool,
        assert_eval_observed: &str,
    ) -> (
        u16,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind multi-window mock cdp");
        let port = listener.local_addr().unwrap().port();
        let target1_calls = Arc::new(Mutex::new(Vec::new()));
        let target2_calls = Arc::new(Mutex::new(Vec::new()));
        let mouse_events = Arc::new(Mutex::new(Vec::new()));
        let state = MultiWindowMockCdpState {
            port,
            assert_eval_ok,
            assert_eval_observed: assert_eval_observed.to_string(),
            target1_calls: Arc::clone(&target1_calls),
            target2_calls: Arc::clone(&target2_calls),
            mouse_events: Arc::clone(&mouse_events),
        };

        let app = Router::new()
            .route("/json/list", get(multi_win_json_list))
            .route("/devtools/page/1", get(multi_win_ws_target1))
            .route("/devtools/page/2", get(multi_win_ws_target2))
            .with_state(state);

        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (port, target1_calls, target2_calls, mouse_events, handle)
    }

    async fn multi_win_json_list(State(state): State<MultiWindowMockCdpState>) -> Json<Value> {
        Json(json!([
            {
                "id": "1",
                "type": "page",
                "title": "Splash Window",
                "url": format!("http://127.0.0.1:{}/splash", state.port),
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/1", state.port)
            },
            {
                "id": "2",
                "type": "page",
                "title": "Deck Window",
                "url": format!("http://127.0.0.1:{}/deck", state.port),
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{}/devtools/page/2", state.port)
            }
        ]))
    }

    async fn multi_win_ws_target1(
        ws: WebSocketUpgrade,
        State(state): State<MultiWindowMockCdpState>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_multi_win_socket(socket, state, 1))
    }

    async fn multi_win_ws_target2(
        ws: WebSocketUpgrade,
        State(state): State<MultiWindowMockCdpState>,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_multi_win_socket(socket, state, 2))
    }

    async fn handle_multi_win_socket(
        mut socket: WebSocket,
        state: MultiWindowMockCdpState,
        target_id: u8,
    ) {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);
        let page_href = if target_id == 1 {
            format!("http://127.0.0.1:{}/splash", state.port)
        } else {
            format!("http://127.0.0.1:{}/deck", state.port)
        };

        while let Some(Ok(msg)) = socket.recv().await {
            let WsMessage::Text(text) = msg else {
                continue;
            };
            let Ok(req) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
            let method = req
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

            match method.as_str() {
                "Runtime.enable" | "Log.enable" | "Page.enable" | "Network.enable"
                | "Runtime.releaseObject" => {
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                }
                "Page.navigate" => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "frameId": "F1", "loaderId": "L1" } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "method": "Page.loadEventFired", "params": { "timestamp": 1.0 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Runtime.evaluate" => {
                    let expr = params.get("expression").and_then(Value::as_str).unwrap_or("");
                    let return_by_value = params
                        .get("returnByValue")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    if expr == "globalThis" && !return_by_value {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({
                                    "id": id,
                                    "result": { "result": { "type": "object", "objectId": "obj-1" } }
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                    } else if expr.contains("window.location.href") {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "result": { "value": page_href } } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else {
                        let _ = socket
                            .send(WsMessage::Text(
                                json!({ "id": id, "result": { "result": { "value": true } } })
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
                "Runtime.callFunctionOn" => {
                    if target_id == 1 {
                        state.target1_calls.lock().unwrap().push(params.clone());
                    } else {
                        state.target2_calls.lock().unwrap().push(params.clone());
                    }
                    let decl = params
                        .get("functionDeclaration")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let val = if decl == cdp_client::JS_ASSERT_EVAL {
                        json!({
                            "ok": state.assert_eval_ok,
                            "actual": state.assert_eval_observed
                        })
                    } else if decl == cdp_client::JS_LOCATE_DRAG_START {
                        let args = params.get("arguments").and_then(Value::as_array);
                        let dx = args
                            .and_then(|a| a.get(1))
                            .and_then(|v| v.get("value"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        let dy = args
                            .and_then(|a| a.get(2))
                            .and_then(|v| v.get("value"))
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        json!({
                            "ok": true,
                            "startX": 100.0,
                            "startY": 200.0,
                            "endX": 100.0 + dx,
                            "endY": 200.0 + dy
                        })
                    } else if decl == cdp_client::JS_HOVER_ELEMENT
                        || decl == cdp_client::JS_DBLCLICK_ELEMENT
                    {
                        json!({ "ok": true, "cx": 40.0, "cy": 60.0 })
                    } else {
                        json!({ "ok": true, "found": true, "visible": true })
                    };
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "result": { "value": val } } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                "Input.dispatchMouseEvent" => {
                    state.mouse_events.lock().unwrap().push(params);
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                }
                "Page.captureScreenshot" => {
                    let _ = socket
                        .send(WsMessage::Text(
                            json!({ "id": id, "result": { "data": png_b64 } })
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
                _ => {
                    let _ = socket
                        .send(WsMessage::Text(json!({ "id": id, "result": {} }).to_string().into()))
                        .await;
                }
            }
        }
    }

    #[tokio::test]
    async fn tc59_03_new_step_primitives_js_helpers_and_cdp_execution() {
        // 1) Execute JS_DBLCLICK_ELEMENT, JS_HOVER_ELEMENT, JS_DRAG_ELEMENT, JS_LOCATE_DRAG_START, JS_ASSERT_EVAL in Node.
        let harness = format!(
            r#"
(async () => {{
  const dblclickFn = ({dblclick_js});
  const hoverFn = ({hover_js});
  const dragFn = ({drag_js});
  const locateDragFn = ({locate_drag_js});
  const assertEvalFn = ({assert_eval_js});

  globalThis.window = {{
    __READY__: true,
    __STATE__: 'loading',
    getComputedStyle: (el) => el._style ?? ({{ display: 'block', visibility: 'visible', opacity: '1' }}),
  }};

  class FakeEvent {{
    constructor(type, init = {{}}) {{
      this.type = type;
      Object.assign(this, init);
    }}
  }}
  globalThis.Event = FakeEvent;
  globalThis.MouseEvent = FakeEvent;
  globalThis.PointerEvent = FakeEvent;

  const mkEl = (left, top, width, height) => ({{
    nodeType: 1,
    parentElement: null,
    disabled: false,
    scrolled: false,
    events: [],
    getBoundingClientRect: () => ({{ left, top, width, height }}),
    getClientRects: () => [{{ left, top, width, height }}],
    matches: () => false,
    scrollIntoView() {{ this.scrolled = true; }},
    dispatchEvent(ev) {{
      this.events.push({{
        type: ev.type,
        clientX: ev.clientX,
        clientY: ev.clientY,
        detail: ev.detail ?? null,
        buttons: ev.buttons ?? null,
      }});
    }},
  }});

  const dragEl = mkEl(100, 200, 40, 20);   // center = (120, 210)
  const locateEl = mkEl(100, 200, 40, 20); // center = (120, 210)
  const hiddenParent = {{ nodeType: 1, parentElement: null, _style: {{ display: 'none', visibility: 'visible', opacity: '1' }} }};
  const hiddenChildEl = mkEl(10, 10, 20, 20);
  hiddenChildEl.parentElement = hiddenParent;
  const disabledEl = mkEl(10, 10, 20, 20);
  disabledEl.disabled = true;
  const dblEl = mkEl(10, 20, 60, 40);      // center = (40, 40)
  const hoverEl = mkEl(50, 50, 20, 20);    // center = (60, 60)
  const evalEl = {{ dataset: {{ status: 'playing' }} }};

  const elements = {{
    '#drag': dragEl,
    '#locate-drag': locateEl,
    '#hidden-child': hiddenChildEl,
    '#disabled-drag': disabledEl,
    '#dbl': dblEl,
    '#hover': hoverEl,
    '#deck': evalEl,
  }};
  globalThis.document = {{
    querySelector: (sel) => elements[sel] ?? null,
  }};

  const dragRes = await dragFn('#drag', 50, -25, 5, 0);
  const locateRes = locateDragFn('#locate-drag', 50, -25);
  const locateNotFound = locateDragFn('#missing-drag', 10, 10);
  const locateHidden = locateDragFn('#hidden-child', 10, 10);
  const locateDisabled = locateDragFn('#disabled-drag', 10, 10);
  const dblRes = dblclickFn('#dbl');
  const hoverRes = hoverFn('#hover');
  const evalPass = await assertEvalFn(null, 'window.__READY__ === true');
  const evalElPass = await assertEvalFn('#deck', "el.dataset.status === 'playing'");
  const evalFail = await assertEvalFn(null, "({{ ok: false, actual: window.__STATE__ }})");
  const evalMissing = await assertEvalFn('#missing', 'Boolean(el)');

  process.stdout.write(JSON.stringify({{
    dragRes,
    dragEvents: dragEl.events,
    locateRes,
    locateScrolled: locateEl.scrolled,
    locateEvents: locateEl.events,
    locateNotFound,
    locateHidden,
    locateDisabled,
    dblRes,
    dblEvents: dblEl.events,
    hoverRes,
    hoverEvents: hoverEl.events,
    evalPass,
    evalElPass,
    evalFail,
    evalMissing,
  }}));
}})();
"#,
            dblclick_js = cdp_client::JS_DBLCLICK_ELEMENT,
            hover_js = cdp_client::JS_HOVER_ELEMENT,
            drag_js = cdp_client::JS_DRAG_ELEMENT,
            locate_drag_js = cdp_client::JS_LOCATE_DRAG_START,
            assert_eval_js = cdp_client::JS_ASSERT_EVAL,
        );

        if let Some(out) = run_node_js_json(&harness) {
            assert_eq!(out["dragRes"]["ok"], json!(true));
            assert_eq!(out["dragRes"]["startX"].as_f64(), Some(120.0));
            assert_eq!(out["dragRes"]["startY"].as_f64(), Some(210.0));
            assert_eq!(out["dragRes"]["endX"].as_f64(), Some(170.0));
            assert_eq!(out["dragRes"]["endY"].as_f64(), Some(185.0));

            assert_eq!(out["locateRes"]["ok"], json!(true));
            assert_eq!(out["locateRes"]["startX"].as_f64(), Some(120.0));
            assert_eq!(out["locateRes"]["startY"].as_f64(), Some(210.0));
            assert_eq!(out["locateRes"]["endX"].as_f64(), Some(170.0));
            assert_eq!(out["locateRes"]["endY"].as_f64(), Some(185.0));
            assert_eq!(out["locateScrolled"], json!(true));
            assert_eq!(
                out["locateEvents"].as_array().unwrap().len(),
                0,
                "JS_LOCATE_DRAG_START must NOT dispatch any DOM pointer/mouse events"
            );
            assert_eq!(
                out["locateNotFound"],
                json!({ "ok": false, "reason": "not_found" })
            );
            assert_eq!(
                out["locateHidden"],
                json!({ "ok": false, "reason": "not_visible" })
            );
            assert_eq!(
                out["locateDisabled"],
                json!({ "ok": false, "reason": "disabled" })
            );

            let drag_events = out["dragEvents"].as_array().unwrap();
            let drag_types: Vec<&str> = drag_events
                .iter()
                .map(|e| e["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                drag_types,
                vec![
                    "pointerdown",
                    "mousedown",
                    "pointermove",
                    "mousemove",
                    "pointermove",
                    "mousemove",
                    "pointermove",
                    "mousemove",
                    "pointermove",
                    "mousemove",
                    "pointermove",
                    "mousemove",
                    "pointerup",
                    "mouseup"
                ]
            );
            let last_ev = drag_events.last().unwrap();
            assert_eq!(last_ev["clientX"].as_f64(), Some(170.0));
            assert_eq!(last_ev["clientY"].as_f64(), Some(185.0));

            assert_eq!(out["dblRes"]["ok"], json!(true));
            let dbl_events = out["dblEvents"].as_array().unwrap();
            let dbl_types: Vec<&str> = dbl_events
                .iter()
                .map(|e| e["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                dbl_types,
                vec![
                    "pointerdown",
                    "mousedown",
                    "pointerup",
                    "mouseup",
                    "click",
                    "pointerdown",
                    "mousedown",
                    "pointerup",
                    "mouseup",
                    "click",
                    "dblclick"
                ]
            );
            assert_eq!(dbl_events.last().unwrap()["detail"], json!(2));

            assert_eq!(out["hoverRes"]["ok"], json!(true));
            let hover_types: Vec<&str> = out["hoverEvents"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["type"].as_str().unwrap())
                .collect();
            assert_eq!(
                hover_types,
                vec![
                    "pointerover",
                    "pointerenter",
                    "mouseover",
                    "mouseenter",
                    "pointermove",
                    "mousemove"
                ]
            );

            assert_eq!(out["evalPass"], json!({ "ok": true, "actual": "true" }));
            assert_eq!(out["evalElPass"], json!({ "ok": true, "actual": "true" }));
            assert_eq!(out["evalFail"], json!({ "ok": false, "actual": "loading" }));
            assert_eq!(
                out["evalMissing"],
                json!({ "ok": false, "actual": "selector_not_found" })
            );
        }

        // 2) Mock CDP server: drag, dblclick, hover, passing assert_eval, and switch_window to target #2.
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        let (port_ok, t1_calls, t2_calls, mouse_evs, _srv_ok) =
            start_multi_window_mock_cdp_server(true, "true").await;

        let ok_steps = vec![
            ProbeActionStep {
                selector: Some("#platter".into()),
                dx: Some(50.0),
                dy: Some(-10.0),
                steps_count: Some(5),
                duration_ms: Some(10),
                ..make_step(ProbeActionKind::Drag)
            },
            ProbeActionStep {
                selector: Some("#eq".into()),
                ..make_step(ProbeActionKind::DblClick)
            },
            ProbeActionStep {
                selector: Some("#cover".into()),
                duration_ms: Some(10),
                ..make_step(ProbeActionKind::Hover)
            },
            ProbeActionStep {
                value: Some("window.__READY__ === true".into()),
                ..make_step(ProbeActionKind::AssertEval)
            },
            ProbeActionStep {
                value: Some("Deck Window".into()),
                ..make_step(ProbeActionKind::SwitchWindow)
            },
            ProbeActionStep {
                selector: Some("#deck-play".into()),
                ..make_step(ProbeActionKind::Click)
            },
        ];

        let job_ok = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{port_ok}/devtools/page/1")),
                routes_or_scenarios: vec![],
                steps: ok_steps,
                headless: Some(true),
                instances: None,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_ok = wait_for_terminal(&verifier, &job_ok, Duration::from_secs(10)).await;
        assert_eq!(
            snap_ok.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            snap_ok.metadata
        );

        let m_evs = mouse_evs.lock().unwrap().clone();
        assert_eq!(
            m_evs.len(),
            8,
            "expected 1 mousePressed + 5 drag mouseMoved + 1 mouseReleased + 1 hover mouseMoved, got {m_evs:?}"
        );
        assert_eq!(m_evs[0]["type"], json!("mousePressed"));
        assert_eq!(m_evs[0]["x"].as_f64(), Some(100.0));
        assert_eq!(m_evs[0]["y"].as_f64(), Some(200.0));
        for ev in &m_evs[1..=5] {
            assert_eq!(ev["type"], json!("mouseMoved"));
        }
        assert_eq!(m_evs[5]["x"].as_f64(), Some(150.0));
        assert_eq!(m_evs[5]["y"].as_f64(), Some(190.0));
        assert_eq!(m_evs[6]["type"], json!("mouseReleased"));
        assert_eq!(m_evs[6]["x"].as_f64(), Some(150.0));
        assert_eq!(m_evs[6]["y"].as_f64(), Some(190.0));
        assert_eq!(m_evs[7]["type"], json!("mouseMoved"));

        let t1 = t1_calls.lock().unwrap().clone();
        assert!(
            !t1.is_empty(),
            "expected calls on target #1 before switch_window"
        );
        assert!(
            t1.iter().any(|c| {
                c["functionDeclaration"].as_str() == Some(cdp_client::JS_LOCATE_DRAG_START)
                    && c["arguments"][0]["value"] == json!("#platter")
                    && c["arguments"][1]["value"] == json!(50.0)
                    && c["arguments"][2]["value"] == json!(-10.0)
            }),
            "expected CdpSession::drag_element to call JS_LOCATE_DRAG_START, got {t1:?}"
        );
        assert!(
            !t1.iter()
                .any(|c| c["functionDeclaration"].as_str() == Some(cdp_client::JS_DRAG_ELEMENT)),
            "CdpSession::drag_element must NOT invoke JS_DRAG_ELEMENT (would duplicate drag gesture)"
        );
        let t2 = t2_calls.lock().unwrap().clone();
        assert!(
            t2.iter()
                .any(|c| c["arguments"][0]["value"] == json!("#deck-play")),
            "expected post-switch_window click on target #2 WebSocket, got {t2:?}"
        );

        // 3) Failing assert_eval records failed_step_index, observed value, and step-01-failed.png.
        let (port_fail, _, _, _, _srv_fail) =
            start_multi_window_mock_cdp_server(false, "still_buffering").await;
        let fail_steps = vec![
            ProbeActionStep {
                selector: Some("#deck".into()),
                ..make_step(ProbeActionKind::WaitFor)
            },
            ProbeActionStep {
                value: Some("window.__PLAYING__ === true".into()),
                timeout_ms: Some(150),
                ..make_step(ProbeActionKind::AssertEval)
            },
        ];
        let job_fail = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("ws://127.0.0.1:{port_fail}/devtools/page/1")),
                routes_or_scenarios: vec![],
                steps: fail_steps,
                headless: Some(true),
                instances: None,
                capture_screenshots: true,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap_fail = wait_for_terminal(&verifier, &job_fail, Duration::from_secs(10)).await;
        assert_eq!(snap_fail.status, JobStatus::Failed);
        assert_eq!(snap_fail.metadata.get("failed_step_index"), Some(&json!(1)));
        let fail_reason = snap_fail
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            fail_reason.contains("still_buffering"),
            "expected observed value 'still_buffering' in failure_reason, got '{fail_reason}'"
        );
        assert!(
            snap_fail
                .screenshot_paths
                .iter()
                .any(|p| p.ends_with("/step-01-failed.png")),
            "expected step-01-failed.png in {:?}",
            snap_fail.screenshot_paths
        );
        let shot_path = snap_fail
            .screenshot_paths
            .iter()
            .find(|p| p.ends_with("/step-01-failed.png"))
            .unwrap();
        assert!(fs::read(shot_path)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[tokio::test]
    async fn tc59_04_multi_instance_dual_peer_isolation_and_screenshot_naming() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let witness_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        let mock_script = witness_tmp.path().join("mock_tauri_peer.py");
        let witness_dir = witness_tmp.path().join("witness");
        fs::create_dir_all(&witness_dir).unwrap();

        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);
        fs::write(
            &mock_script,
            format!(
                r#"import base64, http.server, json, os, sys
port = int(os.environ["SPLITFLOW_TAURI_DRIVER_PORT"])
token = os.environ["SPLITFLOW_TAURI_DRIVER_TOKEN"]
inst_idx = os.environ["SPLITFLOW_INSTANCE_INDEX"]
data_dir = os.environ["SPLITFLOW_DATA_DIR"]
witness_dir = sys.argv[1]
png_bytes = base64.b64decode({png_b64:?})
with open(os.path.join(witness_dir, f"inst_{{inst_idx}}.json"), "w") as f:
    json.dump({{"pid": os.getpid(), "inst": inst_idx, "data_dir": data_dir}}, f)

class H(http.server.BaseHTTPRequestHandler):
    def _auth(self):
        if self.headers.get("x-splitflow-token") != token:
            self.send_response(403)
            self.end_headers()
            return False
        return True
    def do_GET(self):
        if not self._auth():
            return
        if self.path.startswith("/__splitflow/v1/health"):
            body = json.dumps({{
                "runtime": "tauri",
                "is_tauri_bridge_active": True,
                "active_window": "main",
                "windows": [{{"label": "main", "visible": True, "url": "tauri://localhost/index.html"}}]
            }}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)
        elif self.path.startswith("/__splitflow/v1/screenshot"):
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.end_headers()
            self.wfile.write(png_bytes)
        else:
            self.send_response(404)
            self.end_headers()
    def do_POST(self):
        if not self._auth():
            return
        length = int(self.headers.get("Content-Length", "0"))
        _ = self.rfile.read(length)
        body = json.dumps({{
            "ok": True,
            "value": {{"ok": True}},
            "active_window": "main",
            "location_href": "tauri://localhost/index.html",
            "uncaught_exceptions": [],
            "console_errors": []
        }}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass

http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
"#
            ),
        )
        .unwrap();

        let steps = vec![
            ProbeActionStep {
                selector: Some("#create-room".into()),
                instance: Some(0),
                ..make_step(ProbeActionKind::Click)
            },
            ProbeActionStep {
                label: Some("host".into()),
                instance: Some(0),
                ..make_step(ProbeActionKind::Screenshot)
            },
            ProbeActionStep {
                selector: Some("#join-room".into()),
                instance: Some(1),
                ..make_step(ProbeActionKind::Click)
            },
            ProbeActionStep {
                label: Some("guest".into()),
                instance: Some(1),
                ..make_step(ProbeActionKind::Screenshot)
            },
        ];

        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Tauri,
                start_command: Some(vec![
                    "python3".into(),
                    mock_script.to_string_lossy().to_string(),
                    witness_dir.to_string_lossy().to_string(),
                ]),
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps,
                headless: Some(true),
                instances: Some(2),
                capture_screenshots: true,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();

        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(
            snap.status,
            JobStatus::Succeeded,
            "metadata={:?} log={:?}",
            snap.metadata,
            snap.log_tail
        );
        assert_eq!(snap.metadata.get("instances"), Some(&json!(2)));

        let w0: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("inst_0.json")).unwrap())
                .unwrap();
        let w1: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("inst_1.json")).unwrap())
                .unwrap();

        assert_eq!(w0["inst"], json!("0"));
        assert_eq!(w1["inst"], json!("1"));
        let dir0 = w0["data_dir"].as_str().unwrap();
        let dir1 = w1["data_dir"].as_str().unwrap();
        assert_ne!(dir0, dir1);
        assert!(dir0.ends_with("/profile-0"), "expected profile-0, got {dir0}");
        assert!(dir1.ends_with("/profile-1"), "expected profile-1, got {dir1}");

        assert_eq!(snap.screenshot_paths.len(), 2);
        assert!(
            snap.screenshot_paths[0].ends_with("/step-01-inst0-host.png"),
            "unexpected screenshot 0: {}",
            snap.screenshot_paths[0]
        );
        assert!(
            snap.screenshot_paths[1].ends_with("/step-03-inst1-guest.png"),
            "unexpected screenshot 1: {}",
            snap.screenshot_paths[1]
        );
        for p in &snap.screenshot_paths {
            assert!(fs::read(p).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        }

        // Both peer process groups are dead and scratch dirs cleaned up.
        assert_process_dead(w0["pid"].as_i64().unwrap() as i32);
        assert_process_dead(w1["pid"].as_i64().unwrap() as i32);
        let job_dir = state_tmp.path().join(&job_id);
        assert!(!job_dir.join("profile-0").exists());
        assert!(!job_dir.join("profile-1").exists());
        assert!(!job_dir.join("tmp-0").exists());
        assert!(!job_dir.join("tmp-1").exists());
        assert_worktree_git_clean(&fixture.linked_worktree);

        // Subcase B: Unit-verify multi-peer Web initialization decision table (`web_peer_needs_initial_load`)
        // and verify `JS_LOCATE_DRAG_START` is side-effect-free.
        assert!(
            cdp_client::JS_LOCATE_DRAG_START.contains("scrollIntoView")
                && cdp_client::JS_LOCATE_DRAG_START.contains(":disabled")
                && !cdp_client::JS_LOCATE_DRAG_START.contains("dispatchEvent"),
            "JS_LOCATE_DRAG_START must mirror visibility/disabled/scroll checks without dispatching DOM events"
        );

        let steps_peer0_click_peer1_click = vec![
            ProbeActionStep {
                selector: Some("#host-btn".into()),
                instance: Some(0),
                ..make_step(ProbeActionKind::Click)
            },
            ProbeActionStep {
                selector: Some("#guest-btn".into()),
                instance: Some(1),
                ..make_step(ProbeActionKind::Click)
            },
        ];
        // When routes_or_scenarios is non-empty: peer 0 already navigated; peer 1 must auto-load last_route_url.
        assert!(!launcher::web_peer_needs_initial_load(
            0,
            true,
            &steps_peer0_click_peer1_click
        ));
        assert!(launcher::web_peer_needs_initial_load(
            1,
            true,
            &steps_peer0_click_peer1_click
        ));
        // When routes_or_scenarios is empty: both targeted peers need initial base_url load.
        assert!(launcher::web_peer_needs_initial_load(
            0,
            false,
            &steps_peer0_click_peer1_click
        ));
        assert!(launcher::web_peer_needs_initial_load(
            1,
            false,
            &steps_peer0_click_peer1_click
        ));

        let steps_peer1_starts_with_nav = vec![
            ProbeActionStep {
                selector: Some("#host-btn".into()),
                instance: Some(0),
                ..make_step(ProbeActionKind::Click)
            },
            ProbeActionStep {
                route: Some("/guest".into()),
                instance: Some(1),
                ..make_step(ProbeActionKind::Navigate)
            },
            ProbeActionStep {
                selector: Some("#guest-btn".into()),
                instance: Some(1),
                ..make_step(ProbeActionKind::Click)
            },
        ];
        assert!(!launcher::web_peer_needs_initial_load(
            1,
            true,
            &steps_peer1_starts_with_nav
        ));
        assert!(!launcher::web_peer_needs_initial_load(
            1,
            false,
            &steps_peer1_starts_with_nav
        ));

        // Untargeted peer 1 must NOT be preloaded needlessly.
        let steps_only_peer0 = vec![ProbeActionStep {
            selector: Some("#host-btn".into()),
            instance: Some(0),
            ..make_step(ProbeActionKind::Click)
        }];
        assert!(!launcher::web_peer_needs_initial_load(
            1,
            true,
            &steps_only_peer0
        ));
        assert!(!launcher::web_peer_needs_initial_load(
            1,
            false,
            &steps_only_peer0
        ));

        // Subcase C: End-to-end multi-instance Web probe with non-empty `routes_or_scenarios`
        // proves peer 1 automatically loads `last_route_url` before its first non-Navigate step.
        let web_witness_dir = witness_tmp.path().join("web_witness");
        fs::create_dir_all(&web_witness_dir).unwrap();
        let mock_chromium = witness_tmp.path().join("mock_chromium.py");
        fs::write(
            &mock_chromium,
            format!(
                r#"#!/usr/bin/env python3
import base64, hashlib, json, os, socket, struct, sys, threading

port = 0
user_data_dir = None
for arg in sys.argv[1:]:
    if arg.startswith("--remote-debugging-port="):
        port = int(arg.split("=", 1)[1])
    elif arg.startswith("--user-data-dir="):
        user_data_dir = arg.split("=", 1)[1]
inst_idx = os.environ.get("SPLITFLOW_INSTANCE_INDEX", "0")
witness_path = os.path.join({web_witness_dir:?}, f"web_inst_{{inst_idx}}.json")
png_b64 = {png_b64:?}

state = {{
    "pid": os.getpid(),
    "inst": inst_idx,
    "navigated_urls": [],
    "events": [],
    "current_href": "about:blank",
}}
lock = threading.Lock()

def flush_state():
    with open(witness_path, "w") as f:
        json.dump(state, f)

flush_state()

def recv_exact(conn, n):
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def ws_send_text(conn, text):
    payload = text.encode("utf-8")
    n = len(payload)
    if n < 126:
        header = bytes([0x81, n])
    elif n < 65536:
        header = bytes([0x81, 126]) + struct.pack("!H", n)
    else:
        header = bytes([0x81, 127]) + struct.pack("!Q", n)
    conn.sendall(header + payload)

def ws_recv_frame(conn):
    hdr = recv_exact(conn, 2)
    if hdr is None:
        return None
    opcode = hdr[0] & 0x0F
    masked = (hdr[1] & 0x80) != 0
    length = hdr[1] & 0x7F
    if length == 126:
        ext = recv_exact(conn, 2)
        if ext is None:
            return None
        length = struct.unpack("!H", ext)[0]
    elif length == 127:
        ext = recv_exact(conn, 8)
        if ext is None:
            return None
        length = struct.unpack("!Q", ext)[0]
    mask = recv_exact(conn, 4) if masked else b""
    data = recv_exact(conn, length) if length > 0 else b""
    if data is None:
        return None
    if masked:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    return opcode, data

def handle_ws(conn):
    while True:
        frame = ws_recv_frame(conn)
        if frame is None:
            break
        opcode, data = frame
        if opcode == 8:
            break
        if opcode == 9:
            conn.sendall(bytes([0x8A, len(data)]) + data)
            continue
        if opcode != 1:
            continue
        req = json.loads(data.decode("utf-8"))
        req_id = req.get("id", 0)
        method = req.get("method", "")
        params = req.get("params", {{}})
        if method in ("Runtime.enable", "Log.enable", "Page.enable", "Network.enable", "Runtime.releaseObject"):
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
        elif method == "Page.navigate":
            url = params.get("url", "")
            with lock:
                state["current_href"] = url
                state["navigated_urls"].append(url)
                state["events"].append({{"method": "Page.navigate", "url": url}})
                flush_state()
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"frameId": "F1", "loaderId": "L1"}}}}))
            ws_send_text(conn, json.dumps({{"method": "Page.loadEventFired", "params": {{"timestamp": 1.0}}}}))
        elif method == "Runtime.evaluate":
            expr = params.get("expression", "")
            ret_val = params.get("returnByValue", True)
            if expr == "globalThis" and not ret_val:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"type": "object", "objectId": "obj-1"}}}}}}))
            elif "window.location.href" in expr:
                with lock:
                    href = state["current_href"]
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": href}}}}}}))
            else:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": True}}}}}}))
        elif method == "Runtime.callFunctionOn":
            args = params.get("arguments", [])
            sel = args[0].get("value") if args else None
            with lock:
                state["events"].append({{"method": "Runtime.callFunctionOn", "selector": sel, "href": state["current_href"]}})
                flush_state()
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": {{"ok": True}}}}}}}}))
        elif method == "Page.captureScreenshot":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"data": png_b64}}}}))
        elif method == "Browser.close":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
            os._exit(0)
        else:
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))

def handle_client(conn):
    try:
        raw = b""
        while b"\r\n\r\n" not in raw:
            chunk = conn.recv(4096)
            if not chunk:
                return
            raw += chunk
        header_text = raw.split(b"\r\n\r\n", 1)[0].decode("latin1")
        lines = header_text.split("\r\n")
        path = lines[0].split(" ")[1]
        headers = {{}}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if path == "/json/version":
            body = json.dumps({{"Browser": "HeadlessChrome/131.0.0.0", "Protocol-Version": "1.3"}}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/json/list":
            body = json.dumps([{{"id": "1", "type": "page", "title": "Mock", "url": "about:blank", "webSocketDebuggerUrl": f"ws://127.0.0.1:{{port}}/devtools/page/1"}}]).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path in ("/devtools/page/1", f"/devtools/browser/mock-{{inst_idx}}") and "sec-websocket-key" in headers:
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            conn.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {{accept}}\r\n\r\n".encode())
            handle_ws(conn)
        else:
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    finally:
        conn.close()

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", port))
port = srv.getsockname()[1]
srv.listen(16)
if user_data_dir:
    with open(os.path.join(user_data_dir, "DevToolsActivePort"), "w") as f:
        f.write(f"{{port}}\n/devtools/browser/mock-{{inst_idx}}\n")
while True:
    c, _ = srv.accept()
    threading.Thread(target=handle_client, args=(c,), daemon=True).start()
"#,
                web_witness_dir = web_witness_dir.to_string_lossy(),
                png_b64 = png_b64,
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock_chromium, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Start a tiny local HTTP server so run_web_probe has a valid loopback target URL.
        let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_port = app_listener.local_addr().unwrap().port();
        let app_router = Router::new().fallback(get(|| async { "<html><body>ok</body></html>" }));
        let _app_srv = tokio::spawn(async move {
            let _ = axum::serve(app_listener, app_router).await;
        });

        let web_state_tmp = TempDir::new().unwrap();
        let mut web_cfg =
            CdpVerifierConfig::with_state_dir(web_state_tmp.path().to_path_buf()).expect("config");
        web_cfg.post_load_settle = Duration::from_millis(20);
        web_cfg.kill_grace_period = Duration::from_millis(100);
        web_cfg.readiness_timeout = Duration::from_secs(5);
        web_cfg.chromium_bin = Some(mock_chromium.clone());
        let web_verifier = CdpProbeVerifier::new(web_cfg);

        let web_job = web_verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{app_port}/")),
                routes_or_scenarios: vec!["/lobby".into(), "/room?id=42".into()],
                steps: vec![
                    ProbeActionStep {
                        selector: Some("#host-ready".into()),
                        instance: Some(0),
                        ..make_step(ProbeActionKind::Click)
                    },
                    ProbeActionStep {
                        selector: Some("#guest-ready".into()),
                        instance: Some(1),
                        ..make_step(ProbeActionKind::Click)
                    },
                ],
                headless: Some(true),
                instances: Some(2),
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let web_snap = wait_for_terminal(&web_verifier, &web_job, Duration::from_secs(10)).await;
        assert_eq!(
            web_snap.status,
            JobStatus::Succeeded,
            "metadata={:?} log={:?}",
            web_snap.metadata,
            web_snap.log_tail
        );

        let web_w0: Value = serde_json::from_str(
            &fs::read_to_string(web_witness_dir.join("web_inst_0.json")).unwrap(),
        )
        .unwrap();
        let web_w1: Value = serde_json::from_str(
            &fs::read_to_string(web_witness_dir.join("web_inst_1.json")).unwrap(),
        )
        .unwrap();

        let expected_lobby = format!("http://127.0.0.1:{app_port}/lobby");
        let expected_room = format!("http://127.0.0.1:{app_port}/room?id=42");
        assert_eq!(
            web_w0["navigated_urls"],
            json!([expected_lobby, expected_room]),
            "peer 0 must traverse routes_or_scenarios"
        );
        assert_eq!(
            web_w1["navigated_urls"],
            json!([expected_room]),
            "peer 1 must auto-load last_route_url instead of staying at about:blank"
        );
        let peer1_events = web_w1["events"].as_array().unwrap();
        assert_eq!(peer1_events[0]["method"], json!("Page.navigate"));
        assert_eq!(peer1_events[0]["url"], json!(expected_room));
        assert_eq!(peer1_events[1]["method"], json!("Runtime.callFunctionOn"));
        assert_eq!(peer1_events[1]["selector"], json!("#guest-ready"));
        assert_eq!(
            peer1_events[1]["href"],
            json!(expected_room),
            "peer 1 click must execute on last_route_url, not about:blank"
        );

        assert_process_dead(web_w0["pid"].as_i64().unwrap() as i32);
        assert_process_dead(web_w1["pid"].as_i64().unwrap() as i32);
        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc59_05_pre_dispatch_validation_rejects_invalid_gestures_and_instances() {
        let fixture = GitWorktreeFixture::new();
        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());

        let invalid_cases: Vec<(AppRuntimeKind, Option<u8>, Vec<ProbeActionStep>)> = vec![
            // instances = 0
            (AppRuntimeKind::Tauri, Some(0), vec![]),
            // instances = 3
            (AppRuntimeKind::Tauri, Some(3), vec![]),
            // instances = 2 on Cli
            (AppRuntimeKind::Cli, Some(2), vec![]),
            // instances = 2 on BackendService
            (AppRuntimeKind::BackendService, Some(2), vec![]),
            // step.instance = 1 when instances = 1
            (
                AppRuntimeKind::Tauri,
                Some(1),
                vec![ProbeActionStep {
                    selector: Some("#btn".into()),
                    instance: Some(1),
                    ..make_step(ProbeActionKind::Click)
                }],
            ),
            // drag missing both dx & dy
            (
                AppRuntimeKind::Tauri,
                Some(1),
                vec![ProbeActionStep {
                    selector: Some("#platter".into()),
                    ..make_step(ProbeActionKind::Drag)
                }],
            ),
            // drag steps_count = 0
            (
                AppRuntimeKind::Web,
                None,
                vec![ProbeActionStep {
                    selector: Some("#platter".into()),
                    dx: Some(50.0),
                    steps_count: Some(0),
                    ..make_step(ProbeActionKind::Drag)
                }],
            ),
            // drag steps_count = 121
            (
                AppRuntimeKind::Web,
                None,
                vec![ProbeActionStep {
                    selector: Some("#platter".into()),
                    dx: Some(50.0),
                    steps_count: Some(121),
                    ..make_step(ProbeActionKind::Drag)
                }],
            ),
            // drag dx = 99999.0
            (
                AppRuntimeKind::Electron,
                None,
                vec![ProbeActionStep {
                    selector: Some("#platter".into()),
                    dx: Some(99_999.0),
                    ..make_step(ProbeActionKind::Drag)
                }],
            ),
            // assert_eval empty value
            (
                AppRuntimeKind::Tauri,
                None,
                vec![ProbeActionStep {
                    value: Some("".into()),
                    ..make_step(ProbeActionKind::AssertEval)
                }],
            ),
            // switch_window empty value
            (
                AppRuntimeKind::Tauri,
                None,
                vec![ProbeActionStep {
                    value: Some("".into()),
                    ..make_step(ProbeActionKind::SwitchWindow)
                }],
            ),
        ];

        for (idx, (rt, instances, steps)) in invalid_cases.into_iter().enumerate() {
            let direct = validate_probe_steps_with_instances(rt, &steps, instances);
            assert!(
                matches!(direct, Err(SplitFlowError::ContractViolation(_))),
                "validate_probe_steps_with_instances case #{idx} must fail with ContractViolation, got {direct:?}"
            );

            let spec = IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: rt,
                start_command: None,
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps,
                headless: None,
                instances,
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            };
            let target_check = validate_target_and_routes(&spec, &fixture.linked_worktree);
            assert!(
                matches!(target_check, Err(SplitFlowError::ContractViolation(_))),
                "validate_target_and_routes case #{idx} must fail with ContractViolation, got {target_check:?}"
            );

            let dispatch_res = verifier.dispatch_probe(spec).await;
            assert!(
                matches!(dispatch_res, Err(SplitFlowError::ContractViolation(_))),
                "dispatch_probe case #{idx} must fail with ContractViolation, got {dispatch_res:?}"
            );
        }

        assert!(
            fs::read_dir(state_tmp.path()).unwrap().next().is_none(),
            "rejected specs must create 0 job directories"
        );
    }

    #[tokio::test]
    async fn tc51_01_devtools_active_port_parser_profile_prep_and_strict_ws_loopback() {
        // 1) Valid DevToolsActivePort inputs (LF, CRLF, port 1, port 80, port 65535).
        let ep_std = parse_devtools_active_port("54321\n/devtools/browser/3b5a1e7c-1234\n")
            .expect("standard LF");
        assert_eq!(ep_std.port, 54321);
        assert_eq!(ep_std.browser_ws_path, "/devtools/browser/3b5a1e7c-1234");
        assert_eq!(
            ep_std.browser_ws_url.as_str(),
            "ws://127.0.0.1:54321/devtools/browser/3b5a1e7c-1234"
        );

        let ep_min =
            parse_devtools_active_port("1\r\n/devtools/browser/min-port").expect("CRLF min port");
        assert_eq!(ep_min.port, 1);
        assert_eq!(ep_min.browser_ws_path, "/devtools/browser/min-port");
        assert_eq!(
            ep_min.browser_ws_url.as_str(),
            "ws://127.0.0.1:1/devtools/browser/min-port"
        );

        let ep_max = parse_devtools_active_port("65535\n/devtools/browser/max-port\n\n")
            .expect("max port with trailing blank lines");
        assert_eq!(ep_max.port, 65535);
        assert_eq!(
            ep_max.browser_ws_url.as_str(),
            "ws://127.0.0.1:65535/devtools/browser/max-port"
        );

        let ep_80 =
            parse_devtools_active_port("80\n/devtools/browser/http-default-port").expect("port 80");
        assert_eq!(ep_80.port, 80);
        assert_eq!(
            verify_cdp_ws_loopback_url(&ep_80.browser_ws_url, Some(80)).unwrap(),
            80
        );

        // 2) Malformed / truncated / adversarial DevToolsActivePort inputs.
        let invalid_active_port_inputs = [
            "",
            "9222",
            "9222\n",
            "0\n/devtools/browser/x",
            "65536\n/devtools/browser/x",
            " 9222\n/devtools/browser/x",
            "+9222\n/devtools/browser/x",
            "-1\n/devtools/browser/x",
            "9222\nws://example.invalid:9222/x",
            "9222\n//example.invalid/devtools",
            "9222\n/devtools/../outside/target",
            "9222\n/devtools/%2e%2e/x",
            "9222\n/devtools/%2e/x",
            "9222\n/devtools/browser/x?tok=1",
            "9222\n/devtools/browser/x#frag",
            "9222\n/devtools\\browser",
            "9222\n/devtools/browser/a b",
            "9222\n/devtools/browser/x\nextra",
            "9222\n/devtools/\0x",
        ];
        assert!(
            matches!(
                parse_devtools_active_port("0\n/devtools/browser/x"),
                Err(SplitFlowError::Verifier(_))
            ),
            "port 0 must be rejected directly by parse_devtools_active_port port range check"
        );
        for bad in invalid_active_port_inputs {
            let res = parse_devtools_active_port(bad);
            assert!(
                matches!(
                    res,
                    Err(SplitFlowError::Verifier(_)) | Err(SplitFlowError::ContractViolation(_))
                ),
                "expected rejection for DevToolsActivePort input {bad:?}, got {res:?}"
            );
        }

        // 3) Disk profile preparation, stale cleanup, symlink rejection, and oversize rejection.
        let tmp = TempDir::new().unwrap();
        let profile_dir = tmp.path().join("isolated-profile");
        fs::create_dir_all(&profile_dir).unwrap();
        let stale_path = profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILENAME);
        fs::write(&stale_path, "12345\n/devtools/browser/stale\n").unwrap();
        assert!(read_devtools_active_port(&profile_dir).unwrap().is_some());

        let cleaned_path = prepare_isolated_cdp_profile_dir(&profile_dir).unwrap();
        assert_eq!(cleaned_path, stale_path);
        assert!(!stale_path.exists(), "stale DevToolsActivePort must be purged");
        assert_eq!(read_devtools_active_port(&profile_dir).unwrap(), None);

        #[cfg(unix)]
        {
            let target_note = tmp.path().join("external-note.txt");
            fs::write(&target_note, "keep-intact").unwrap();
            std::os::unix::fs::symlink(&target_note, &stale_path).unwrap();

            let sym_read = read_devtools_active_port(&profile_dir);
            assert!(
                matches!(sym_read, Err(SplitFlowError::ProcessSupervision(_))),
                "symlink DevToolsActivePort must fail with ProcessSupervision: {sym_read:?}"
            );

            prepare_isolated_cdp_profile_dir(&profile_dir).unwrap();
            assert!(!stale_path.exists());
            assert_eq!(fs::read_to_string(&target_note).unwrap(), "keep-intact");
        }

        let oversized = "9".repeat((MAX_DEVTOOLS_ACTIVE_PORT_BYTES as usize) + 500);
        fs::write(&stale_path, oversized).unwrap();
        let big_read = read_devtools_active_port(&profile_dir);
        assert!(
            matches!(big_read, Err(SplitFlowError::ProcessSupervision(_))),
            "oversized DevToolsActivePort must fail with ProcessSupervision: {big_read:?}"
        );

        // 4) Strict ws://127.0.0.1:<port>/... validation and CdpSession::connect guard.
        let (ws_ok, port_ok) =
            verify_cdp_ws_loopback_url_str("ws://127.0.0.1:9222/devtools/page/1", Some(9222))
                .expect("valid loopback ws");
        assert_eq!(port_ok, 9222);
        assert_eq!(verify_cdp_ws_loopback_url(&ws_ok, Some(9222)).unwrap(), 9222);

        let (ws_80, port_80) =
            verify_cdp_ws_loopback_url_str("ws://127.0.0.1:80/devtools/browser/1", Some(80))
                .expect("valid port 80 ws");
        assert_eq!(port_80, 80);
        assert_eq!(verify_cdp_ws_loopback_url(&ws_80, Some(80)).unwrap(), 80);
        assert!(matches!(
            verify_cdp_ws_loopback_url(&ws_80, None),
            Err(SplitFlowError::ContractViolation(_))
        ));
        assert!(matches!(
            CdpSession::connect(&ws_80, Duration::from_millis(50)).await,
            Err(SplitFlowError::ContractViolation(_))
        ));

        let invalid_ws_cases: &[(&str, Option<u16>)] = &[
            ("ws://localhost:9222/devtools/page/1", Some(9222)),
            ("ws://[::1]:9222/devtools/page/1", Some(9222)),
            ("ws://0.0.0.0:9222/devtools/page/1", Some(9222)),
            ("wss://127.0.0.1:9222/devtools/page/1", Some(9222)),
            ("http://127.0.0.1:9222/devtools/page/1", Some(9222)),
            ("ws://acct@127.0.0.1:9222/devtools/page/1", Some(9222)),
            ("ws://127.0.0.1/devtools/page/1", None),
            ("ws://127.0.0.1/devtools/page/1", Some(80)),
            ("ws://127.0.0.1:9222/devtools/page/1", Some(9223)),
            ("ws://127.0.0.1:9222//example.invalid/p", Some(9222)),
            ("ws://127.0.0.1:9222/devtools/page/1#frag", Some(9222)),
        ];
        for (raw_ws, exp_port) in invalid_ws_cases {
            let str_res = verify_cdp_ws_loopback_url_str(raw_ws, *exp_port);
            assert!(
                matches!(str_res, Err(SplitFlowError::ContractViolation(_))),
                "expected ContractViolation for ({raw_ws:?}, {exp_port:?}), got {str_res:?}"
            );
            if let Ok(parsed_url) = url::Url::parse(raw_ws) {
                if *exp_port != Some(80) || raw_ws != &"ws://127.0.0.1/devtools/page/1" {
                    let url_res = verify_cdp_ws_loopback_url(&parsed_url, *exp_port);
                    assert!(
                        matches!(url_res, Err(SplitFlowError::ContractViolation(_))),
                        "expected Url ContractViolation for ({raw_ws:?}, {exp_port:?}), got {url_res:?}"
                    );
                }
                if exp_port.is_none() {
                    let conn_res = CdpSession::connect(&parsed_url, Duration::from_millis(50)).await;
                    assert!(
                        matches!(conn_res, Err(SplitFlowError::ContractViolation(_))),
                        "CdpSession::connect must reject {raw_ws:?} upfront"
                    );
                }
            }
        }
        for pct_dot_ws in [
            "ws://127.0.0.1:9222/devtools/%2e%2e/p",
            "ws://127.0.0.1:9222/devtools/%2e/p",
        ] {
            assert!(
                matches!(
                    verify_cdp_ws_loopback_url_str(pct_dot_ws, Some(9222)),
                    Err(SplitFlowError::ContractViolation(_))
                ),
                "percent-encoded dot segments must be rejected in {pct_dot_ws:?}"
            );
        }
    }

    #[tokio::test]
    async fn tc51_03_custom_start_command_cdp_port_placeholder_and_probe_json_compat() {
        let tmp = TempDir::new().unwrap();
        let profile_dir = fs::canonicalize(tmp.path()).unwrap().join("profile");
        fs::create_dir_all(&profile_dir).unwrap();

        // Subcase B: Unit tests on prepare_electron_launch_plan fixed-port & rejection rules.
        let fixed_cmd = vec![
            "./my-electron".to_string(),
            "--remote-debugging-port=19222".to_string(),
        ];
        let fixed_plan =
            prepare_electron_launch_plan(Some(&fixed_cmd), None, None, &profile_dir, 0, 1)
                .expect("valid single-instance fixed port plan");
        assert!(
            !fixed_plan.args.iter().any(|a| a == "--remote-debugging-port=0"),
            "must not overwrite explicit port 19222 with 0: {:?}",
            fixed_plan.args
        );
        assert!(fixed_plan
            .args
            .iter()
            .any(|a| a == "--remote-debugging-port=19222"));
        assert_eq!(
            fixed_plan.negotiation,
            CdpPortNegotiation::CompatibleFallback {
                profile_dir: profile_dir.clone(),
                fallback_port: 19222,
            }
        );

        // Multi-instance with hardcoded non-zero port -> ContractViolation.
        assert!(matches!(
            prepare_electron_launch_plan(Some(&fixed_cmd), None, None, &profile_dir, 0, 2),
            Err(SplitFlowError::ContractViolation(_))
        ));

        let bad_cmds: Vec<Vec<String>> = vec![
            vec!["./my-electron".into(), "--remote-debugging-address=0.0.0.0".into()],
            vec!["./my-electron".into(), "--remote-debugging-port=70000".into()],
            vec!["./my-electron".into(), "--user-data-dir=/tmp/other-profile".into()],
            vec!["./my-electron".into(), "--remote-debugging-port".into()],
            vec!["./my-electron".into(), "--remote-debugging-address".into()],
            vec!["./my-electron".into(), "--user-data-dir".into()],
            vec!["./my-electron".into(), "--remote-debugging-port=".into()],
            vec!["./{cdp_port}".into(), "arg".into()],
        ];
        for bad_cmd in bad_cmds {
            let res = prepare_electron_launch_plan(Some(&bad_cmd), None, None, &profile_dir, 0, 1);
            assert!(
                matches!(res, Err(SplitFlowError::ContractViolation(_))),
                "expected ContractViolation for {bad_cmd:?}, got {res:?}"
            );
        }

        // Subcase A: End-to-end .splitflow/probe.json {cdp_port} template that rejects unknown
        // Chromium flags and does NOT write DevToolsActivePort.
        let fixture = GitWorktreeFixture::new();
        let witness_tmp = TempDir::new().unwrap();
        let witness_file = witness_tmp.path().join("compat_witness.json");
        let custom_host = witness_tmp.path().join("custom_electron_host.py");
        let index_file = fixture.linked_worktree.join("dist/index.html");
        let file_url = url::Url::from_file_path(&index_file).unwrap().to_string();

        fs::write(
            &custom_host,
            format!(
                r#"#!/usr/bin/env python3
import base64, hashlib, json, os, socket, struct, sys, threading

args = sys.argv[1:]
for a in args:
    if a.startswith("--remote-debugging-") or a.startswith("--user-data-dir"):
        sys.exit(92)
if len(args) != 2 or args[0] != "--listen-port":
    sys.exit(93)
port = int(args[1])

witness = {{
    "pid": os.getpid(),
    "argv": args,
    "port": port,
    "env_cdp_port": os.environ.get("SPLITFLOW_CDP_PORT"),
}}
with open({witness_path:?}, "w") as f:
    json.dump(witness, f)

initial_href = {file_url:?}

def recv_exact(conn, n):
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def ws_send_text(conn, text):
    payload = text.encode("utf-8")
    n = len(payload)
    header = bytes([0x81, n]) if n < 126 else bytes([0x81, 126]) + struct.pack("!H", n)
    conn.sendall(header + payload)

def ws_recv_frame(conn):
    hdr = recv_exact(conn, 2)
    if hdr is None:
        return None
    opcode = hdr[0] & 0x0F
    masked = (hdr[1] & 0x80) != 0
    length = hdr[1] & 0x7F
    if length == 126:
        ext = recv_exact(conn, 2)
        if ext is None:
            return None
        length = struct.unpack("!H", ext)[0]
    mask = recv_exact(conn, 4) if masked else b""
    data = recv_exact(conn, length) if length > 0 else b""
    if data is None:
        return None
    if masked:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    return opcode, data

def handle_ws(conn):
    while True:
        frame = ws_recv_frame(conn)
        if frame is None:
            break
        opcode, data = frame
        if opcode == 8:
            break
        if opcode != 1:
            continue
        req = json.loads(data.decode("utf-8"))
        req_id = req.get("id", 0)
        method = req.get("method", "")
        params = req.get("params", {{}})
        if method == "Page.reload":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
            ws_send_text(conn, json.dumps({{"method": "Page.loadEventFired", "params": {{"timestamp": 1.0}}}}))
        elif method == "Runtime.evaluate":
            expr = params.get("expression", "")
            if "window.location.href" in expr:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": initial_href}}}}}}))
            else:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": True}}}}}}))
        elif method == "Browser.close":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
            os._exit(0)
        else:
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))

def handle_client(conn):
    try:
        raw = b""
        while b"\r\n\r\n" not in raw:
            chunk = conn.recv(4096)
            if not chunk:
                return
            raw += chunk
        lines = raw.split(b"\r\n\r\n", 1)[0].decode("latin1").split("\r\n")
        path = lines[0].split(" ")[1]
        headers = {{}}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if path == "/json/version":
            body = json.dumps({{"Browser": "Electron/33.2.0", "Protocol-Version": "1.3"}}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/json/list":
            body = json.dumps([{{"id": "1", "type": "page", "title": "Compat", "url": initial_href, "webSocketDebuggerUrl": f"ws://127.0.0.1:{{port}}/devtools/page/1"}}]).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/devtools/page/1" and "sec-websocket-key" in headers:
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            conn.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {{accept}}\r\n\r\n".encode())
            handle_ws(conn)
        else:
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    finally:
        conn.close()

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", port))
srv.listen(8)
while True:
    c, _ = srv.accept()
    threading.Thread(target=handle_client, args=(c,), daemon=True).start()
"#,
                witness_path = witness_file.to_string_lossy(),
                file_url = file_url,
            ),
        )
        .unwrap();

        let probe_dir = fixture.linked_worktree.join(".splitflow");
        fs::create_dir_all(&probe_dir).unwrap();
        fs::write(
            probe_dir.join("probe.json"),
            serde_json::to_string_pretty(&json!({
                "electron": {
                    "start_command": [
                        "python3",
                        custom_host.to_string_lossy(),
                        "--listen-port",
                        "{cdp_port}"
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        run_git(&fixture.linked_worktree, &["add", ".splitflow/probe.json"]);
        run_git(&fixture.linked_worktree, &["commit", "-m", "add probe.json"]);

        let state_tmp = TempDir::new().unwrap();
        let verifier = test_verifier(state_tmp.path().to_path_buf());
        let job_id = verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Electron,
                start_command: None,
                target_url_or_entry: None,
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: Some(1),
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
        assert_eq!(
            snap.status,
            JobStatus::Succeeded,
            "metadata={:?} log={:?}",
            snap.metadata,
            snap.log_tail
        );

        let witness: Value =
            serde_json::from_str(&fs::read_to_string(&witness_file).unwrap()).unwrap();
        let port = witness["port"].as_u64().unwrap();
        assert!((1..=65535).contains(&port));
        assert_eq!(witness["env_cdp_port"], json!(port.to_string()));
        assert_eq!(witness["argv"], json!(["--listen-port", port.to_string()]));
        assert_process_dead(witness["pid"].as_i64().unwrap() as i32);
        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc51_02_managed_chromium_and_electron_zero_toctou_devtools_active_port() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let fixture = GitWorktreeFixture::new();
        let witness_tmp = TempDir::new().unwrap();
        let witness_dir = witness_tmp.path().join("atomic_witness");
        fs::create_dir_all(&witness_dir).unwrap();
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);
        let index_file = fixture.linked_worktree.join("dist/index.html");
        let file_url = url::Url::from_file_path(&index_file).unwrap().to_string();

        let mock_atomic_host = witness_tmp.path().join("mock_atomic_cdp_host.py");
        fs::write(
            &mock_atomic_host,
            format!(
                r#"#!/usr/bin/env python3
import base64, hashlib, json, os, socket, struct, sys, threading, time

port_arg = None
addr_arg = None
user_data_dir = None
for arg in sys.argv[1:]:
    if arg.startswith("--remote-debugging-port="):
        port_arg = arg.split("=", 1)[1]
    elif arg.startswith("--remote-debugging-address="):
        addr_arg = arg.split("=", 1)[1]
    elif arg.startswith("--user-data-dir="):
        user_data_dir = arg.split("=", 1)[1]

if port_arg != "0" or addr_arg != "127.0.0.1" or not user_data_dir:
    sys.exit(91)

mode = os.environ.get("MOCK_CDP_MODE", "electron")
inst_idx = os.environ.get("SPLITFLOW_INSTANCE_INDEX", "0")
witness_file = os.path.join({witness_dir:?}, f"{{mode}}_inst_{{inst_idx}}.json")
active_port_file = os.path.join(user_data_dir, "DevToolsActivePort")
png_b64 = {png_b64:?}
initial_href = {file_url:?} if mode.startswith("electron") else "about:blank"

if mode == "corrupt":
    with open(witness_file, "w") as f:
        json.dump({{"pid": os.getpid(), "argv": sys.argv[1:]}}, f)
    with open(active_port_file, "w") as f:
        f.write("99999\n//example.invalid/ws\n")
    time.sleep(30)
    sys.exit(0)

if mode == "corrupt_fast_exit":
    with open(witness_file, "w") as f:
        json.dump({{"pid": os.getpid(), "argv": sys.argv[1:]}}, f)
    with open(active_port_file, "w") as f:
        f.write("99999\n//example.invalid/ws\n")
    sys.exit(1)

# Pre-write delay (80ms) so any uncleaned stale DevToolsActivePort would be hit first,
# followed by transient partial-write simulation (empty -> 1-line truncated -> full).
time.sleep(0.08)
with open(active_port_file, "w") as f:
    f.write("")
time.sleep(0.05)
with open(active_port_file, "w") as f:
    f.write("123")
time.sleep(0.05)

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
port = srv.getsockname()[1]
srv.listen(16)

with open(active_port_file, "w") as f:
    f.write(f"{{port}}\n/devtools/browser/atomic-{{mode}}-{{inst_idx}}\n")

state = {{
    "pid": os.getpid(),
    "argv": sys.argv[1:],
    "bound_port": port,
    "current_href": initial_href,
}}
lock = threading.Lock()
with open(witness_file, "w") as f:
    json.dump(state, f)

def recv_exact(conn, n):
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def ws_send_text(conn, text):
    payload = text.encode("utf-8")
    n = len(payload)
    if n < 126:
        header = bytes([0x81, n])
    elif n < 65536:
        header = bytes([0x81, 126]) + struct.pack("!H", n)
    else:
        header = bytes([0x81, 127]) + struct.pack("!Q", n)
    conn.sendall(header + payload)

def ws_recv_frame(conn):
    hdr = recv_exact(conn, 2)
    if hdr is None:
        return None
    opcode = hdr[0] & 0x0F
    masked = (hdr[1] & 0x80) != 0
    length = hdr[1] & 0x7F
    if length == 126:
        ext = recv_exact(conn, 2)
        if ext is None:
            return None
        length = struct.unpack("!H", ext)[0]
    elif length == 127:
        ext = recv_exact(conn, 8)
        if ext is None:
            return None
        length = struct.unpack("!Q", ext)[0]
    mask = recv_exact(conn, 4) if masked else b""
    data = recv_exact(conn, length) if length > 0 else b""
    if data is None:
        return None
    if masked:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    return opcode, data

def handle_ws(conn):
    while True:
        frame = ws_recv_frame(conn)
        if frame is None:
            break
        opcode, data = frame
        if opcode == 8:
            break
        if opcode != 1:
            continue
        req = json.loads(data.decode("utf-8"))
        req_id = req.get("id", 0)
        method = req.get("method", "")
        params = req.get("params", {{}})
        if method == "Page.reload":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
            ws_send_text(conn, json.dumps({{"method": "Page.loadEventFired", "params": {{"timestamp": 1.0}}}}))
        elif method == "Page.navigate":
            url = params.get("url", "")
            with lock:
                old_doc = state["current_href"].split('#', 1)[0]
                new_doc = url.split('#', 1)[0]
                same_doc = ('#' in url) and (old_doc == new_doc)
                state["current_href"] = url
            if same_doc:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"frameId": "F1"}}}}))
                ws_send_text(conn, json.dumps({{"method": "Page.navigatedWithinDocument", "params": {{"frameId": "F1", "url": url}}}}))
            else:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"frameId": "F1", "loaderId": "L1"}}}}))
                ws_send_text(conn, json.dumps({{"method": "Page.loadEventFired", "params": {{"timestamp": 1.0}}}}))
        elif method == "Runtime.evaluate":
            expr = params.get("expression", "")
            ret_val = params.get("returnByValue", True)
            if expr == "globalThis" and not ret_val:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"type": "object", "objectId": "obj-1"}}}}}}))
            elif "window.location.href" in expr:
                with lock:
                    href = state["current_href"]
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": href}}}}}}))
            else:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": True}}}}}}))
        elif method == "Runtime.callFunctionOn":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": {{"ok": True, "found": True, "visible": True, "matched": True}}}}}}}}))
        elif method == "Page.captureScreenshot":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"data": png_b64}}}}))
        elif method == "Browser.close":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
            os._exit(0)
        else:
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))

browser_name = "Electron/33.2.0" if mode.startswith("electron") else "HeadlessChrome/131.0.0.0"

def handle_client(conn):
    try:
        raw = b""
        while b"\r\n\r\n" not in raw:
            chunk = conn.recv(4096)
            if not chunk:
                return
            raw += chunk
        lines = raw.split(b"\r\n\r\n", 1)[0].decode("latin1").split("\r\n")
        path = lines[0].split(" ")[1]
        headers = {{}}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if path == "/json/version":
            body = json.dumps({{"Browser": browser_name, "Protocol-Version": "1.3"}}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/json/list":
            body = json.dumps([{{"id": "1", "type": "page", "title": "AtomicMock", "url": state["current_href"], "webSocketDebuggerUrl": f"ws://127.0.0.1:{{port}}/devtools/page/1"}}]).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif (path == "/devtools/page/1" or path.startswith("/devtools/browser/")) and "sec-websocket-key" in headers:
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            conn.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {{accept}}\r\n\r\n".encode())
            handle_ws(conn)
        else:
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    finally:
        conn.close()

while True:
    c, _ = srv.accept()
    threading.Thread(target=handle_client, args=(c,), daemon=True).start()
"#,
                witness_dir = witness_dir.to_string_lossy(),
                png_b64 = png_b64,
                file_url = file_url,
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mock_atomic_host, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // Write thin wrapper scripts for electron / web / corrupt modes so env vars don't rely on global process env.
        let make_wrapper = |name: &str, mode: &str| -> PathBuf {
            let p = witness_tmp.path().join(name);
            fs::write(
                &p,
                format!(
                    "#!/bin/sh\nexport MOCK_CDP_MODE={mode}\nexec python3 {:?} \"$@\"\n",
                    mock_atomic_host.to_string_lossy()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };
        let electron_bin = make_wrapper("electron-atomic-wrapper.sh", "electron");
        let web_bin = make_wrapper("chromium-atomic-wrapper.sh", "web");
        let corrupt_bin = make_wrapper("electron-corrupt-wrapper.sh", "corrupt");
        let corrupt_fast_bin = make_wrapper("electron-corrupt-fast-wrapper.sh", "corrupt_fast_exit");

        // Subcase A: Live non-Electron decoy server + pre-seeded stale DevToolsActivePort (kills M-51-03),
        // plus full dispatch_probe Electron run with partial-write simulation & screenshot.
        let decoy_hits = Arc::new(AtomicUsize::new(0));
        let decoy_hits_srv = Arc::clone(&decoy_hits);
        let decoy_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let decoy_port = decoy_listener.local_addr().unwrap().port();
        let decoy_app = Router::new().route(
            "/json/version",
            get(move || {
                let hits = Arc::clone(&decoy_hits_srv);
                async move {
                    hits.fetch_add(1, AtomicOrdering::SeqCst);
                    Json(json!({ "Browser": "Chrome/131.0.0.0", "Protocol-Version": "1.3" }))
                }
            }),
        );
        let _decoy_srv = tokio::spawn(async move {
            let _ = axum::serve(decoy_listener, decoy_app).await;
        });

        let state_tmp = TempDir::new().unwrap();
        let mut elec_cfg =
            CdpVerifierConfig::with_state_dir(state_tmp.path().to_path_buf()).expect("config");
        elec_cfg.post_load_settle = Duration::from_millis(20);
        elec_cfg.kill_grace_period = Duration::from_millis(100);
        elec_cfg.readiness_timeout = Duration::from_secs(5);
        elec_cfg.electron_bin = Some(electron_bin);
        let elec_verifier = CdpProbeVerifier::new(elec_cfg.clone());

        let layout_stale = elec_verifier
            .supervisor()
            .create_job_layout("probe-tc5102-stale")
            .unwrap();
        fs::write(
            layout_stale.profile_dir.join(DEVTOOLS_ACTIVE_PORT_FILENAME),
            format!("{decoy_port}\n/devtools/browser/stale\n"),
        )
        .unwrap();
        let elec_spec = IntegrationProbeSpec {
            worktree: fixture.worktree_context(),
            runtime_kind: AppRuntimeKind::Electron,
            start_command: None,
            target_url_or_entry: Some("dist/index.html".into()),
            routes_or_scenarios: vec!["#/deck".into()],
            steps: vec![],
            headless: Some(true),
            instances: Some(1),
            capture_screenshots: true,
            fail_on_console_error: true,
            timeout_seconds: 15,
        };
        let mut stale_guards = Vec::new();
        let stale_out = launcher::run_probe_for_runtime(
            &elec_cfg,
            &elec_spec,
            &fixture.linked_worktree,
            &layout_stale,
            &mut stale_guards,
        )
        .await
        .unwrap();
        for g in stale_guards.iter_mut().rev() {
            let _ = g
                .shutdown_with_cdp_grace(DEFAULT_BROWSER_CLOSE_TIMEOUT, elec_cfg.kill_grace_period)
                .await;
        }
        assert_eq!(
            stale_out.failure_reason, None,
            "stale DevToolsActivePort must be purged before spawn"
        );
        assert_eq!(
            decoy_hits.load(AtomicOrdering::SeqCst),
            0,
            "decoy server must receive 0 hits when stale DevToolsActivePort is purged"
        );

        let e2e_elec_job = elec_verifier.dispatch_probe(elec_spec).await.unwrap();
        let e2e_elec_snap =
            wait_for_terminal(&elec_verifier, &e2e_elec_job, Duration::from_secs(10)).await;
        assert_eq!(
            e2e_elec_snap.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            e2e_elec_snap.metadata
        );
        assert_eq!(e2e_elec_snap.screenshot_paths.len(), 1);
        let elec_w: Value = serde_json::from_str(
            &fs::read_to_string(witness_dir.join("electron_inst_0.json")).unwrap(),
        )
        .unwrap();
        let elec_argv = elec_w["argv"].as_array().unwrap();
        assert!(elec_argv.contains(&json!("--remote-debugging-port=0")));
        assert!(elec_argv.contains(&json!("--remote-debugging-address=127.0.0.1")));
        let elec_port = elec_w["bound_port"].as_u64().unwrap();
        assert!((1..=65535).contains(&elec_port));
        assert_process_dead(elec_w["pid"].as_i64().unwrap() as i32);

        // Subcase B: Managed Web Chromium instances=2 concurrent atomic negotiation.
        let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_port = app_listener.local_addr().unwrap().port();
        let app_router = Router::new().fallback(get(|| async { "<html><body>ok</body></html>" }));
        let _app_srv = tokio::spawn(async move {
            let _ = axum::serve(app_listener, app_router).await;
        });

        let mut web_cfg = elec_cfg.clone();
        web_cfg.chromium_bin = Some(web_bin);
        let web_verifier = CdpProbeVerifier::new(web_cfg);
        let web_job = web_verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Web,
                start_command: None,
                target_url_or_entry: Some(format!("http://127.0.0.1:{app_port}/")),
                routes_or_scenarios: vec![],
                steps: vec![
                    ProbeActionStep {
                        selector: Some("#peer-0".into()),
                        instance: Some(0),
                        ..make_step(ProbeActionKind::WaitFor)
                    },
                    ProbeActionStep {
                        selector: Some("#peer-1".into()),
                        instance: Some(1),
                        ..make_step(ProbeActionKind::WaitFor)
                    },
                ],
                headless: Some(true),
                instances: Some(2),
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let web_snap = wait_for_terminal(&web_verifier, &web_job, Duration::from_secs(10)).await;
        assert_eq!(
            web_snap.status,
            JobStatus::Succeeded,
            "metadata={:?}",
            web_snap.metadata
        );
        let w0: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("web_inst_0.json")).unwrap())
                .unwrap();
        let w1: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("web_inst_1.json")).unwrap())
                .unwrap();
        assert!(w0["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--remote-debugging-port=0")));
        assert!(w1["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--remote-debugging-port=0")));
        let p0 = w0["bound_port"].as_u64().unwrap();
        let p1 = w1["bound_port"].as_u64().unwrap();
        assert!((1..=65535).contains(&p0) && (1..=65535).contains(&p1) && p0 != p1);
        assert_process_dead(w0["pid"].as_i64().unwrap() as i32);
        assert_process_dead(w1["pid"].as_i64().unwrap() as i32);

        // Subcase C: Permanently corrupt DevToolsActivePort fails closed with diagnostic & reaps host.
        let mut corrupt_cfg = elec_cfg.clone();
        corrupt_cfg.electron_bin = Some(corrupt_bin);
        corrupt_cfg.readiness_timeout = Duration::from_millis(2500);
        let corrupt_verifier = CdpProbeVerifier::new(corrupt_cfg);
        let corrupt_job = corrupt_verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Electron,
                start_command: None,
                target_url_or_entry: Some("dist/index.html".into()),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: Some(1),
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let corrupt_snap =
            wait_for_terminal(&corrupt_verifier, &corrupt_job, Duration::from_secs(10)).await;
        assert_eq!(corrupt_snap.status, JobStatus::Failed);
        let fail_reason = corrupt_snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            fail_reason.contains("last DevToolsActivePort error") && fail_reason.contains("99999"),
            "expected explicit DevToolsActivePort parse rejection in failure_reason, got '{fail_reason}'"
        );
        let corrupt_w: Value = serde_json::from_str(
            &fs::read_to_string(witness_dir.join("corrupt_inst_0.json")).unwrap(),
        )
        .unwrap();
        assert_process_dead(corrupt_w["pid"].as_i64().unwrap() as i32);
        let corrupt_job_dir = corrupt_verifier.supervisor().job_dir(&corrupt_job).unwrap();
        assert!(!corrupt_job_dir.join("profile").exists());

        // Subcase D: Fast-exiting corrupt DevToolsActivePort snapshots parse error BEFORE scratch cleanup (IR1-51-01).
        let mut fast_cfg = elec_cfg;
        fast_cfg.electron_bin = Some(corrupt_fast_bin);
        fast_cfg.readiness_timeout = Duration::from_secs(5);
        let fast_verifier = CdpProbeVerifier::new(fast_cfg);
        let fast_job = fast_verifier
            .dispatch_probe(IntegrationProbeSpec {
                worktree: fixture.worktree_context(),
                runtime_kind: AppRuntimeKind::Electron,
                start_command: None,
                target_url_or_entry: Some("dist/index.html".into()),
                routes_or_scenarios: vec![],
                steps: vec![],
                headless: Some(true),
                instances: Some(1),
                capture_screenshots: false,
                fail_on_console_error: true,
                timeout_seconds: 15,
            })
            .await
            .unwrap();
        let fast_snap =
            wait_for_terminal(&fast_verifier, &fast_job, Duration::from_secs(10)).await;
        assert_eq!(fast_snap.status, JobStatus::Failed);
        let fast_reason = fast_snap
            .metadata
            .get("failure_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            fast_reason.contains("exited early")
                && fast_reason.contains("last DevToolsActivePort error")
                && fast_reason.contains("99999"),
            "fast-exiting corrupt DevToolsActivePort must surface parse error before profile cleanup, got '{fast_reason}'"
        );
        let fast_job_dir = fast_verifier.supervisor().job_dir(&fast_job).unwrap();
        assert!(!fast_job_dir.join("profile").exists());
        assert_worktree_git_clean(&fixture.linked_worktree);
    }

    #[tokio::test]
    async fn tc51_04_browser_close_graceful_exit_and_timeout_force_kill_fallback() {
        let fixture = GitWorktreeFixture::new();
        let witness_tmp = TempDir::new().unwrap();
        let witness_dir = witness_tmp.path().join("close_witness");
        fs::create_dir_all(&witness_dir).unwrap();
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(TINY_PNG_BYTES);

        let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_port = app_listener.local_addr().unwrap().port();
        let app_router = Router::new().fallback(get(|| async { "<html><body>ok</body></html>" }));
        let _app_srv = tokio::spawn(async move {
            let _ = axum::serve(app_listener, app_router).await;
        });

        let mock_close_host = witness_tmp.path().join("mock_close_host.py");
        fs::write(
            &mock_close_host,
            format!(
                r#"#!/usr/bin/env python3
import base64, hashlib, json, os, signal, socket, struct, subprocess, sys, threading, time

user_data_dir = None
for arg in sys.argv[1:]:
    if arg.startswith("--user-data-dir="):
        user_data_dir = arg.split("=", 1)[1]

behavior = os.environ.get("MOCK_CLOSE_BEHAVIOR", "graceful")
witness_file = os.path.join({witness_dir:?}, f"{{behavior}}.json")
png_b64 = {png_b64:?}

state = {{
    "pid": os.getpid(),
    "grandchild_pid": None,
    "behavior": behavior,
    "browser_close_count": 0,
    "browser_close_received": False,
    "browser_ws_fallback_closed": False,
    "graceful_flushed": False,
    "sigterm_received": False,
    "current_href": "about:blank",
}}
lock = threading.Lock()

def flush_state():
    tmp = witness_file + ".tmp"
    with open(tmp, "w") as f:
        json.dump(state, f)
    os.replace(tmp, witness_file)

if behavior == "hang":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    child = subprocess.Popen(["sleep", "60"])
    state["grandchild_pid"] = child.pid
else:
    def on_sigterm(_signum, _frame):
        with lock:
            state["sigterm_received"] = True
            flush_state()
        os._exit(143)
    signal.signal(signal.SIGTERM, on_sigterm)

flush_state()

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
port = srv.getsockname()[1]
srv.listen(16)

with open(os.path.join(user_data_dir, "DevToolsActivePort"), "w") as f:
    f.write(f"{{port}}\n/devtools/browser/{{behavior}}\n")

def recv_exact(conn, n):
    buf = b""
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return buf

def ws_send_text(conn, text):
    payload = text.encode("utf-8")
    n = len(payload)
    header = bytes([0x81, n]) if n < 126 else bytes([0x81, 126]) + struct.pack("!H", n)
    conn.sendall(header + payload)

def ws_recv_frame(conn):
    hdr = recv_exact(conn, 2)
    if hdr is None:
        return None
    opcode = hdr[0] & 0x0F
    masked = (hdr[1] & 0x80) != 0
    length = hdr[1] & 0x7F
    if length == 126:
        ext = recv_exact(conn, 2)
        if ext is None:
            return None
        length = struct.unpack("!H", ext)[0]
    mask = recv_exact(conn, 4) if masked else b""
    data = recv_exact(conn, length) if length > 0 else b""
    if data is None:
        return None
    if masked:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    return opcode, data

def handle_ws(conn, is_browser_endpoint):
    while True:
        frame = ws_recv_frame(conn)
        if frame is None:
            break
        opcode, data = frame
        if opcode == 8:
            break
        if opcode != 1:
            continue
        req = json.loads(data.decode("utf-8"))
        req_id = req.get("id", 0)
        method = req.get("method", "")
        params = req.get("params", {{}})
        if method == "Page.navigate":
            url = params.get("url", "")
            with lock:
                state["current_href"] = url
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"frameId": "F1", "loaderId": "L1"}}}}))
            ws_send_text(conn, json.dumps({{"method": "Page.loadEventFired", "params": {{"timestamp": 1.0}}}}))
        elif method == "Runtime.evaluate":
            expr = params.get("expression", "")
            ret_val = params.get("returnByValue", True)
            if expr == "globalThis" and not ret_val:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"type": "object", "objectId": "obj-1"}}}}}}))
            elif "window.location.href" in expr:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": state["current_href"]}}}}}}))
            else:
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"result": {{"value": True}}}}}}))
        elif method == "Page.captureScreenshot":
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{"data": png_b64}}}}))
            if behavior == "page_closed" and not is_browser_endpoint:
                # Close the page WebSocket immediately after final screenshot while main process stays alive.
                conn.sendall(bytes([0x88, 0x00]))
                break
        elif method == "Browser.close":
            if behavior == "graceful":
                with lock:
                    state["browser_close_count"] += 1
                    state["browser_close_received"] = True
                ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
                time.sleep(0.04)
                with lock:
                    state["graceful_flushed"] = True
                    flush_state()
                os._exit(0)
            elif behavior in ("rpc_fallback", "page_closed"):
                if not is_browser_endpoint:
                    ws_send_text(conn, json.dumps({{"id": req_id, "error": {{"code": -32601, "message": "'Browser.close' wasn't found"}}}}))
                else:
                    ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))
                    time.sleep(0.03)
                    with lock:
                        state["browser_ws_fallback_closed"] = True
                        state["graceful_flushed"] = True
                        flush_state()
                    os._exit(0)
            elif behavior == "hang":
                with lock:
                    state["browser_close_received"] = True
                    flush_state()
                # Never reply and never exit on Browser.close
                time.sleep(60)
        else:
            ws_send_text(conn, json.dumps({{"id": req_id, "result": {{}}}}))

def handle_client(conn):
    try:
        raw = b""
        while b"\r\n\r\n" not in raw:
            chunk = conn.recv(4096)
            if not chunk:
                return
            raw += chunk
        lines = raw.split(b"\r\n\r\n", 1)[0].decode("latin1").split("\r\n")
        path = lines[0].split(" ")[1]
        headers = {{}}
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                headers[k.strip().lower()] = v.strip()
        if path == "/json/version":
            body = json.dumps({{"Browser": "HeadlessChrome/131.0.0.0", "Protocol-Version": "1.3"}}).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/json/list":
            body = json.dumps([{{"id": "1", "type": "page", "title": "CloseMock", "url": "about:blank", "webSocketDebuggerUrl": f"ws://127.0.0.1:{{port}}/devtools/page/1"}}]).encode()
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        elif path == "/devtools/page/1" and "sec-websocket-key" in headers:
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            conn.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {{accept}}\r\n\r\n".encode())
            handle_ws(conn, False)
        elif path.startswith("/devtools/browser/") and "sec-websocket-key" in headers:
            key = headers["sec-websocket-key"]
            accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
            conn.sendall(f"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {{accept}}\r\n\r\n".encode())
            handle_ws(conn, True)
        else:
            conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    finally:
        conn.close()

while True:
    c, _ = srv.accept()
    threading.Thread(target=handle_client, args=(c,), daemon=True).start()
"#,
                witness_dir = witness_dir.to_string_lossy(),
                png_b64 = png_b64,
            ),
        )
        .unwrap();

        let make_behavior_bin = |behavior: &str| -> PathBuf {
            let p = witness_tmp.path().join(format!("chromium-{behavior}.sh"));
            fs::write(
                &p,
                format!(
                    "#!/bin/sh\nexport MOCK_CLOSE_BEHAVIOR={behavior}\nexec python3 {:?} \"$@\"\n",
                    mock_close_host.to_string_lossy()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        };

        let run_case = |behavior: &'static str| {
            let bin = make_behavior_bin(behavior);
            let worktree = fixture.worktree_context();
            async move {
                let state_tmp = TempDir::new().unwrap();
                let mut cfg = CdpVerifierConfig::with_state_dir(state_tmp.path().to_path_buf())
                    .expect("config");
                cfg.post_load_settle = Duration::from_millis(20);
                cfg.kill_grace_period = Duration::from_millis(100);
                cfg.readiness_timeout = Duration::from_secs(5);
                cfg.chromium_bin = Some(bin);
                let verifier = CdpProbeVerifier::new(cfg);

                let t0 = Instant::now();
                let job_id = verifier
                    .dispatch_probe(IntegrationProbeSpec {
                        worktree,
                        runtime_kind: AppRuntimeKind::Web,
                        start_command: None,
                        target_url_or_entry: Some(format!("http://127.0.0.1:{app_port}/")),
                        routes_or_scenarios: vec!["/".into()],
                        steps: vec![],
                        headless: Some(true),
                        instances: Some(1),
                        capture_screenshots: true,
                        fail_on_console_error: true,
                        timeout_seconds: 15,
                    })
                    .await
                    .unwrap();
                let snap = wait_for_terminal(&verifier, &job_id, Duration::from_secs(10)).await;
                let elapsed = t0.elapsed();
                let job_dir = verifier.supervisor().job_dir(&job_id).unwrap();
                assert!(!job_dir.join("profile").exists());
                assert!(!job_dir.join("tmp").exists());
                (snap, elapsed, state_tmp)
            }
        };

        // Subcase A: Graceful exit via Browser.close with 0 SIGTERM signals.
        let (snap_a, _, _st_a) = run_case("graceful").await;
        assert_eq!(snap_a.status, JobStatus::Succeeded);
        let wa: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("graceful.json")).unwrap())
                .unwrap();
        assert_eq!(wa["browser_close_count"], json!(1));
        assert_eq!(wa["graceful_flushed"], json!(true));
        assert_eq!(wa["sigterm_received"], json!(false));
        assert_process_dead(wa["pid"].as_i64().unwrap() as i32);

        // Subcase B1: Page-level JSON-RPC -32601 error falls back to DevToolsActivePort browser WS.
        let (snap_b1, _, _st_b1) = run_case("rpc_fallback").await;
        assert_eq!(snap_b1.status, JobStatus::Succeeded);
        let wb1: Value = serde_json::from_str(
            &fs::read_to_string(witness_dir.join("rpc_fallback.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(wb1["browser_ws_fallback_closed"], json!(true));
        assert_eq!(wb1["sigterm_received"], json!(false));
        assert_process_dead(wb1["pid"].as_i64().unwrap() as i32);

        // Subcase B2: Pre-closed page WebSocket fails fast via PendingRpcMap.closed (0ms) and falls back to browser WS.
        let (snap_b2, _, _st_b2) = run_case("page_closed").await;
        assert_eq!(snap_b2.status, JobStatus::Succeeded);
        let wb2: Value = serde_json::from_str(
            &fs::read_to_string(witness_dir.join("page_closed.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(wb2["browser_ws_fallback_closed"], json!(true));
        assert_eq!(wb2["sigterm_received"], json!(false));
        assert_process_dead(wb2["pid"].as_i64().unwrap() as i32);

        // Subcase C: Hung host ignoring Browser.close + ignoring SIGTERM + grandchild -> ProcessGroupGuard force-kills tree.
        let (snap_c, elapsed_c, _st_c) = run_case("hang").await;
        assert_eq!(
            snap_c.status,
            JobStatus::Succeeded,
            "hung Browser.close after passing assertions must fall back to force-kill without corrupting verdict"
        );
        assert!(
            elapsed_c < Duration::from_secs(5),
            "force-kill fallback must complete promptly (~400ms + 100ms), took {elapsed_c:?}"
        );
        let wc: Value =
            serde_json::from_str(&fs::read_to_string(witness_dir.join("hang.json")).unwrap())
                .unwrap();
        assert_eq!(wc["browser_close_received"], json!(true));
        assert_process_dead(wc["pid"].as_i64().unwrap() as i32);
        assert_process_dead(wc["grandchild_pid"].as_i64().unwrap() as i32);
        assert_worktree_git_clean(&fixture.linked_worktree);
    }
}
