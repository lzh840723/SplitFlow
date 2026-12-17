//! Generic, zero-business-logic JavaScript instrumentation injected into Tauri 2 WebViews
//! exclusively when the QA driver is active (`cfg!(debug_assertions)` + valid port).

use serde_json::Value;

/// Build the idempotent initialization script installed on every WebView via
/// `tauri::plugin::Builder::js_init_script`.
///
/// The per-process `internal_secret` is closed inside an IIFE and never exposed on `window`.
pub fn build_init_script(port: u16, internal_secret: &str) -> String {
    let base_url = format!("http://127.0.0.1:{port}/__splitflow/v1/_internal");
    let secret_json = serde_json::to_string(internal_secret).unwrap_or_else(|_| "\"\"".to_string());
    let base_url_json = serde_json::to_string(&base_url).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(function () {{
  if (window.__SPLITFLOW_QA_INSTALLED__) return;
  window.__SPLITFLOW_QA_INSTALLED__ = true;

  var BASE_URL = {base_url_json};
  var INTERNAL_SECRET = {secret_json};
  var MAX_ERROR_LEN = 2048;

  function currentWindowLabel() {{
    try {{
      var label =
        window.__TAURI_INTERNALS__ &&
        window.__TAURI_INTERNALS__.metadata &&
        window.__TAURI_INTERNALS__.metadata.currentWindow &&
        window.__TAURI_INTERNALS__.metadata.currentWindow.label;
      if (typeof label === 'string' && label.length > 0) return label;
    }} catch (_) {{}}
    return 'main';
  }}

  function truncateMsg(str) {{
    var s = String(str == null ? '' : str);
    return s.length > MAX_ERROR_LEN ? s.slice(0, MAX_ERROR_LEN) : s;
  }}

  function safeFormatArg(arg) {{
    try {{
      if (arg instanceof Error) {{
        return arg.stack || arg.message || String(arg);
      }}
      if (typeof arg === 'string') return arg;
      if (typeof arg === 'number' || typeof arg === 'boolean' || arg == null) {{
        return String(arg);
      }}
      var seen = typeof WeakSet === 'function' ? new WeakSet() : null;
      return JSON.stringify(arg, function (_key, value) {{
        if (typeof value === 'object' && value !== null) {{
          if (seen) {{
            if (seen.has(value)) return '[Circular]';
            seen.add(value);
          }}
        }}
        return value;
      }});
    }} catch (_) {{
      try {{
        return Object.prototype.toString.call(arg);
      }} catch (_2) {{
        return '[Unserializable]';
      }}
    }}
  }}

  function postInternal(endpoint, payload) {{
    try {{
      var body = JSON.stringify(payload);
      if (typeof window.fetch === 'function') {{
        window
          .fetch(BASE_URL + '/' + endpoint, {{
            method: 'POST',
            mode: 'cors',
            credentials: 'omit',
            headers: {{
              'Content-Type': 'application/json',
              'X-Splitflow-Internal-Token': INTERNAL_SECRET
            }},
            body: body
          }})
          .catch(function () {{}});
      }}
    }} catch (_) {{}}
  }}

  // 1. Safe error & console.error capture
  window.addEventListener('error', function (ev) {{
    try {{
      var msg =
        (ev && ev.error && (ev.error.stack || ev.error.message)) ||
        (ev && ev.message) ||
        'Uncaught window error';
      postInternal('error', {{ kind: 'uncaught', message: truncateMsg(msg) }});
    }} catch (_) {{}}
  }});

  window.addEventListener('unhandledrejection', function (ev) {{
    try {{
      var reason = ev ? ev.reason : 'Unhandled promise rejection';
      postInternal('error', {{
        kind: 'uncaught',
        message: truncateMsg('UnhandledRejection: ' + safeFormatArg(reason))
      }});
    }} catch (_) {{}}
  }});

  if (typeof console !== 'undefined' && typeof console.error === 'function') {{
    var origConsoleError = console.error;
    console.error = function () {{
      try {{
        origConsoleError.apply(console, arguments);
      }} catch (_) {{}}
      try {{
        var parts = [];
        for (var i = 0; i < arguments.length; i++) {{
          parts.push(safeFormatArg(arguments[i]));
        }}
        postInternal('error', {{
          kind: 'console_error',
          message: truncateMsg(parts.join(' '))
        }});
      }} catch (_) {{}}
    }};
  }}

  // 2. Rolling 240-frame rAF profiler
  var MAX_SAMPLES = 240;
  var deltas = [];
  var lastTs = null;

  function onRaf(ts) {{
    if (lastTs !== null) {{
      var dt = ts - lastTs;
      if (dt >= 0 && dt < 10000) {{
        deltas.push(dt);
        if (deltas.length > MAX_SAMPLES) deltas.shift();
      }}
    }}
    lastTs = ts;
    if (typeof window.requestAnimationFrame === 'function') {{
      window.requestAnimationFrame(onRaf);
    }}
  }}
  if (typeof window.requestAnimationFrame === 'function') {{
    window.requestAnimationFrame(onRaf);
  }}

  function computeRafStats() {{
    var n = deltas.length;
    if (n === 0) {{
      return {{
        sampleCount: 0,
        fps: 0,
        p50Ms: 0,
        p95Ms: 0,
        maxMs: 0,
        longFramesGt22Ms: 0,
        longFramesGt33Ms: 0
      }};
    }}
    var sorted = deltas.slice().sort(function (a, b) {{ return a - b; }});
    var sum = 0;
    var gt22 = 0;
    var gt33 = 0;
    for (var i = 0; i < n; i++) {{
      var d = deltas[i];
      sum += d;
      if (d > 22) gt22++;
      if (d > 33) gt33++;
    }}
    var avg = sum / n;
    var p50Idx = Math.min(n - 1, Math.floor(n * 0.5));
    var p95Idx = Math.min(n - 1, Math.floor(n * 0.95));
    return {{
      sampleCount: n,
      fps: avg > 0 ? Math.round((1000 / avg) * 100) / 100 : 0,
      p50Ms: Math.round(sorted[p50Idx] * 100) / 100,
      p95Ms: Math.round(sorted[p95Idx] * 100) / 100,
      maxMs: Math.round(sorted[n - 1] * 100) / 100,
      longFramesGt22Ms: gt22,
      longFramesGt33Ms: gt33
    }};
  }}

  // Preserve any host-app extensions already attached to window.__SPLITFLOW_QA__
  var qaObj = window.__SPLITFLOW_QA__ && typeof window.__SPLITFLOW_QA__ === 'object'
    ? window.__SPLITFLOW_QA__
    : {{}};
  Object.defineProperty(qaObj, 'raf', {{
    configurable: true,
    enumerable: true,
    get: computeRafStats
  }});
  qaObj.resetRaf = function () {{
    deltas.length = 0;
    lastTs = null;
  }};
  window.__SPLITFLOW_QA__ = qaObj;

  // 3. DOM-ready heartbeat with bounded retry on transient network error
  var heartbeatAcked = false;
  var heartbeatInFlight = false;
  var heartbeatAttempts = 0;
  function sendHeartbeat() {{
    if (heartbeatAcked || heartbeatInFlight || heartbeatAttempts >= 10) return;
    heartbeatInFlight = true;
    heartbeatAttempts++;
    try {{
      var body = JSON.stringify({{
        label: currentWindowLabel(),
        url: String(window.location && window.location.href ? window.location.href : '')
      }});
      if (typeof window.fetch === 'function') {{
        window
          .fetch(BASE_URL + '/heartbeat', {{
            method: 'POST',
            mode: 'cors',
            credentials: 'omit',
            headers: {{
              'Content-Type': 'application/json',
              'X-Splitflow-Internal-Token': INTERNAL_SECRET
            }},
            body: body
          }})
          .then(function (resp) {{
            heartbeatInFlight = false;
            if (resp && resp.ok) {{
              heartbeatAcked = true;
            }} else if (heartbeatAttempts < 10) {{
              window.setTimeout(sendHeartbeat, 200);
            }}
          }})
          .catch(function () {{
            heartbeatInFlight = false;
            if (heartbeatAttempts < 10) {{
              window.setTimeout(sendHeartbeat, 200);
            }}
          }});
      }} else {{
        heartbeatInFlight = false;
      }}
    }} catch (_) {{
      heartbeatInFlight = false;
    }}
  }}

  if (typeof document !== 'undefined' && document.readyState !== 'loading') {{
    sendHeartbeat();
  }} else {{
    window.addEventListener('DOMContentLoaded', sendHeartbeat, {{ once: true }});
    window.addEventListener('load', sendHeartbeat, {{ once: true }});
  }}
}})();
"#
    )
}

/// Build the async JS wrapper for `op == "call_fn"` that executes `await fn.apply(null, args)`,
/// normalizes `undefined -> null`, handles non-JSON-serializable values, and posts the result back
/// to `/__splitflow/v1/_internal/exec_result`.
pub fn build_call_fn_script(
    port: u16,
    internal_secret: &str,
    req_id: u64,
    fn_decl: &str,
    args: &[Value],
) -> String {
    let url = format!("http://127.0.0.1:{port}/__splitflow/v1/_internal/exec_result");
    let url_json = serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".to_string());
    let secret_json = serde_json::to_string(internal_secret).unwrap_or_else(|_| "\"\"".to_string());
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
    let fn_decl_json = serde_json::to_string(fn_decl).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(async function () {{
  var __url = {url_json};
  var __sec = {secret_json};
  var __reqId = {req_id};
  function __report(payload) {{
    var __body;
    try {{
      __body = JSON.stringify(payload);
    }} catch (_serErr) {{
      __body = JSON.stringify({{
        req_id: __reqId,
        ok: false,
        value: null,
        error: 'exec result is not JSON-serializable',
        location_href: String(window.location && window.location.href ? window.location.href : '')
      }});
    }}
    try {{
      window.fetch(__url, {{
        method: 'POST',
        mode: 'cors',
        credentials: 'omit',
        headers: {{
          'Content-Type': 'application/json',
          'X-Splitflow-Internal-Token': __sec
        }},
        body: __body
      }}).catch(function () {{}});
    }} catch (_) {{}}
  }}
  try {{
    var __fn = new Function('return (' + {fn_decl_json} + '\n)')();
    if (typeof __fn !== 'function') {{
      throw new TypeError('call_fn fn_decl did not evaluate to a function');
    }}
    var __raw = await __fn.apply(null, {args_json});
    var __val = __raw === undefined ? null : __raw;
    __report({{
      req_id: __reqId,
      ok: true,
      value: __val,
      error: null,
      location_href: String(window.location && window.location.href ? window.location.href : '')
    }});
  }} catch (__err) {{
    __report({{
      req_id: __reqId,
      ok: false,
      value: null,
      error: String(__err && (__err.stack || __err.message) ? (__err.stack || __err.message) : __err),
      location_href: String(window.location && window.location.href ? window.location.href : '')
    }});
  }}
}})();"#
    )
}

/// Build the async JS wrapper for `op == "eval"` (expression-first with statement-block fallback).
pub fn build_eval_script(port: u16, internal_secret: &str, req_id: u64, expression: &str) -> String {
    let url = format!("http://127.0.0.1:{port}/__splitflow/v1/_internal/exec_result");
    let url_json = serde_json::to_string(&url).unwrap_or_else(|_| "\"\"".to_string());
    let secret_json = serde_json::to_string(internal_secret).unwrap_or_else(|_| "\"\"".to_string());
    let expr_json = serde_json::to_string(expression).unwrap_or_else(|_| "\"\"".to_string());

    format!(
        r#"(async function () {{
  var __url = {url_json};
  var __sec = {secret_json};
  var __reqId = {req_id};
  var __expr = {expr_json};
  function __report(payload) {{
    var __body;
    try {{
      __body = JSON.stringify(payload);
    }} catch (_serErr) {{
      __body = JSON.stringify({{
        req_id: __reqId,
        ok: false,
        value: null,
        error: 'exec result is not JSON-serializable',
        location_href: String(window.location && window.location.href ? window.location.href : '')
      }});
    }}
    try {{
      window.fetch(__url, {{
        method: 'POST',
        mode: 'cors',
        credentials: 'omit',
        headers: {{
          'Content-Type': 'application/json',
          'X-Splitflow-Internal-Token': __sec
        }},
        body: __body
      }}).catch(function () {{}});
    }} catch (_) {{}}
  }}
  try {{
    var __runner;
    try {{
      __runner = new Function('return (async () => {{ return (' + __expr + '\n); }})()');
    }} catch (_syntaxErr) {{
      __runner = new Function('return (async () => {{ ' + __expr + '\n }})()');
    }}
    var __raw = await __runner();
    var __val = __raw === undefined ? null : __raw;
    __report({{
      req_id: __reqId,
      ok: true,
      value: __val,
      error: null,
      location_href: String(window.location && window.location.href ? window.location.href : '')
    }});
  }} catch (__err) {{
    __report({{
      req_id: __reqId,
      ok: false,
      value: null,
      error: String(__err && (__err.stack || __err.message) ? (__err.stack || __err.message) : __err),
      location_href: String(window.location && window.location.href ? window.location.href : '')
    }});
  }}
}})();"#
    )
}
