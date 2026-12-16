use std::fmt;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use splitflow_core::{
    AppRuntimeKind, IntegrationProbeSpec, ProbeActionKind, ProbeActionStep, SplitFlowError,
    SplitFlowResult,
};
use tokio::process::Command;
use url::{Host, Url};

pub const DEFAULT_TIMEOUT_SECS: u64 = 180;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const MAX_TIMEOUT_SECS: u64 = 3600;
pub const DEFAULT_READINESS_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_POST_LOAD_SETTLE_MS: u64 = 200;
pub const DEFAULT_KILL_GRACE_PERIOD_SECS: u64 = 2;

pub const MAX_PROBE_STEPS: usize = 64;
pub const MAX_PROBE_INSTANCES: u8 = 2;
pub const DEFAULT_STEP_TIMEOUT_MS: u64 = 5_000;
pub const MAX_STEP_TIMEOUT_MS: u64 = 60_000;
pub const MAX_SLEEP_MS: u64 = 30_000;
pub const MAX_SELECTOR_CHARS: usize = 1024;
pub const MAX_STEP_VALUE_BYTES: usize = 16_384;
pub const MAX_STEP_LABEL_CHARS: usize = 32;
pub const DEFAULT_HOVER_DURATION_MS: u64 = 300;
pub const DEFAULT_DRAG_STEPS_COUNT: u32 = 12;
pub const MAX_DRAG_STEPS_COUNT: u32 = 120;
pub const DEFAULT_DRAG_DURATION_MS: u64 = 240;
pub const MAX_GESTURE_DURATION_MS: u64 = 10_000;
pub const MAX_DRAG_DELTA: f64 = 10_000.0;
pub const MAX_WINDOW_LABEL_CHARS: usize = 256;

const DISALLOWED_DESKTOP_BROWSER_BINS: &[&str] = &[
    "chrome",
    "google-chrome",
    "google chrome",
    "chromium",
    "chromium-browser",
    "safari",
    "firefox",
];

/// Injectable desktop screen-lock checker (`Ok(true)` means screen is locked) (`DD-59-2`).
pub type DesktopLockChecker = Arc<dyn Fn() -> SplitFlowResult<bool> + Send + Sync>;

/// Runtime configuration for Track A `CdpProbeVerifier` (`DD-1`, `DD-59-2`).
#[derive(Clone)]
pub struct CdpVerifierConfig {
    pub state_dir: PathBuf,
    pub canonical_state_dir: PathBuf,
    pub default_timeout: Duration,
    pub readiness_timeout: Duration,
    pub post_load_settle: Duration,
    pub kill_grace_period: Duration,
    pub electron_bin: Option<PathBuf>,
    pub chromium_bin: Option<PathBuf>,
    pub desktop_lock_checker: Option<DesktopLockChecker>,
}

impl fmt::Debug for CdpVerifierConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CdpVerifierConfig")
            .field("state_dir", &self.state_dir)
            .field("canonical_state_dir", &self.canonical_state_dir)
            .field("default_timeout", &self.default_timeout)
            .field("readiness_timeout", &self.readiness_timeout)
            .field("post_load_settle", &self.post_load_settle)
            .field("kill_grace_period", &self.kill_grace_period)
            .field("electron_bin", &self.electron_bin)
            .field("chromium_bin", &self.chromium_bin)
            .field("desktop_lock_checker", &self.desktop_lock_checker.is_some())
            .finish()
    }
}

impl CdpVerifierConfig {
    /// Load configuration from environment variables (`SPLITFLOW_STATE_DIR`,
    /// `SPLITFLOW_PROBE_TIMEOUT_SECONDS`, `SPLITFLOW_ELECTRON_BIN`, `SPLITFLOW_CHROMIUM_BIN`).
    pub fn from_env() -> SplitFlowResult<Self> {
        let raw_state_dir = std::env::var("SPLITFLOW_STATE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "~/.splitflow/jobs".to_string());
        let state_dir = expand_tilde(&raw_state_dir)?;

        let default_timeout_secs = match std::env::var("SPLITFLOW_PROBE_TIMEOUT_SECONDS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let parsed = raw.trim().parse::<u64>().map_err(|err| {
                    SplitFlowError::ContractViolation(format!(
                        "invalid SPLITFLOW_PROBE_TIMEOUT_SECONDS '{raw}': {err}"
                    ))
                })?;
                if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&parsed) {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "SPLITFLOW_PROBE_TIMEOUT_SECONDS must be in {MIN_TIMEOUT_SECS}..={MAX_TIMEOUT_SECS}, got {parsed}"
                    )));
                }
                parsed
            }
            _ => DEFAULT_TIMEOUT_SECS,
        };

        let electron_bin = std::env::var("SPLITFLOW_ELECTRON_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);

        let chromium_bin = std::env::var("SPLITFLOW_CHROMIUM_BIN")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from);

        let mut cfg = Self::with_state_dir(state_dir)?;
        cfg.default_timeout = Duration::from_secs(default_timeout_secs);
        cfg.electron_bin = electron_bin;
        cfg.chromium_bin = chromium_bin;
        #[cfg(target_os = "macos")]
        {
            cfg.desktop_lock_checker = Some(Arc::new(default_macos_desktop_lock_checker));
        }
        Ok(cfg)
    }

    /// Build a configuration rooted at `state_dir`, creating it with `0o700` and canonicalizing.
    pub fn with_state_dir(state_dir: PathBuf) -> SplitFlowResult<Self> {
        let canonical_state_dir = prepare_state_dir(&state_dir)?;
        Ok(Self {
            state_dir,
            canonical_state_dir,
            default_timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            readiness_timeout: Duration::from_secs(DEFAULT_READINESS_TIMEOUT_SECS),
            post_load_settle: Duration::from_millis(DEFAULT_POST_LOAD_SETTLE_MS),
            kill_grace_period: Duration::from_secs(DEFAULT_KILL_GRACE_PERIOD_SECS),
            electron_bin: None,
            chromium_bin: None,
            desktop_lock_checker: None,
        })
    }

    /// Builder method to inject a custom desktop screen-lock checker (`DD-59-2`).
    pub fn with_desktop_lock_checker<F>(mut self, checker: F) -> Self
    where
        F: Fn() -> SplitFlowResult<bool> + Send + Sync + 'static,
    {
        self.desktop_lock_checker = Some(Arc::new(checker));
        self
    }

    /// Fail-fast macOS screen-lock preflight before spawning visible GUI windows (`DD-59-2`).
    pub fn check_desktop_locked_for_visible_probe(
        &self,
        effective_headless: bool,
    ) -> SplitFlowResult<()> {
        if effective_headless {
            return Ok(());
        }
        if let Some(checker) = &self.desktop_lock_checker {
            if checker()? {
                return Err(SplitFlowError::Verifier(
                    "macOS desktop session is locked; unlock desktop for visible GUI probe (headless=false) or pass headless=true"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Resolve a Chromium/Chrome executable path from explicit override or common system paths.
    pub fn resolve_chromium_bin(&self) -> Option<PathBuf> {
        if let Some(path) = &self.chromium_bin {
            if path.is_file() {
                return Some(path.clone());
            }
            return None;
        }

        let candidates = [
            "chromium",
            "chromium-browser",
            "google-chrome",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ];

        for candidate in candidates {
            let p = Path::new(candidate);
            if p.is_absolute() {
                if p.is_file() {
                    return Some(p.to_path_buf());
                }
            } else if let Some(found) = find_in_path(candidate) {
                return Some(found);
            }
        }
        None
    }

    /// Resolve an Electron executable path from explicit override or `<worktree>/node_modules/.bin/electron`.
    pub fn resolve_electron_bin(&self, canonical_worktree: &Path) -> Option<PathBuf> {
        if let Some(path) = &self.electron_bin {
            if path.is_file() {
                return Some(path.clone());
            }
            return None;
        }
        let local = canonical_worktree.join("node_modules/.bin/electron");
        if local.is_file() {
            return Some(local);
        }
        None
    }
}

/// Validate `job_id` against `^[a-zA-Z0-9_-]{1,64}$` (`DD-5`).
pub fn validate_job_id(job_id: &str) -> SplitFlowResult<()> {
    if job_id.is_empty() || job_id.len() > 64 {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid job_id '{job_id}': length must be 1..=64"
        )));
    }
    if !job_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid job_id '{job_id}': only [a-zA-Z0-9_-] characters are allowed"
        )));
    }
    Ok(())
}

/// Strictly verify that `url` uses an allowed scheme, carries no userinfo, and targets loopback
/// (`127.0.0.1`, `::1`, or `localhost`) (`DD-1`).
pub fn verify_loopback_url(url: &Url, allowed_schemes: &[&str]) -> SplitFlowResult<()> {
    if !allowed_schemes.contains(&url.scheme()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "disallowed URL scheme '{}' in '{}' (allowed: {:?})",
            url.scheme(),
            url,
            allowed_schemes
        )));
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "URL userinfo is forbidden in '{}'",
            url
        )));
    }

    let is_loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    };

    if !is_loopback {
        return Err(SplitFlowError::ContractViolation(format!(
            "non-loopback host rejected in '{}'",
            url
        )));
    }

    Ok(())
}

/// Validate that `worktree_path` is an existing, non-symlink isolated linked `git worktree`
/// (not `/`, `$HOME`, an ancestor of `$HOME`, or the primary `.git` repo) (`DD-1`).
pub async fn validate_isolated_worktree(worktree_path: &Path) -> SplitFlowResult<PathBuf> {
    if !worktree_path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must be an absolute path",
            worktree_path.display()
        )));
    }

    let meta = fs::symlink_metadata(worktree_path).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' is not accessible: {err}",
            worktree_path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must not be a symlink",
            worktree_path.display()
        )));
    }
    if !meta.is_dir() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must be a directory",
            worktree_path.display()
        )));
    }

    let canonical = fs::canonicalize(worktree_path).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize worktree_path '{}': {err}",
            worktree_path.display()
        ))
    })?;

    if canonical == Path::new("/") {
        return Err(SplitFlowError::ContractViolation(
            "worktree_path must not be filesystem root '/'".into(),
        ));
    }

    if let Some(home) = home_dir_canonical() {
        if canonical == home || home.starts_with(&canonical) {
            return Err(SplitFlowError::ContractViolation(format!(
                "worktree_path '{}' must not be $HOME or an ancestor of $HOME",
                canonical.display()
            )));
        }
    }

    let output = Command::new("git")
        .arg("-C")
        .arg(&canonical)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ])
        .output()
        .await
        .map_err(|err| {
            SplitFlowError::ContractViolation(format!(
                "failed to execute git rev-parse on '{}': {err}",
                canonical.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' is not a valid git worktree: {}",
            canonical.display(),
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.len() != 3 {
        return Err(SplitFlowError::ContractViolation(format!(
            "unexpected git rev-parse output for '{}': {:?}",
            canonical.display(),
            lines
        )));
    }

    let canonical_toplevel = fs::canonicalize(lines[0]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git toplevel '{}': {err}",
            lines[0]
        ))
    })?;
    let canonical_git_dir = fs::canonicalize(lines[1]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git dir '{}': {err}",
            lines[1]
        ))
    })?;
    let canonical_git_common_dir = fs::canonicalize(lines[2]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git common dir '{}': {err}",
            lines[2]
        ))
    })?;

    if canonical_toplevel != canonical {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must be the git worktree root (toplevel is '{}')",
            canonical.display(),
            canonical_toplevel.display()
        )));
    }

    if canonical_git_dir == canonical_git_common_dir {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' is a primary git repository; only isolated linked git worktrees are permitted",
            canonical.display()
        )));
    }

    Ok(canonical)
}

/// Resolve effective `headless` mode from `runtime_kind` and optional caller override (`DD-59-2`).
pub fn resolve_effective_headless(runtime_kind: AppRuntimeKind, requested: Option<bool>) -> bool {
    match runtime_kind {
        AppRuntimeKind::Tauri | AppRuntimeKind::Electron => requested.unwrap_or(false),
        AppRuntimeKind::Web => requested.unwrap_or(true),
        AppRuntimeKind::BackendService | AppRuntimeKind::Cli => true,
    }
}

/// Resolve and validate `instances` (`None -> 1`, `Some(1..=2) -> n`, else `ContractViolation`) (`DD-59-4`).
pub fn resolve_effective_instances(requested: Option<u8>) -> SplitFlowResult<u8> {
    match requested {
        None => Ok(1),
        Some(n) if (1..=MAX_PROBE_INSTANCES).contains(&n) => Ok(n),
        Some(other) => Err(SplitFlowError::ContractViolation(format!(
            "instances must be in 1..={MAX_PROBE_INSTANCES}, got {other}"
        ))),
    }
}

/// Parse `/usr/sbin/ioreg -n Root -d1 -a` XML plist output for macOS screen-lock flags (`DD-59-2`).
pub fn parse_ioreg_screen_locked(plist_xml: &str) -> bool {
    for key in ["CGSSessionScreenIsLocked", "IOConsoleLocked"] {
        let needle = format!("<key>{key}</key>");
        let mut rest = plist_xml;
        while let Some(pos) = rest.find(&needle) {
            let after = &rest[pos + needle.len()..];
            let trimmed = after.trim_start();
            if trimmed.starts_with("<true/>") || trimmed.starts_with("<true />") {
                return true;
            }
            rest = after;
        }
    }
    false
}

#[cfg(target_os = "macos")]
fn default_macos_desktop_lock_checker() -> SplitFlowResult<bool> {
    let output = match std::process::Command::new("/usr/sbin/ioreg")
        .args(["-n", "Root", "-d1", "-a"])
        .output()
    {
        Ok(out) => out,
        Err(_) => return Ok(false),
    };
    if !output.status.success() {
        return Ok(false);
    }
    let xml = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ioreg_screen_locked(&xml))
}

/// Validate an explicit `start_command` for desktop runtimes (`Tauri` / `Electron`), rejecting
/// plain browser binaries upfront (`DD-2`, `DD-59-1`, `TC-03`, `TC-59-01`).
pub fn validate_desktop_start_command(
    cmd: &[String],
    runtime_kind: AppRuntimeKind,
) -> SplitFlowResult<()> {
    if cmd.is_empty() || cmd[0].trim().is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "start_command must not be empty or have a blank program name".into(),
        ));
    }

    let program = cmd[0].trim();
    let basename = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    let normalized = basename.strip_suffix(".exe").unwrap_or(&basename);

    if DISALLOWED_DESKTOP_BROWSER_BINS.contains(&normalized) {
        return Err(SplitFlowError::ContractViolation(format!(
            "plain browser binary '{}' is forbidden for AppRuntimeKind::{runtime_kind:?}",
            program
        )));
    }

    Ok(())
}

/// Backward-compatible wrapper validating an explicit `start_command` for `AppRuntimeKind::Electron`.
pub fn validate_electron_start_command(cmd: &[String]) -> SplitFlowResult<()> {
    validate_desktop_start_command(cmd, AppRuntimeKind::Electron)
}

/// Validate a single route/URL entry for `Electron`, `Web`, or `BackendService` using WHATWG
/// pre-resolution checks (`DD-1`).
pub fn validate_route_entry(route: &str) -> SplitFlowResult<()> {
    let trimmed = route.trim();
    if trimmed.is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "route entry must not be empty".into(),
        ));
    }
    if route != trimmed {
        return Err(SplitFlowError::ContractViolation(format!(
            "route entry '{route}' must not contain leading/trailing whitespace"
        )));
    }
    if route.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "route entry '{route}' contains forbidden whitespace or control characters"
        )));
    }
    if route.contains('\\') {
        return Err(SplitFlowError::ContractViolation(format!(
            "route entry '{route}' contains forbidden backslash character"
        )));
    }

    let is_relative = if route.starts_with('#') {
        true
    } else if route.starts_with('/') {
        if route.starts_with("//") {
            return Err(SplitFlowError::ContractViolation(format!(
                "scheme-relative route '{route}' is forbidden"
            )));
        }
        true
    } else if route.starts_with("http://") || route.starts_with("https://") {
        false
    } else {
        return Err(SplitFlowError::ContractViolation(format!(
            "route entry '{route}' must start with '#', '/', 'http://', or 'https://'"
        )));
    };

    let base = Url::parse("http://127.0.0.1:80/").expect("static loopback base URL is valid");
    let probe_resolved = base.join(route).map_err(|err| {
        SplitFlowError::ContractViolation(format!("invalid route '{route}': {err}"))
    })?;

    verify_loopback_url(&probe_resolved, &["http", "https"])?;

    if is_relative
        && (probe_resolved.host_str() != Some("127.0.0.1")
            || probe_resolved.port_or_known_default() != Some(80))
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "relative route '{route}' attempted to override loopback origin"
        )));
    }

    Ok(())
}

/// Validate `target_url_or_entry` for a given runtime kind (`DD-1`).
pub fn validate_target_url_or_entry(
    runtime_kind: AppRuntimeKind,
    target: &str,
    canonical_worktree: &Path,
) -> SplitFlowResult<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed != target {
        return Err(SplitFlowError::ContractViolation(format!(
            "target_url_or_entry '{target}' must be non-empty without surrounding whitespace"
        )));
    }
    if target.chars().any(|c| c.is_control()) {
        return Err(SplitFlowError::ContractViolation(format!(
            "target_url_or_entry '{target}' contains control characters"
        )));
    }

    match runtime_kind {
        AppRuntimeKind::Web => {
            let parsed = Url::parse(target).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "invalid Web target_url_or_entry '{target}': {err}"
                ))
            })?;
            verify_loopback_url(&parsed, &["http", "https", "ws"])
        }
        AppRuntimeKind::BackendService => {
            let parsed = Url::parse(target).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "invalid BackendService target_url_or_entry '{target}': {err}"
                ))
            })?;
            verify_loopback_url(&parsed, &["http", "https"])
        }
        AppRuntimeKind::Tauri => {
            if target.contains("://") {
                let parsed = Url::parse(target).map_err(|err| {
                    SplitFlowError::ContractViolation(format!(
                        "invalid Tauri target_url_or_entry '{target}': {err}"
                    ))
                })?;
                verify_loopback_url(&parsed, &["http", "https"])
            } else {
                validate_relative_worktree_entry(target, canonical_worktree)
            }
        }
        AppRuntimeKind::Electron => {
            if target.contains("://") {
                let parsed = Url::parse(target).map_err(|err| {
                    SplitFlowError::ContractViolation(format!(
                        "invalid Electron target_url_or_entry '{target}': {err}"
                    ))
                })?;
                verify_loopback_url(&parsed, &["http", "https", "ws"])
            } else {
                validate_relative_worktree_entry(target, canonical_worktree)
            }
        }
        AppRuntimeKind::Cli => Ok(()),
    }
}

/// Validate a relative entry path for Electron inside `canonical_worktree` (`DD-1`).
pub fn validate_relative_worktree_entry(
    rel_entry: &str,
    canonical_worktree: &Path,
) -> SplitFlowResult<()> {
    if rel_entry.contains('\0') || rel_entry.contains('\\') {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid relative entry path '{rel_entry}'"
        )));
    }
    let path = Path::new(rel_entry);
    if path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "Electron entry path '{rel_entry}' must be relative to the worktree"
        )));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "Electron entry path '{rel_entry}' contains disallowed path traversal"
                )));
            }
        }
    }
    let joined = canonical_worktree.join(path);
    let canonical = fs::canonicalize(&joined).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "Electron entry path '{}' does not exist inside worktree: {err}",
            rel_entry
        ))
    })?;
    if !canonical.starts_with(canonical_worktree) {
        return Err(SplitFlowError::ContractViolation(format!(
            "Electron entry path '{rel_entry}' escapes canonical worktree"
        )));
    }
    Ok(())
}

/// Synchronous fail-closed validation of interactive `steps` (`DD-39-1`, `DD-59-3`).
pub fn validate_probe_steps(
    runtime_kind: AppRuntimeKind,
    steps: &[ProbeActionStep],
) -> SplitFlowResult<()> {
    validate_probe_steps_with_instances(runtime_kind, steps, None)
}

/// Synchronous fail-closed validation of `instances` and interactive `steps` (`DD-59-3`, `DD-59-4`).
pub fn validate_probe_steps_with_instances(
    runtime_kind: AppRuntimeKind,
    steps: &[ProbeActionStep],
    instances: Option<u8>,
) -> SplitFlowResult<()> {
    let effective_instances = resolve_effective_instances(instances)?;
    let interactive_runtime = matches!(
        runtime_kind,
        AppRuntimeKind::Tauri | AppRuntimeKind::Electron | AppRuntimeKind::Web
    );

    if effective_instances > 1 && !interactive_runtime {
        return Err(SplitFlowError::ContractViolation(
            "multi-instance probes (instances > 1) are only supported for 'tauri', 'electron', and 'web' runtimes"
                .into(),
        ));
    }

    if steps.len() > MAX_PROBE_STEPS {
        return Err(SplitFlowError::ContractViolation(format!(
            "steps length {} exceeds maximum {MAX_PROBE_STEPS}",
            steps.len()
        )));
    }

    if !steps.is_empty() && !interactive_runtime {
        return Err(SplitFlowError::ContractViolation(
            "interactive 'steps' are only supported for 'tauri', 'electron', and 'web' runtimes"
                .into(),
        ));
    }

    for (idx, step) in steps.iter().enumerate() {
        let step_instance = step.instance.unwrap_or(0);
        if step_instance >= effective_instances {
            return Err(SplitFlowError::ContractViolation(format!(
                "step #{idx} instance ({step_instance}) is out of range for instances={effective_instances}"
            )));
        }

        if let Some(lbl) = &step.label {
            let len = lbl.chars().count();
            if len == 0
                || len > MAX_STEP_LABEL_CHARS
                || !lbl
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(SplitFlowError::ContractViolation(format!(
                    "step #{idx} label '{lbl}' must be 1..={MAX_STEP_LABEL_CHARS} chars matching [A-Za-z0-9_-]"
                )));
            }
        }

        if let Some(ms) = step.timeout_ms {
            let max_allowed = if step.action == ProbeActionKind::SleepMs {
                MAX_SLEEP_MS
            } else {
                MAX_STEP_TIMEOUT_MS
            };
            if ms == 0 || ms > max_allowed {
                return Err(SplitFlowError::ContractViolation(format!(
                    "step #{idx} timeout_ms ({ms}) must be in 1..={max_allowed}"
                )));
            }
        }

        match step.action {
            ProbeActionKind::Navigate => {
                let route = step.route.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (navigate) requires 'route'"
                    ))
                })?;
                validate_route_entry(route).map_err(|err| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (navigate) invalid route: {err}"
                    ))
                })?;
            }
            ProbeActionKind::WaitFor
            | ProbeActionKind::Click
            | ProbeActionKind::DblClick
            | ProbeActionKind::AssertVisible => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
            }
            ProbeActionKind::Hover => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
                if let Some(dur) = step.duration_ms {
                    if dur > MAX_GESTURE_DURATION_MS {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "step #{idx} (hover) duration_ms ({dur}) must be <= {MAX_GESTURE_DURATION_MS}"
                        )));
                    }
                }
            }
            ProbeActionKind::Drag => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
                if step.dx.is_none() && step.dy.is_none() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (drag) requires at least one of 'dx' or 'dy'"
                    )));
                }
                for (axis, maybe_val) in [("dx", step.dx), ("dy", step.dy)] {
                    if let Some(v) = maybe_val {
                        if !v.is_finite() || !(-MAX_DRAG_DELTA..=MAX_DRAG_DELTA).contains(&v) {
                            return Err(SplitFlowError::ContractViolation(format!(
                                "step #{idx} (drag) {axis} ({v}) must be finite and within -{MAX_DRAG_DELTA}..={MAX_DRAG_DELTA}"
                            )));
                        }
                    }
                }
                if let Some(sc) = step.steps_count {
                    if !(1..=MAX_DRAG_STEPS_COUNT).contains(&sc) {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "step #{idx} (drag) steps_count ({sc}) must be in 1..={MAX_DRAG_STEPS_COUNT}"
                        )));
                    }
                }
                if let Some(dur) = step.duration_ms {
                    if dur > MAX_GESTURE_DURATION_MS {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "step #{idx} (drag) duration_ms ({dur}) must be <= {MAX_GESTURE_DURATION_MS}"
                        )));
                    }
                }
            }
            ProbeActionKind::Fill => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
                let value = step.value.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (fill) requires 'value' (empty string permitted)"
                    ))
                })?;
                if value.len() > MAX_STEP_VALUE_BYTES || value.contains('\0') {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (fill) value must be <= {MAX_STEP_VALUE_BYTES} bytes and contain no NUL bytes"
                    )));
                }
            }
            ProbeActionKind::AssertText => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
                let value = step.value.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (assert_text) requires non-empty 'value'"
                    ))
                })?;
                if value.is_empty() || value.len() > MAX_STEP_VALUE_BYTES || value.contains('\0') {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (assert_text) value must be 1..={MAX_STEP_VALUE_BYTES} bytes and contain no NUL bytes"
                    )));
                }
            }
            ProbeActionKind::AssertEval => {
                let expr = step.value.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (assert_eval) requires non-empty 'value' JS expression"
                    ))
                })?;
                if expr.trim().is_empty()
                    || expr.len() > MAX_STEP_VALUE_BYTES
                    || expr.contains('\0')
                {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (assert_eval) value must be 1..={MAX_STEP_VALUE_BYTES} non-blank bytes without NUL bytes"
                    )));
                }
                if let Some(sel) = step.selector.as_deref() {
                    validate_step_selector(idx, Some(sel), step.action)?;
                }
            }
            ProbeActionKind::SwitchWindow => {
                let target = step.value.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (switch_window) requires non-empty 'value' window label or title"
                    ))
                })?;
                let char_len = target.chars().count();
                if target.trim().is_empty()
                    || char_len == 0
                    || char_len > MAX_WINDOW_LABEL_CHARS
                    || target.chars().any(char::is_control)
                {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (switch_window) value must be 1..={MAX_WINDOW_LABEL_CHARS} non-blank, non-control chars"
                    )));
                }
            }
            ProbeActionKind::PressKey => {
                let key = step.value.as_deref().ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (press_key) requires 'value' key name"
                    ))
                })?;
                let char_len = key.chars().count();
                if key.trim().is_empty()
                    || char_len == 0
                    || char_len > 32
                    || key.chars().any(char::is_control)
                {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (press_key) value must be 1..=32 non-blank, non-control chars"
                    )));
                }
                if let Some(sel) = step.selector.as_deref() {
                    validate_step_selector(idx, Some(sel), step.action)?;
                }
            }
            ProbeActionKind::SleepMs => {
                let ms = step.timeout_ms.ok_or_else(|| {
                    SplitFlowError::ContractViolation(format!(
                        "step #{idx} (sleep_ms) requires 'timeout_ms' in 1..={MAX_SLEEP_MS}"
                    ))
                })?;
                if ms == 0 || ms > MAX_SLEEP_MS {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "step #{idx} (sleep_ms) timeout_ms ({ms}) must be in 1..={MAX_SLEEP_MS}"
                    )));
                }
            }
            ProbeActionKind::Screenshot => {}
        }
    }

    Ok(())
}

fn validate_step_selector(
    idx: usize,
    selector: Option<&str>,
    action: ProbeActionKind,
) -> SplitFlowResult<()> {
    let sel = selector.ok_or_else(|| {
        SplitFlowError::ContractViolation(format!(
            "step #{idx} ({action:?}) requires 'selector'"
        ))
    })?;
    let char_len = sel.chars().count();
    if char_len == 0 || char_len > MAX_SELECTOR_CHARS || sel.trim().is_empty() || sel.contains('\0')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "step #{idx} ({action:?}) selector must be 1..={MAX_SELECTOR_CHARS} non-blank chars without NUL bytes"
        )));
    }
    Ok(())
}

/// Synchronous pre-dispatch validation of `IntegrationProbeSpec` (Gates 1 & 3 of `DD-1`, `DD-59-1..4`).
pub fn validate_target_and_routes(
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
) -> SplitFlowResult<()> {
    validate_probe_steps_with_instances(spec.runtime_kind, &spec.steps, spec.instances)?;

    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&spec.timeout_seconds) {
        return Err(SplitFlowError::ContractViolation(format!(
            "timeout_seconds must be in {MIN_TIMEOUT_SECS}..={MAX_TIMEOUT_SECS}, got {}",
            spec.timeout_seconds
        )));
    }

    if let Some(cmd) = &spec.start_command {
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "start_command must not be empty or have a blank program name".into(),
            ));
        }
        if matches!(
            spec.runtime_kind,
            AppRuntimeKind::Tauri | AppRuntimeKind::Electron
        ) {
            validate_desktop_start_command(cmd, spec.runtime_kind)?;
        }
    }

    match spec.runtime_kind {
        AppRuntimeKind::Tauri
        | AppRuntimeKind::Electron
        | AppRuntimeKind::Web
        | AppRuntimeKind::BackendService => {
            if let Some(target) = &spec.target_url_or_entry {
                validate_target_url_or_entry(spec.runtime_kind, target, canonical_worktree)?;
            }
            for route in &spec.routes_or_scenarios {
                validate_route_entry(route)?;
            }
        }
        AppRuntimeKind::Cli => {
            for scenario in &spec.routes_or_scenarios {
                if scenario.trim().is_empty() || scenario.contains('\0') {
                    return Err(SplitFlowError::ContractViolation(
                        "Cli routes_or_scenarios entries must be non-empty and free of NUL bytes"
                            .into(),
                    ));
                }
            }
        }
    }

    Ok(())
}

fn prepare_state_dir(state_dir: &Path) -> SplitFlowResult<PathBuf> {
    if let Ok(meta) = fs::symlink_metadata(state_dir) {
        if meta.file_type().is_symlink() {
            return Err(SplitFlowError::Verifier(format!(
                "state_dir '{}' must not be a symlink",
                state_dir.display()
            )));
        }
    }
    fs::create_dir_all(state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(fs::canonicalize(state_dir)?)
}

fn expand_tilde(raw: &str) -> SplitFlowResult<PathBuf> {
    if raw == "~" {
        return home_dir_raw().ok_or_else(|| {
            SplitFlowError::ContractViolation("cannot expand '~': HOME is not set".into())
        });
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = home_dir_raw().ok_or_else(|| {
            SplitFlowError::ContractViolation("cannot expand '~/': HOME is not set".into())
        })?;
        return Ok(home.join(rest));
    }
    Ok(PathBuf::from(raw))
}

fn home_dir_raw() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home_dir_canonical() -> Option<PathBuf> {
    home_dir_raw().and_then(|p| fs::canonicalize(p).ok())
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
