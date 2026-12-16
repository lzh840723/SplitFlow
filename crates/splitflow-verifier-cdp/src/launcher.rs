use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use splitflow_core::{
    AppRuntimeKind, IntegrationProbeSpec, ProbeActionKind, ProbeActionStep, SplitFlowError,
    SplitFlowResult,
};
use url::Url;

use uuid::Uuid;

use crate::cdp_client::{format_screenshot_filename, CdpSession};
use crate::config::{
    resolve_effective_headless, resolve_effective_instances, validate_desktop_start_command,
    validate_route_entry, validate_target_url_or_entry, verify_loopback_url, CdpVerifierConfig,
    DEFAULT_DRAG_DURATION_MS, DEFAULT_DRAG_STEPS_COUNT, DEFAULT_HOVER_DURATION_MS,
    DEFAULT_STEP_TIMEOUT_MS,
};
use crate::process_guard::ProcessGroupGuard;
use crate::supervisor::ProbeJobLayout;
use crate::tauri_driver::TauriDriverSession;

const READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Result returned by a single runtime-specific probe execution (`DD-2`, `DD-39-2`).
#[derive(Debug, Default)]
pub struct ProbeRunOutput {
    pub exit_code: Option<i32>,
    pub screenshot_paths: Vec<String>,
    pub uncaught_exceptions: Vec<String>,
    pub console_errors: Vec<String>,
    pub failure_reason: Option<String>,
    pub failed_step_index: Option<usize>,
}

/// Optional `.splitflow/probe.json` per-runtime entry (`DD-2`, `DD-38-1`, `DD-38-2`).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ProbeJsonEntry {
    pub(crate) start_command: Option<Vec<String>>,
    pub(crate) target_url_or_entry: Option<String>,
    pub(crate) health_path: Option<String>,
    #[serde(default)]
    pub(crate) exempt_ignored_paths: Vec<String>,
    #[serde(default)]
    pub(crate) scenarios: BTreeMap<String, Vec<String>>,
}

/// Optional `.splitflow/probe.json` root schema (`DD-2`, `DD-38-1`, `DD-38-2`, `DD-59-1`).
#[derive(Debug, Default, Deserialize)]
struct ProbeJsonFile {
    start_command: Option<Vec<String>>,
    target_url_or_entry: Option<String>,
    health_path: Option<String>,
    #[serde(default)]
    exempt_ignored_paths: Vec<String>,
    #[serde(default)]
    scenarios: BTreeMap<String, Vec<String>>,
    tauri: Option<ProbeJsonEntry>,
    electron: Option<ProbeJsonEntry>,
    web: Option<ProbeJsonEntry>,
    backend_service: Option<ProbeJsonEntry>,
    cli: Option<ProbeJsonEntry>,
}

/// Validate a single custom `exempt_ignored_paths` entry from `.splitflow/probe.json` (`DD-38-1`).
pub fn validate_exempt_ignored_path(raw: &str) -> SplitFlowResult<String> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(SplitFlowError::ContractViolation(format!(
            ".splitflow/probe.json exempt_ignored_paths entry '{raw}' must be non-empty without surrounding whitespace"
        )));
    }
    if raw.starts_with('/') {
        return Err(SplitFlowError::ContractViolation(format!(
            ".splitflow/probe.json exempt_ignored_paths entry '{raw}' must not start with '/'"
        )));
    }
    if raw.contains('\\') || raw.chars().any(|c| c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            ".splitflow/probe.json exempt_ignored_paths entry '{raw}' contains forbidden backslash or control characters"
        )));
    }

    let normalized = raw.trim_end_matches('/');
    if normalized.is_empty() {
        return Err(SplitFlowError::ContractViolation(format!(
            ".splitflow/probe.json exempt_ignored_paths entry '{raw}' must not be empty"
        )));
    }

    for seg in normalized.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg == ".git" {
            return Err(SplitFlowError::ContractViolation(format!(
                ".splitflow/probe.json exempt_ignored_paths entry '{raw}' contains disallowed segment '{seg}'"
            )));
        }
    }

    Ok(normalized.to_string())
}

/// Load and validate merged root + runtime-scoped `exempt_ignored_paths` from
/// `.splitflow/probe.json` inside `canonical_worktree` (`DD-38-1`).
pub fn load_exempt_ignored_paths(
    canonical_worktree: &Path,
    runtime_kind: AppRuntimeKind,
) -> SplitFlowResult<Vec<String>> {
    let entry = load_probe_json(canonical_worktree, runtime_kind)?;
    Ok(entry.exempt_ignored_paths)
}

/// Mandatory per-navigation WHATWG resolved URL guard (`DD-2`).
///
/// Executed immediately before every `Page.navigate` or `reqwest` HTTP request.
pub fn resolve_and_verify_navigation_url(
    base_url: &Url,
    route: &str,
    canonical_worktree: &Path,
) -> SplitFlowResult<Url> {
    let trimmed = route.trim();
    if trimmed.is_empty() || trimmed != route {
        return Err(SplitFlowError::ContractViolation(format!(
            "navigation route '{route}' must be non-empty without surrounding whitespace"
        )));
    }
    if route.contains('\\') || route.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "navigation route '{route}' contains forbidden backslash, whitespace, or control characters"
        )));
    }

    let resolved = base_url.join(route).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to resolve route '{route}' against '{base_url}': {err}"
        ))
    })?;

    if base_url.scheme() == "file" {
        if route.starts_with("http://") || route.starts_with("https://") {
            verify_loopback_url(&resolved, &["http", "https"])?;
            return Ok(resolved);
        }
        if !route.starts_with('#') || resolved.scheme() != "file" {
            return Err(SplitFlowError::ContractViolation(format!(
                "non-hash route '{route}' is forbidden on file:// Electron origin '{base_url}'"
            )));
        }
        let file_path = resolved.to_file_path().map_err(|_| {
            SplitFlowError::ContractViolation(format!(
                "failed to convert file:// URL '{resolved}' to local path"
            ))
        })?;
        let canonical_file = fs::canonicalize(&file_path).map_err(|err| {
            SplitFlowError::ContractViolation(format!(
                "file:// target '{}' could not be canonicalized: {err}",
                file_path.display()
            ))
        })?;
        if !canonical_file.starts_with(canonical_worktree) {
            return Err(SplitFlowError::ContractViolation(format!(
                "file:// navigation target '{}' escapes canonical worktree '{}'",
                canonical_file.display(),
                canonical_worktree.display()
            )));
        }
        Ok(resolved)
    } else if is_tauri_internal_origin(base_url) {
        if route.starts_with("http://") || route.starts_with("https://") {
            verify_tauri_http_or_loopback(&resolved)?;
            return Ok(resolved);
        }
        if !is_tauri_internal_origin(&resolved)
            || resolved.scheme() != base_url.scheme()
            || resolved.host_str() != base_url.host_str()
            || resolved.port() != base_url.port()
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "relative route '{route}' escaped Tauri origin '{base_url}' to '{resolved}'"
            )));
        }
        Ok(resolved)
    } else {
        verify_loopback_url(&resolved, &["http", "https"])?;
        if (route.starts_with('/') || route.starts_with('#'))
            && resolved.origin() != base_url.origin()
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "relative route '{route}' changed origin from '{}' to '{}'",
                base_url.origin().ascii_serialization(),
                resolved.origin().ascii_serialization()
            )));
        }
        Ok(resolved)
    }
}

fn is_tauri_internal_origin(url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "tauri" => url
            .host_str()
            .map(|h| h.eq_ignore_ascii_case("localhost"))
            .unwrap_or(false),
        "http" | "https" => url
            .host_str()
            .map(|h| h.eq_ignore_ascii_case("tauri.localhost"))
            .unwrap_or(false),
        _ => false,
    }
}

fn verify_tauri_http_or_loopback(url: &Url) -> SplitFlowResult<()> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "URL userinfo is forbidden in '{url}'"
        )));
    }
    if matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .map(|h| h.eq_ignore_ascii_case("tauri.localhost"))
            .unwrap_or(false)
    {
        return Ok(());
    }
    verify_loopback_url(url, &["http", "https"])
}

/// Allocate an available ephemeral TCP port on `127.0.0.1`.
pub fn allocate_ephemeral_loopback_port() -> SplitFlowResult<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

/// Build Chromium/Chrome launch arguments respecting visible (`headless=false`) vs
/// headless (`headless=true`) GPU compositing flags (`DD-59-2`).
pub fn build_web_chromium_args(headless: bool, cdp_port: u16, profile_dir: &Path) -> Vec<String> {
    let mut args = Vec::new();
    if headless {
        args.push("--headless=new".to_string());
        args.push("--disable-gpu".to_string());
    } else {
        args.push("--new-window".to_string());
    }
    args.push("--no-first-run".to_string());
    args.push("--no-default-browser-check".to_string());
    args.push("--remote-debugging-address=127.0.0.1".to_string());
    args.push(format!("--remote-debugging-port={cdp_port}"));
    args.push(format!("--user-data-dir={}", profile_dir.display()));
    args.push("about:blank".to_string());
    args
}

/// Dispatch probe execution for the requested `AppRuntimeKind` (`DD-2`, `DD-59-1..4`).
pub async fn run_probe_for_runtime(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let probe_json = load_probe_json(canonical_worktree, spec.runtime_kind)?;
    let resolved_target = spec
        .target_url_or_entry
        .clone()
        .or_else(|| probe_json.target_url_or_entry.clone());
    let resolved_start_command = resolve_start_command(spec, &probe_json, canonical_worktree)?;

    if let Some(target) = &resolved_target {
        validate_target_url_or_entry(spec.runtime_kind, target, canonical_worktree)?;
    }

    match spec.runtime_kind {
        AppRuntimeKind::Tauri => {
            run_tauri_probe(
                config,
                spec,
                canonical_worktree,
                layout,
                resolved_start_command,
                resolved_target,
                guards,
            )
            .await
        }
        AppRuntimeKind::Electron => {
            run_electron_probe(
                config,
                spec,
                canonical_worktree,
                layout,
                resolved_start_command,
                resolved_target,
                guards,
            )
            .await
        }
        AppRuntimeKind::Web => {
            run_web_probe(
                config,
                spec,
                canonical_worktree,
                layout,
                resolved_start_command,
                resolved_target,
                guards,
            )
            .await
        }
        AppRuntimeKind::BackendService => {
            run_backend_service_probe(
                config,
                spec,
                canonical_worktree,
                layout,
                resolved_start_command,
                resolved_target,
                probe_json.health_path,
                guards,
            )
            .await
        }
        AppRuntimeKind::Cli => {
            run_cli_probe(
                config,
                spec,
                canonical_worktree,
                layout,
                resolved_start_command,
                &probe_json.scenarios,
                guards,
            )
            .await
        }
    }
}

struct CdpInstanceSession {
    session: CdpSession,
    cdp_port: u16,
    base_url: Url,
    checked_nav_idx: usize,
}

async fn run_tauri_probe(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    start_command: Option<Vec<String>>,
    target_url_or_entry: Option<String>,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let mut output = ProbeRunOutput::default();
    let effective_headless = resolve_effective_headless(AppRuntimeKind::Tauri, spec.headless);
    let effective_instances = resolve_effective_instances(spec.instances)?;
    config.check_desktop_locked_for_visible_probe(effective_headless)?;

    let readiness_timeout = effective_readiness_timeout(config, spec);
    let step_timeout = Duration::from_secs(spec.timeout_seconds);
    let http_client = build_loopback_http_client()?;

    let mut sessions: Vec<TauriDriverSession> = Vec::with_capacity(usize::from(effective_instances));
    let mut guard_indices: Vec<(&str, usize)> = Vec::new();

    let is_direct_attach = start_command.is_none()
        && target_url_or_entry
            .as_deref()
            .map(|t| t.starts_with("http://") || t.starts_with("https://"))
            .unwrap_or(false);

    if is_direct_attach {
        if effective_instances > 1 {
            return Err(SplitFlowError::ContractViolation(
                "Tauri direct attach target_url_or_entry is only supported for instances=1".into(),
            ));
        }
        let raw = target_url_or_entry.as_deref().unwrap();
        let parsed = Url::parse(raw).map_err(|err| {
            SplitFlowError::ContractViolation(format!("invalid Tauri driver target '{raw}': {err}"))
        })?;
        verify_loopback_url(&parsed, &["http", "https"])?;
        match TauriDriverSession::connect_and_verify(
            parsed,
            None,
            http_client.clone(),
            readiness_timeout,
            None,
            guards,
            config.kill_grace_period,
            effective_headless,
            canonical_worktree,
        )
        .await
        {
            Ok(sess) => sessions.push(sess),
            Err(err) => {
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        }
    } else {
        let cmd = start_command.ok_or_else(|| {
            SplitFlowError::Verifier(
                "Tauri probe requires start_command, .splitflow/probe.json (tauri.start_command), src-tauri/Cargo.toml, or a direct loopback target_url_or_entry"
                    .into(),
            )
        })?;
        validate_desktop_start_command(&cmd, AppRuntimeKind::Tauri)?;

        let mut spawned: Vec<(Url, String, usize)> = Vec::with_capacity(usize::from(effective_instances));
        for inst_idx in 0..effective_instances {
            let driver_port = allocate_ephemeral_loopback_port()?;
            let token = Uuid::new_v4().simple().to_string();
            let profile_dir = layout.instance_profile_dir(inst_idx, effective_instances)?;
            let tmp_dir = layout.instance_tmp_dir(inst_idx, effective_instances)?;

            let env_overrides = vec![
                ("SPLITFLOW_TAURI_DRIVER_PORT", driver_port.to_string()),
                ("SPLITFLOW_TAURI_DRIVER_TOKEN", token.clone()),
                ("SPLITFLOW_INSTANCE_INDEX", inst_idx.to_string()),
                ("SPLITFLOW_DATA_DIR", profile_dir.to_string_lossy().to_string()),
                (
                    "SPLITFLOW_HEADLESS",
                    if effective_headless { "1" } else { "0" }.to_string(),
                ),
                ("TMPDIR", tmp_dir.to_string_lossy().to_string()),
            ];

            let guard = ProcessGroupGuard::spawn(
                &cmd[0],
                &cmd[1..],
                canonical_worktree,
                &env_overrides,
                &layout.output_log,
                vec![profile_dir, tmp_dir],
            )?;
            guards.push(guard);
            let g_idx = guards.len() - 1;
            guard_indices.push(("Tauri host process", g_idx));

            let driver_url = Url::parse(&format!("http://127.0.0.1:{driver_port}"))
                .expect("loopback Tauri driver URL is valid");
            spawned.push((driver_url, token, g_idx));
        }

        for (driver_url, token, g_idx) in spawned {
            match TauriDriverSession::connect_and_verify(
                driver_url,
                Some(token),
                http_client.clone(),
                readiness_timeout,
                Some(g_idx),
                guards,
                config.kill_grace_period,
                effective_headless,
                canonical_worktree,
            )
            .await
            {
                Ok(sess) => sessions.push(sess),
                Err(err) => {
                    collect_tauri_telemetry(&sessions, &mut output);
                    output.failure_reason = Some(err.to_string());
                    return Ok(output);
                }
            }
        }
    }

    let base_urls: Vec<Url> = sessions
        .iter()
        .map(|s| {
            s.last_location_href()
                .and_then(|u| Url::parse(u).ok())
                .unwrap_or_else(|| {
                    Url::parse("tauri://localhost/").expect("static tauri URL is valid")
                })
        })
        .collect();

    if !spec.routes_or_scenarios.is_empty() {
        for (idx, route) in spec.routes_or_scenarios.iter().enumerate() {
            if let Some((label, code)) =
                check_guards_early_exit(&guard_indices, guards, config.kill_grace_period).await?
            {
                output.exit_code = code;
                output.failure_reason = Some(format!(
                    "{label} exited unexpectedly during route '{route}' (exit_code={code:?})"
                ));
                break;
            }
            let nav_url = match resolve_and_verify_navigation_url(
                &base_urls[0],
                route,
                canonical_worktree,
            ) {
                Ok(u) => u,
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            };
            if let Err(err) = sessions[0]
                .navigate(
                    nav_url.as_str(),
                    step_timeout,
                    config.post_load_settle,
                    canonical_worktree,
                )
                .await
            {
                output.failure_reason = Some(err.to_string());
                break;
            }
            if spec.capture_screenshots {
                let filename = format_screenshot_filename(idx, 0, effective_instances, None);
                match sessions[0]
                    .capture_screenshot(&layout.screenshots_dir, &filename, step_timeout)
                    .await
                {
                    Ok(path) => output.screenshot_paths.push(path),
                    Err(err) => {
                        output.failure_reason = Some(err.to_string());
                        break;
                    }
                }
            }
        }
    }

    if output.failure_reason.is_none() {
        if spec.steps.is_empty() {
            if spec.routes_or_scenarios.is_empty() && spec.capture_screenshots {
                for (inst_idx, sess) in sessions.iter().enumerate() {
                    let filename = format_screenshot_filename(
                        0,
                        inst_idx as u8,
                        effective_instances,
                        None,
                    );
                    match sess
                        .capture_screenshot(&layout.screenshots_dir, &filename, step_timeout)
                        .await
                    {
                        Ok(path) => output.screenshot_paths.push(path),
                        Err(err) => {
                            output.failure_reason = Some(err.to_string());
                            break;
                        }
                    }
                }
            }
        } else {
            execute_tauri_steps(
                config,
                spec,
                effective_instances,
                &mut sessions,
                &base_urls,
                canonical_worktree,
                layout,
                &guard_indices,
                guards,
                step_timeout,
                &mut output,
            )
            .await?;
        }
    }

    collect_tauri_telemetry(&sessions, &mut output);
    Ok(output)
}

async fn run_electron_probe(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    start_command: Option<Vec<String>>,
    target_url_or_entry: Option<String>,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let mut output = ProbeRunOutput::default();
    let effective_headless = resolve_effective_headless(AppRuntimeKind::Electron, spec.headless);
    let effective_instances = resolve_effective_instances(spec.instances)?;
    config.check_desktop_locked_for_visible_probe(effective_headless)?;

    let readiness_timeout = effective_readiness_timeout(config, spec);
    let step_timeout = Duration::from_secs(spec.timeout_seconds);
    let http_client = build_loopback_http_client()?;

    let mut instance_targets: Vec<(u16, Option<Url>, Option<usize>)> =
        Vec::with_capacity(usize::from(effective_instances));
    let mut guard_indices: Vec<(&str, usize)> = Vec::new();

    // Mode 1A: Direct attach to an already-listening loopback CDP endpoint (no spawn).
    if start_command.is_none()
        && target_url_or_entry
            .as_deref()
            .map(|t| t.starts_with("http://") || t.starts_with("https://") || t.starts_with("ws://"))
            .unwrap_or(false)
    {
        if effective_instances > 1 {
            return Err(SplitFlowError::ContractViolation(
                "Electron direct attach CDP target is only supported for instances=1".into(),
            ));
        }
        let raw = target_url_or_entry.as_deref().unwrap();
        let parsed = Url::parse(raw).map_err(|err| {
            SplitFlowError::ContractViolation(format!("invalid Electron CDP target '{raw}': {err}"))
        })?;
        verify_loopback_url(&parsed, &["http", "https", "ws"])?;
        let port = parsed.port_or_known_default().ok_or_else(|| {
            SplitFlowError::ContractViolation(format!(
                "Electron CDP target '{raw}' must specify an explicit port"
            ))
        })?;
        let direct_ws = if parsed.scheme() == "ws" {
            Some(parsed)
        } else {
            None
        };
        instance_targets.push((port, direct_ws, None));
    } else {
        // Mode 1B: Spawn real Electron binary with remote debugging port per instance.
        for inst_idx in 0..effective_instances {
            let cdp_port = allocate_ephemeral_loopback_port()?;
            let profile_dir = layout.instance_profile_dir(inst_idx, effective_instances)?;
            let tmp_dir = layout.instance_tmp_dir(inst_idx, effective_instances)?;

            let (program, mut args) = if let Some(cmd) = &start_command {
                validate_desktop_start_command(cmd, AppRuntimeKind::Electron)?;
                (cmd[0].clone(), cmd[1..].to_vec())
            } else {
                let electron_bin = config
                    .resolve_electron_bin(canonical_worktree)
                    .ok_or_else(|| {
                        SplitFlowError::Verifier(
                            "Electron binary not found (set config.electron_bin or install node_modules/.bin/electron)"
                                .into(),
                        )
                    })?;
                let entry = target_url_or_entry
                    .clone()
                    .unwrap_or_else(|| ".".to_string());
                (electron_bin.to_string_lossy().to_string(), vec![entry])
            };

            args.push("--remote-debugging-address=127.0.0.1".into());
            args.push(format!("--remote-debugging-port={cdp_port}"));
            args.push(format!("--user-data-dir={}", profile_dir.display()));

            let env_overrides = vec![
                ("SPLITFLOW_INSTANCE_INDEX", inst_idx.to_string()),
                ("SPLITFLOW_DATA_DIR", profile_dir.to_string_lossy().to_string()),
                (
                    "SPLITFLOW_HEADLESS",
                    if effective_headless { "1" } else { "0" }.to_string(),
                ),
                ("TMPDIR", tmp_dir.to_string_lossy().to_string()),
            ];
            let guard = ProcessGroupGuard::spawn(
                &program,
                &args,
                canonical_worktree,
                &env_overrides,
                &layout.output_log,
                vec![profile_dir, tmp_dir],
            )?;
            guards.push(guard);
            let g_idx = guards.len() - 1;
            guard_indices.push(("Electron host process", g_idx));
            instance_targets.push((cdp_port, None, Some(g_idx)));
        }
    }

    let mut sessions: Vec<CdpInstanceSession> =
        Vec::with_capacity(usize::from(effective_instances));

    for (cdp_port, direct_ws_url, host_guard_idx) in instance_targets {
        // Mandatory Electron Anti-Spoofing Gate: poll /json/version and /json/list.
        let ws_url = match discover_cdp_websocket(
            &http_client,
            cdp_port,
            direct_ws_url,
            true,
            readiness_timeout,
            host_guard_idx,
            guards,
            config.kill_grace_period,
        )
        .await
        {
            Ok(url) => url,
            Err(err) => {
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        };

        let session = match CdpSession::connect(&ws_url, readiness_timeout).await {
            Ok(s) => s,
            Err(err) => {
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        };

        if let Err(err) = session.enable_domains(step_timeout).await {
            collect_cdp_telemetry(&session, &mut output);
            collect_cdp_sessions_telemetry(&sessions, &mut output);
            output.failure_reason = Some(err.to_string());
            return Ok(output);
        }

        if let Err(err) = session
            .reload_and_wait(step_timeout, config.post_load_settle)
            .await
        {
            collect_cdp_telemetry(&session, &mut output);
            collect_cdp_sessions_telemetry(&sessions, &mut output);
            output.failure_reason = Some(err.to_string());
            return Ok(output);
        }

        // Verify Electron runtime userAgent, document.readyState, and preload error flag.
        let runtime_ok = session
            .evaluate_value(
                r#"navigator.userAgent.includes("Electron") && document.readyState === "complete" && window.__SPLITFLOW_PRELOAD_ERROR__ === undefined"#,
                step_timeout,
            )
            .await;
        match runtime_ok {
            Ok(Value::Bool(true)) => {}
            Ok(other) => {
                collect_cdp_telemetry(&session, &mut output);
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(format!(
                    "anti-spoofing / preload check failed: Runtime.evaluate returned {other}"
                ));
                return Ok(output);
            }
            Err(err) => {
                collect_cdp_telemetry(&session, &mut output);
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        }

        let href_val = match session
            .evaluate_value("window.location.href", step_timeout)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                collect_cdp_telemetry(&session, &mut output);
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        };

        let initial_href = href_val.as_str().unwrap_or("");
        let initial_base_url = match Url::parse(initial_href) {
            Ok(u) => u,
            Err(err) => {
                collect_cdp_telemetry(&session, &mut output);
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(format!(
                    "Electron window.location.href '{initial_href}' is not a valid URL: {err}"
                ));
                return Ok(output);
            }
        };

        sessions.push(CdpInstanceSession {
            session,
            cdp_port,
            base_url: initial_base_url,
            checked_nav_idx: 0,
        });
    }

    if !spec.routes_or_scenarios.is_empty() {
        for (idx, route) in spec.routes_or_scenarios.iter().enumerate() {
            if let Some((label, code)) =
                check_guards_early_exit(&guard_indices, guards, config.kill_grace_period).await?
            {
                output.exit_code = code;
                output.failure_reason = Some(format!(
                    "{label} exited unexpectedly during route '{route}' (exit_code={code:?})"
                ));
                break;
            }

            let nav_url = match resolve_and_verify_navigation_url(
                &sessions[0].base_url,
                route,
                canonical_worktree,
            ) {
                Ok(u) => u,
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            };

            match sessions[0]
                .session
                .visit_and_capture(
                    nav_url.as_str(),
                    spec.capture_screenshots,
                    &layout.screenshots_dir,
                    idx,
                    step_timeout,
                    config.post_load_settle,
                )
                .await
            {
                Ok(Some(path)) => output.screenshot_paths.push(path),
                Ok(None) => {}
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            }
        }
    }

    if output.failure_reason.is_none() {
        if spec.steps.is_empty() {
            if spec.routes_or_scenarios.is_empty() && spec.capture_screenshots {
                for (inst_idx, inst) in sessions.iter().enumerate() {
                    let filename = format_screenshot_filename(
                        0,
                        inst_idx as u8,
                        effective_instances,
                        None,
                    );
                    match inst
                        .session
                        .capture_screenshot_named(&layout.screenshots_dir, &filename, step_timeout)
                        .await
                    {
                        Ok(path) => output.screenshot_paths.push(path),
                        Err(err) => {
                            output.failure_reason = Some(err.to_string());
                            break;
                        }
                    }
                }
            }
        } else {
            execute_cdp_steps(
                config,
                spec,
                AppRuntimeKind::Electron,
                effective_instances,
                &http_client,
                &mut sessions,
                canonical_worktree,
                layout,
                &guard_indices,
                guards,
                step_timeout,
                &mut output,
            )
            .await?;
        }
    }

    collect_cdp_sessions_telemetry(&sessions, &mut output);
    Ok(output)
}

async fn run_web_probe(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    start_command: Option<Vec<String>>,
    target_url_or_entry: Option<String>,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let mut output = ProbeRunOutput::default();
    let effective_headless = resolve_effective_headless(AppRuntimeKind::Web, spec.headless);
    let effective_instances = resolve_effective_instances(spec.instances)?;
    config.check_desktop_locked_for_visible_probe(effective_headless)?;

    let readiness_timeout = effective_readiness_timeout(config, spec);
    let step_timeout = Duration::from_secs(spec.timeout_seconds);
    let http_client = build_loopback_http_client()?;

    let direct_ws_target = match target_url_or_entry.as_deref() {
        Some(raw) if raw.starts_with("ws://") => {
            if effective_instances > 1 {
                return Err(SplitFlowError::ContractViolation(
                    "Web direct ws:// CDP attach is only supported for instances=1".into(),
                ));
            }
            let parsed = Url::parse(raw).map_err(|err| {
                SplitFlowError::ContractViolation(format!("invalid Web CDP ws URL '{raw}': {err}"))
            })?;
            verify_loopback_url(&parsed, &["ws"])?;
            Some(parsed)
        }
        _ => None,
    };

    let app_port = allocate_ephemeral_loopback_port()?;
    let base_url = if let Some(ws_url) = &direct_ws_target {
        let host = ws_url.host_str().unwrap_or("127.0.0.1");
        let port = ws_url.port_or_known_default().unwrap_or(app_port);
        Url::parse(&format!("http://{host}:{port}/")).expect("loopback base URL is valid")
    } else if let Some(raw) = &target_url_or_entry {
        let parsed = Url::parse(raw).map_err(|err| {
            SplitFlowError::ContractViolation(format!("invalid Web target URL '{raw}': {err}"))
        })?;
        verify_loopback_url(&parsed, &["http", "https"])?;
        parsed
    } else {
        Url::parse(&format!("http://127.0.0.1:{app_port}/")).expect("loopback base URL is valid")
    };

    let mut guard_indices: Vec<(&str, usize)> = Vec::new();

    // Spawn at most 1 shared web server process in its own ProcessGroupGuard (`DD-59-4`).
    let server_guard_idx = if let Some(cmd) = start_command {
        let env_overrides = vec![
            ("PORT", app_port.to_string()),
            ("TMPDIR", layout.tmp_dir.to_string_lossy().to_string()),
        ];
        let guard = ProcessGroupGuard::spawn(
            &cmd[0],
            &cmd[1..],
            canonical_worktree,
            &env_overrides,
            &layout.output_log,
            vec![layout.tmp_dir.clone()],
        )?;
        guards.push(guard);
        let s_idx = guards.len() - 1;
        guard_indices.push(("Web server process", s_idx));
        Some(s_idx)
    } else {
        None
    };

    // If launching a local web server with an HTTP base_url (not direct ws:// CDP attach),
    // wait for HTTP readiness while watching for early server exit.
    if let (Some(srv_idx), None) = (server_guard_idx, &direct_ws_target) {
        if let Err(err) = wait_for_http_readiness(
            &http_client,
            &base_url,
            readiness_timeout,
            Some(srv_idx),
            guards,
            config.kill_grace_period,
        )
        .await
        {
            output.failure_reason = Some(err.to_string());
            return Ok(output);
        }
    }

    // Connect directly to ws:// CDP endpoint or launch `effective_instances` Chromium processes.
    let mut sessions: Vec<CdpInstanceSession> =
        Vec::with_capacity(usize::from(effective_instances));

    if let Some(ws_url) = direct_ws_target {
        let cdp_port = ws_url.port_or_known_default().unwrap_or(app_port);
        let session = match CdpSession::connect(&ws_url, readiness_timeout).await {
            Ok(s) => s,
            Err(err) => {
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }
        };
        if let Err(err) = session.enable_domains(step_timeout).await {
            collect_cdp_telemetry(&session, &mut output);
            output.failure_reason = Some(err.to_string());
            return Ok(output);
        }
        sessions.push(CdpInstanceSession {
            session,
            cdp_port,
            base_url: base_url.clone(),
            checked_nav_idx: 0,
        });
    } else {
        let chromium_bin = config.resolve_chromium_bin().ok_or_else(|| {
            SplitFlowError::Verifier(
                "Chromium/Chrome binary not found (set config.chromium_bin or install Chromium/Chrome)"
                    .into(),
            )
        })?;

        let mut browser_targets: Vec<(u16, usize)> =
            Vec::with_capacity(usize::from(effective_instances));

        for inst_idx in 0..effective_instances {
            let cdp_port = allocate_ephemeral_loopback_port()?;
            let profile_dir = layout.instance_profile_dir(inst_idx, effective_instances)?;
            let tmp_dir = layout.instance_tmp_dir(inst_idx, effective_instances)?;
            let args = build_web_chromium_args(effective_headless, cdp_port, &profile_dir);
            let env_overrides = vec![
                ("SPLITFLOW_INSTANCE_INDEX", inst_idx.to_string()),
                ("TMPDIR", tmp_dir.to_string_lossy().to_string()),
            ];
            let guard = ProcessGroupGuard::spawn(
                &chromium_bin.to_string_lossy(),
                &args,
                canonical_worktree,
                &env_overrides,
                &layout.output_log,
                vec![profile_dir, tmp_dir],
            )?;
            guards.push(guard);
            let b_idx = guards.len() - 1;
            guard_indices.push((
                if effective_headless {
                    "Headless Chromium"
                } else {
                    "Visible Chromium"
                },
                b_idx,
            ));
            browser_targets.push((cdp_port, b_idx));
        }

        for (cdp_port, b_idx) in browser_targets {
            let ws_url = match discover_cdp_websocket(
                &http_client,
                cdp_port,
                None,
                false,
                readiness_timeout,
                Some(b_idx),
                guards,
                config.kill_grace_period,
            )
            .await
            {
                Ok(url) => url,
                Err(err) => {
                    collect_cdp_sessions_telemetry(&sessions, &mut output);
                    output.failure_reason = Some(err.to_string());
                    return Ok(output);
                }
            };

            let session = match CdpSession::connect(&ws_url, readiness_timeout).await {
                Ok(s) => s,
                Err(err) => {
                    collect_cdp_sessions_telemetry(&sessions, &mut output);
                    output.failure_reason = Some(err.to_string());
                    return Ok(output);
                }
            };

            if let Err(err) = session.enable_domains(step_timeout).await {
                collect_cdp_telemetry(&session, &mut output);
                collect_cdp_sessions_telemetry(&sessions, &mut output);
                output.failure_reason = Some(err.to_string());
                return Ok(output);
            }

            sessions.push(CdpInstanceSession {
                session,
                cdp_port,
                base_url: base_url.clone(),
                checked_nav_idx: 0,
            });
        }
    }

    if spec.steps.is_empty() {
        let targets: Vec<Url> = if spec.routes_or_scenarios.is_empty() {
            vec![base_url.clone()]
        } else {
            let mut urls = Vec::with_capacity(spec.routes_or_scenarios.len());
            for route in &spec.routes_or_scenarios {
                match resolve_and_verify_navigation_url(&base_url, route, canonical_worktree) {
                    Ok(u) => urls.push(u),
                    Err(err) => {
                        collect_cdp_sessions_telemetry(&sessions, &mut output);
                        output.failure_reason = Some(err.to_string());
                        return Ok(output);
                    }
                }
            }
            urls
        };

        for (idx, nav_url) in targets.iter().enumerate() {
            if let Some((label, code)) =
                check_guards_early_exit(&guard_indices, guards, config.kill_grace_period).await?
            {
                output.exit_code = code;
                output.failure_reason = Some(format!(
                    "{label} exited unexpectedly before '{nav_url}' (exit_code={code:?})"
                ));
                break;
            }

            match sessions[0]
                .session
                .visit_and_capture(
                    nav_url.as_str(),
                    spec.capture_screenshots,
                    &layout.screenshots_dir,
                    idx,
                    step_timeout,
                    config.post_load_settle,
                )
                .await
            {
                Ok(Some(path)) => output.screenshot_paths.push(path),
                Ok(None) => {}
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            }
        }
    } else {
        let mut last_route_url: Option<Url> = None;
        if !spec.routes_or_scenarios.is_empty() {
            let mut urls = Vec::with_capacity(spec.routes_or_scenarios.len());
            for route in &spec.routes_or_scenarios {
                match resolve_and_verify_navigation_url(&base_url, route, canonical_worktree) {
                    Ok(u) => urls.push(u),
                    Err(err) => {
                        collect_cdp_sessions_telemetry(&sessions, &mut output);
                        output.failure_reason = Some(err.to_string());
                        return Ok(output);
                    }
                }
            }
            last_route_url = urls.last().cloned();

            for (idx, nav_url) in urls.iter().enumerate() {
                if let Some((label, code)) =
                    check_guards_early_exit(&guard_indices, guards, config.kill_grace_period)
                        .await?
                {
                    output.exit_code = code;
                    output.failure_reason = Some(format!(
                        "{label} exited unexpectedly before '{nav_url}' (exit_code={code:?})"
                    ));
                    break;
                }

                match sessions[0]
                    .session
                    .visit_and_capture(
                        nav_url.as_str(),
                        spec.capture_screenshots,
                        &layout.screenshots_dir,
                        idx,
                        step_timeout,
                        config.post_load_settle,
                    )
                    .await
                {
                    Ok(Some(path)) => output.screenshot_paths.push(path),
                    Ok(None) => {}
                    Err(err) => {
                        output.failure_reason = Some(err.to_string());
                        break;
                    }
                }
            }
        }

        if output.failure_reason.is_none() {
            // Load initial target URL on every peer that has not yet navigated (`inst_idx > 0`,
            // or `inst_idx == 0 && spec.routes_or_scenarios.is_empty()`) and is targeted by at
            // least one step whose first targeted step is not Navigate (`DD-39-2`, `DD-59-4`).
            let peer_initial_url = last_route_url.as_ref().unwrap_or(&base_url);
            for (inst_idx, inst) in sessions.iter().enumerate() {
                if !web_peer_needs_initial_load(
                    inst_idx,
                    !spec.routes_or_scenarios.is_empty(),
                    &spec.steps,
                ) {
                    continue;
                }
                if let Some((label, code)) =
                    check_guards_early_exit(&guard_indices, guards, config.kill_grace_period)
                        .await?
                {
                    output.exit_code = code;
                    output.failure_reason = Some(format!(
                        "{label} exited unexpectedly before '{peer_initial_url}' (exit_code={code:?})"
                    ));
                    break;
                }
                if let Err(err) = inst
                    .session
                    .visit_and_capture(
                        peer_initial_url.as_str(),
                        false,
                        &layout.screenshots_dir,
                        0,
                        step_timeout,
                        config.post_load_settle,
                    )
                    .await
                {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            }
        }

        if output.failure_reason.is_none() {
            execute_cdp_steps(
                config,
                spec,
                AppRuntimeKind::Web,
                effective_instances,
                &http_client,
                &mut sessions,
                canonical_worktree,
                layout,
                &guard_indices,
                guards,
                step_timeout,
                &mut output,
            )
            .await?;
        }
    }

    collect_cdp_sessions_telemetry(&sessions, &mut output);
    Ok(output)
}

/// Determine whether Web peer `inst_idx` needs an automatic initial page load before
/// `execute_cdp_steps` runs (`DD-39-2`, `DD-59-4`).
pub(crate) fn web_peer_needs_initial_load(
    inst_idx: usize,
    has_routes_or_scenarios: bool,
    steps: &[ProbeActionStep],
) -> bool {
    if inst_idx == 0 && has_routes_or_scenarios {
        return false;
    }
    steps
        .iter()
        .find(|s| s.instance.unwrap_or(0) as usize == inst_idx)
        .map(|s| s.action != ProbeActionKind::Navigate)
        .unwrap_or(false)
}

#[allow(clippy::too_many_arguments)]
async fn run_backend_service_probe(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    start_command: Option<Vec<String>>,
    target_url_or_entry: Option<String>,
    health_path: Option<String>,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let mut output = ProbeRunOutput::default();
    let readiness_timeout = effective_readiness_timeout(config, spec);
    let http_client = build_loopback_http_client()?;

    let cmd = start_command.ok_or_else(|| {
        SplitFlowError::Verifier(
            "BackendService probe requires start_command, .splitflow/probe.json, Cargo.toml, or package.json"
                .into(),
        )
    })?;

    let app_port = allocate_ephemeral_loopback_port()?;
    let base_url = if let Some(raw) = target_url_or_entry {
        let parsed = Url::parse(&raw).map_err(|err| {
            SplitFlowError::ContractViolation(format!("invalid BackendService URL '{raw}': {err}"))
        })?;
        verify_loopback_url(&parsed, &["http", "https"])?;
        parsed
    } else {
        let path = health_path.as_deref().unwrap_or("/health");
        validate_route_entry(path)?;
        let root =
            Url::parse(&format!("http://127.0.0.1:{app_port}/")).expect("loopback URL is valid");
        resolve_and_verify_navigation_url(&root, path, canonical_worktree)?
    };

    let bound_port = base_url.port_or_known_default().unwrap_or(app_port);
    let env_overrides = vec![
        ("PORT", bound_port.to_string()),
        ("TMPDIR", layout.tmp_dir.to_string_lossy().to_string()),
    ];

    let guard = ProcessGroupGuard::spawn(
        &cmd[0],
        &cmd[1..],
        canonical_worktree,
        &env_overrides,
        &layout.output_log,
        vec![layout.tmp_dir.clone()],
    )?;
    guards.push(guard);
    let srv_idx = guards.len() - 1;

    if let Err(err) = wait_for_http_readiness(
        &http_client,
        &base_url,
        readiness_timeout,
        Some(srv_idx),
        guards,
        config.kill_grace_period,
    )
    .await
    {
        output.failure_reason = Some(err.to_string());
        return Ok(output);
    }

    let targets: Vec<Url> = if spec.routes_or_scenarios.is_empty() {
        vec![base_url.clone()]
    } else {
        let mut urls = Vec::with_capacity(spec.routes_or_scenarios.len());
        for route in &spec.routes_or_scenarios {
            urls.push(resolve_and_verify_navigation_url(
                &base_url,
                route,
                canonical_worktree,
            )?);
        }
        urls
    };

    for target in targets {
        if let Some(code) = guards[srv_idx]
            .check_early_exit(config.kill_grace_period)
            .await?
        {
            output.exit_code = code;
            output.failure_reason = Some(format!(
                "BackendService exited unexpectedly before '{target}' (exit_code={code:?})"
            ));
            return Ok(output);
        }

        let resp = match http_client.get(target.clone()).send().await {
            Ok(r) => r,
            Err(err) => {
                output.failure_reason = Some(format!("HTTP GET '{target}' failed: {err}"));
                return Ok(output);
            }
        };

        let status = resp.status().as_u16();
        if !(200..400).contains(&status) {
            output.failure_reason = Some(format!(
                "HTTP GET '{target}' returned non-success status {status}"
            ));
            return Ok(output);
        }
    }

    // Final check that the service did not crash during smoke requests.
    if let Some(code) = guards[srv_idx]
        .check_early_exit(config.kill_grace_period)
        .await?
    {
        output.exit_code = code;
        output.failure_reason = Some(format!(
            "BackendService crashed before teardown (exit_code={code:?})"
        ));
    }

    Ok(output)
}

async fn run_cli_probe(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    start_command: Option<Vec<String>>,
    named_scenarios: &BTreeMap<String, Vec<String>>,
    guards: &mut Vec<ProcessGroupGuard>,
) -> SplitFlowResult<ProbeRunOutput> {
    let mut output = ProbeRunOutput::default();
    let missing_cmd_err = || {
        SplitFlowError::Verifier(
            "Cli probe requires start_command, .splitflow/probe.json, Cargo.toml, or package.json"
                .into(),
        )
    };

    let mut commands: Vec<(String, Vec<String>)> = Vec::new();
    if spec.routes_or_scenarios.is_empty() {
        let base_cmd = start_command.as_ref().ok_or_else(missing_cmd_err)?;
        commands.push((base_cmd[0].clone(), base_cmd[1..].to_vec()));
    } else {
        for raw_scenario in &spec.routes_or_scenarios {
            if let Some(named_cmd) = named_scenarios.get(raw_scenario.trim()) {
                commands.push((named_cmd[0].clone(), named_cmd[1..].to_vec()));
            } else {
                let base_cmd = start_command.as_ref().ok_or_else(missing_cmd_err)?;
                let mut args = base_cmd[1..].to_vec();
                args.extend(raw_scenario.split_whitespace().map(String::from));
                commands.push((base_cmd[0].clone(), args));
            }
        }
    }

    let env_overrides = vec![("TMPDIR", layout.tmp_dir.to_string_lossy().to_string())];

    for (program, args) in commands {
        let guard = ProcessGroupGuard::spawn(
            &program,
            &args,
            canonical_worktree,
            &env_overrides,
            &layout.output_log,
            vec![layout.tmp_dir.clone()],
        )?;
        guards.push(guard);
        let idx = guards.len() - 1;

        let exit_code = guards[idx].wait_natural_exit(config.kill_grace_period).await?;
        output.exit_code = exit_code;
        if exit_code != Some(0) {
            output.failure_reason = Some(format!(
                "Cli command '{program}' exited with non-zero status {exit_code:?}"
            ));
            return Ok(output);
        }
    }

    Ok(output)
}

#[allow(clippy::too_many_arguments)]
async fn discover_cdp_websocket(
    http_client: &reqwest::Client,
    cdp_port: u16,
    direct_ws_url: Option<Url>,
    require_electron: bool,
    timeout: Duration,
    guard_idx: Option<usize>,
    guards: &mut [ProcessGroupGuard],
    kill_grace: Duration,
) -> SplitFlowResult<Url> {
    let version_url = Url::parse(&format!("http://127.0.0.1:{cdp_port}/json/version"))
        .expect("loopback version URL is valid");
    let list_url = Url::parse(&format!("http://127.0.0.1:{cdp_port}/json/list"))
        .expect("loopback list URL is valid");

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(idx) = guard_idx {
            if let Some(code) = guards[idx].check_early_exit(kill_grace).await? {
                return Err(SplitFlowError::Verifier(format!(
                    "CDP host process exited early during readiness polling (exit_code={code:?})"
                )));
            }
        }

        if let Ok(resp) = http_client.get(version_url.clone()).send().await {
            if resp.status().is_success() {
                if let Ok(ver_json) = resp.json::<Value>().await {
                    if require_electron {
                        let browser = ver_json
                            .get("Browser")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let ua = ver_json
                            .get("User-Agent")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !browser.contains("Electron/") && !ua.contains("Electron/") {
                            return Err(SplitFlowError::Verifier(format!(
                                "anti-spoofing check failed: connected CDP host is not an Electron runtime (Browser='{browser}')"
                            )));
                        }
                    }

                    if let Some(ws) = &direct_ws_url {
                        verify_loopback_url(ws, &["ws"])?;
                        if ws.port_or_known_default() != Some(cdp_port) {
                            return Err(SplitFlowError::Verifier(format!(
                                "CDP WebSocket port mismatch: expected {cdp_port}, got '{}'",
                                ws
                            )));
                        }
                        return Ok(ws.clone());
                    }

                    if let Ok(list_resp) = http_client.get(list_url.clone()).send().await {
                        if list_resp.status().is_success() {
                            if let Ok(targets) = list_resp.json::<Vec<Value>>().await {
                                if let Some(ws_str) = targets.iter().find_map(|t| {
                                    let is_page = t
                                        .get("type")
                                        .and_then(Value::as_str)
                                        .map(|ty| ty == "page")
                                        .unwrap_or(false);
                                    if is_page {
                                        t.get("webSocketDebuggerUrl")
                                            .and_then(Value::as_str)
                                            .map(str::to_string)
                                    } else {
                                        None
                                    }
                                }) {
                                    let ws_url = Url::parse(&ws_str).map_err(|err| {
                                        SplitFlowError::Verifier(format!(
                                            "invalid webSocketDebuggerUrl '{ws_str}': {err}"
                                        ))
                                    })?;
                                    verify_loopback_url(&ws_url, &["ws"])?;
                                    if ws_url.port_or_known_default() != Some(cdp_port) {
                                        return Err(SplitFlowError::Verifier(format!(
                                            "webSocketDebuggerUrl '{ws_url}' port does not match expected CDP port {cdp_port}"
                                        )));
                                    }
                                    return Ok(ws_url);
                                }
                            }
                        }
                    }
                }
            }
        }

        if Instant::now() >= deadline {
            return Err(SplitFlowError::Verifier(format!(
                "timed out waiting for CDP endpoint on 127.0.0.1:{cdp_port}"
            )));
        }
        tokio::time::sleep(READINESS_POLL_INTERVAL).await;
    }
}

async fn wait_for_http_readiness(
    http_client: &reqwest::Client,
    url: &Url,
    timeout: Duration,
    guard_idx: Option<usize>,
    guards: &mut [ProcessGroupGuard],
    kill_grace: Duration,
) -> SplitFlowResult<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(idx) = guard_idx {
            if let Some(code) = guards[idx].check_early_exit(kill_grace).await? {
                return Err(SplitFlowError::Verifier(format!(
                    "host server exited early before '{url}' became ready (exit_code={code:?})"
                )));
            }
        }

        if http_client.get(url.clone()).send().await.is_ok() {
            return Ok(());
        }

        if Instant::now() >= deadline {
            return Err(SplitFlowError::Verifier(format!(
                "timed out waiting for HTTP readiness at '{url}'"
            )));
        }
        tokio::time::sleep(READINESS_POLL_INTERVAL).await;
    }
}

/// Verify that an active or navigated top-frame URL remains strictly confined to loopback
/// HTTP(S), Tauri internal origins (`tauri://localhost`, `http(s)://tauri.localhost`), or
/// canonical worktree `file://` origins (`DD-39-2`, `DD-59-1`).
pub fn verify_active_location_url(
    runtime_kind: AppRuntimeKind,
    raw_url: &str,
    initial_base_url: &Url,
    canonical_worktree: &Path,
) -> SplitFlowResult<()> {
    if matches!(runtime_kind, AppRuntimeKind::Web | AppRuntimeKind::Tauri)
        && raw_url == "about:blank"
    {
        return Ok(());
    }
    let parsed = Url::parse(raw_url).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "active URL '{raw_url}' is not a valid URL: {err}"
        ))
    })?;
    match runtime_kind {
        AppRuntimeKind::Web => verify_loopback_url(&parsed, &["http", "https"]),
        AppRuntimeKind::Tauri => {
            if parsed.scheme() == "tauri" {
                if is_tauri_internal_origin(&parsed) {
                    Ok(())
                } else {
                    Err(SplitFlowError::ContractViolation(format!(
                        "Tauri active URL '{raw_url}' violated tauri://localhost origin containment"
                    )))
                }
            } else if parsed.scheme() == "http" || parsed.scheme() == "https" {
                verify_tauri_http_or_loopback(&parsed)
            } else if parsed.scheme() == "file" {
                verify_worktree_file_url(&parsed, canonical_worktree)
            } else {
                Err(SplitFlowError::ContractViolation(format!(
                    "Tauri active URL '{raw_url}' violated Tauri/loopback/worktree origin containment"
                )))
            }
        }
        AppRuntimeKind::Electron => {
            if parsed.scheme() == "http" || parsed.scheme() == "https" {
                verify_loopback_url(&parsed, &["http", "https"])
            } else if initial_base_url.scheme() == "file" && parsed.scheme() == "file" {
                verify_worktree_file_url(&parsed, canonical_worktree)
            } else {
                Err(SplitFlowError::ContractViolation(format!(
                    "Electron active URL '{raw_url}' violated loopback/worktree origin containment"
                )))
            }
        }
        other => Err(SplitFlowError::ContractViolation(format!(
            "interactive CDP URL verification unsupported for runtime {other:?}"
        ))),
    }
}

fn verify_worktree_file_url(parsed: &Url, canonical_worktree: &Path) -> SplitFlowResult<()> {
    let file_path = parsed.to_file_path().map_err(|_| {
        SplitFlowError::ContractViolation(format!(
            "failed to convert file:// URL '{parsed}' to local path"
        ))
    })?;
    let canonical_file = fs::canonicalize(&file_path).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "file:// location '{}' could not be canonicalized: {err}",
            file_path.display()
        ))
    })?;
    if !canonical_file.starts_with(canonical_worktree) {
        return Err(SplitFlowError::ContractViolation(format!(
            "file:// location '{}' escapes canonical worktree '{}'",
            canonical_file.display(),
            canonical_worktree.display()
        )));
    }
    Ok(())
}

async fn check_guards_early_exit(
    guard_indices: &[(&str, usize)],
    guards: &mut [ProcessGroupGuard],
    kill_grace: Duration,
) -> SplitFlowResult<Option<(String, Option<i32>)>> {
    for &(label, g_idx) in guard_indices {
        if let Some(code) = guards[g_idx].check_early_exit(kill_grace).await? {
            return Ok(Some((label.to_string(), code)));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn execute_tauri_steps(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    effective_instances: u8,
    sessions: &mut [TauriDriverSession],
    base_urls: &[Url],
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    guard_indices: &[(&str, usize)],
    guards: &mut [ProcessGroupGuard],
    step_timeout: Duration,
    output: &mut ProbeRunOutput,
) -> SplitFlowResult<()> {
    for (step_idx, step) in spec.steps.iter().enumerate() {
        if let Some((label, code)) =
            check_guards_early_exit(guard_indices, guards, config.kill_grace_period).await?
        {
            output.exit_code = code;
            output.failed_step_index = Some(step_idx);
            output.failure_reason = Some(format!(
                "step #{step_idx} ({:?}) failed: {label} exited unexpectedly (exit_code={code:?})",
                step.action
            ));
            return Ok(());
        }

        let inst_idx = step.instance.unwrap_or(0);
        let inst_pos = usize::from(inst_idx);
        let session = &mut sessions[inst_pos];
        let base_url = &base_urls[inst_pos];

        let effective_timeout =
            Duration::from_millis(step.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS))
                .min(step_timeout);

        let step_result: SplitFlowResult<()> = async {
            match step.action {
                ProbeActionKind::Navigate => {
                    let route = step.route.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("navigate step missing route".into())
                    })?;
                    let nav_url =
                        resolve_and_verify_navigation_url(base_url, route, canonical_worktree)?;
                    session
                        .navigate(
                            nav_url.as_str(),
                            effective_timeout,
                            config.post_load_settle,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::WaitFor | ProbeActionKind::AssertVisible => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(format!(
                            "{:?} step missing selector",
                            step.action
                        ))
                    })?;
                    session
                        .wait_for_visible(sel, effective_timeout, canonical_worktree)
                        .await?;
                }
                ProbeActionKind::Click => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("click step missing selector".into())
                    })?;
                    session
                        .click_element(
                            sel,
                            effective_timeout,
                            config.post_load_settle,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::DblClick => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("dblclick step missing selector".into())
                    })?;
                    session
                        .dblclick_element(
                            sel,
                            effective_timeout,
                            config.post_load_settle,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::Hover => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("hover step missing selector".into())
                    })?;
                    let dur = step.duration_ms.unwrap_or(DEFAULT_HOVER_DURATION_MS);
                    session
                        .hover_element(sel, dur, effective_timeout, canonical_worktree)
                        .await?;
                }
                ProbeActionKind::Drag => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("drag step missing selector".into())
                    })?;
                    let dx = step.dx.unwrap_or(0.0);
                    let dy = step.dy.unwrap_or(0.0);
                    let steps_count = step.steps_count.unwrap_or(DEFAULT_DRAG_STEPS_COUNT);
                    let duration_ms = step.duration_ms.unwrap_or(DEFAULT_DRAG_DURATION_MS);
                    session
                        .drag_element(
                            sel,
                            dx,
                            dy,
                            steps_count,
                            duration_ms,
                            effective_timeout,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::Fill => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("fill step missing selector".into())
                    })?;
                    let val = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("fill step missing value".into())
                    })?;
                    session
                        .fill_element(sel, val, effective_timeout, canonical_worktree)
                        .await?;
                }
                ProbeActionKind::PressKey => {
                    let key = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("press_key step missing value".into())
                    })?;
                    session
                        .press_key(
                            step.selector.as_deref(),
                            key,
                            effective_timeout,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::AssertText => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "assert_text step missing selector".into(),
                        )
                    })?;
                    let expected = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("assert_text step missing value".into())
                    })?;
                    session
                        .assert_text(sel, expected, effective_timeout, canonical_worktree)
                        .await?;
                }
                ProbeActionKind::AssertEval => {
                    let expr = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("assert_eval step missing value".into())
                    })?;
                    session
                        .assert_eval(
                            step.selector.as_deref(),
                            expr,
                            effective_timeout,
                            canonical_worktree,
                        )
                        .await?;
                }
                ProbeActionKind::SwitchWindow => {
                    let target = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "switch_window step missing value".into(),
                        )
                    })?;
                    session
                        .switch_window(target, effective_timeout, canonical_worktree)
                        .await?;
                }
                ProbeActionKind::SleepMs => {
                    let ms = step.timeout_ms.ok_or_else(|| {
                        SplitFlowError::ContractViolation("sleep_ms step missing timeout_ms".into())
                    })?;
                    tokio::time::sleep(Duration::from_millis(ms).min(step_timeout)).await;
                }
                ProbeActionKind::Screenshot => {
                    let shot_index = if effective_instances <= 1 {
                        output.screenshot_paths.len()
                    } else {
                        step_idx
                    };
                    let filename = format_screenshot_filename(
                        shot_index,
                        inst_idx,
                        effective_instances,
                        step.label.as_deref(),
                    );
                    let path = session
                        .capture_screenshot(&layout.screenshots_dir, &filename, effective_timeout)
                        .await?;
                    output.screenshot_paths.push(path);
                }
            }

            if let Some(href) = session.last_location_href() {
                verify_active_location_url(
                    AppRuntimeKind::Tauri,
                    href,
                    base_url,
                    canonical_worktree,
                )?;
            }

            Ok(())
        }
        .await;

        if let Err(err) = step_result {
            output.failed_step_index = Some(step_idx);
            output.failure_reason = Some(format!(
                "step #{step_idx} ({:?}) failed: {err}",
                step.action
            ));
            if spec.capture_screenshots {
                let shot_timeout = Duration::from_secs(5).min(step_timeout);
                let filename = format_screenshot_filename(
                    step_idx,
                    inst_idx,
                    effective_instances,
                    Some("failed"),
                );
                if let Ok(path) = session
                    .capture_screenshot(&layout.screenshots_dir, &filename, shot_timeout)
                    .await
                {
                    output.screenshot_paths.push(path);
                }
            }
            return Ok(());
        }
    }

    if spec.capture_screenshots && output.screenshot_paths.is_empty() {
        for (inst_idx, sess) in sessions.iter().enumerate() {
            let filename = format_screenshot_filename(
                0,
                inst_idx as u8,
                effective_instances,
                None,
            );
            match sess
                .capture_screenshot(&layout.screenshots_dir, &filename, step_timeout)
                .await
            {
                Ok(path) => output.screenshot_paths.push(path),
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_cdp_steps(
    config: &CdpVerifierConfig,
    spec: &IntegrationProbeSpec,
    runtime_kind: AppRuntimeKind,
    effective_instances: u8,
    http_client: &reqwest::Client,
    sessions: &mut [CdpInstanceSession],
    canonical_worktree: &Path,
    layout: &ProbeJobLayout,
    guard_indices: &[(&str, usize)],
    guards: &mut [ProcessGroupGuard],
    step_timeout: Duration,
    output: &mut ProbeRunOutput,
) -> SplitFlowResult<()> {
    for (step_idx, step) in spec.steps.iter().enumerate() {
        if let Some((label, code)) =
            check_guards_early_exit(guard_indices, guards, config.kill_grace_period).await?
        {
            output.exit_code = code;
            output.failed_step_index = Some(step_idx);
            output.failure_reason = Some(format!(
                "step #{step_idx} ({:?}) failed: {label} exited unexpectedly (exit_code={code:?})",
                step.action
            ));
            return Ok(());
        }

        let inst_idx = step.instance.unwrap_or(0);
        let inst = &mut sessions[usize::from(inst_idx)];

        let effective_timeout =
            Duration::from_millis(step.timeout_ms.unwrap_or(DEFAULT_STEP_TIMEOUT_MS))
                .min(step_timeout);

        let step_result: SplitFlowResult<()> = async {
            match step.action {
                ProbeActionKind::Navigate => {
                    let route = step.route.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("navigate step missing route".into())
                    })?;
                    let nav_url = resolve_and_verify_navigation_url(
                        &inst.base_url,
                        route,
                        canonical_worktree,
                    )?;
                    inst.session
                        .visit_and_capture(
                            nav_url.as_str(),
                            false,
                            &layout.screenshots_dir,
                            step_idx,
                            effective_timeout,
                            config.post_load_settle,
                        )
                        .await?;
                }
                ProbeActionKind::WaitFor | ProbeActionKind::AssertVisible => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(format!(
                            "{:?} step missing selector",
                            step.action
                        ))
                    })?;
                    inst.session
                        .wait_for_visible(sel, effective_timeout)
                        .await?;
                }
                ProbeActionKind::Click => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("click step missing selector".into())
                    })?;
                    inst.session
                        .click_element(sel, effective_timeout, config.post_load_settle)
                        .await?;
                }
                ProbeActionKind::DblClick => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("dblclick step missing selector".into())
                    })?;
                    inst.session
                        .dblclick_element(sel, effective_timeout, config.post_load_settle)
                        .await?;
                }
                ProbeActionKind::Hover => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("hover step missing selector".into())
                    })?;
                    let dur = step.duration_ms.unwrap_or(DEFAULT_HOVER_DURATION_MS);
                    inst.session
                        .hover_element(sel, dur, effective_timeout)
                        .await?;
                }
                ProbeActionKind::Drag => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("drag step missing selector".into())
                    })?;
                    let dx = step.dx.unwrap_or(0.0);
                    let dy = step.dy.unwrap_or(0.0);
                    let steps_count = step.steps_count.unwrap_or(DEFAULT_DRAG_STEPS_COUNT);
                    let duration_ms = step.duration_ms.unwrap_or(DEFAULT_DRAG_DURATION_MS);
                    inst.session
                        .drag_element(
                            sel,
                            dx,
                            dy,
                            steps_count,
                            duration_ms,
                            effective_timeout,
                        )
                        .await?;
                }
                ProbeActionKind::Fill => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("fill step missing selector".into())
                    })?;
                    let val = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("fill step missing value".into())
                    })?;
                    inst.session
                        .fill_element(sel, val, effective_timeout)
                        .await?;
                }
                ProbeActionKind::PressKey => {
                    let key = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("press_key step missing value".into())
                    })?;
                    inst.session
                        .press_key(step.selector.as_deref(), key, effective_timeout)
                        .await?;
                }
                ProbeActionKind::AssertText => {
                    let sel = step.selector.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "assert_text step missing selector".into(),
                        )
                    })?;
                    let expected = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("assert_text step missing value".into())
                    })?;
                    inst.session
                        .assert_text(sel, expected, effective_timeout)
                        .await?;
                }
                ProbeActionKind::AssertEval => {
                    let expr = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation("assert_eval step missing value".into())
                    })?;
                    inst.session
                        .assert_eval(step.selector.as_deref(), expr, effective_timeout)
                        .await?;
                }
                ProbeActionKind::SwitchWindow => {
                    let target = step.value.as_deref().ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "switch_window step missing value".into(),
                        )
                    })?;
                    let matched_url = inst
                        .session
                        .switch_window(http_client, inst.cdp_port, target, effective_timeout)
                        .await?;
                    if !matched_url.is_empty() {
                        verify_active_location_url(
                            runtime_kind,
                            &matched_url,
                            &inst.base_url,
                            canonical_worktree,
                        )?;
                    }
                }
                ProbeActionKind::SleepMs => {
                    let ms = step.timeout_ms.ok_or_else(|| {
                        SplitFlowError::ContractViolation("sleep_ms step missing timeout_ms".into())
                    })?;
                    tokio::time::sleep(Duration::from_millis(ms).min(step_timeout)).await;
                }
                ProbeActionKind::Screenshot => {
                    let shot_index = if effective_instances <= 1 {
                        output.screenshot_paths.len()
                    } else {
                        step_idx
                    };
                    let filename = format_screenshot_filename(
                        shot_index,
                        inst_idx,
                        effective_instances,
                        step.label.as_deref(),
                    );
                    let path = inst
                        .session
                        .capture_screenshot_named(
                            &layout.screenshots_dir,
                            &filename,
                            effective_timeout,
                        )
                        .await?;
                    output.screenshot_paths.push(path);
                }
            }

            // Post-action URL origin containment verification (`DD-39-2`, `DD-59-3`).
            if matches!(
                step.action,
                ProbeActionKind::Navigate
                    | ProbeActionKind::Click
                    | ProbeActionKind::DblClick
                    | ProbeActionKind::Drag
                    | ProbeActionKind::PressKey
                    | ProbeActionKind::SwitchWindow
            ) {
                let href_val = inst
                    .session
                    .evaluate_value("window.location.href", effective_timeout)
                    .await?;
                if let Some(href) = href_val.as_str().filter(|s| !s.is_empty()) {
                    verify_active_location_url(
                        runtime_kind,
                        href,
                        &inst.base_url,
                        canonical_worktree,
                    )?;
                }

                let telemetry = inst.session.telemetry_snapshot();
                while inst.checked_nav_idx < telemetry.navigated_urls.len() {
                    let nav_url = &telemetry.navigated_urls[inst.checked_nav_idx];
                    inst.checked_nav_idx += 1;
                    verify_active_location_url(
                        runtime_kind,
                        nav_url,
                        &inst.base_url,
                        canonical_worktree,
                    )?;
                }
            }

            Ok(())
        }
        .await;

        if let Err(err) = step_result {
            output.failed_step_index = Some(step_idx);
            output.failure_reason = Some(format!(
                "step #{step_idx} ({:?}) failed: {err}",
                step.action
            ));
            if spec.capture_screenshots {
                let shot_timeout = Duration::from_secs(5).min(step_timeout);
                let filename = format_screenshot_filename(
                    step_idx,
                    inst_idx,
                    effective_instances,
                    Some("failed"),
                );
                if let Ok(path) = inst
                    .session
                    .capture_screenshot_named(&layout.screenshots_dir, &filename, shot_timeout)
                    .await
                {
                    output.screenshot_paths.push(path);
                }
            }
            return Ok(());
        }
    }

    // Final check on any remaining top-frame navigated URLs across all instances.
    for inst in sessions.iter_mut() {
        let telemetry = inst.session.telemetry_snapshot();
        while inst.checked_nav_idx < telemetry.navigated_urls.len() {
            let nav_url = &telemetry.navigated_urls[inst.checked_nav_idx];
            inst.checked_nav_idx += 1;
            if let Err(err) = verify_active_location_url(
                runtime_kind,
                nav_url,
                &inst.base_url,
                canonical_worktree,
            ) {
                output.failure_reason = Some(format!("post-step URL containment failed: {err}"));
                return Ok(());
            }
        }
    }

    if spec.capture_screenshots && output.screenshot_paths.is_empty() {
        for (inst_idx, inst) in sessions.iter().enumerate() {
            let filename = format_screenshot_filename(
                0,
                inst_idx as u8,
                effective_instances,
                None,
            );
            match inst
                .session
                .capture_screenshot_named(&layout.screenshots_dir, &filename, step_timeout)
                .await
            {
                Ok(path) => output.screenshot_paths.push(path),
                Err(err) => {
                    output.failure_reason = Some(err.to_string());
                    break;
                }
            }
        }
    }

    Ok(())
}

fn collect_cdp_telemetry(session: &CdpSession, output: &mut ProbeRunOutput) {
    let telemetry = session.telemetry_snapshot();
    output
        .uncaught_exceptions
        .extend(telemetry.uncaught_exceptions);
    output.console_errors.extend(telemetry.console_errors);
    if !telemetry.document_http_errors.is_empty() && output.failure_reason.is_none() {
        output.failure_reason = Some(telemetry.document_http_errors.join("; "));
    }
}

fn collect_cdp_sessions_telemetry(sessions: &[CdpInstanceSession], output: &mut ProbeRunOutput) {
    for inst in sessions {
        collect_cdp_telemetry(&inst.session, output);
    }
}

fn collect_tauri_telemetry(sessions: &[TauriDriverSession], output: &mut ProbeRunOutput) {
    for sess in sessions {
        output
            .uncaught_exceptions
            .extend(sess.uncaught_exceptions().iter().cloned());
        output
            .console_errors
            .extend(sess.console_errors().iter().cloned());
    }
}

fn build_loopback_http_client() -> SplitFlowResult<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| SplitFlowError::Verifier(format!("failed to build HTTP client: {err}")))
}

fn effective_readiness_timeout(config: &CdpVerifierConfig, spec: &IntegrationProbeSpec) -> Duration {
    config
        .readiness_timeout
        .min(Duration::from_secs(spec.timeout_seconds))
}

fn load_probe_json(
    canonical_worktree: &Path,
    runtime_kind: AppRuntimeKind,
) -> SplitFlowResult<ProbeJsonEntry> {
    let path = canonical_worktree.join(".splitflow/probe.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ProbeJsonEntry::default());
        }
        Err(err) => return Err(SplitFlowError::Io(err)),
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(SplitFlowError::ContractViolation(
            ".splitflow/probe.json must be a regular non-symlink file".into(),
        ));
    }

    let canonical = fs::canonicalize(&path)?;
    if !canonical.starts_with(canonical_worktree) {
        return Err(SplitFlowError::ContractViolation(
            ".splitflow/probe.json escapes canonical worktree".into(),
        ));
    }

    let raw = fs::read(&canonical)?;
    let parsed: ProbeJsonFile = serde_json::from_slice(&raw).map_err(|err| {
        SplitFlowError::ContractViolation(format!("invalid .splitflow/probe.json: {err}"))
    })?;

    let scoped = match runtime_kind {
        AppRuntimeKind::Tauri => parsed.tauri,
        AppRuntimeKind::Electron => parsed.electron,
        AppRuntimeKind::Web => parsed.web,
        AppRuntimeKind::BackendService => parsed.backend_service,
        AppRuntimeKind::Cli => parsed.cli,
    };

    let mut exempt_ignored_paths = Vec::new();
    for raw_path in parsed.exempt_ignored_paths.iter().chain(
        scoped
            .as_ref()
            .into_iter()
            .flat_map(|s| s.exempt_ignored_paths.iter()),
    ) {
        let normalized = validate_exempt_ignored_path(raw_path)?;
        if !exempt_ignored_paths.contains(&normalized) {
            exempt_ignored_paths.push(normalized);
        }
    }

    let mut scenarios = parsed.scenarios;
    if let Some(s) = scoped.as_ref() {
        for (key, cmd) in &s.scenarios {
            scenarios.insert(key.clone(), cmd.clone());
        }
    }
    for (key, cmd) in &scenarios {
        if key.is_empty()
            || key.trim() != key
            || key.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(SplitFlowError::ContractViolation(format!(
                ".splitflow/probe.json scenario key '{key}' must be non-empty without whitespace or control characters"
            )));
        }
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(format!(
                ".splitflow/probe.json scenario '{key}' command must not be empty"
            )));
        }
    }

    let entry = ProbeJsonEntry {
        start_command: scoped
            .as_ref()
            .and_then(|s| s.start_command.clone())
            .or(parsed.start_command),
        target_url_or_entry: scoped
            .as_ref()
            .and_then(|s| s.target_url_or_entry.clone())
            .or(parsed.target_url_or_entry),
        health_path: scoped
            .as_ref()
            .and_then(|s| s.health_path.clone())
            .or(parsed.health_path),
        exempt_ignored_paths,
        scenarios,
    };

    if let Some(cmd) = &entry.start_command {
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(
                ".splitflow/probe.json start_command must not be empty".into(),
            ));
        }
        if matches!(runtime_kind, AppRuntimeKind::Tauri | AppRuntimeKind::Electron) {
            validate_desktop_start_command(cmd, runtime_kind)?;
        }
    }
    if let Some(target) = &entry.target_url_or_entry {
        validate_target_url_or_entry(runtime_kind, target, canonical_worktree)?;
    }
    if let Some(health) = &entry.health_path {
        validate_route_entry(health)?;
    }

    Ok(entry)
}

pub(crate) fn resolve_start_command(
    spec: &IntegrationProbeSpec,
    probe_json: &ProbeJsonEntry,
    canonical_worktree: &Path,
) -> SplitFlowResult<Option<Vec<String>>> {
    if let Some(cmd) = &spec.start_command {
        return Ok(Some(cmd.clone()));
    }
    if let Some(cmd) = &probe_json.start_command {
        return Ok(Some(cmd.clone()));
    }

    match spec.runtime_kind {
        AppRuntimeKind::Tauri => {
            let effective_instances = spec.instances.unwrap_or(1);
            let target = spec
                .target_url_or_entry
                .as_deref()
                .or(probe_json.target_url_or_entry.as_deref());
            if effective_instances <= 1
                && target
                    .map(|t| t.starts_with("http://") || t.starts_with("https://"))
                    .unwrap_or(false)
            {
                return Ok(None);
            }
            if canonical_worktree.join("src-tauri/Cargo.toml").is_file() {
                return Ok(Some(vec![
                    "cargo".into(),
                    "run".into(),
                    "--manifest-path".into(),
                    "src-tauri/Cargo.toml".into(),
                ]));
            }
            if let Ok(entries) = fs::read_dir(canonical_worktree.join("apps")) {
                let mut matches = Vec::new();
                for entry in entries.flatten() {
                    let Ok(ft) = entry.file_type() else {
                        continue;
                    };
                    if !ft.is_dir() {
                        continue;
                    }
                    if entry.path().join("src-tauri/Cargo.toml").is_file() {
                        if let Some(pkg) = entry.file_name().to_str() {
                            matches.push(pkg.to_string());
                        }
                    }
                }
                if matches.len() == 1 {
                    let pkg = &matches[0];
                    return Ok(Some(vec![
                        "cargo".into(),
                        "run".into(),
                        "--manifest-path".into(),
                        format!("apps/{pkg}/src-tauri/Cargo.toml"),
                    ]));
                }
            }
            Ok(None)
        }
        AppRuntimeKind::Electron => Ok(None),
        AppRuntimeKind::Web => {
            if let Some(script) = find_package_json_script(canonical_worktree, &["preview", "start", "dev"]) {
                return Ok(Some(vec!["npm".into(), "run".into(), script]));
            }
            Ok(None)
        }
        AppRuntimeKind::BackendService => {
            if canonical_worktree.join("Cargo.toml").is_file() {
                return Ok(Some(vec!["cargo".into(), "run".into(), "--quiet".into()]));
            }
            if let Some(script) = find_package_json_script(canonical_worktree, &["start"]) {
                return Ok(Some(vec!["npm".into(), "run".into(), script]));
            }
            Ok(None)
        }
        AppRuntimeKind::Cli => {
            if canonical_worktree.join("Cargo.toml").is_file() {
                return Ok(Some(vec![
                    "cargo".into(),
                    "run".into(),
                    "--quiet".into(),
                    "--".into(),
                ]));
            }
            if let Some(script) =
                find_package_json_script(canonical_worktree, &["verify:release", "verify", "test"])
            {
                let pm = detect_node_package_manager(canonical_worktree);
                return Ok(Some(vec![pm.into(), "run".into(), script]));
            }
            Ok(None)
        }
    }
}

fn detect_node_package_manager(canonical_worktree: &Path) -> &'static str {
    if canonical_worktree.join("pnpm-lock.yaml").is_file() {
        "pnpm"
    } else if canonical_worktree.join("yarn.lock").is_file() {
        "yarn"
    } else if canonical_worktree.join("bun.lockb").is_file()
        || canonical_worktree.join("bun.lock").is_file()
    {
        "bun"
    } else {
        "npm"
    }
}

fn find_package_json_script(canonical_worktree: &Path, candidates: &[&str]) -> Option<String> {
    let pkg_path = canonical_worktree.join("package.json");
    let raw = fs::read_to_string(pkg_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let scripts = val.get("scripts")?.as_object()?;
    for name in candidates {
        if scripts.get(*name).and_then(Value::as_str).is_some() {
            return Some((*name).to_string());
        }
    }
    None
}
