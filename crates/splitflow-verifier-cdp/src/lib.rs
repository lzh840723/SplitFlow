pub mod cdp_client;
pub mod config;
pub mod launcher;
pub mod process_guard;
pub mod supervisor;
pub mod verifier;

pub use cdp_client::{CdpSession, CdpTelemetry};
pub use config::{
    validate_isolated_worktree, validate_job_id, validate_probe_steps, validate_route_entry,
    validate_target_and_routes, verify_loopback_url, CdpVerifierConfig, DEFAULT_STEP_TIMEOUT_MS,
    MAX_PROBE_STEPS, MAX_SELECTOR_CHARS, MAX_SLEEP_MS, MAX_STEP_LABEL_CHARS, MAX_STEP_TIMEOUT_MS,
    MAX_STEP_VALUE_BYTES,
};
pub use launcher::{
    allocate_ephemeral_loopback_port, load_exempt_ignored_paths,
    resolve_and_verify_navigation_url, validate_exempt_ignored_path, verify_active_location_url,
};
pub use process_guard::{
    is_exempt_ignored_path, ProcessGroupGuard, WorktreePuritySnapshot, EXEMPT_IGNORED_BUILD_DIRS,
};
pub use supervisor::{ProbeJobLayout, ProbeSessionSupervisor, StandaloneProbeSupervisor};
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
    use axum::extract::State;
    use axum::response::IntoResponse;
    use axum::routing::get;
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
        ProbeActionStep {
            action,
            route: None,
            selector: None,
            value: None,
            timeout_ms: None,
            label: None,
        }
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
}
