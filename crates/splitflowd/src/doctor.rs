use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use splitflow_auth::SplitFlowAuthGuard;
use splitflow_core::CoderEngineKind;

use crate::assembly::build_auth_config;
use crate::config::{DaemonConfig, IngressMode};

/// Severity of an individual `splitflowd doctor` diagnostic check (`DD-4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckSeverity {
    Pass,
    Warn,
    Fail,
}

/// Single diagnostic check item emitted by `splitflowd doctor` (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub name: String,
    pub severity: CheckSeverity,
    pub summary: String,
    pub detail: String,
}

/// Complete structured report produced by `splitflowd doctor` (`DD-4`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub overall_ok: bool,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn from_checks(checks: Vec<DoctorCheck>) -> Self {
        let overall_ok = checks.iter().all(|c| c.severity != CheckSeverity::Fail);
        Self { overall_ok, checks }
    }

    pub fn overall_ok(&self) -> bool {
        self.overall_ok
    }

    /// Render a concise human-readable diagnostic table (zero secret values).
    pub fn render_human(&self) -> String {
        let mut out = String::new();
        out.push_str("SplitFlow Doctor Report\n");
        out.push_str("=======================\n");
        for check in &self.checks {
            let badge = match check.severity {
                CheckSeverity::Pass => "PASS",
                CheckSeverity::Warn => "WARN",
                CheckSeverity::Fail => "FAIL",
            };
            out.push_str(&format!(
                "[{badge}] {:<28} {} — {}\n",
                check.name, check.summary, check.detail
            ));
        }
        out.push_str(&format!(
            "\nOverall: {}\n",
            if self.overall_ok { "OK" } else { "FAILED" }
        ));
        out
    }

    /// Render machine-readable JSON (`--json`).
    pub fn render_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// Run `splitflowd doctor` from an arbitrary key-value environment lookup (`DD-4`).
///
/// If `DaemonConfig::from_lookup` fails (e.g., non-loopback bind or `local_bearer_dev_only`
/// on public ingress), records `bind_and_ingress_security` as `Fail` rather than panicking.
pub async fn run_doctor_from_lookup<F>(get: F, offline: bool) -> DoctorReport
where
    F: Fn(&str) -> Option<String>,
{
    match DaemonConfig::from_lookup(&get) {
        Ok(config) => run_doctor(&config, offline).await,
        Err(err) => {
            let checks = vec![DoctorCheck {
                name: "bind_and_ingress_security".to_owned(),
                severity: CheckSeverity::Fail,
                summary: "configuration failed security invariants".to_owned(),
                detail: err.to_string(),
            }];
            DoctorReport::from_checks(checks)
        }
    }
}

/// Run all four mandatory `splitflowd doctor` check categories against a parsed [`DaemonConfig`] (`DD-4`).
pub async fn run_doctor(config: &DaemonConfig, offline: bool) -> DoctorReport {
    let mut checks = Vec::with_capacity(4);
    checks.push(check_bind_and_ingress(config));
    checks.push(check_workspace_and_state_dirs(config));
    checks.push(check_local_toolchains(config));
    checks.push(check_oauth_and_public_endpoint(config, offline).await);
    DoctorReport::from_checks(checks)
}

fn check_bind_and_ingress(config: &DaemonConfig) -> DoctorCheck {
    let loopback_ok = config.bind_ip.is_loopback();
    let public_frozen_ok = config.ingress_mode == IngressMode::Local || config.require_frozen_spec;
    if loopback_ok && public_frozen_ok {
        DoctorCheck {
            name: "bind_and_ingress_security".to_owned(),
            severity: CheckSeverity::Pass,
            summary: format!(
                "loopback {}:{} ({:?}, auth={:?})",
                config.bind_ip, config.port, config.ingress_mode, config.auth_provider
            ),
            detail: format!("require_frozen_spec={}", config.require_frozen_spec),
        }
    } else {
        DoctorCheck {
            name: "bind_and_ingress_security".to_owned(),
            severity: CheckSeverity::Fail,
            summary: "loopback or ingress security invariant violated".to_owned(),
            detail: format!(
                "bind_ip={} (is_loopback={}), ingress_mode={:?}, require_frozen_spec={}",
                config.bind_ip, loopback_ok, config.ingress_mode, config.require_frozen_spec
            ),
        }
    }
}

fn check_workspace_and_state_dirs(config: &DaemonConfig) -> DoctorCheck {
    let mut issues = Vec::new();

    for root in &config.repo_roots {
        match fs::metadata(root) {
            Ok(meta) if meta.is_dir() => {
                if !is_dir_readable_and_writable(root) {
                    issues.push(format!("repo root '{}' is not read/write accessible", root.display()));
                }
                if let Some(parent) = root.parent() {
                    if !parent.as_os_str().is_empty() && !is_dir_writable(parent) {
                        issues.push(format!(
                            "parent '{}' of repo root '{}' is not writable for sibling worktrees",
                            parent.display(),
                            root.display()
                        ));
                    }
                }
            }
            Ok(_) => issues.push(format!("repo root '{}' is not a directory", root.display())),
            Err(err) => issues.push(format!("repo root '{}' missing or unreadable: {err}", root.display())),
        }
    }

    match fs::metadata(&config.state_dir) {
        Ok(meta) if meta.is_dir() => {
            if !is_dir_readable_and_writable(&config.state_dir) {
                issues.push(format!(
                    "SPLITFLOW_STATE_DIR '{}' is not read/write accessible",
                    config.state_dir.display()
                ));
            }
        }
        Ok(_) => issues.push(format!(
            "SPLITFLOW_STATE_DIR '{}' exists and is not a directory",
            config.state_dir.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let parent_ok = nearest_existing_ancestor(&config.state_dir)
                .map(|p| is_dir_writable(&p))
                .unwrap_or(false);
            if !parent_ok {
                issues.push(format!(
                    "SPLITFLOW_STATE_DIR '{}' does not exist and its parent is not writable",
                    config.state_dir.display()
                ));
            }
        }
        Err(err) => issues.push(format!(
            "SPLITFLOW_STATE_DIR '{}' unreadable: {err}",
            config.state_dir.display()
        )),
    }

    if issues.is_empty() {
        DoctorCheck {
            name: "workspace_and_state_dirs".to_owned(),
            severity: CheckSeverity::Pass,
            summary: format!(
                "{} repo root(s) and state_dir ready",
                config.repo_roots.len()
            ),
            detail: format!("state_dir={}", config.state_dir.display()),
        }
    } else {
        DoctorCheck {
            name: "workspace_and_state_dirs".to_owned(),
            severity: CheckSeverity::Fail,
            summary: format!("{} directory check(s) failed", issues.len()),
            detail: issues.join("; "),
        }
    }
}

fn check_local_toolchains(config: &DaemonConfig) -> DoctorCheck {
    let mut failures = Vec::new();
    let mut warnings = Vec::new();
    let mut ok_bins = Vec::new();

    // 1. Mandatory `git` executable
    match Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => ok_bins.push("git".to_owned()),
        _ => failures.push("git executable not found or failed --version".to_owned()),
    }

    // 2. Primary coding CLI executable
    let (coder_label, coder_path): (&str, Option<&Path>) = match config.default_coder_engine {
        CoderEngineKind::Agy => ("agy", Some(config.agy_bin.as_path())),
        CoderEngineKind::Claude => ("claude", Some(config.claude_bin.as_path())),
        CoderEngineKind::Codex => ("codex", Some(config.codex_bin.as_path())),
        CoderEngineKind::Custom => ("custom", config.custom_coder_bin.as_deref()),
    };

    match coder_path {
        Some(path) if resolve_executable(path).is_some() => {
            ok_bins.push(format!("{coder_label}({})", path.display()));
        }
        Some(path) => {
            failures.push(format!(
                "primary coder CLI '{coder_label}' not found or not executable at '{}'",
                path.display()
            ));
        }
        None => {
            failures.push("SPLITFLOW_CUSTOM_CODER_BIN is not set for custom coder engine".to_owned());
        }
    }

    // 3. Optional built-in GitHub CLI (`gh`) when Channel 0 is enabled (`DD-34-5`)
    if config.enable_builtin_github_tools {
        if resolve_executable(&config.gh_bin).is_some() {
            ok_bins.push(format!("gh({})", config.gh_bin.display()));
        } else {
            failures.push(format!(
                "built-in GitHub CLI 'gh' not found or not executable at '{}' (required when SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true)",
                config.gh_bin.display()
            ));
        }
    }

    // 3b. Optional Railway CLI (`railway`) when Railway ops tools are enabled (`DD-45-1`)
    if config.enable_railway_tools {
        if resolve_executable(&config.railway_bin).is_some() {
            ok_bins.push(format!("railway({})", config.railway_bin.display()));
        } else {
            failures.push(format!(
                "Railway CLI 'railway' not found or not executable at '{}' (required when SPLITFLOW_ENABLE_RAILWAY_TOOLS=true)",
                config.railway_bin.display()
            ));
        }
    }

    // 3c. Optional LiveKit CLI (`lk`) when LiveKit ops tools are enabled (`DD-45-1`)
    if config.enable_livekit_tools {
        if resolve_executable(&config.livekit_bin).is_some() {
            ok_bins.push(format!("lk({})", config.livekit_bin.display()));
        } else {
            failures.push(format!(
                "LiveKit CLI 'lk' not found or not executable at '{}' (required when SPLITFLOW_ENABLE_LIVEKIT_TOOLS=true)",
                config.livekit_bin.display()
            ));
        }
    }

    // 4. Optional tunnel binary matching ingress mode
    match config.ingress_mode {
        IngressMode::Tailscale => {
            if resolve_executable(Path::new("tailscale")).is_some() {
                ok_bins.push("tailscale".to_owned());
            } else {
                warnings.push("optional 'tailscale' CLI not found on PATH".to_owned());
            }
        }
        IngressMode::Cloudflare => {
            if resolve_executable(Path::new("cloudflared")).is_some() {
                ok_bins.push("cloudflared".to_owned());
            } else {
                warnings.push("optional 'cloudflared' CLI not found on PATH".to_owned());
            }
        }
        IngressMode::Local | IngressMode::VpsRelay => {}
    }

    if !failures.is_empty() {
        DoctorCheck {
            name: "local_toolchains".to_owned(),
            severity: CheckSeverity::Fail,
            summary: format!("{} required binary missing", failures.len()),
            detail: failures.join("; "),
        }
    } else if !warnings.is_empty() {
        DoctorCheck {
            name: "local_toolchains".to_owned(),
            severity: CheckSeverity::Warn,
            summary: format!("core tools ready ({}) with tunnel warning", ok_bins.join(", ")),
            detail: warnings.join("; "),
        }
    } else {
        DoctorCheck {
            name: "local_toolchains".to_owned(),
            severity: CheckSeverity::Pass,
            summary: format!("all toolchains ready ({})", ok_bins.join(", ")),
            detail: "git, primary coder CLI, and tunnel tooling verified".to_owned(),
        }
    }
}

async fn check_oauth_and_public_endpoint(config: &DaemonConfig, offline: bool) -> DoctorCheck {
    // 1. Validate SplitFlowAuthGuard configuration without leaking any secret material.
    let auth_cfg = match build_auth_config(config) {
        Ok(cfg) => cfg,
        Err(err) => {
            return DoctorCheck {
                name: "oauth_and_public_endpoint".to_owned(),
                severity: CheckSeverity::Fail,
                summary: "auth configuration unsupported or invalid".to_owned(),
                detail: sanitize_auth_error(&err.to_string(), config),
            };
        }
    };

    if let Err(err) = SplitFlowAuthGuard::new(auth_cfg) {
        return DoctorCheck {
            name: "oauth_and_public_endpoint".to_owned(),
            severity: CheckSeverity::Fail,
            summary: "OAuth/auth guard validation failed".to_owned(),
            detail: sanitize_auth_error(&err.to_string(), config),
        };
    }

    // 2. Optional public HTTPS reachability probe when online and non-local.
    if offline || config.ingress_mode == IngressMode::Local {
        return DoctorCheck {
            name: "oauth_and_public_endpoint".to_owned(),
            severity: CheckSeverity::Pass,
            summary: format!("auth config valid (provider={:?})", config.auth_provider),
            detail: if offline {
                "public HTTPS probe skipped (--offline)".to_owned()
            } else {
                format!("local mode public_base_url={}", config.public_base_url)
            },
        };
    }

    let probe_url = format!(
        "{}/.well-known/oauth-protected-resource",
        config.public_base_url.trim_end_matches('/')
    );
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            return DoctorCheck {
                name: "oauth_and_public_endpoint".to_owned(),
                severity: CheckSeverity::Warn,
                summary: "auth config valid; HTTP probe client init failed".to_owned(),
                detail: err.to_string(),
            };
        }
    };

    match client.get(&probe_url).send().await {
        Ok(resp) if resp.status() == reqwest::StatusCode::OK => {
            let status = resp.status();
            match resp.json::<serde_json::Value>().await {
                Ok(_) => DoctorCheck {
                    name: "oauth_and_public_endpoint".to_owned(),
                    severity: CheckSeverity::Pass,
                    summary: "auth config valid and public HTTPS metadata reachable".to_owned(),
                    detail: format!("GET {probe_url} -> {status} JSON"),
                },
                Err(err) => DoctorCheck {
                    name: "oauth_and_public_endpoint".to_owned(),
                    severity: CheckSeverity::Warn,
                    summary: "auth config valid; public HTTPS endpoint returned non-JSON 200"
                        .to_owned(),
                    detail: format!("GET {probe_url} -> {status} invalid JSON: {err}"),
                },
            }
        }
        Ok(resp) => DoctorCheck {
            name: "oauth_and_public_endpoint".to_owned(),
            severity: CheckSeverity::Warn,
            summary: "auth config valid; public HTTPS endpoint returned non-200".to_owned(),
            detail: format!("GET {probe_url} -> {}", resp.status()),
        },
        Err(err) => DoctorCheck {
            name: "oauth_and_public_endpoint".to_owned(),
            severity: CheckSeverity::Warn,
            summary: "auth config valid; public HTTPS endpoint not yet reachable".to_owned(),
            detail: format!("GET {probe_url} unreachable (start daemon/tunnel first): {err}"),
        },
    }
}

/// Scrub any configured secret literal from diagnostic text as defense-in-depth (`DD-4`).
fn sanitize_auth_error(raw: &str, config: &DaemonConfig) -> String {
    let mut sanitized = raw.to_owned();
    for secret in [
        config.github_oauth_client_secret.as_ref(),
        config.jwt_signing_secret.as_ref(),
        config.dev_bearer_token.as_ref(),
        config.notify_bearer_token.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let literal = secret.expose();
        if !literal.is_empty() {
            sanitized = sanitized.replace(literal, "[REDACTED]");
        }
    }
    sanitized
}

fn is_dir_readable_and_writable(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok() && is_dir_writable(dir)
}

#[cfg(unix)]
fn is_dir_writable(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // `access(path, W_OK | X_OK)` checks real writability without creating any files.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_dir_writable(dir: &Path) -> bool {
    fs::metadata(dir)
        .map(|m| !m.permissions().readonly())
        .unwrap_or(false)
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(p) = cur {
        if p.exists() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

fn resolve_executable(bin: &Path) -> Option<PathBuf> {
    if bin.components().count() > 1 {
        return is_executable_file(bin).then(|| bin.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}
