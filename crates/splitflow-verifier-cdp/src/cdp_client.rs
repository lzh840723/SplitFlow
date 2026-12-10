use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::warn;
use url::Url;
use uuid::Uuid;

const MAX_CDP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const SAME_DOC_FALLBACK_WAIT: Duration = Duration::from_millis(500);

/// Accumulated CDP telemetry collected asynchronously by [`CdpSession`] (`DD-3`).
#[derive(Debug, Default, Clone)]
pub struct CdpTelemetry {
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub document_http_errors: Vec<String>,
}

/// Lightweight `tokio-tungstenite` Chrome DevTools Protocol (CDP) multiplexer (`DD-3`).
pub struct CdpSession {
    next_id: AtomicU64,
    outbound_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>,
    telemetry: Arc<Mutex<CdpTelemetry>>,
    load_event_tx: broadcast::Sender<()>,
    same_doc_tx: broadcast::Sender<String>,
    io_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl CdpSession {
    /// Connect to a validated loopback CDP WebSocket endpoint (`ws://127.0.0.1:<port>/...`).
    pub async fn connect(ws_url: &Url, timeout: Duration) -> SplitFlowResult<Self> {
        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(MAX_CDP_MESSAGE_BYTES);
        ws_config.max_frame_size = Some(MAX_CDP_MESSAGE_BYTES);

        let (ws_stream, _response) = tokio::time::timeout(
            timeout,
            tokio_tungstenite::connect_async_with_config(ws_url.as_str(), Some(ws_config), false),
        )
        .await
        .map_err(|_| {
            SplitFlowError::Verifier(format!("timed out connecting to CDP WebSocket '{ws_url}'"))
        })?
        .map_err(|err| {
            SplitFlowError::Verifier(format!("failed to connect to CDP WebSocket '{ws_url}': {err}"))
        })?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let telemetry = Arc::new(Mutex::new(CdpTelemetry::default()));
        let (load_event_tx, _) = broadcast::channel::<()>(64);
        let (same_doc_tx, _) = broadcast::channel::<String>(64);

        let writer_handle = tokio::spawn(async move {
            while let Some(text) = outbound_rx.recv().await {
                if let Err(err) = ws_sink.send(Message::Text(text.into())).await {
                    warn!(error = %err, "CDP WebSocket write failed");
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });

        let pending_reader = Arc::clone(&pending);
        let telemetry_reader = Arc::clone(&telemetry);
        let load_tx_reader = load_event_tx.clone();
        let same_doc_tx_reader = same_doc_tx.clone();

        let reader_handle = tokio::spawn(async move {
            while let Some(frame) = ws_source.next().await {
                let text = match frame {
                    Ok(Message::Text(txt)) => txt.to_string(),
                    Ok(Message::Binary(bin)) => String::from_utf8_lossy(&bin).to_string(),
                    Ok(Message::Ping(_)) | Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {
                        continue;
                    }
                    Ok(Message::Close(_)) => break,
                    Err(err) => {
                        warn!(error = %err, "CDP WebSocket read error");
                        break;
                    }
                };

                let Ok(msg) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    let tx_opt = pending_reader
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&id));
                    if let Some(tx) = tx_opt {
                        if let Some(err_obj) = msg.get("error") {
                            let message = err_obj
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown CDP error")
                                .to_string();
                            let _ = tx.send(Err(message));
                        } else {
                            let result = msg.get("result").cloned().unwrap_or_else(|| json!({}));
                            let _ = tx.send(Ok(result));
                        }
                    }
                } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                    handle_cdp_event(
                        method,
                        &params,
                        &telemetry_reader,
                        &load_tx_reader,
                        &same_doc_tx_reader,
                    );
                }
            }

            // Fail any remaining in-flight RPC callers if the socket closed unexpectedly.
            if let Ok(mut map) = pending_reader.lock() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err("CDP WebSocket closed before response".into()));
                }
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            outbound_tx,
            pending,
            telemetry,
            load_event_tx,
            same_doc_tx,
            io_handles: Mutex::new(vec![writer_handle, reader_handle]),
        })
    }

    /// Send a CDP JSON-RPC command and await its response.
    pub async fn send_command(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> SplitFlowResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| SplitFlowError::Verifier("CDP pending map lock poisoned".into()))?;
            map.insert(id, tx);
        }

        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();

        if self.outbound_tx.send(payload).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(SplitFlowError::Verifier(format!(
                "CDP WebSocket channel closed while sending '{method}'"
            )));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err_msg))) => Err(SplitFlowError::Verifier(format!(
                "CDP command '{method}' failed: {err_msg}"
            ))),
            Ok(Err(_)) => Err(SplitFlowError::Verifier(format!(
                "CDP command '{method}' dropped before reply"
            ))),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(SplitFlowError::Verifier(format!(
                    "CDP command '{method}' timed out"
                )))
            }
        }
    }

    /// Enable required CDP domains before any navigation or reload (`DD-3`).
    pub async fn enable_domains(&self, timeout: Duration) -> SplitFlowResult<()> {
        for method in [
            "Runtime.enable",
            "Log.enable",
            "Page.enable",
            "Network.enable",
        ] {
            self.send_command(method, json!({}), timeout).await?;
        }
        Ok(())
    }

    /// Reload the active page (`ignoreCache: true`) and wait for `Page.loadEventFired` + settle.
    pub async fn reload_and_wait(
        &self,
        timeout: Duration,
        post_load_settle: Duration,
    ) -> SplitFlowResult<()> {
        let mut load_rx = self.load_event_tx.subscribe();
        self.send_command("Page.reload", json!({ "ignoreCache": true }), timeout)
            .await?;

        tokio::time::timeout(timeout, wait_for_load_event(&mut load_rx))
            .await
            .map_err(|_| {
                SplitFlowError::Verifier("timed out waiting for Page.loadEventFired on reload".into())
            })??;

        tokio::time::sleep(post_load_settle).await;
        Ok(())
    }

    /// Evaluate a JavaScript expression with `returnByValue: true`.
    pub async fn evaluate_value(
        &self,
        expression: &str,
        timeout: Duration,
    ) -> SplitFlowResult<Value> {
        let resp = self
            .send_command(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": false
                }),
                timeout,
            )
            .await?;

        if let Some(exc) = resp.get("exceptionDetails") {
            let text = format_exception_details(exc);
            self.push_uncaught_exception(text.clone());
            return Err(SplitFlowError::Verifier(format!(
                "Runtime.evaluate threw exception: {text}"
            )));
        }

        Ok(resp
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Navigate to a pre-validated URL, handling both cross-document (`loaderId` present ->
    /// `Page.loadEventFired`) and same-document (`loaderId` omitted/empty ->
    /// `Page.navigatedWithinDocument`) transitions, then optionally capture a PNG screenshot (`DD-3`).
    pub async fn visit_and_capture(
        &self,
        nav_url: &str,
        capture_screenshots: bool,
        screenshot_dir: &Path,
        step_index: usize,
        timeout: Duration,
        post_load_settle: Duration,
    ) -> SplitFlowResult<Option<String>> {
        // Subscribe BEFORE issuing Page.navigate to prevent event races.
        let mut load_rx = self.load_event_tx.subscribe();
        let mut same_doc_rx = self.same_doc_tx.subscribe();

        let nav_resp = self
            .send_command("Page.navigate", json!({ "url": nav_url }), timeout)
            .await?;

        if let Some(err_text) = nav_resp
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let formatted = format!("navigation error on {nav_url}: {err_text}");
            self.push_uncaught_exception(formatted.clone());
            return Err(SplitFlowError::Verifier(formatted));
        }

        let loader_id = nav_resp
            .get("loaderId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        if loader_id.is_some() {
            // Branch A: Cross-document navigation -> wait for Page.loadEventFired.
            tokio::time::timeout(timeout, wait_for_load_event(&mut load_rx))
                .await
                .map_err(|_| {
                    SplitFlowError::Verifier(format!(
                        "timed out waiting for Page.loadEventFired on '{nav_url}'"
                    ))
                })??;
        } else {
            // Branch B: Same-document / hash-fragment navigation -> wait for
            // Page.navigatedWithinDocument with graceful 500ms fallback for no-op hash nav.
            let wait_limit = SAME_DOC_FALLBACK_WAIT.min(timeout);
            let _ = tokio::time::timeout(wait_limit, wait_for_same_doc(&mut same_doc_rx)).await;
        }

        tokio::time::sleep(post_load_settle).await;

        if capture_screenshots {
            let path = self
                .capture_screenshot_png(screenshot_dir, step_index, timeout)
                .await?;
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Capture a PNG screenshot via `Page.captureScreenshot`, validate PNG magic bytes, and
    /// persist atomically (`0o600`) to `<screenshot_dir>/step-<step_index:02>.png` (`DD-3`).
    pub async fn capture_screenshot_png(
        &self,
        screenshot_dir: &Path,
        step_index: usize,
        timeout: Duration,
    ) -> SplitFlowResult<String> {
        let resp = self
            .send_command("Page.captureScreenshot", json!({ "format": "png" }), timeout)
            .await?;

        let b64 = resp
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SplitFlowError::Verifier("Page.captureScreenshot returned empty data".into())
            })?;

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|err| {
                SplitFlowError::Verifier(format!("failed to decode screenshot base64: {err}"))
            })?;

        if bytes.len() < PNG_MAGIC_HEADER.len() || &bytes[..8] != PNG_MAGIC_HEADER {
            return Err(SplitFlowError::Verifier(
                "Page.captureScreenshot payload failed PNG magic header validation".into(),
            ));
        }

        let target_path = screenshot_dir.join(format!("step-{step_index:02}.png"));
        let tmp_path = screenshot_dir.join(format!(".step-{step_index:02}.tmp.{}", Uuid::new_v4().simple()));

        let write_result = (|| -> SplitFlowResult<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, &target_path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result?;

        let canonical = fs::canonicalize(&target_path)?;
        Ok(canonical.to_string_lossy().to_string())
    }

    /// Snapshot accumulated CDP telemetry (`uncaught_exceptions`, `console_errors`, HTTP errors).
    pub fn telemetry_snapshot(&self) -> CdpTelemetry {
        self.telemetry
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn push_uncaught_exception(&self, message: String) {
        if let Ok(mut guard) = self.telemetry.lock() {
            guard.uncaught_exceptions.push(message);
        }
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        if let Ok(mut handles) = self.io_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
    }
}

async fn wait_for_load_event(rx: &mut broadcast::Receiver<()>) -> SplitFlowResult<()> {
    loop {
        match rx.recv().await {
            Ok(()) => return Ok(()),
            Err(broadcast::error::RecvError::Lagged(_)) => return Ok(()),
            Err(broadcast::error::RecvError::Closed) => {
                return Err(SplitFlowError::Verifier(
                    "CDP session closed while waiting for Page.loadEventFired".into(),
                ));
            }
        }
    }
}

async fn wait_for_same_doc(rx: &mut broadcast::Receiver<String>) -> SplitFlowResult<()> {
    loop {
        match rx.recv().await {
            Ok(_) => return Ok(()),
            Err(broadcast::error::RecvError::Lagged(_)) => return Ok(()),
            Err(broadcast::error::RecvError::Closed) => {
                return Err(SplitFlowError::Verifier(
                    "CDP session closed while waiting for Page.navigatedWithinDocument".into(),
                ));
            }
        }
    }
}

fn handle_cdp_event(
    method: &str,
    params: &Value,
    telemetry: &Arc<Mutex<CdpTelemetry>>,
    load_tx: &broadcast::Sender<()>,
    same_doc_tx: &broadcast::Sender<String>,
) {
    match method {
        "Runtime.exceptionThrown" => {
            if let Some(details) = params.get("exceptionDetails") {
                let formatted = format_exception_details(details);
                if let Ok(mut guard) = telemetry.lock() {
                    guard.uncaught_exceptions.push(formatted);
                }
            }
        }
        "Runtime.consoleAPICalled" => {
            if params.get("type").and_then(Value::as_str) == Some("error") {
                let message = format_console_args(params.get("args"));
                if let Ok(mut guard) = telemetry.lock() {
                    guard.console_errors.push(message);
                }
            }
        }
        "Log.entryAdded" => {
            if let Some(entry) = params.get("entry") {
                if entry.get("level").and_then(Value::as_str) == Some("error") {
                    let source = entry
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("log");
                    let text = entry
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("error");
                    let url = entry.get("url").and_then(Value::as_str).unwrap_or("");
                    let formatted = if url.is_empty() {
                        format!("[{source}] {text}")
                    } else {
                        format!("[{source}] {text} ({url})")
                    };
                    if let Ok(mut guard) = telemetry.lock() {
                        guard.console_errors.push(formatted);
                    }
                }
            }
        }
        "Network.responseReceived" => {
            let is_doc = params
                .get("type")
                .and_then(Value::as_str)
                .map(|t| t.eq_ignore_ascii_case("Document"))
                .unwrap_or(false);
            if is_doc {
                if let Some(resp) = params.get("response") {
                    let status = resp.get("status").and_then(Value::as_u64).unwrap_or(0);
                    if status >= 400 {
                        let url = resp.get("url").and_then(Value::as_str).unwrap_or("");
                        let formatted = format!("HTTP {status} on Document '{url}'");
                        if let Ok(mut guard) = telemetry.lock() {
                            guard.document_http_errors.push(formatted);
                        }
                    }
                }
            }
        }
        "Page.loadEventFired" => {
            let _ = load_tx.send(());
        }
        "Page.navigatedWithinDocument" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let _ = same_doc_tx.send(url);
        }
        _ => {}
    }
}

fn format_exception_details(details: &Value) -> String {
    let text = details
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("Uncaught exception");
    let description = details
        .get("exception")
        .and_then(|e| e.get("description"))
        .and_then(Value::as_str)
        .or_else(|| {
            details
                .get("exception")
                .and_then(|e| e.get("value"))
                .and_then(Value::as_str)
        });
    let url = details.get("url").and_then(Value::as_str).unwrap_or("");
    let line = details.get("lineNumber").and_then(Value::as_u64);
    let col = details.get("columnNumber").and_then(Value::as_u64);

    let mut out = match description {
        Some(desc) if !desc.is_empty() && desc != text => format!("{text}: {desc}"),
        _ => text.to_string(),
    };

    if !url.is_empty() {
        match (line, col) {
            (Some(l), Some(c)) => out.push_str(&format!(" ({url}:{l}:{c})")),
            (Some(l), None) => out.push_str(&format!(" ({url}:{l})")),
            _ => out.push_str(&format!(" ({url})")),
        }
    }
    out
}

fn format_console_args(args: Option<&Value>) -> String {
    let Some(arr) = args.and_then(Value::as_array) else {
        return "console.error".to_string();
    };

    let parts: Vec<String> = arr
        .iter()
        .map(|arg| {
            if let Some(val) = arg.get("value") {
                match val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                }
            } else if let Some(desc) = arg.get("description").and_then(Value::as_str) {
                desc.to_string()
            } else if let Some(unser) = arg.get("unserializableValue").and_then(Value::as_str) {
                unser.to_string()
            } else {
                arg.get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string()
            }
        })
        .collect();

    if parts.is_empty() {
        "console.error".to_string()
    } else {
        parts.join(" ")
    }
}
