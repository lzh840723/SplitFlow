//! Real loopback HTTP/1.1 & cross-crate `splitflow-verifier-cdp::tauri_driver::TauriDriverSession`
//! integration tests (`TC-64-02` & `TC-64-03`).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use splitflow_tauri_qa::init_script::build_init_script;
use splitflow_tauri_qa::macos_capture::PNG_MAGIC_HEADER;
use splitflow_tauri_qa::protocol::{
    serve_on_listener, ExecResponse, HealthResponse, LiveWindowInfo, QaDriverBackend, QaDriverState,
};
use splitflow_verifier_cdp::tauri_driver::TauriDriverSession;
use url::Url;

const FAKE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";

#[derive(Clone, Copy)]
enum EvalBehavior {
    ImmediateCallback,
    DropNeverRespond,
}

struct MockBackend {
    windows: Mutex<Vec<LiveWindowInfo>>,
    port: u16,
    internal_secret: String,
    eval_behavior: Mutex<EvalBehavior>,
    last_eval_req_id: Mutex<Option<u64>>,
    navigated_urls: Mutex<Vec<(String, String)>>,
}

impl MockBackend {
    fn new(port: u16, internal_secret: String, windows: Vec<LiveWindowInfo>) -> Self {
        Self {
            windows: Mutex::new(windows),
            port,
            internal_secret,
            eval_behavior: Mutex::new(EvalBehavior::ImmediateCallback),
            last_eval_req_id: Mutex::new(None),
            navigated_urls: Mutex::new(Vec::new()),
        }
    }

    fn set_windows(&self, windows: Vec<LiveWindowInfo>) {
        *self.windows.lock().unwrap() = windows;
    }

    fn set_eval_behavior(&self, behavior: EvalBehavior) {
        *self.eval_behavior.lock().unwrap() = behavior;
    }

    fn last_req_id(&self) -> Option<u64> {
        *self.last_eval_req_id.lock().unwrap()
    }
}

fn extract_req_id(script: &str) -> u64 {
    let marker = "var __reqId = ";
    let idx = script.find(marker).expect("script must contain __reqId");
    let rest = &script[idx + marker.len()..];
    let end = rest.find(';').expect("__reqId terminated by ';'");
    rest[..end].trim().parse::<u64>().expect("valid u64 req_id")
}

fn send_raw_http(port: u16, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect loopback");
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.write_all(raw).expect("write raw HTTP");
    stream.flush().ok();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read raw HTTP response");
    String::from_utf8_lossy(&buf).into_owned()
}

fn post_internal(port: u16, secret: &str, endpoint: &str, body: &Value) -> String {
    let payload = serde_json::to_string(body).unwrap();
    let raw = format!(
        "POST /__splitflow/v1/_internal/{endpoint} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nX-Splitflow-Internal-Token: {secret}\r\nContent-Length: {}\r\n\r\n{}",
        payload.len(),
        payload
    );
    send_raw_http(port, raw.as_bytes())
}

impl QaDriverBackend for MockBackend {
    fn list_live_windows(&self) -> Vec<LiveWindowInfo> {
        self.windows.lock().unwrap().clone()
    }

    fn eval_js(&self, label: &str, script: &str) -> Result<(), String> {
        let req_id = extract_req_id(script);
        *self.last_eval_req_id.lock().unwrap() = Some(req_id);
        let behavior = *self.eval_behavior.lock().unwrap();
        if matches!(behavior, EvalBehavior::DropNeverRespond) {
            return Ok(());
        }

        let port = self.port;
        let secret = self.internal_secret.clone();
        let label_owned = label.to_string();
        let is_eval_expr = script.contains("var __expr = ");
        std::thread::spawn(move || {
            let val = if is_eval_expr {
                json!({ "kind": "eval", "window": label_owned, "sum": 42 })
            } else {
                json!({ "ok": true, "kind": "call_fn", "window": label_owned })
            };
            let _ = post_internal(
                port,
                &secret,
                "exec_result",
                &json!({
                    "req_id": req_id,
                    "ok": true,
                    "value": val,
                    "error": null,
                    "location_href": "tauri://localhost/index.html"
                }),
            );
        });
        Ok(())
    }

    fn navigate(&self, label: &str, target: &str) -> Result<(), String> {
        self.navigated_urls
            .lock()
            .unwrap()
            .push((label.to_string(), target.to_string()));
        if let Some(win) = self.windows.lock().unwrap().iter_mut().find(|w| w.label == label) {
            win.url = Some(target.to_string());
        }
        Ok(())
    }

    fn capture_screenshot_png(&self, label: &str) -> Result<Vec<u8>, String> {
        if self.windows.lock().unwrap().iter().any(|w| w.label == label) {
            Ok(FAKE_PNG.to_vec())
        } else {
            Err(format!("window '{label}' missing"))
        }
    }
}

fn start_test_server(
    external_token: Option<&str>,
    internal_secret: &str,
    exec_timeout: Duration,
    windows: Vec<LiveWindowInfo>,
) -> (u16, Arc<QaDriverState>, Arc<MockBackend>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral loopback port");
    let port = listener.local_addr().unwrap().port();
    let state = Arc::new(QaDriverState::with_exec_timeout(
        port,
        external_token.map(str::to_string),
        internal_secret.to_string(),
        exec_timeout,
    ));
    let backend = Arc::new(MockBackend::new(port, internal_secret.to_string(), windows));
    let s = Arc::clone(&state);
    let b: Arc<dyn QaDriverBackend> = backend.clone();
    std::thread::spawn(move || serve_on_listener(listener, s, b));
    (port, state, backend)
}

#[tokio::test]
async fn tc_64_02_http_protocol_auth_cors_errors_timeouts_and_keepalive_reuse() {
    let ext_tok = "qa-ext-tok";
    let int_sec = "0123456789abcdef0123456789abcdef";
    let (port, state, backend) = start_test_server(
        Some(ext_tok),
        int_sec,
        Duration::from_millis(150),
        vec![
            LiveWindowInfo {
                label: "deck main".into(),
                title: "PyroSyncX Main".into(),
                url: Some("tauri://localhost/".into()),
                visible: Some(true),
                cg_window_id: None,
            },
            LiveWindowInfo {
                label: "settings".into(),
                title: "Audio Settings".into(),
                url: Some("tauri://localhost/settings".into()),
                visible: Some(true),
                cg_window_id: None,
            },
        ],
    );

    // 1. 401 on missing/wrong external token & NO Access-Control-Allow-Origin header
    let resp_no_tok = send_raw_http(
        port,
        format!("GET /__splitflow/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
    );
    assert!(resp_no_tok.starts_with("HTTP/1.1 401 "), "got: {resp_no_tok}");
    assert!(!resp_no_tok.to_ascii_lowercase().contains("access-control-allow-origin"));

    let resp_bad_tok = send_raw_http(
        port,
        format!(
            "GET /__splitflow/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Splitflow-Token: wrong\r\n\r\n"
        )
        .as_bytes(),
    );
    assert!(resp_bad_tok.starts_with("HTTP/1.1 401 "), "got: {resp_bad_tok}");

    // 2. 400 malformed HTTP & 413 oversized Content-Length (> 2 MiB)
    let resp_400 = send_raw_http(port, b"NOT_A_VALID_REQUEST_LINE\r\n\r\n");
    assert!(resp_400.starts_with("HTTP/1.1 400 "), "got: {resp_400}");

    let resp_413 = send_raw_http(
        port,
        format!(
            "POST /__splitflow/v1/exec HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Splitflow-Token: {ext_tok}\r\nContent-Length: 3000000\r\n\r\n"
        )
        .as_bytes(),
    );
    assert!(resp_413.starts_with("HTTP/1.1 413 "), "got: {resp_413}");

    // 3. 404 unknown route & 405 wrong method
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let r404 = client
        .get(format!("{base}/__splitflow/v1/unknown"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(r404.status(), 404);

    let r405 = client
        .delete(format!("{base}/__splitflow/v1/health"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(r405.status(), 405);

    // 4. Internal CORS OPTIONS preflight (204) & bad internal token (401)
    let opt = send_raw_http(
        port,
        format!(
            "OPTIONS /__splitflow/v1/_internal/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: tauri://localhost\r\n\r\n"
        )
        .as_bytes(),
    );
    assert!(opt.starts_with("HTTP/1.1 204 "), "got: {opt}");
    assert!(opt.contains("Access-Control-Allow-Origin: *"));
    assert!(opt.to_ascii_lowercase().contains("x-splitflow-internal-token"));
    assert!(
        !opt.to_ascii_lowercase().contains("content-length:"),
        "204 No Content must omit Content-Length per RFC 9110"
    );

    let bad_int = post_internal(port, "wrong-secret", "heartbeat", &json!({ "label": "deck main" }));
    assert!(bad_int.starts_with("HTTP/1.1 401 "), "got: {bad_int}");

    // 5. Before heartbeat: /health reports windows: []
    let h_pre: HealthResponse = client
        .get(format!("{base}/__splitflow/v1/health"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h_pre.runtime, "tauri");
    assert!(h_pre.is_tauri_bridge_active);
    assert!(h_pre.windows.is_empty());

    // 6. Send heartbeats for both windows + report 1 uncaught & 1 console_error
    assert!(post_internal(port, int_sec, "heartbeat", &json!({ "label": "deck main" })).starts_with("HTTP/1.1 200 "));
    assert!(post_internal(port, int_sec, "heartbeat", &json!({ "label": "settings" })).starts_with("HTTP/1.1 200 "));
    assert!(post_internal(
        port,
        int_sec,
        "error",
        &json!({ "kind": "uncaught", "message": "boom-uncaught" })
    )
    .starts_with("HTTP/1.1 200 "));
    assert!(post_internal(
        port,
        int_sec,
        "error",
        &json!({ "kind": "console_error", "message": "boom-console" })
    )
    .starts_with("HTTP/1.1 200 "));

    // 7. /exec drains buffered errors and returns all 8 fields
    let exec_res: ExecResponse = client
        .post(format!("{base}/__splitflow/v1/exec"))
        .header("x-splitflow-token", ext_tok)
        .json(&json!({ "op": "eval", "expression": "40 + 2" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(exec_res.ok);
    assert_eq!(exec_res.uncaught_exceptions, vec!["boom-uncaught".to_string()]);
    assert_eq!(exec_res.console_errors, vec!["boom-console".to_string()]);
    assert_eq!(exec_res.active_window.as_deref(), Some("deck main"));

    // Subsequent /health sees drained (empty) error buffers
    let h_post: HealthResponse = client
        .get(format!("{base}/__splitflow/v1/health"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(h_post.uncaught_exceptions.is_empty());
    assert!(h_post.console_errors.is_empty());
    assert_eq!(h_post.windows.len(), 2);

    // 8. switch_window success (substring) & failure
    let sw_ok: ExecResponse = client
        .post(format!("{base}/__splitflow/v1/exec"))
        .header("x-splitflow-token", ext_tok)
        .json(&json!({ "op": "switch_window", "target": "settings" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sw_ok.ok);
    assert_eq!(sw_ok.active_window.as_deref(), Some("settings"));

    let sw_miss: ExecResponse = client
        .post(format!("{base}/__splitflow/v1/exec"))
        .header("x-splitflow-token", ext_tok)
        .json(&json!({ "op": "switch_window", "target": "nonexistent-win" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!sw_miss.ok);
    assert!(sw_miss.error.as_deref().unwrap_or("").contains("not found"));

    // 9. Percent-decoded ?window=deck%20main screenshot returns valid PNG + Connection: close
    let shot_resp = client
        .get(format!("{base}/__splitflow/v1/screenshot?window=deck%20main"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap();
    assert_eq!(shot_resp.status(), 200);
    assert_eq!(
        shot_resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        shot_resp.headers().get("connection").and_then(|v| v.to_str().ok()),
        Some("close")
    );
    let png_bytes = shot_resp.bytes().await.unwrap();
    assert!(png_bytes.starts_with(PNG_MAGIC_HEADER));

    // 10. Closed window pruning: remove "settings" from live windows; /health prunes it and resets active_window
    backend.set_windows(vec![LiveWindowInfo {
        label: "deck main".into(),
        title: "PyroSyncX Main".into(),
        url: Some("tauri://localhost/".into()),
        visible: Some(true),
        cg_window_id: None,
    }]);
    let h_pruned: HealthResponse = client
        .get(format!("{base}/__splitflow/v1/health"))
        .header("x-splitflow-token", ext_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h_pruned.windows.len(), 1);
    assert_eq!(h_pruned.windows[0].label, "deck main");
    assert_eq!(h_pruned.active_window.as_deref(), Some("deck main"));

    // 11. Exec timeout cleans up pending_execs and safely ignores late callback
    backend.set_eval_behavior(EvalBehavior::DropNeverRespond);
    let timed_out: ExecResponse = client
        .post(format!("{base}/__splitflow/v1/exec"))
        .header("x-splitflow-token", ext_tok)
        .json(&json!({ "op": "eval", "expression": "await new Promise(() => {})" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!timed_out.ok);
    assert!(timed_out.error.as_deref().unwrap_or("").contains("timed out"));
    assert_eq!(state.pending_exec_count(), 0);

    let late_id = backend.last_req_id().expect("captured timed out req_id");
    let late_resp = post_internal(
        port,
        int_sec,
        "exec_result",
        &json!({ "req_id": late_id, "ok": true, "value": 99 }),
    );
    assert!(late_resp.starts_with("HTTP/1.1 200 "));
    assert_eq!(state.pending_exec_count(), 0);

    // 12. Sequential reuse of the same reqwest::Client across >= 5 mixed requests
    backend.set_eval_behavior(EvalBehavior::ImmediateCallback);
    for _ in 0..5 {
        let r = client
            .get(format!("{base}/__splitflow/v1/health"))
            .header("x-splitflow-token", ext_tok)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let e = client
            .post(format!("{base}/__splitflow/v1/exec"))
            .header("x-splitflow-token", ext_tok)
            .json(&json!({ "op": "eval", "expression": "1 + 1" }))
            .send()
            .await
            .unwrap();
        assert_eq!(e.status(), 200);
    }
}

#[tokio::test]
async fn tc_64_03_real_tauri_driver_session_loopback_interop_and_init_script_contract() {
    // 1. Verify init script contract (no Tauri ACL plugin commands, safe console.error, rAF, internal token)
    let init_js = build_init_script(43123, "sec-abc-123");
    assert!(init_js.contains("__SPLITFLOW_QA_INSTALLED__"));
    assert!(init_js.contains("__SPLITFLOW_QA__"));
    assert!(init_js.contains("sampleCount"));
    assert!(init_js.contains("p95Ms"));
    assert!(init_js.contains("resetRaf"));
    assert!(init_js.contains("/__splitflow/v1/_internal"));
    assert!(init_js.contains("heartbeat"));
    assert!(init_js.contains("X-Splitflow-Internal-Token"));
    assert!(init_js.contains("origConsoleError.apply"));
    assert!(init_js.contains("[Circular]"));
    assert!(
        !init_js.contains("plugin:splitflow-tauri-qa|"),
        "must not invoke Tauri ACL-blocked plugin commands"
    );

    // 2. Start real loopback server and connect via splitflow-verifier-cdp::TauriDriverSession
    let ext_tok = "interop-tok";
    let int_sec = "fedcba9876543210fedcba9876543210";
    let (port, _state, backend) = start_test_server(
        Some(ext_tok),
        int_sec,
        Duration::from_secs(5),
        vec![
            LiveWindowInfo {
                label: "main".into(),
                title: "Main Window".into(),
                url: Some("tauri://localhost/index.html".into()),
                visible: Some(true),
                cg_window_id: None, // Forces TauriDriverSession::capture_screenshot to use /__splitflow/v1/screenshot
            },
            LiveWindowInfo {
                label: "inspector".into(),
                title: "Inspector".into(),
                url: Some("tauri://localhost/inspector.html".into()),
                visible: Some(true),
                cg_window_id: None,
            },
        ],
    );

    // Simulate WebView DOM-ready heartbeats arriving slightly after server start
    let port_bg = port;
    let sec_bg = int_sec.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        let _ = post_internal(port_bg, &sec_bg, "heartbeat", &json!({ "label": "main" }));
        let _ = post_internal(port_bg, &sec_bg, "heartbeat", &json!({ "label": "inspector" }));
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let canonical_wt = tmp_dir.path().canonicalize().unwrap();
    let base_url = Url::parse(&format!("http://127.0.0.1:{port}")).unwrap();
    let http_client = reqwest::Client::new();
    let mut guards = Vec::new();

    let mut session = TauriDriverSession::connect_and_verify(
        base_url,
        Some(ext_tok.to_string()),
        http_client,
        Duration::from_secs(5),
        None,
        &mut guards,
        Duration::from_millis(100),
        false,
        &canonical_wt,
    )
    .await
    .expect("TauriDriverSession::connect_and_verify must succeed against splitflow-tauri-qa");

    // call_fn
    let fn_val = session
        .call_fn(
            "function(x) { return { ok: true, x: x }; }",
            vec![json!(7)],
            Duration::from_secs(3),
            &canonical_wt,
        )
        .await
        .expect("call_fn interop");
    assert_eq!(fn_val.get("ok").and_then(Value::as_bool), Some(true));
    assert_eq!(fn_val.get("window").and_then(Value::as_str), Some("main"));

    // eval_expr
    let eval_val = session
        .eval_expr("21 * 2", Duration::from_secs(3), &canonical_wt)
        .await
        .expect("eval_expr interop");
    assert_eq!(eval_val.get("sum").and_then(Value::as_i64), Some(42));

    // navigate
    session
        .navigate(
            "tauri://localhost/deck",
            Duration::from_secs(3),
            Duration::ZERO,
            &canonical_wt,
        )
        .await
        .expect("navigate interop");
    assert_eq!(
        backend.navigated_urls.lock().unwrap().as_slice(),
        &[("main".to_string(), "tauri://localhost/deck".to_string())]
    );

    // switch_window
    session
        .switch_window("inspector", Duration::from_secs(3), &canonical_wt)
        .await
        .expect("switch_window interop");

    // capture_screenshot via GET /__splitflow/v1/screenshot?window=inspector
    let shot_path = session
        .capture_screenshot(&canonical_wt, "interop.png", Duration::from_secs(3))
        .await
        .expect("capture_screenshot interop");
    let saved_bytes = std::fs::read(&shot_path).expect("screenshot saved on disk");
    assert!(saved_bytes.starts_with(PNG_MAGIC_HEADER));
}
