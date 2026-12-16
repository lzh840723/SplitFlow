use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use splitflow_core::{AppRuntimeKind, SplitFlowError, SplitFlowResult};
use url::Url;

use crate::cdp_client::{
    persist_png_atomic, JS_ASSERT_EVAL, JS_ASSERT_TEXT, JS_CHECK_VISIBLE, JS_CLICK_ELEMENT,
    JS_DBLCLICK_ELEMENT, JS_DRAG_ELEMENT, JS_FILL_ELEMENT, JS_FOCUS_ELEMENT, JS_HOVER_ELEMENT,
    JS_PRESS_KEY, PNG_MAGIC_HEADER,
};
use crate::config::verify_loopback_url;
use crate::launcher::verify_active_location_url;
use crate::process_guard::ProcessGroupGuard;

const TAURI_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PRESS_KEY_SETTLE: Duration = Duration::from_millis(50);
#[cfg(target_os = "macos")]
const SCREENCAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Window descriptor reported by the Tauri Loopback QA Driver (`/__splitflow/v1/health`).
#[derive(Debug, Clone, Deserialize)]
pub struct TauriWindowDescriptor {
    pub label: String,
    #[serde(default)]
    pub visible: Option<bool>,
    #[serde(default)]
    pub cg_window_id: Option<u32>,
    #[serde(default)]
    pub url: Option<String>,
}

/// Payload returned by `GET /__splitflow/v1/health` (`DD-59-1`).
#[derive(Debug, Clone, Deserialize)]
pub struct TauriHealthResponse {
    #[serde(default)]
    pub runtime: Option<String>,
    #[serde(default)]
    pub is_tauri_bridge_active: Option<bool>,
    #[serde(default)]
    pub active_window: Option<String>,
    #[serde(default)]
    pub windows: Vec<TauriWindowDescriptor>,
    #[serde(default)]
    pub uncaught_exceptions: Vec<String>,
    #[serde(default)]
    pub console_errors: Vec<String>,
}

/// Payload returned by `POST /__splitflow/v1/exec` (`DD-59-1`).
#[derive(Debug, Clone, Deserialize)]
pub struct TauriExecResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub active_window: Option<String>,
    #[serde(default)]
    pub location_href: Option<String>,
    #[serde(default)]
    pub cg_window_id: Option<u32>,
    #[serde(default)]
    pub uncaught_exceptions: Vec<String>,
    #[serde(default)]
    pub console_errors: Vec<String>,
}

/// Client session for the Tauri 2 Loopback QA Driver HTTP JSON protocol (`DD-59-1`).
pub struct TauriDriverSession {
    base_url: Url,
    token: Option<String>,
    http_client: reqwest::Client,
    active_window: String,
    windows: Vec<TauriWindowDescriptor>,
    last_location_href: Option<String>,
    uncaught_exceptions: Vec<String>,
    console_errors: Vec<String>,
    effective_headless: bool,
}

impl TauriDriverSession {
    /// Poll `GET /__splitflow/v1/health` until the Tauri driver is ready and passes the
    /// mandatory anti-spoofing & window-inventory gate (`DD-59-1`).
    #[allow(clippy::too_many_arguments)]
    pub async fn connect_and_verify(
        base_url: Url,
        token: Option<String>,
        http_client: reqwest::Client,
        readiness_timeout: Duration,
        guard_idx: Option<usize>,
        guards: &mut [ProcessGroupGuard],
        kill_grace: Duration,
        effective_headless: bool,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<Self> {
        verify_loopback_url(&base_url, &["http", "https"])?;
        let health_url = base_url.join("/__splitflow/v1/health").map_err(|err| {
            SplitFlowError::Verifier(format!(
                "failed to construct Tauri health URL from '{base_url}': {err}"
            ))
        })?;

        let deadline = Instant::now() + readiness_timeout;
        let mut saw_empty_windows = false;

        loop {
            if let Some(idx) = guard_idx {
                if let Some(code) = guards[idx].check_early_exit(kill_grace).await? {
                    return Err(SplitFlowError::Verifier(format!(
                        "Tauri host process exited early during readiness polling (exit_code={code:?})"
                    )));
                }
            }

            let mut req = http_client.get(health_url.clone());
            if let Some(tok) = &token {
                req = req.header("x-splitflow-token", tok);
            }

            if let Ok(resp) = req.send().await {
                if resp.status().is_success() {
                    let health: TauriHealthResponse = resp.json().await.map_err(|err| {
                        SplitFlowError::Verifier(format!(
                            "anti-spoofing check failed: invalid JSON from Tauri /__splitflow/v1/health: {err}"
                        ))
                    })?;

                    if health.runtime.as_deref() != Some("tauri") {
                        return Err(SplitFlowError::Verifier(format!(
                            "anti-spoofing check failed: connected host is not a Tauri native runtime (runtime={:?})",
                            health.runtime
                        )));
                    }

                    if health.is_tauri_bridge_active == Some(false) {
                        return Err(SplitFlowError::Verifier(
                            "anti-spoofing check failed: Tauri native desktop bridge is inactive"
                                .into(),
                        ));
                    }

                    if health.windows.is_empty() {
                        saw_empty_windows = true;
                    } else {
                        let active_window = health
                            .active_window
                            .clone()
                            .filter(|s| !s.is_empty())
                            .or_else(|| {
                                health
                                    .windows
                                    .iter()
                                    .find(|w| w.visible == Some(true))
                                    .map(|w| w.label.clone())
                            })
                            .unwrap_or_else(|| health.windows[0].label.clone());

                        let last_location_href = health
                            .windows
                            .iter()
                            .find(|w| w.label == active_window)
                            .and_then(|w| w.url.clone())
                            .or_else(|| health.windows.iter().find_map(|w| w.url.clone()));

                        if let Some(href) = last_location_href.as_deref().filter(|s| !s.is_empty())
                        {
                            let fallback_base = Url::parse("tauri://localhost/")
                                .expect("static tauri base URL is valid");
                            verify_active_location_url(
                                AppRuntimeKind::Tauri,
                                href,
                                &fallback_base,
                                canonical_worktree,
                            )?;
                        }

                        return Ok(Self {
                            base_url,
                            token,
                            http_client,
                            active_window,
                            windows: health.windows,
                            last_location_href,
                            uncaught_exceptions: health.uncaught_exceptions,
                            console_errors: health.console_errors,
                            effective_headless,
                        });
                    }
                }
            }

            if Instant::now() >= deadline {
                if saw_empty_windows {
                    return Err(SplitFlowError::Verifier(
                        "anti-spoofing check failed: Tauri driver reported empty windows list"
                            .into(),
                    ));
                }
                return Err(SplitFlowError::Verifier(format!(
                    "timed out waiting for Tauri QA driver health endpoint at '{health_url}'"
                )));
            }
            tokio::time::sleep(TAURI_POLL_INTERVAL).await;
        }
    }

    pub fn active_window(&self) -> &str {
        &self.active_window
    }

    pub fn last_location_href(&self) -> Option<&str> {
        self.last_location_href.as_deref()
    }

    pub fn uncaught_exceptions(&self) -> &[String] {
        &self.uncaught_exceptions
    }

    pub fn console_errors(&self) -> &[String] {
        &self.console_errors
    }

    /// Issue `POST /__splitflow/v1/exec`, collect telemetry, update active window state,
    /// and verify Tauri origin containment whenever `location_href` is reported (`DD-59-1`).
    pub async fn exec(
        &mut self,
        payload: Value,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<TauriExecResponse> {
        let exec_url = self.base_url.join("/__splitflow/v1/exec").map_err(|err| {
            SplitFlowError::Verifier(format!("failed to construct Tauri exec URL: {err}"))
        })?;

        let mut req = self.http_client.post(exec_url).json(&payload).timeout(timeout);
        if let Some(tok) = &self.token {
            req = req.header("x-splitflow-token", tok);
        }

        let resp = req.send().await.map_err(|err| {
            SplitFlowError::Verifier(format!("Tauri driver /__splitflow/v1/exec request failed: {err}"))
        })?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SplitFlowError::Verifier(format!(
                "Tauri driver /__splitflow/v1/exec returned HTTP {status}: {}",
                body.trim()
            )));
        }

        let parsed: TauriExecResponse = resp.json().await.map_err(|err| {
            SplitFlowError::Verifier(format!(
                "invalid JSON response from Tauri /__splitflow/v1/exec: {err}"
            ))
        })?;

        self.uncaught_exceptions.extend(parsed.uncaught_exceptions.iter().cloned());
        self.console_errors.extend(parsed.console_errors.iter().cloned());

        if let Some(active) = parsed.active_window.as_deref().filter(|s| !s.is_empty()) {
            self.active_window = active.to_string();
        }
        if let Some(wid) = parsed.cg_window_id {
            if let Some(desc) = self.windows.iter_mut().find(|w| w.label == self.active_window) {
                desc.cg_window_id = Some(wid);
            } else {
                self.windows.push(TauriWindowDescriptor {
                    label: self.active_window.clone(),
                    visible: Some(true),
                    cg_window_id: Some(wid),
                    url: parsed.location_href.clone(),
                });
            }
        }
        if let Some(href) = parsed.location_href.as_deref().filter(|s| !s.is_empty()) {
            let fallback_base =
                Url::parse("tauri://localhost/").expect("static tauri base URL is valid");
            verify_active_location_url(
                AppRuntimeKind::Tauri,
                href,
                &fallback_base,
                canonical_worktree,
            )?;
            self.last_location_href = Some(href.to_string());
        }

        if !parsed.ok {
            let msg = parsed
                .error
                .unwrap_or_else(|| "Tauri driver /__splitflow/v1/exec returned ok=false".into());
            return Err(SplitFlowError::Verifier(msg));
        }

        Ok(parsed)
    }

    pub async fn call_fn(
        &mut self,
        fn_decl: &'static str,
        args: Vec<Value>,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<Value> {
        let payload = json!({
            "window": self.active_window,
            "op": "call_fn",
            "fn_decl": fn_decl,
            "args": args,
        });
        let resp = self.exec(payload, timeout, canonical_worktree).await?;
        Ok(resp.value)
    }

    pub async fn eval_expr(
        &mut self,
        expression: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<Value> {
        let payload = json!({
            "window": self.active_window,
            "op": "eval",
            "expression": expression,
        });
        let resp = self.exec(payload, timeout, canonical_worktree).await?;
        Ok(resp.value)
    }

    pub async fn navigate(
        &mut self,
        target_url: &str,
        timeout: Duration,
        post_load_settle: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let payload = json!({
            "window": self.active_window,
            "op": "navigate",
            "target": target_url,
        });
        let _ = self.exec(payload, timeout, canonical_worktree).await?;
        if !post_load_settle.is_zero() {
            tokio::time::sleep(post_load_settle).await;
        }
        Ok(())
    }

    /// Poll `switch_window` every 50ms up to `timeout` until `target_label` becomes active (`DD-59-3`).
    pub async fn switch_window(
        &mut self,
        target_label: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let payload = json!({
                "window": self.active_window,
                "op": "switch_window",
                "target": target_label,
            });
            match self.exec(payload, call_timeout, canonical_worktree).await {
                Ok(resp) => {
                    if resp.active_window.as_deref().unwrap_or("").is_empty() {
                        self.active_window = target_label.to_string();
                    }
                    return Ok(());
                }
                Err(err) => {
                    if Instant::now() >= deadline {
                        return Err(SplitFlowError::Verifier(format!(
                            "switch_window('{target_label}') timed out after {}ms: {err}",
                            timeout.as_millis()
                        )));
                    }
                    let sleep_dur = TAURI_POLL_INTERVAL
                        .min(deadline.saturating_duration_since(Instant::now()));
                    if !sleep_dur.is_zero() {
                        tokio::time::sleep(sleep_dur).await;
                    }
                }
            }
        }
    }

    pub async fn wait_for_visible(
        &mut self,
        selector: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(JS_CHECK_VISIBLE, vec![json!(selector)], call_timeout, canonical_worktree)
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
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn click_element(
        &mut self,
        selector: &str,
        timeout: Duration,
        post_load_settle: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(JS_CLICK_ELEMENT, vec![json!(selector)], call_timeout, canonical_worktree)
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                if !post_load_settle.is_zero() {
                    tokio::time::sleep(post_load_settle).await;
                }
                return Ok(());
            }
            let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "click failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn dblclick_element(
        &mut self,
        selector: &str,
        timeout: Duration,
        post_load_settle: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(
                    JS_DBLCLICK_ELEMENT,
                    vec![json!(selector)],
                    call_timeout,
                    canonical_worktree,
                )
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                if !post_load_settle.is_zero() {
                    tokio::time::sleep(post_load_settle).await;
                }
                return Ok(());
            }
            let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "dblclick failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn hover_element(
        &mut self,
        selector: &str,
        duration_ms: u64,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(JS_HOVER_ELEMENT, vec![json!(selector)], call_timeout, canonical_worktree)
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                if duration_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(duration_ms).min(timeout)).await;
                }
                return Ok(());
            }
            let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "hover failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn drag_element(
        &mut self,
        selector: &str,
        dx: f64,
        dy: f64,
        steps_count: u32,
        duration_ms: u64,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let steps = steps_count.max(1);
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(
                    JS_DRAG_ELEMENT,
                    vec![
                        json!(selector),
                        json!(dx),
                        json!(dy),
                        json!(steps),
                        json!(duration_ms),
                    ],
                    call_timeout,
                    canonical_worktree,
                )
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "drag failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn fill_element(
        &mut self,
        selector: &str,
        value: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(
                    JS_FILL_ELEMENT,
                    vec![json!(selector), json!(value)],
                    call_timeout,
                    canonical_worktree,
                )
                .await?;
            if res.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            if Instant::now() >= deadline {
                return Err(SplitFlowError::Verifier(format!(
                    "fill failed on '{selector}' within {}ms (last_reason={last_reason})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn press_key(
        &mut self,
        selector: Option<&str>,
        key: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        if let Some(sel) = selector {
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
                let res = self
                    .call_fn(JS_FOCUS_ELEMENT, vec![json!(sel)], call_timeout, canonical_worktree)
                    .await?;
                if res.get("ok").and_then(Value::as_bool) == Some(true) {
                    break;
                }
                let last_reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                if Instant::now() >= deadline {
                    return Err(SplitFlowError::Verifier(format!(
                        "press_key focus failed on '{sel}' within {}ms (last_reason={last_reason})",
                        timeout.as_millis()
                    )));
                }
                let sleep_dur =
                    TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
                if !sleep_dur.is_zero() {
                    tokio::time::sleep(sleep_dur).await;
                }
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
        let res = self
            .call_fn(JS_PRESS_KEY, vec![json!(key)], call_timeout, canonical_worktree)
            .await?;
        if res.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = res.get("reason").and_then(Value::as_str).unwrap_or("unknown");
            return Err(SplitFlowError::Verifier(format!(
                "press_key '{key}' failed in Tauri window '{}' (reason={reason})",
                self.active_window
            )));
        }
        tokio::time::sleep(PRESS_KEY_SETTLE).await;
        Ok(())
    }

    pub async fn assert_text(
        &mut self,
        selector: &str,
        expected: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let res = self
                .call_fn(
                    JS_ASSERT_TEXT,
                    vec![json!(selector), json!(expected)],
                    call_timeout,
                    canonical_worktree,
                )
                .await?;
            if res.get("matched").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            let last_found = res.get("found").and_then(Value::as_bool).unwrap_or(false);
            let last_actual = res.get("actual").and_then(Value::as_str).unwrap_or("");
            if Instant::now() >= deadline {
                let truncated: String = last_actual.chars().take(200).collect();
                return Err(SplitFlowError::Verifier(format!(
                    "assert_text on '{selector}' timed out after {}ms: expected '{expected}', observed '{truncated}' (found={last_found})",
                    timeout.as_millis()
                )));
            }
            let sleep_dur =
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    pub async fn assert_eval(
        &mut self,
        selector: Option<&str>,
        expression: &str,
        timeout: Duration,
        canonical_worktree: &Path,
    ) -> SplitFlowResult<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let call_timeout = remaining.max(TAURI_POLL_INTERVAL).min(timeout);
            let sel_arg = match selector {
                Some(s) => json!(s),
                None => Value::Null,
            };
            let res = self
                .call_fn(
                    JS_ASSERT_EVAL,
                    vec![sel_arg, json!(expression)],
                    call_timeout,
                    canonical_worktree,
                )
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
                TAURI_POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            if !sleep_dur.is_zero() {
                tokio::time::sleep(sleep_dur).await;
            }
        }
    }

    /// Capture a PNG screenshot of the active Tauri window (`DD-59-1`):
    /// 1) On macOS when `!effective_headless` and active window has `cg_window_id > 0`,
    ///    attempt `/usr/sbin/screencapture -x -o -l <wid>`.
    /// 2) Fall back to `GET /__splitflow/v1/screenshot?window=<label>` (raw PNG or JSON base64).
    pub async fn capture_screenshot(
        &self,
        screenshot_dir: &Path,
        filename: &str,
        timeout: Duration,
    ) -> SplitFlowResult<String> {
        #[cfg(target_os = "macos")]
        if !self.effective_headless {
            let maybe_wid = self
                .windows
                .iter()
                .find(|w| w.label == self.active_window)
                .and_then(|w| w.cg_window_id)
                .filter(|&wid| wid > 0);
            if let Some(wid) = maybe_wid {
                if let Some(path) =
                    try_macos_screencapture(wid, screenshot_dir, filename).await
                {
                    return Ok(path);
                }
            }
        }

        let mut shot_url = self.base_url.join("/__splitflow/v1/screenshot").map_err(|err| {
            SplitFlowError::Verifier(format!("failed to construct Tauri screenshot URL: {err}"))
        })?;
        shot_url
            .query_pairs_mut()
            .append_pair("window", &self.active_window);

        let mut req = self.http_client.get(shot_url).timeout(timeout);
        if let Some(tok) = &self.token {
            req = req.header("x-splitflow-token", tok);
        }

        let resp = req.send().await.map_err(|err| {
            SplitFlowError::Verifier(format!("Tauri screenshot request failed: {err}"))
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(SplitFlowError::Verifier(format!(
                "Tauri /__splitflow/v1/screenshot returned HTTP {status}: {}",
                body.trim()
            )));
        }

        let raw_bytes = resp.bytes().await.map_err(|err| {
            SplitFlowError::Verifier(format!("failed to read Tauri screenshot body: {err}"))
        })?;

        let png_bytes = if raw_bytes.len() >= PNG_MAGIC_HEADER.len()
            && &raw_bytes[..PNG_MAGIC_HEADER.len()] == PNG_MAGIC_HEADER
        {
            raw_bytes.to_vec()
        } else {
            let val: Value = serde_json::from_slice(&raw_bytes).map_err(|err| {
                SplitFlowError::Verifier(format!(
                    "Tauri screenshot response is neither raw PNG nor JSON base64: {err}"
                ))
            })?;
            let b64 = val
                .get("data")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    SplitFlowError::Verifier(
                        "Tauri screenshot JSON response missing non-empty 'data' field".into(),
                    )
                })?;
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|err| {
                    SplitFlowError::Verifier(format!(
                        "failed to decode Tauri screenshot base64: {err}"
                    ))
                })?
        };

        persist_png_atomic(screenshot_dir, filename, &png_bytes)
    }
}

#[cfg(target_os = "macos")]
async fn try_macos_screencapture(
    wid: u32,
    screenshot_dir: &Path,
    filename: &str,
) -> Option<String> {
    let tmp_capture = screenshot_dir.join(format!(
        ".screencapture-{}.png",
        uuid::Uuid::new_v4().simple()
    ));
    let mut cmd = tokio::process::Command::new("/usr/sbin/screencapture");
    cmd.args(["-x", "-o", "-l", &wid.to_string()])
        .arg(&tmp_capture);

    let status = tokio::time::timeout(SCREENCAPTURE_TIMEOUT, cmd.status())
        .await
        .ok()?
        .ok()?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp_capture);
        return None;
    }

    let bytes = std::fs::read(&tmp_capture).ok();
    let _ = std::fs::remove_file(&tmp_capture);
    let bytes = bytes?;
    if bytes.len() < PNG_MAGIC_HEADER.len() || &bytes[..PNG_MAGIC_HEADER.len()] != PNG_MAGIC_HEADER
    {
        return None;
    }
    persist_png_atomic(screenshot_dir, filename, &bytes).ok()
}
