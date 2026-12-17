//! SplitFlow `/__splitflow/v1/*` loopback HTTP/1.1 wire protocol, constant-time token verification,
//! authenticated `/__splitflow/v1/_internal/*` callbacks (zero Tauri ACL boilerplate), and
//! concurrency-safe QA driver state machine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;

use crate::init_script::{build_call_fn_script, build_eval_script};

pub const MAX_HEADER_BYTES: usize = 64 * 1024;
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ERROR_ITEMS: usize = 200;
pub const MAX_ERROR_ENTRY_BYTES: usize = 2048;
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(12);

/// Window descriptor serialized in `GET /__splitflow/v1/health`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowDescriptor {
    pub label: String,
    pub visible: Option<bool>,
    pub cg_window_id: Option<u32>,
    pub url: Option<String>,
}

/// Response body for `GET /__splitflow/v1/health` (1:1 compatible with `TauriHealthResponse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthResponse {
    pub runtime: String,
    pub is_tauri_bridge_active: bool,
    pub active_window: Option<String>,
    pub windows: Vec<WindowDescriptor>,
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
}

/// Request body for `POST /__splitflow/v1/exec`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExecRequest {
    #[serde(default)]
    pub window: Option<String>,
    #[serde(default)]
    pub op: String,
    #[serde(default)]
    pub fn_decl: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<Value>>,
    #[serde(default)]
    pub expression: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
}

/// Response body for `POST /__splitflow/v1/exec` (1:1 compatible with `TauriExecResponse`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExecResponse {
    pub ok: bool,
    pub value: Value,
    pub error: Option<String>,
    pub active_window: Option<String>,
    pub location_href: Option<String>,
    pub cg_window_id: Option<u32>,
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalHeartbeatRequest {
    pub label: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalErrorRequest {
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InternalExecResultRequest {
    pub req_id: u64,
    pub ok: bool,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub location_href: Option<String>,
}

/// Live window metadata supplied by the runtime backend (real Tauri `AppHandle` or test harness).
#[derive(Debug, Clone)]
pub struct LiveWindowInfo {
    pub label: String,
    pub title: String,
    pub url: Option<String>,
    pub visible: Option<bool>,
    pub cg_window_id: Option<u32>,
}

/// Runtime abstraction decoupling HTTP routing from Tauri's `AppHandle` for deterministic testing.
pub trait QaDriverBackend: Send + Sync + 'static {
    fn list_live_windows(&self) -> Vec<LiveWindowInfo>;
    fn eval_js(&self, label: &str, script: &str) -> Result<(), String>;
    fn navigate(&self, label: &str, target: &str) -> Result<(), String>;
    fn capture_screenshot_png(&self, label: &str) -> Result<Vec<u8>, String>;
}

/// Constant-time token verification using `subtle::ConstantTimeEq`.
///
/// When `expected` is `None`, authentication is disabled and this returns `true`.
pub fn verify_token(expected: Option<&str>, provided: Option<&str>) -> bool {
    let Some(exp) = expected else {
        return true;
    };
    let Some(got) = provided else {
        return false;
    };
    let exp_bytes = exp.as_bytes();
    let got_bytes = got.as_bytes();
    if exp_bytes.len() != got_bytes.len() {
        return false;
    }
    bool::from(exp_bytes.ct_eq(got_bytes))
}

/// Percent-decode a URL query parameter value (`+` as space and `%XX` UTF-8 bytes).
pub fn percent_decode_query_value(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// UTF-8 safe truncation to at most `max_bytes` bytes.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

struct InnerState {
    active_window: Option<String>,
    ready_windows: HashSet<String>,
    pending_execs: HashMap<u64, mpsc::SyncSender<InternalExecResultRequest>>,
    uncaught_exceptions: VecDeque<String>,
    console_errors: VecDeque<String>,
}

/// Thread-safe state shared between loopback HTTP handlers and internal callback endpoints.
pub struct QaDriverState {
    pub port: u16,
    pub external_token: Option<String>,
    pub internal_secret: String,
    pub exec_timeout: Duration,
    next_req_id: AtomicU64,
    inner: Mutex<InnerState>,
}

impl QaDriverState {
    pub fn new(port: u16, external_token: Option<String>, internal_secret: String) -> Self {
        Self::with_exec_timeout(port, external_token, internal_secret, DEFAULT_EXEC_TIMEOUT)
    }

    pub fn with_exec_timeout(
        port: u16,
        external_token: Option<String>,
        internal_secret: String,
        exec_timeout: Duration,
    ) -> Self {
        Self {
            port,
            external_token,
            internal_secret,
            exec_timeout,
            next_req_id: AtomicU64::new(1),
            inner: Mutex::new(InnerState {
                active_window: None,
                ready_windows: HashSet::new(),
                pending_execs: HashMap::new(),
                uncaught_exceptions: VecDeque::new(),
                console_errors: VecDeque::new(),
            }),
        }
    }

    pub fn record_heartbeat(&self, label: String) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.ready_windows.insert(label.clone());
            if guard.active_window.is_none() {
                guard.active_window = Some(label);
            }
        }
    }

    pub fn record_error(&self, kind: &str, message: &str) {
        let truncated = truncate_utf8_bytes(message, MAX_ERROR_ENTRY_BYTES);
        if let Ok(mut guard) = self.inner.lock() {
            let queue = if kind == "console_error" {
                &mut guard.console_errors
            } else {
                &mut guard.uncaught_exceptions
            };
            if queue.len() >= MAX_ERROR_ITEMS {
                queue.pop_front();
            }
            queue.push_back(truncated);
        }
    }

    pub fn complete_exec(&self, payload: InternalExecResultRequest) -> bool {
        let sender = self
            .inner
            .lock()
            .ok()
            .and_then(|mut guard| guard.pending_execs.remove(&payload.req_id));
        if let Some(tx) = sender {
            let _ = tx.send(payload);
            true
        } else {
            false
        }
    }

    pub fn pending_exec_count(&self) -> usize {
        self.inner
            .lock()
            .map(|guard| guard.pending_execs.len())
            .unwrap_or(0)
    }

    fn drain_errors(&self) -> (Vec<String>, Vec<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            let uncaught = guard.uncaught_exceptions.drain(..).collect();
            let console = guard.console_errors.drain(..).collect();
            (uncaught, console)
        } else {
            (Vec::new(), Vec::new())
        }
    }

    fn register_pending_exec(&self) -> (u64, mpsc::Receiver<InternalExecResultRequest>) {
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending_execs.insert(req_id, tx);
        }
        (req_id, rx)
    }

    fn remove_pending_exec(&self, req_id: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending_execs.remove(&req_id);
        }
    }

    /// Prune closed windows from `ready_windows` and keep `active_window` pointing at a live ready
    /// window (deterministic lexicographical fallback). Returns sorted live+ready windows and the
    /// current `active_window`.
    fn prune_and_collect_ready(
        &self,
        live_windows: &[LiveWindowInfo],
    ) -> (Vec<LiveWindowInfo>, Option<String>) {
        let live_labels: HashSet<&str> = live_windows.iter().map(|w| w.label.as_str()).collect();
        let mut sorted_live: Vec<LiveWindowInfo> = live_windows.to_vec();
        sorted_live.sort_by(|a, b| a.label.cmp(&b.label));

        let Ok(mut guard) = self.inner.lock() else {
            return (Vec::new(), None);
        };

        guard.ready_windows.retain(|lbl| live_labels.contains(lbl.as_str()));

        let ready_live: Vec<LiveWindowInfo> = sorted_live
            .into_iter()
            .filter(|w| guard.ready_windows.contains(&w.label))
            .collect();

        if ready_live.is_empty() {
            guard.active_window = None;
            return (Vec::new(), None);
        }

        let active_still_live = guard
            .active_window
            .as_deref()
            .map(|a| ready_live.iter().any(|w| w.label == a))
            .unwrap_or(false);
        if !active_still_live {
            guard.active_window = Some(ready_live[0].label.clone());
        }

        (ready_live, guard.active_window.clone())
    }

    fn set_active_window(&self, label: String) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.active_window = Some(label);
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum ParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
    Eof,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    extra_headers: Vec<(&'static str, &'static str)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn json(status: u16, reason: &'static str, value: &impl Serialize) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            reason,
            content_type: "application/json",
            extra_headers: Vec::new(),
            body,
        }
    }

    fn json_internal_ok() -> Self {
        let mut resp = Self::json(200, "OK", &json!({ "ok": true }));
        resp.extra_headers.push(("Access-Control-Allow-Origin", "*"));
        resp
    }

    fn text(status: u16, reason: &'static str, msg: &str) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            extra_headers: Vec::new(),
            body: msg.as_bytes().to_vec(),
        }
    }

    fn cors_preflight_204() -> Self {
        Self {
            status: 204,
            reason: "No Content",
            content_type: "text/plain",
            extra_headers: vec![
                ("Access-Control-Allow-Origin", "*"),
                ("Access-Control-Allow-Methods", "POST, OPTIONS"),
                (
                    "Access-Control-Allow-Headers",
                    "content-type, x-splitflow-internal-token",
                ),
                ("Access-Control-Max-Age", "600"),
            ],
            body: Vec::new(),
        }
    }
}

/// Serve the SplitFlow Loopback QA HTTP/1.1 protocol on `listener` until `listener` closes.
pub fn serve_on_listener(
    listener: TcpListener,
    state: Arc<QaDriverState>,
    backend: Arc<dyn QaDriverBackend>,
) {
    for stream_res in listener.incoming() {
        let Ok(stream) = stream_res else {
            continue;
        };
        let state_cl = Arc::clone(&state);
        let backend_cl = Arc::clone(&backend);
        std::thread::spawn(move || {
            handle_connection(stream, state_cl, backend_cl);
        });
    }
}

fn handle_connection(
    mut stream: TcpStream,
    state: Arc<QaDriverState>,
    backend: Arc<dyn QaDriverBackend>,
) {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));

    let resp = match read_http_request(&mut stream) {
        Ok(req) => route_request(req, &state, &*backend),
        Err(ParseError::Eof) => return,
        Err(ParseError::BadRequest(msg)) => HttpResponse::text(400, "Bad Request", msg),
        Err(ParseError::PayloadTooLarge) => {
            HttpResponse::text(413, "Payload Too Large", "request body exceeds 2 MiB limit")
        }
    };

    let _ = write_http_response(&mut stream, &resp);
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, ParseError> {
    let mut buf = Vec::new();
    let mut limited = reader.by_ref().take((max_bytes + 1) as u64);
    let n = limited
        .read_until(b'\n', &mut buf)
        .map_err(|_| ParseError::Eof)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        return Err(ParseError::BadRequest("header line exceeds 64 KiB limit"));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| ParseError::BadRequest("non-UTF-8 HTTP header"))
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, ParseError> {
    let mut reader = BufReader::new(stream);
    let Some(request_line) = read_bounded_line(&mut reader, MAX_HEADER_BYTES)? else {
        return Err(ParseError::Eof);
    };

    let trimmed = request_line.trim_end_matches(['\r', '\n']);
    let mut parts = trimmed.split_whitespace();
    let method = parts
        .next()
        .ok_or(ParseError::BadRequest("missing HTTP method"))?
        .to_string();
    let raw_target = parts
        .next()
        .ok_or(ParseError::BadRequest("missing request target"))?;
    let version = parts
        .next()
        .ok_or(ParseError::BadRequest("missing HTTP version"))?;
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return Err(ParseError::BadRequest("invalid HTTP request line"));
    }

    let (path, query) = split_path_and_query(raw_target);

    let mut headers = HashMap::new();
    let mut header_bytes = request_line.len();
    loop {
        let remaining = MAX_HEADER_BYTES.saturating_sub(header_bytes);
        let Some(line) = read_bounded_line(&mut reader, remaining)? else {
            return Err(ParseError::BadRequest("unexpected EOF in headers"));
        };
        header_bytes += line.len();
        if header_bytes > MAX_HEADER_BYTES {
            return Err(ParseError::BadRequest("headers exceed 64 KiB limit"));
        }
        let line_trimmed = line.trim_end_matches(['\r', '\n']);
        if line_trimmed.is_empty() {
            break;
        }
        let Some((name, val)) = line_trimmed.split_once(':') else {
            return Err(ParseError::BadRequest("malformed HTTP header"));
        };
        headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
    }

    let content_length = match headers.get("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| ParseError::BadRequest("invalid Content-Length header"))?,
        None => 0,
    };

    if content_length > MAX_BODY_BYTES {
        return Err(ParseError::PayloadTooLarge);
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| ParseError::BadRequest("truncated request body"))?;
    }

    Ok(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn split_path_and_query(raw_target: &str) -> (String, HashMap<String, String>) {
    let (path_part, query_part) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let mut query = HashMap::new();
    if let Some(qs) = query_part {
        for pair in qs.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            query.insert(
                percent_decode_query_value(k),
                percent_decode_query_value(v),
            );
        }
    }
    (path_part.to_string(), query)
}

fn write_http_response(stream: &mut TcpStream, resp: &HttpResponse) -> std::io::Result<()> {
    let mut head = if resp.status == 204 {
        format!("HTTP/1.1 {} {}\r\nConnection: close\r\n", resp.status, resp.reason)
    } else {
        format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            resp.status,
            resp.reason,
            resp.content_type,
            resp.body.len()
        )
    };
    for (k, v) in &resp.extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !resp.body.is_empty() {
        stream.write_all(&resp.body)?;
    }
    stream.flush()
}

fn route_request(
    req: ParsedHttpRequest,
    state: &QaDriverState,
    backend: &dyn QaDriverBackend,
) -> HttpResponse {
    // Internal loopback callbacks: CORS preflight + per-process internal secret auth
    if req.path.starts_with("/__splitflow/v1/_internal/") {
        if req.method == "OPTIONS" {
            return HttpResponse::cors_preflight_204();
        }
        let provided = req
            .headers
            .get("x-splitflow-internal-token")
            .map(String::as_str);
        if !verify_token(Some(state.internal_secret.as_str()), provided) {
            let mut r = HttpResponse::text(401, "Unauthorized", "invalid internal token");
            r.extra_headers.push(("Access-Control-Allow-Origin", "*"));
            return r;
        }
        if req.method != "POST" {
            let mut r = HttpResponse::text(405, "Method Not Allowed", "expected POST");
            r.extra_headers.push(("Access-Control-Allow-Origin", "*"));
            return r;
        }
        return handle_internal_post(&req.path, &req.body, state);
    }

    // External SplitFlow driver endpoints: enforce x-splitflow-token; NO CORS headers
    let provided = req.headers.get("x-splitflow-token").map(String::as_str);
    if !verify_token(state.external_token.as_deref(), provided) {
        return HttpResponse::text(401, "Unauthorized", "invalid or missing x-splitflow-token");
    }

    match req.path.as_str() {
        "/__splitflow/v1/health" => {
            if req.method != "GET" {
                return HttpResponse::text(405, "Method Not Allowed", "expected GET");
            }
            handle_health(state, backend)
        }
        "/__splitflow/v1/exec" => {
            if req.method != "POST" {
                return HttpResponse::text(405, "Method Not Allowed", "expected POST");
            }
            handle_exec(&req.body, state, backend)
        }
        "/__splitflow/v1/screenshot" => {
            if req.method != "GET" {
                return HttpResponse::text(405, "Method Not Allowed", "expected GET");
            }
            let win_param = req.query.get("window").map(String::as_str);
            handle_screenshot(win_param, state, backend)
        }
        _ => HttpResponse::text(404, "Not Found", "unknown splitflow QA endpoint"),
    }
}

fn handle_internal_post(path: &str, body: &[u8], state: &QaDriverState) -> HttpResponse {
    let bad_json = |msg: &str| {
        let mut r = HttpResponse::text(400, "Bad Request", msg);
        r.extra_headers.push(("Access-Control-Allow-Origin", "*"));
        r
    };

    match path {
        "/__splitflow/v1/_internal/heartbeat" => {
            let Ok(payload) = serde_json::from_slice::<InternalHeartbeatRequest>(body) else {
                return bad_json("invalid heartbeat JSON");
            };
            if !payload.label.trim().is_empty() {
                state.record_heartbeat(payload.label);
            }
            HttpResponse::json_internal_ok()
        }
        "/__splitflow/v1/_internal/error" => {
            let Ok(payload) = serde_json::from_slice::<InternalErrorRequest>(body) else {
                return bad_json("invalid error JSON");
            };
            state.record_error(&payload.kind, &payload.message);
            HttpResponse::json_internal_ok()
        }
        "/__splitflow/v1/_internal/exec_result" => {
            let Ok(payload) = serde_json::from_slice::<InternalExecResultRequest>(body) else {
                return bad_json("invalid exec_result JSON");
            };
            let _ = state.complete_exec(payload);
            HttpResponse::json_internal_ok()
        }
        _ => {
            let mut r = HttpResponse::text(404, "Not Found", "unknown internal endpoint");
            r.extra_headers.push(("Access-Control-Allow-Origin", "*"));
            r
        }
    }
}

fn handle_health(state: &QaDriverState, backend: &dyn QaDriverBackend) -> HttpResponse {
    let live = backend.list_live_windows();
    let (ready_live, active_window) = state.prune_and_collect_ready(&live);
    let (uncaught_exceptions, console_errors) = state.drain_errors();

    let windows: Vec<WindowDescriptor> = ready_live
        .into_iter()
        .map(|w| WindowDescriptor {
            label: w.label,
            visible: w.visible,
            cg_window_id: w.cg_window_id,
            url: w.url,
        })
        .collect();

    let payload = HealthResponse {
        runtime: "tauri".to_string(),
        is_tauri_bridge_active: true,
        active_window,
        windows,
        uncaught_exceptions,
        console_errors,
    };
    HttpResponse::json(200, "OK", &payload)
}

fn handle_exec(body: &[u8], state: &QaDriverState, backend: &dyn QaDriverBackend) -> HttpResponse {
    let Ok(req) = serde_json::from_slice::<ExecRequest>(body) else {
        return HttpResponse::text(400, "Bad Request", "invalid exec JSON body");
    };

    let live = backend.list_live_windows();
    let (ready_live, active_window) = state.prune_and_collect_ready(&live);

    if req.op == "switch_window" {
        return handle_switch_window(&req, &ready_live, active_window, state);
    }

    // Target window resolution order: req.window -> state.active_window -> first ready live window
    let target_label = req
        .window
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| active_window.clone())
        .or_else(|| ready_live.first().map(|w| w.label.clone()));

    let Some(target_label) = target_label else {
        let (uncaught, console) = state.drain_errors();
        return HttpResponse::json(
            200,
            "OK",
            &ExecResponse {
                ok: false,
                value: Value::Null,
                error: Some("no ready target window available".into()),
                active_window,
                location_href: None,
                cg_window_id: None,
                uncaught_exceptions: uncaught,
                console_errors: console,
            },
        );
    };

    let Some(win_info) = live.iter().find(|w| w.label == target_label) else {
        let (uncaught, console) = state.drain_errors();
        return HttpResponse::json(
            200,
            "OK",
            &ExecResponse {
                ok: false,
                value: Value::Null,
                error: Some(format!("target window '{target_label}' not found")),
                active_window,
                location_href: None,
                cg_window_id: None,
                uncaught_exceptions: uncaught,
                console_errors: console,
            },
        );
    };

    match req.op.as_str() {
        "navigate" => {
            let target = req.target.as_deref().unwrap_or("").trim();
            if target.is_empty() {
                let (uncaught, console) = state.drain_errors();
                return HttpResponse::json(
                    200,
                    "OK",
                    &ExecResponse {
                        ok: false,
                        value: Value::Null,
                        error: Some("navigate requires non-empty 'target'".into()),
                        active_window: Some(target_label),
                        location_href: win_info.url.clone(),
                        cg_window_id: win_info.cg_window_id,
                        uncaught_exceptions: uncaught,
                        console_errors: console,
                    },
                );
            }
            let nav_res = backend.navigate(&target_label, target);
            let (uncaught, console) = state.drain_errors();
            let resolved_href = url::Url::parse(target)
                .map(|u| u.to_string())
                .ok()
                .or_else(|| {
                    win_info
                        .url
                        .as_deref()
                        .and_then(|base| url::Url::parse(base).ok())
                        .and_then(|base| base.join(target).ok())
                        .map(|u| u.to_string())
                })
                .or_else(|| win_info.url.clone());
            match nav_res {
                Ok(()) => HttpResponse::json(
                    200,
                    "OK",
                    &ExecResponse {
                        ok: true,
                        value: Value::Null,
                        error: None,
                        active_window: Some(target_label),
                        location_href: resolved_href,
                        cg_window_id: win_info.cg_window_id,
                        uncaught_exceptions: uncaught,
                        console_errors: console,
                    },
                ),
                Err(err) => HttpResponse::json(
                    200,
                    "OK",
                    &ExecResponse {
                        ok: false,
                        value: Value::Null,
                        error: Some(err),
                        active_window: Some(target_label),
                        location_href: win_info.url.clone(),
                        cg_window_id: win_info.cg_window_id,
                        uncaught_exceptions: uncaught,
                        console_errors: console,
                    },
                ),
            }
        }
        "call_fn" | "eval" => {
            let (req_id, rx) = state.register_pending_exec();
            let script = if req.op == "call_fn" {
                let Some(fn_decl) = req.fn_decl.as_deref().filter(|s| !s.trim().is_empty()) else {
                    state.remove_pending_exec(req_id);
                    let (uncaught, console) = state.drain_errors();
                    return HttpResponse::json(
                        200,
                        "OK",
                        &ExecResponse {
                            ok: false,
                            value: Value::Null,
                            error: Some("call_fn requires non-empty 'fn_decl'".into()),
                            active_window: Some(target_label),
                            location_href: win_info.url.clone(),
                            cg_window_id: win_info.cg_window_id,
                            uncaught_exceptions: uncaught,
                            console_errors: console,
                        },
                    );
                };
                let args = req.args.as_deref().unwrap_or(&[]);
                build_call_fn_script(state.port, &state.internal_secret, req_id, fn_decl, args)
            } else {
                let Some(expr) = req.expression.as_deref().filter(|s| !s.trim().is_empty()) else {
                    state.remove_pending_exec(req_id);
                    let (uncaught, console) = state.drain_errors();
                    return HttpResponse::json(
                        200,
                        "OK",
                        &ExecResponse {
                            ok: false,
                            value: Value::Null,
                            error: Some("eval requires non-empty 'expression'".into()),
                            active_window: Some(target_label),
                            location_href: win_info.url.clone(),
                            cg_window_id: win_info.cg_window_id,
                            uncaught_exceptions: uncaught,
                            console_errors: console,
                        },
                    );
                };
                build_eval_script(state.port, &state.internal_secret, req_id, expr)
            };

            if let Err(err) = backend.eval_js(&target_label, &script) {
                state.remove_pending_exec(req_id);
                let (uncaught, console) = state.drain_errors();
                return HttpResponse::json(
                    200,
                    "OK",
                    &ExecResponse {
                        ok: false,
                        value: Value::Null,
                        error: Some(format!("webview.eval failed: {err}")),
                        active_window: Some(target_label),
                        location_href: win_info.url.clone(),
                        cg_window_id: win_info.cg_window_id,
                        uncaught_exceptions: uncaught,
                        console_errors: console,
                    },
                );
            }

            match rx.recv_timeout(state.exec_timeout) {
                Ok(cb) => {
                    let (uncaught, console) = state.drain_errors();
                    HttpResponse::json(
                        200,
                        "OK",
                        &ExecResponse {
                            ok: cb.ok,
                            value: cb.value,
                            error: cb.error,
                            active_window: Some(target_label),
                            location_href: cb.location_href.or_else(|| win_info.url.clone()),
                            cg_window_id: win_info.cg_window_id,
                            uncaught_exceptions: uncaught,
                            console_errors: console,
                        },
                    )
                }
                Err(_) => {
                    state.remove_pending_exec(req_id);
                    let (uncaught, console) = state.drain_errors();
                    HttpResponse::json(
                        200,
                        "OK",
                        &ExecResponse {
                            ok: false,
                            value: Value::Null,
                            error: Some(format!(
                                "exec timed out after {}ms",
                                state.exec_timeout.as_millis()
                            )),
                            active_window: Some(target_label),
                            location_href: win_info.url.clone(),
                            cg_window_id: win_info.cg_window_id,
                            uncaught_exceptions: uncaught,
                            console_errors: console,
                        },
                    )
                }
            }
        }
        other => {
            let (uncaught, console) = state.drain_errors();
            HttpResponse::json(
                200,
                "OK",
                &ExecResponse {
                    ok: false,
                    value: Value::Null,
                    error: Some(format!("unsupported exec op '{other}'")),
                    active_window: Some(target_label),
                    location_href: win_info.url.clone(),
                    cg_window_id: win_info.cg_window_id,
                    uncaught_exceptions: uncaught,
                    console_errors: console,
                },
            )
        }
    }
}

fn handle_switch_window(
    req: &ExecRequest,
    ready_live: &[LiveWindowInfo],
    current_active: Option<String>,
    state: &QaDriverState,
) -> HttpResponse {
    let target = req.target.as_deref().unwrap_or("").trim();
    if target.is_empty() {
        let (uncaught, console) = state.drain_errors();
        return HttpResponse::json(
            200,
            "OK",
            &ExecResponse {
                ok: false,
                value: Value::Null,
                error: Some("switch_window requires non-empty 'target'".into()),
                active_window: current_active,
                location_href: None,
                cg_window_id: None,
                uncaught_exceptions: uncaught,
                console_errors: console,
            },
        );
    }

    // `ready_live` is already sorted lexicographically by label for deterministic tie-breaking.
    let target_lower = target.to_ascii_lowercase();
    let matched = ready_live
        .iter()
        .find(|w| w.label == target)
        .or_else(|| {
            ready_live.iter().find(|w| {
                w.title.to_ascii_lowercase().contains(&target_lower)
                    || w.url
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&target_lower)
            })
        });

    let (uncaught, console) = state.drain_errors();
    match matched {
        Some(win) => {
            state.set_active_window(win.label.clone());
            HttpResponse::json(
                200,
                "OK",
                &ExecResponse {
                    ok: true,
                    value: json!({ "active_window": win.label }),
                    error: None,
                    active_window: Some(win.label.clone()),
                    location_href: win.url.clone(),
                    cg_window_id: win.cg_window_id,
                    uncaught_exceptions: uncaught,
                    console_errors: console,
                },
            )
        }
        None => HttpResponse::json(
            200,
            "OK",
            &ExecResponse {
                ok: false,
                value: Value::Null,
                error: Some(format!("window matching '{target}' not found")),
                active_window: current_active,
                location_href: None,
                cg_window_id: None,
                uncaught_exceptions: uncaught,
                console_errors: console,
            },
        ),
    }
}

fn handle_screenshot(
    window_param: Option<&str>,
    state: &QaDriverState,
    backend: &dyn QaDriverBackend,
) -> HttpResponse {
    let live = backend.list_live_windows();
    let (ready_live, active_window) = state.prune_and_collect_ready(&live);

    let target_label = window_param
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(active_window)
        .or_else(|| ready_live.first().map(|w| w.label.clone()));

    let Some(label) = target_label else {
        return HttpResponse::json(
            404,
            "Not Found",
            &json!({ "error": "no active or matching window found for screenshot" }),
        );
    };

    if !live.iter().any(|w| w.label == label) {
        return HttpResponse::json(
            404,
            "Not Found",
            &json!({ "error": format!("window '{label}' not found") }),
        );
    }

    match backend.capture_screenshot_png(&label) {
        Ok(png_bytes) => HttpResponse {
            status: 200,
            reason: "OK",
            content_type: "image/png",
            extra_headers: Vec::new(),
            body: png_bytes,
        },
        Err(err) => HttpResponse::json(
            500,
            "Internal Server Error",
            &json!({ "error": err }),
        ),
    }
}
