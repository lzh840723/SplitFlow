use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::Ipv4Addr;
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
use url::{Host, Url};
use uuid::Uuid;

pub const DEFAULT_BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_millis(400);
const SOCKET_CLOSED_AFTER_SEND_PREFIX: &str = "[socket_closed]";
const MAX_CDP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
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

pub(crate) const JS_DBLCLICK_ELEMENT: &str = r#"function(selector) {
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
  const r = el.getBoundingClientRect();
  const cx = (r.left ?? 0) + (r.width ?? 0) / 2;
  const cy = (r.top ?? 0) + (r.height ?? 0) / 2;
  const mkPtr = (type, detail, buttons) => {
    const init = { bubbles: true, cancelable: true, composed: true, clientX: cx, clientY: cy, button: 0, buttons, detail, pointerId: 1, pointerType: 'mouse', isPrimary: true };
    if (typeof PointerEvent === 'function') return new PointerEvent(type, init);
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles: true, cancelable: true, composed: true }), init);
  };
  const mkMouse = (type, detail, buttons) => {
    const init = { bubbles: true, cancelable: true, composed: true, clientX: cx, clientY: cy, button: 0, buttons, detail };
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles: true, cancelable: true, composed: true }), init);
  };
  el.dispatchEvent(mkPtr('pointerdown', 1, 1));
  el.dispatchEvent(mkMouse('mousedown', 1, 1));
  el.dispatchEvent(mkPtr('pointerup', 1, 0));
  el.dispatchEvent(mkMouse('mouseup', 1, 0));
  el.dispatchEvent(mkMouse('click', 1, 0));
  el.dispatchEvent(mkPtr('pointerdown', 2, 1));
  el.dispatchEvent(mkMouse('mousedown', 2, 1));
  el.dispatchEvent(mkPtr('pointerup', 2, 0));
  el.dispatchEvent(mkMouse('mouseup', 2, 0));
  el.dispatchEvent(mkMouse('click', 2, 0));
  el.dispatchEvent(mkMouse('dblclick', 2, 0));
  return { ok: true, cx: cx, cy: cy };
}"#;

pub(crate) const JS_HOVER_ELEMENT: &str = r#"function(selector) {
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
  if (typeof el.scrollIntoView === 'function') {
    el.scrollIntoView({ block: 'center', inline: 'center' });
  }
  const r = el.getBoundingClientRect();
  const cx = (r.left ?? 0) + (r.width ?? 0) / 2;
  const cy = (r.top ?? 0) + (r.height ?? 0) / 2;
  const mkPtr = (type, bubbles) => {
    const init = { bubbles, cancelable: true, composed: true, clientX: cx, clientY: cy, pointerId: 1, pointerType: 'mouse', isPrimary: true };
    if (typeof PointerEvent === 'function') return new PointerEvent(type, init);
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles, cancelable: true, composed: true }), init);
  };
  const mkMouse = (type, bubbles) => {
    const init = { bubbles, cancelable: true, composed: true, clientX: cx, clientY: cy };
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles, cancelable: true, composed: true }), init);
  };
  el.dispatchEvent(mkPtr('pointerover', true));
  el.dispatchEvent(mkPtr('pointerenter', false));
  el.dispatchEvent(mkMouse('mouseover', true));
  el.dispatchEvent(mkMouse('mouseenter', false));
  el.dispatchEvent(mkPtr('pointermove', true));
  el.dispatchEvent(mkMouse('mousemove', true));
  return { ok: true, cx: cx, cy: cy };
}"#;

pub(crate) const JS_DRAG_ELEMENT: &str = r#"async function(selector, dx, dy, stepsCount, durationMs) {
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
  const r = el.getBoundingClientRect();
  const startX = (r.left ?? 0) + (r.width ?? 0) / 2;
  const startY = (r.top ?? 0) + (r.height ?? 0) / 2;
  const steps = Math.max(1, Math.floor(Number(stepsCount) || 12));
  const totalMs = Math.max(0, Number(durationMs) || 0);
  const stepDelay = totalMs > 0 ? Math.floor(totalMs / steps) : 0;
  const endX = startX + Number(dx || 0);
  const endY = startY + Number(dy || 0);
  const mkPtr = (type, x, y, button, buttons) => {
    const init = { bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, button, buttons, pointerId: 1, pointerType: 'mouse', isPrimary: true };
    if (typeof PointerEvent === 'function') return new PointerEvent(type, init);
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles: true, cancelable: true, composed: true }), init);
  };
  const mkMouse = (type, x, y, button, buttons) => {
    const init = { bubbles: true, cancelable: true, composed: true, clientX: x, clientY: y, button, buttons };
    if (typeof MouseEvent === 'function') return new MouseEvent(type, init);
    return Object.assign(new Event(type, { bubbles: true, cancelable: true, composed: true }), init);
  };
  el.dispatchEvent(mkPtr('pointerdown', startX, startY, 0, 1));
  el.dispatchEvent(mkMouse('mousedown', startX, startY, 0, 1));
  for (let i = 1; i <= steps; i++) {
    if (stepDelay > 0) {
      await new Promise((resolve) => setTimeout(resolve, stepDelay));
    }
    const ratio = i / steps;
    const x = i === steps ? endX : startX + Number(dx || 0) * ratio;
    const y = i === steps ? endY : startY + Number(dy || 0) * ratio;
    el.dispatchEvent(mkPtr('pointermove', x, y, 0, 1));
    el.dispatchEvent(mkMouse('mousemove', x, y, 0, 1));
  }
  el.dispatchEvent(mkPtr('pointerup', endX, endY, 0, 0));
  el.dispatchEvent(mkMouse('mouseup', endX, endY, 0, 0));
  return { ok: true, startX: startX, startY: startY, endX: endX, endY: endY, steps: steps };
}"#;

pub(crate) const JS_LOCATE_DRAG_START: &str = r#"function(selector, dx, dy) {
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
  const r = el.getBoundingClientRect();
  const startX = (r.left ?? 0) + (r.width ?? 0) / 2;
  const startY = (r.top ?? 0) + (r.height ?? 0) / 2;
  const endX = startX + Number(dx || 0);
  const endY = startY + Number(dy || 0);
  return { ok: true, startX: startX, startY: startY, endX: endX, endY: endY };
}"#;

pub(crate) const JS_ASSERT_EVAL: &str = r#"function(selector, expr) {
  let el = null;
  if (selector !== null && selector !== undefined) {
    el = document.querySelector(selector);
    if (!el) return { ok: false, actual: 'selector_not_found' };
  }
  let fn;
  try {
    fn = new Function('el', 'window', 'return (' + expr + ');');
  } catch (_) {
    try {
      fn = new Function('el', 'window', expr);
    } catch (syntaxErr) {
      return { ok: false, actual: 'syntax_error: ' + (syntaxErr && syntaxErr.message ? syntaxErr.message : String(syntaxErr)) };
    }
  }
  const normalize = (raw) => {
    if (raw && typeof raw === 'object' && 'ok' in raw) {
      const passed = Boolean(raw.ok);
      let actual = '';
      if ('actual' in raw) {
        actual = typeof raw.actual === 'string' ? raw.actual : JSON.stringify(raw.actual);
      } else {
        try { actual = JSON.stringify(raw); } catch (_) { actual = String(raw); }
      }
      if (actual === undefined) actual = 'undefined';
      return { ok: passed, actual: actual };
    }
    let actual = '';
    try { actual = typeof raw === 'string' ? raw : JSON.stringify(raw); } catch (_) { actual = String(raw); }
    if (actual === undefined) actual = 'undefined';
    return { ok: Boolean(raw), actual: actual };
  };
  try {
    const raw = fn(el, typeof window !== 'undefined' ? window : globalThis);
    if (raw && typeof raw.then === 'function') {
      return raw.then(normalize, (err) => ({
        ok: false,
        actual: 'error: ' + (err && err.message ? err.message : String(err)),
      }));
    }
    return normalize(raw);
  } catch (err) {
    return { ok: false, actual: 'error: ' + (err && err.message ? err.message : String(err)) };
  }
}"#;

pub(crate) const JS_PRESS_KEY: &str = r#"function(key) {
  const target = document.activeElement || document.body || document.documentElement;
  if (!target || typeof target.dispatchEvent !== 'function') return { ok: false, reason: 'no_target' };
  const init = { key: key, bubbles: true, cancelable: true, composed: true };
  const mkKey = (type) => {
    if (typeof KeyboardEvent === 'function') return new KeyboardEvent(type, init);
    return Object.assign(new Event(type, { bubbles: true, cancelable: true, composed: true }), init);
  };
  target.dispatchEvent(mkKey('keydown'));
  if (key === 'Enter' || key.length === 1) {
    target.dispatchEvent(mkKey('keypress'));
  }
  target.dispatchEvent(mkKey('keyup'));
  return { ok: true };
}"#;

/// Outcome of sending `Browser.close` over CDP (`DD-51-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserCloseOutcome {
    /// Host explicitly replied with JSON-RPC `{"id": ..., "result": {}}`.
    Acknowledged,
    /// Command was queued onto a live WebSocket which then hit EOF before JSON-RPC reply.
    SocketClosedAfterSend,
}

#[derive(Default)]
struct PendingRpcMap {
    closed: bool,
    callers: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

impl PendingRpcMap {
    fn mark_closed_and_drain(&mut self, reason: &str) {
        self.closed = true;
        for (_, tx) in self.callers.drain() {
            let _ = tx.send(Err(format!("{SOCKET_CLOSED_AFTER_SEND_PREFIX} {reason}")));
        }
    }
}

/// Strictly validate a raw CDP WebSocket URL string (`ws://127.0.0.1:<port>/...`), enforcing
/// explicit port presence (`1..=65535`), exact `127.0.0.1` IPv4 loopback host, no userinfo,
/// no fragment, no path traversal, and optional `expected_port` consistency (`DD-51-03`).
pub fn verify_cdp_ws_loopback_url_str(
    raw: &str,
    expected_port: Option<u16>,
) -> SplitFlowResult<(Url, u16)> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' must be non-empty without surrounding whitespace"
        )));
    }
    if raw.contains('\\') || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' contains forbidden backslash, whitespace, or control characters"
        )));
    }
    let after_scheme = raw.strip_prefix("ws://").ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' must use 'ws://' scheme"
        ))
    })?;
    let slash_pos = after_scheme.find('/').ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' must include an explicit '/' path"
        ))
    })?;
    let authority = &after_scheme[..slash_pos];
    if authority.contains('@') {
        return Err(SplitFlowError::ContractViolation(format!(
            "URL userinfo is forbidden in CDP WebSocket URL '{raw}'"
        )));
    }
    let port_str = authority.strip_prefix("127.0.0.1:").ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' must strictly target '127.0.0.1:<port>' with an explicit port"
        ))
    })?;
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' has invalid explicit port '{port_str}'"
        )));
    }
    let explicit_port = port_str.parse::<u16>().map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' port '{port_str}' out of u16 range: {err}"
        ))
    })?;
    if explicit_port == 0 {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' port must be in 1..=65535, got 0"
        )));
    }
    if let Some(exp) = expected_port {
        if exp == 0 || explicit_port != exp {
            return Err(SplitFlowError::ContractViolation(format!(
                "CDP WebSocket URL '{raw}' port {explicit_port} does not match expected port {exp}"
            )));
        }
    }

    let raw_path_and_rest = &after_scheme[slash_pos..];
    if raw_path_and_rest.starts_with("//") {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' path must not start with '//'"
        )));
    }
    if raw_path_and_rest.contains('#') {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' must not contain a URL fragment"
        )));
    }
    let raw_path = raw_path_and_rest.split('?').next().unwrap_or("");
    if raw_path.split('/').any(|seg| seg == ".." || seg == ".") {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' contains disallowed path traversal segment"
        )));
    }

    let parsed = Url::parse(raw).map_err(|err| {
        SplitFlowError::ContractViolation(format!("invalid CDP WebSocket URL '{raw}': {err}"))
    })?;
    if parsed.path() != raw_path {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{raw}' path changed under normalization ('{}' != '{raw_path}')",
            parsed.path()
        )));
    }
    verify_cdp_ws_loopback_url(&parsed, Some(explicit_port))?;
    Ok((parsed, explicit_port))
}

/// Strictly validate a parsed CDP WebSocket [`Url`] against `ws://127.0.0.1:<port>/...` (`DD-51-03`).
pub fn verify_cdp_ws_loopback_url(
    ws_url: &Url,
    expected_port: Option<u16>,
) -> SplitFlowResult<u16> {
    if ws_url.scheme() != "ws" {
        return Err(SplitFlowError::ContractViolation(format!(
            "disallowed CDP WebSocket scheme '{}' in '{ws_url}' (only 'ws' allowed)",
            ws_url.scheme()
        )));
    }
    if !ws_url.username().is_empty() || ws_url.password().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "URL userinfo is forbidden in CDP WebSocket URL '{ws_url}'"
        )));
    }
    if ws_url.host() != Some(Host::Ipv4(Ipv4Addr::LOCALHOST)) {
        return Err(SplitFlowError::ContractViolation(format!(
            "non-127.0.0.1 CDP WebSocket host rejected in '{ws_url}'"
        )));
    }
    let port = match ws_url.port() {
        Some(p) if p >= 1 => p,
        None if expected_port == Some(80) => 80,
        _ => {
            return Err(SplitFlowError::ContractViolation(format!(
                "CDP WebSocket URL '{ws_url}' must specify an explicit port in 1..=65535"
            )));
        }
    };
    if let Some(exp) = expected_port {
        if exp == 0 || port != exp {
            return Err(SplitFlowError::ContractViolation(format!(
                "CDP WebSocket URL '{ws_url}' port {port} does not match expected CDP port {exp}"
            )));
        }
    }
    let path = ws_url.path();
    if !path.starts_with('/')
        || path.starts_with("//")
        || path.contains('\\')
        || path.split('/').any(|seg| seg == ".." || seg == ".")
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{ws_url}' has invalid path '{path}'"
        )));
    }
    if ws_url.fragment().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "CDP WebSocket URL '{ws_url}' must not contain a fragment"
        )));
    }
    Ok(port)
}

/// Connect to a validated browser-level CDP WebSocket endpoint (`ws://127.0.0.1:<port>/...`)
/// and issue `Browser.close` within `timeout` (`DD-51-04`).
pub async fn send_browser_close_to_endpoint(
    browser_ws_url: &Url,
    expected_port: Option<u16>,
    timeout: Duration,
) -> SplitFlowResult<BrowserCloseOutcome> {
    verify_cdp_ws_loopback_url(browser_ws_url, expected_port)?;
    if timeout.is_zero() {
        return Err(SplitFlowError::Verifier(
            "Browser.close endpoint connect timed out".into(),
        ));
    }
    let deadline = Instant::now() + timeout;
    let sess = CdpSession::connect_with_expected_port(browser_ws_url, expected_port, timeout).await?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let res = sess.request_browser_close(remaining).await;
    drop(sess);
    res
}

/// Accumulated CDP telemetry collected asynchronously by [`CdpSession`] (`DD-3`, `DD-39-2`).
#[derive(Debug, Default, Clone)]
pub struct CdpTelemetry {
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub document_http_errors: Vec<String>,
    pub navigated_urls: Vec<String>,
}

/// Lightweight `tokio-tungstenite` Chrome DevTools Protocol (CDP) multiplexer (`DD-3`, `DD-51-03`, `DD-51-04`).
pub struct CdpSession {
    next_id: AtomicU64,
    outbound_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<PendingRpcMap>>,
    telemetry: Arc<Mutex<CdpTelemetry>>,
    load_event_tx: broadcast::Sender<()>,
    same_doc_tx: broadcast::Sender<String>,
    io_handles: Mutex<Vec<JoinHandle<()>>>,
}

impl CdpSession {
    /// Connect to a validated loopback CDP WebSocket endpoint (`ws://127.0.0.1:<port>/...`).
    pub async fn connect(ws_url: &Url, timeout: Duration) -> SplitFlowResult<Self> {
        Self::connect_with_expected_port(ws_url, None, timeout).await
    }

    /// Connect to a validated loopback CDP WebSocket endpoint while verifying `expected_port`
    /// consistency (including WHATWG `:80` default port normalization) (`DD-51-03`).
    pub async fn connect_with_expected_port(
        ws_url: &Url,
        expected_port: Option<u16>,
        timeout: Duration,
    ) -> SplitFlowResult<Self> {
        verify_cdp_ws_loopback_url(ws_url, expected_port)?;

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
        let pending: Arc<Mutex<PendingRpcMap>> = Arc::new(Mutex::new(PendingRpcMap::default()));
        let telemetry = Arc::new(Mutex::new(CdpTelemetry::default()));
        let (load_event_tx, _) = broadcast::channel::<()>(64);
        let (same_doc_tx, _) = broadcast::channel::<String>(64);

        let pending_writer = Arc::clone(&pending);
        let writer_handle = tokio::spawn(async move {
            while let Some(text) = outbound_rx.recv().await {
                if let Err(err) = ws_sink.send(Message::Text(text.into())).await {
                    warn!(error = %err, "CDP WebSocket write failed");
                    if let Ok(mut map) = pending_writer.lock() {
                        map.mark_closed_and_drain("CDP WebSocket write failed");
                    }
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
                        .and_then(|mut map| map.callers.remove(&id));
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

            // Mark session closed and fail any remaining in-flight RPC callers immediately (`DD-51-04`).
            if let Ok(mut map) = pending_reader.lock() {
                map.mark_closed_and_drain("CDP WebSocket closed before response");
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
            if map.closed {
                return Err(SplitFlowError::Verifier(format!(
                    "CDP WebSocket already closed before sending '{method}'"
                )));
            }
            map.callers.insert(id, tx);
        }

        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();

        if self.outbound_tx.send(payload).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.closed = true;
                map.callers.remove(&id);
            }
            return Err(SplitFlowError::Verifier(format!(
                "CDP WebSocket channel closed while sending '{method}'"
            )));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err_msg))) => {
                if err_msg.starts_with(SOCKET_CLOSED_AFTER_SEND_PREFIX) {
                    Err(SplitFlowError::Verifier(format!(
                        "{SOCKET_CLOSED_AFTER_SEND_PREFIX} during '{method}': {err_msg}"
                    )))
                } else {
                    Err(SplitFlowError::Verifier(format!(
                        "CDP command '{method}' failed: {err_msg}"
                    )))
                }
            }
            Ok(Err(_)) => Err(SplitFlowError::Verifier(format!(
                "{SOCKET_CLOSED_AFTER_SEND_PREFIX} CDP command '{method}' dropped before reply"
            ))),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.callers.remove(&id);
                }
                Err(SplitFlowError::Verifier(format!(
                    "CDP command '{method}' timed out"
                )))
            }
        }
    }

    /// Request graceful browser shutdown via CDP `Browser.close` within `timeout` (`DD-51-04`).
    pub async fn request_browser_close(
        &self,
        timeout: Duration,
    ) -> SplitFlowResult<BrowserCloseOutcome> {
        if timeout.is_zero() {
            return Err(SplitFlowError::Verifier(
                "CDP command 'Browser.close' timed out".into(),
            ));
        }
        match self.send_command("Browser.close", json!({}), timeout).await {
            Ok(_) => Ok(BrowserCloseOutcome::Acknowledged),
            Err(SplitFlowError::Verifier(msg)) if msg.starts_with(SOCKET_CLOSED_AFTER_SEND_PREFIX) => {
                Ok(BrowserCloseOutcome::SocketClosedAfterSend)
            }
            Err(other) => Err(other),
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

    /// Poll every 50ms until `selector` is visible and enabled, scroll into view, and dispatch
    /// a double-click pointer/mouse sequence (`DD-59-3`).
    pub async fn dblclick_element(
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
                .call_global_function(JS_DBLCLICK_ELEMENT, vec![json!(selector)], call_timeout)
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
                    "dblclick failed on '{selector}' within {}ms (last_reason={last_reason})",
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

    /// Poll every 50ms until `selector` is visible, dispatch hover pointer/mouse events + CDP
    /// `Input.dispatchMouseEvent` (`mouseMoved`), then wait `duration_ms` (`DD-59-3`).
    pub async fn hover_element(
        &self,
        selector: &str,
        duration_ms: u64,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        let (cx, cy) = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(JS_HOVER_ELEMENT, vec![json!(selector)], call_timeout)
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                let cx = res.get("cx").and_then(Value::as_f64).unwrap_or(0.0);
                let cy = res.get("cy").and_then(Value::as_f64).unwrap_or(0.0);
                break (cx, cy);
            }
            let last_reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "hover failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        };

        let remaining = deadline.saturating_duration_since(Instant::now());
        let cmd_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
        let _ = self
            .send_command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": cx,
                    "y": cy,
                    "button": "none",
                    "buttons": 0
                }),
                cmd_timeout,
            )
            .await?;

        if duration_ms > 0 {
            tokio::time::sleep(Duration::from_millis(duration_ms).min(timeout)).await;
        }
        Ok(())
    }

    /// Poll every 50ms until `selector` is visible and enabled via side-effect-free
    /// `JS_LOCATE_DRAG_START`, then execute a single trusted drag gesture via CDP
    /// `Input.dispatchMouseEvent` (`mousePressed` -> `steps_count` paced interpolated
    /// `mouseMoved` -> `mouseReleased`) (`DD-59-3`).
    pub async fn drag_element(
        &self,
        selector: &str,
        dx: f64,
        dy: f64,
        steps_count: u32,
        duration_ms: u64,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let steps = steps_count.max(1);
        let deadline = Instant::now() + timeout;
        let (start_x, start_y, end_x, end_y) = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let res = self
                .call_global_function(
                    JS_LOCATE_DRAG_START,
                    vec![json!(selector), json!(dx), json!(dy)],
                    call_timeout,
                )
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                let sx = res.get("startX").and_then(Value::as_f64).unwrap_or(0.0);
                let sy = res.get("startY").and_then(Value::as_f64).unwrap_or(0.0);
                let ex = res.get("endX").and_then(Value::as_f64).unwrap_or(sx + dx);
                let ey = res.get("endY").and_then(Value::as_f64).unwrap_or(sy + dy);
                break (sx, sy, ex, ey);
            }
            let last_reason = res
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "drag failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        };

        let cmd_timeout = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(2))
            .min(timeout.max(Duration::from_secs(2)));

        self.send_command(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": start_x,
                "y": start_y,
                "button": "left",
                "buttons": 1,
                "clickCount": 1
            }),
            cmd_timeout,
        )
        .await?;

        let step_delay = duration_ms / u64::from(steps);
        for i in 1..=steps {
            if step_delay > 0 {
                tokio::time::sleep(Duration::from_millis(step_delay)).await;
            }
            let ratio = f64::from(i) / f64::from(steps);
            let x = if i == steps { end_x } else { start_x + dx * ratio };
            let y = if i == steps { end_y } else { start_y + dy * ratio };
            self.send_command(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "buttons": 1
                }),
                cmd_timeout,
            )
            .await?;
        }

        self.send_command(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": end_x,
                "y": end_y,
                "button": "left",
                "buttons": 0,
                "clickCount": 1
            }),
            cmd_timeout,
        )
        .await?;

        Ok(())
    }

    /// Poll every 50ms until `JS_ASSERT_EVAL(selector, expression)` evaluates truthy or returns
    /// `{ ok: true }` (`DD-59-3`).
    pub async fn assert_eval(
        &self,
        selector: Option<&str>,
        expression: &str,
        timeout: Duration,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(ACTION_POLL_INTERVAL).min(timeout);
            let sel_arg = match selector {
                Some(s) => json!(s),
                None => Value::Null,
            };
            let res = self
                .call_global_function(JS_ASSERT_EVAL, vec![sel_arg, json!(expression)], call_timeout)
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let observed = res
                .get("actual")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| res.to_string());

            if Instant::now() >= deadline {
                let trunc_expr: String = expression.chars().take(120).collect();
                let trunc_obs: String = observed.chars().take(200).collect();
                return Err(SplitFlowError::Verifier(format!(
                    "assert_eval timed out after {}ms: expr='{trunc_expr}', observed='{trunc_obs}'",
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

    /// Poll `/json/list` on `cdp_port` for a `"type": "page"` target whose `title` or `url`
    /// contains `target_query`, connect a new `CdpSession` to that target with strict
    /// `ws://127.0.0.1:<cdp_port>/...` validation, enable CDP domains, merge prior telemetry,
    /// and return `(new_session, matched_url)` (`DD-59-3`, `DD-51-03`).
    pub async fn switch_window_session(
        &self,
        http_client: &reqwest::Client,
        cdp_port: u16,
        target_query: &str,
        timeout: Duration,
    ) -> SplitFlowResult<(Self, String)> {
        let list_url = Url::parse(&format!("http://127.0.0.1:{cdp_port}/json/list"))
            .expect("loopback /json/list URL is valid");
        let deadline = Instant::now() + timeout;

        let (matched_ws, matched_url) = loop {
            if let Ok(resp) = http_client.get(list_url.clone()).send().await {
                if resp.status().is_success() {
                    if let Ok(targets) = resp.json::<Vec<Value>>().await {
                        if let Some((ws_str, page_url)) = targets.iter().find_map(|t| {
                            let is_page = t
                                .get("type")
                                .and_then(Value::as_str)
                                .map(|ty| ty == "page")
                                .unwrap_or(false);
                            if !is_page {
                                return None;
                            }
                            let title = t.get("title").and_then(Value::as_str).unwrap_or("");
                            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
                            if title.contains(target_query) || url.contains(target_query) {
                                t.get("webSocketDebuggerUrl")
                                    .and_then(Value::as_str)
                                    .map(|ws| (ws.to_string(), url.to_string()))
                            } else {
                                None
                            }
                        }) {
                            let (ws_url, _) =
                                verify_cdp_ws_loopback_url_str(&ws_str, Some(cdp_port))?;
                            break (ws_url, page_url);
                        }
                    }
                }
            }

            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "switch_window('{target_query}') timed out after {}ms waiting for matching CDP page target on 127.0.0.1:{cdp_port}",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                ACTION_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        };

        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(2));
        let new_session =
            Self::connect_with_expected_port(&matched_ws, Some(cdp_port), remaining).await?;
        new_session.enable_domains(remaining).await?;
        let prior = self.telemetry_snapshot();
        new_session.merge_telemetry(&prior);
        Ok((new_session, matched_url))
    }

    /// Poll `/json/list` on `cdp_port` for a `"type": "page"` target whose `title` or `url`
    /// contains `target_query`, reconnect this session's WebSocket to that target, enable CDP
    /// domains, preserve prior telemetry, and return the matched target's URL (`DD-59-3`).
    pub async fn switch_window(
        &mut self,
        http_client: &reqwest::Client,
        cdp_port: u16,
        target_query: &str,
        timeout: Duration,
    ) -> SplitFlowResult<String> {
        let (new_session, matched_url) = self
            .switch_window_session(http_client, cdp_port, target_query, timeout)
            .await?;
        *self = new_session;
        Ok(matched_url)
    }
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
        let filename = format_screenshot_filename(step_index, 0, 1, suffix);
        self.capture_screenshot_named(screenshot_dir, &filename, timeout)
            .await
    }

    /// Capture a PNG screenshot via `Page.captureScreenshot` and persist atomically (`0o600`)
    /// under `<screenshot_dir>/<filename>` (`DD-3`, `DD-59-4`).
    pub async fn capture_screenshot_named(
        &self,
        screenshot_dir: &Path,
        filename: &str,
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

        persist_png_atomic(screenshot_dir, filename, &bytes)
    }

    /// Snapshot accumulated CDP telemetry (`uncaught_exceptions`, `console_errors`, HTTP errors).
    pub fn telemetry_snapshot(&self) -> CdpTelemetry {
        self.telemetry
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Prepend prior telemetry into this session (used when reconnecting during `switch_window`).
    pub fn merge_telemetry(&self, prior: &CdpTelemetry) {
        if let Ok(mut guard) = self.telemetry.lock() {
            let mut merged_exc = prior.uncaught_exceptions.clone();
            merged_exc.extend(guard.uncaught_exceptions.drain(..));
            guard.uncaught_exceptions = merged_exc;

            let mut merged_con = prior.console_errors.clone();
            merged_con.extend(guard.console_errors.drain(..));
            guard.console_errors = merged_con;

            let mut merged_http = prior.document_http_errors.clone();
            merged_http.extend(guard.document_http_errors.drain(..));
            guard.document_http_errors = merged_http;

            let mut merged_nav = prior.navigated_urls.clone();
            merged_nav.extend(guard.navigated_urls.drain(..));
            guard.navigated_urls = merged_nav;
        }
    }

    pub fn push_uncaught_exception(&self, message: String) {
        if let Ok(mut guard) = self.telemetry.lock() {
            guard.uncaught_exceptions.push(message);
        }
    }
}

/// Format screenshot filename according to single-instance (`step-XX[-label].png`) vs
/// multi-instance (`step-XX-inst{N}[-label].png`) conventions (`DD-39-2`, `DD-59-4`).
pub(crate) fn format_screenshot_filename(
    index: usize,
    instance_idx: u8,
    effective_instances: u8,
    suffix: Option<&str>,
) -> String {
    let suffix = suffix.filter(|s| !s.is_empty());
    if effective_instances <= 1 {
        match suffix {
            Some(sfx) => format!("step-{index:02}-{sfx}.png"),
            None => format!("step-{index:02}.png"),
        }
    } else {
        match suffix {
            Some(sfx) => format!("step-{index:02}-inst{instance_idx}-{sfx}.png"),
            None => format!("step-{index:02}-inst{instance_idx}.png"),
        }
    }
}

/// Validate 8-byte PNG magic header and atomically persist (`0o600`, `tmp + sync_all + rename`).
pub(crate) fn persist_png_atomic(
    screenshot_dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> SplitFlowResult<String> {
    if bytes.len() < PNG_MAGIC_HEADER.len() || &bytes[..8] != PNG_MAGIC_HEADER {
        return Err(SplitFlowError::Verifier(
            "screenshot payload failed PNG magic header validation".into(),
        ));
    }

    let target_path = screenshot_dir.join(filename);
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
        file.write_all(bytes)?;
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
