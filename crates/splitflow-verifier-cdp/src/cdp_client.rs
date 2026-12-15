use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
const ACTION_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PRESS_KEY_SETTLE: Duration = Duration::from_millis(50);

pub(crate) const JS_CHECK_VISIBLE: &str = r#"function(selector) {
  const el = document.querySelector(selector);
  if (!el) return { found: false, visible: false };
  const style = window.getComputedStyle(el);
  const rect = el.getBoundingClientRect();
  let visible = style.display !== 'none'
    && style.visibility !== 'hidden'
    && parseFloat(style.opacity) > 0
    && (rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0);
  if (visible) {
    for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement) {
      const curStyle = window.getComputedStyle(cur);
      if (!(curStyle.display !== 'none' && parseFloat(curStyle.opacity) > 0)) {
        visible = false;
        break;
      }
    }
  }
  return { found: true, visible: visible };
}"#;

pub(crate) const JS_CLICK_ELEMENT: &str = r#"function(selector) {
  const el = document.querySelector(selector);
  if (!el) return { ok: false, reason: 'not_found' };
  const style = window.getComputedStyle(el);
  const rect = el.getBoundingClientRect();
  let visible = style.display !== 'none'
    && style.visibility !== 'hidden'
    && parseFloat(style.opacity) > 0
    && (rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0);
  if (visible) {
    for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement) {
      const curStyle = window.getComputedStyle(cur);
      if (!(curStyle.display !== 'none' && parseFloat(curStyle.opacity) > 0)) {
        visible = false;
        break;
      }
    }
  }
  if (!visible) return { ok: false, reason: 'not_visible' };
  const isDisabled = Boolean(el.disabled) || (typeof el.matches === 'function' && el.matches(':disabled'));
  if (isDisabled) return { ok: false, reason: 'disabled' };
  if (typeof el.scrollIntoView === 'function') {
    el.scrollIntoView({ block: 'center', inline: 'center' });
  }
  if (typeof el.focus === 'function') {
    el.focus();
  }
  if (typeof el.click === 'function') {
    el.click();
  } else {
    el.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, composed: true }));
  }
  return { ok: true };
}"#;

pub(crate) const JS_FILL_ELEMENT: &str = r#"function(selector, text) {
  const el = document.querySelector(selector);
  if (!el) return { ok: false, reason: 'not_found' };
  const style = window.getComputedStyle(el);
  const rect = el.getBoundingClientRect();
  let visible = style.display !== 'none'
    && style.visibility !== 'hidden'
    && parseFloat(style.opacity) > 0
    && (rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0);
  if (visible) {
    for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement) {
      const curStyle = window.getComputedStyle(cur);
      if (!(curStyle.display !== 'none' && parseFloat(curStyle.opacity) > 0)) {
        visible = false;
        break;
      }
    }
  }
  if (!visible) return { ok: false, reason: 'not_visible' };
  const isDisabled = Boolean(el.disabled) || (typeof el.matches === 'function' && el.matches(':disabled'));
  if (isDisabled) return { ok: false, reason: 'disabled' };
  if (el.readOnly) return { ok: false, reason: 'readonly' };
  const isContentEditable = el.isContentEditable === true;
  let proto = null;
  if (!isContentEditable) {
    if (typeof HTMLInputElement !== 'undefined' && el instanceof HTMLInputElement) {
      proto = HTMLInputElement.prototype;
    } else if (typeof HTMLTextAreaElement !== 'undefined' && el instanceof HTMLTextAreaElement) {
      proto = HTMLTextAreaElement.prototype;
    } else if (typeof HTMLSelectElement !== 'undefined' && el instanceof HTMLSelectElement) {
      proto = HTMLSelectElement.prototype;
    } else {
      return { ok: false, reason: 'not_editable' };
    }
  }
  if (typeof el.focus === 'function') {
    el.focus();
  }
  if (isContentEditable) {
    el.textContent = text;
  } else {
    const desc = proto ? Object.getOwnPropertyDescriptor(proto, 'value') : null;
    if (desc && typeof desc.set === 'function') {
      desc.set.call(el, text);
    } else {
      el.value = text;
    }
  }
  el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
  el.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
  return { ok: true };
}"#;

pub(crate) const JS_FOCUS_ELEMENT: &str = r#"function(selector) {
  const el = document.querySelector(selector);
  if (!el) return { ok: false, reason: 'not_found' };
  const style = window.getComputedStyle(el);
  const rect = el.getBoundingClientRect();
  let visible = style.display !== 'none'
    && style.visibility !== 'hidden'
    && parseFloat(style.opacity) > 0
    && (rect.width > 0 || rect.height > 0 || el.getClientRects().length > 0);
  if (visible) {
    for (let cur = el; cur && cur.nodeType === 1; cur = cur.parentElement) {
      const curStyle = window.getComputedStyle(cur);
      if (!(curStyle.display !== 'none' && parseFloat(curStyle.opacity) > 0)) {
        visible = false;
        break;
      }
    }
  }
  if (!visible) return { ok: false, reason: 'not_visible' };
  const isDisabled = Boolean(el.disabled) || (typeof el.matches === 'function' && el.matches(':disabled'));
  if (isDisabled) return { ok: false, reason: 'disabled' };
  if (typeof el.focus === 'function') {
    el.focus();
  }
  const root = typeof el.getRootNode === 'function' ? el.getRootNode() : document;
  const active = (root && 'activeElement' in root) ? root.activeElement : document.activeElement;
  if (active !== el && document.activeElement !== el) return { ok: false, reason: 'not_focused' };
  return { ok: true };
}"#;

pub(crate) const JS_ASSERT_TEXT: &str = r#"function(selector, expected) {
  const el = document.querySelector(selector);
  if (!el) return { found: false, matched: false, actual: '' };
  const isFormControl = (typeof HTMLInputElement !== 'undefined' && el instanceof HTMLInputElement)
    || (typeof HTMLTextAreaElement !== 'undefined' && el instanceof HTMLTextAreaElement)
    || (typeof HTMLSelectElement !== 'undefined' && el instanceof HTMLSelectElement);
  const raw = isFormControl
    ? (el.value ?? '')
    : (el.innerText ?? el.textContent ?? '');
  const actual = String(raw);
  return { found: true, matched: actual.includes(expected), actual: actual };
}"#;

/// Accumulated CDP telemetry collected asynchronously by [`CdpSession`] (`DD-3`, `DD-39-2`).
#[derive(Debug, Default, Clone)]
pub struct CdpTelemetry {
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub document_http_errors: Vec<String>,
    pub navigated_urls: Vec<String>,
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

    /// Execute a compile-time static JS helper function via `Runtime.callFunctionOn` with
    /// JSON-serialized arguments (`DD-39-2`), guaranteeing zero dynamic JS string interpolation.
    pub async fn call_global_function(
        &self,
        function_declaration: &'static str,
        args: Vec<Value>,
        timeout: Duration,
    ) -> SplitFlowResult<Value> {
        let eval_resp = self
            .send_command(
                "Runtime.evaluate",
                json!({
                    "expression": "globalThis",
                    "returnByValue": false
                }),
                timeout,
            )
            .await?;

        if let Some(exc) = eval_resp.get("exceptionDetails") {
            let text = format_exception_details(exc);
            self.push_uncaught_exception(text.clone());
            return Err(SplitFlowError::Verifier(format!(
                "Runtime.evaluate('globalThis') threw exception: {text}"
            )));
        }

        let object_id = eval_resp
            .get("result")
            .and_then(|r| r.get("objectId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SplitFlowError::Verifier(
                    "Runtime.evaluate('globalThis') did not return a valid objectId".into(),
                )
            })?
            .to_string();

        let arguments: Vec<Value> = args.into_iter().map(|v| json!({ "value": v })).collect();
        let call_res = self
            .send_command(
                "Runtime.callFunctionOn",
                json!({
                    "functionDeclaration": function_declaration,
                    "objectId": object_id,
                    "arguments": arguments,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
                timeout,
            )
            .await;

        let release_timeout = Duration::from_secs(2).min(timeout);
        let _ = self
            .send_command(
                "Runtime.releaseObject",
                json!({ "objectId": object_id }),
                release_timeout,
            )
            .await;

        let call_resp = call_res?;
        if let Some(exc) = call_resp.get("exceptionDetails") {
            let text = format_exception_details(exc);
            self.push_uncaught_exception(text.clone());
            return Err(SplitFlowError::Verifier(format!(
                "Runtime.callFunctionOn threw exception: {text}"
            )));
        }

        Ok(call_resp
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Poll every 50ms until `selector` matches a visible DOM element (`DD-39-2`).
    pub async fn wait_for_visible(
        &self,
        selector: &str,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(JS_CHECK_VISIBLE, vec![json!(selector)], call_timeout)
                .await?;
            if res.get("visible").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let found = res.get("found").and_then(Value::as_bool).unwrap_or(false);
            let last_state = if found {
                "found_but_hidden"
            } else {
                "not_found"
            };
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "selector '{selector}' not visible within {}ms (last_state={last_state})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur = ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// Poll every 50ms until `selector` is visible and enabled, scroll into view, focus, click,
    /// and wait `post_load_settle` (`DD-39-2`).
    pub async fn click_element(
        &self,
        selector: &str,
        timeout: Duration,
        post_load_settle: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(JS_CLICK_ELEMENT, vec![json!(selector)], call_timeout)
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                if !post_load_settle.is_zero() {
                    tokio::time::sleep(post_load_settle).await;
                }
                return Ok(());
            }
            let last_reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "click failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur = ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// Poll every 50ms until `selector` is visible, enabled, and writable, then set its value via
    /// React-compatible native prototype setter and dispatch `input` + `change` events (`DD-39-2`).
    pub async fn fill_element(
        &self,
        selector: &str,
        value: &str,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(
                    JS_FILL_ELEMENT,
                    vec![json!(selector), json!(value)],
                    call_timeout,
                )
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let last_reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "fill failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur = ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// Optionally focus `selector` when visible, then dispatch trusted CDP `Input.dispatchKeyEvent`
    /// (`keyDown` + `keyUp`) and sleep 50ms (`DD-39-2`).
    pub async fn press_key(
        &self,
        selector: Option<&str>,
        key: &str,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        if let Some(sel) = selector {
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
                let res = self
                    .call_global_function(JS_FOCUS_ELEMENT, vec![json!(sel)], call_timeout)
                    .await?;
                if res.get("ok").and_then(Value::as_bool) == Some(true) {
                    break;
                }
                let last_reason = res
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                if Instant::now() >= deadline {
                    return Err(SplitFlowError::Verifier(format!(
                        "press_key focus failed on '{sel}' within {}ms (last_reason={last_reason})",
                        timeout.as_millis()
                    )));
                }
                let sleep_dur =
                    ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
                if !sleep_dur.is_zero() {
                    tokio::time::sleep(sleep_dur).await;
                }
            }
        }

        let (dom_key, virtual_key_code) = map_virtual_key(key);
        let remaining = deadline.saturating_duration_since(Instant::now());
        let cmd_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);

        let mut key_down = json!({
            "type": "keyDown",
            "key": dom_key,
        });
        let mut key_up = json!({
            "type": "keyUp",
            "key": dom_key,
        });
        if let Some(vk) = virtual_key_code {
            key_down["windowsVirtualKeyCode"] = json!(vk);
            key_down["nativeVirtualKeyCode"] = json!(vk);
            key_up["windowsVirtualKeyCode"] = json!(vk);
            key_up["nativeVirtualKeyCode"] = json!(vk);
        }
        if dom_key == "Enter" {
            key_down["text"] = json!("\r");
        } else if dom_key.chars().count() == 1 {
            key_down["text"] = json!(dom_key);
        }

        self.send_command("Input.dispatchKeyEvent", key_down, cmd_timeout)
            .await?;
        self.send_command("Input.dispatchKeyEvent", key_up, cmd_timeout)
            .await?;
        tokio::time::sleep(PRESS_KEY_SETTLE).await;
        Ok(())
    }

    /// Poll every 50ms until `selector` exists and contains `expected` substring (`DD-39-2`).
    pub async fn assert_text(
        &self,
        selector: &str,
        expected: &str,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(
                    JS_ASSERT_TEXT,
                    vec![json!(selector), json!(expected)],
                    call_timeout,
                )
                .await?;
            if res.get("matched").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let last_found = res.get("found").and_then(Value::as_bool).unwrap_or(false);
            let last_actual = res
                .get("actual")
                .and_then(Value::as_str)
                .unwrap_or("");

            if Instant::now() >= deadline {
                let truncated: String = last_actual.chars().take(200).collect();
                return Err(SplitFlowError::Verifier(format!(
                    "assert_text on '{selector}' timed out after {}ms: expected '{expected}', observed '{truncated}' (found={last_found})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur = ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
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
        self.capture_screenshot_with_suffix(screenshot_dir, step_index, None, timeout)
            .await
    }

    /// Capture a PNG screenshot with an optional validated label suffix (`step-XX.png` or
    /// `step-XX-<suffix>.png`), validating PNG magic bytes and persisting atomically (`0o600`)
    /// (`DD-39-2`).
    pub async fn capture_screenshot_with_suffix(
        &self,
        screenshot_dir: &Path,
        step_index: usize,
        suffix: Option<&str>,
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

        let filename = match suffix.filter(|s| !s.is_empty()) {
            Some(sfx) => format!("step-{step_index:02}-{sfx}.png"),
            None => format!("step-{step_index:02}.png"),
        };
        let target_path = screenshot_dir.join(&filename);
        let tmp_path = screenshot_dir.join(format!(".{filename}.tmp.{}", Uuid::new_v4().simple()));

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
        "Page.frameNavigated" => {
            if let Some(frame) = params.get("frame") {
                let has_parent = frame
                    .get("parentId")
                    .map(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true))
                    .unwrap_or(false);
                if !has_parent {
                    if let Some(url) = frame
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Ok(mut guard) = telemetry.lock() {
                            guard.navigated_urls.push(url.to_string());
                        }
                    }
                }
            }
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

fn map_virtual_key(key: &str) -> (&str, Option<u16>) {
    match key {
        "Enter" => ("Enter", Some(13)),
        "Escape" => ("Escape", Some(27)),
        "Tab" => ("Tab", Some(9)),
        "Backspace" => ("Backspace", Some(8)),
        "Space" | " " => (" ", Some(32)),
        "ArrowUp" => ("ArrowUp", Some(38)),
        "ArrowDown" => ("ArrowDown", Some(40)),
        "ArrowLeft" => ("ArrowLeft", Some(37)),
        "ArrowRight" => ("ArrowRight", Some(39)),
        other => (other, None),
    }
}
