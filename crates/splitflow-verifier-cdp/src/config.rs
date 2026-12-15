use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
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
pub const DEFAULT_STEP_TIMEOUT_MS: u64 = 5_000;
pub const MAX_STEP_TIMEOUT_MS: u64 = 60_000;
pub const MAX_SLEEP_MS: u64 = 30_000;
pub const MAX_SELECTOR_CHARS: usize = 1024;
pub const MAX_STEP_VALUE_BYTES: usize = 16_384;
pub const MAX_STEP_LABEL_CHARS: usize = 32;

const DISALLOWED_ELECTRON_BROWSER_BINS: &[&str] = &[
    "chrome",
    "google-chrome",
    "google chrome",
    "chromium",
    "chromium-browser",
    "safari",
    "firefox",
];

/// Runtime configuration for Track A `CdpProbeVerifier` (`DD-1`).
#[derive(Debug, Clone)]
pub struct CdpVerifierConfig {
    pub state_dir: PathBuf,
    pub canonical_state_dir: PathBuf,
    pub default_timeout: Duration,
    pub readiness_timeout: Duration,
    pub post_load_settle: Duration,
    pub kill_grace_period: Duration,
    pub electron_bin: Option<PathBuf>,
    pub chromium_bin: Option<PathBuf>,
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
        })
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

/// Validate an explicit `start_command` for `AppRuntimeKind::Electron`, rejecting known plain
/// browsers upfront (`DD-2`, `TC-03`).
pub fn validate_electron_start_command(cmd: &[String]) -> SplitFlowResult<()> {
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

    if DISALLOWED_ELECTRON_BROWSER_BINS.contains(&normalized) {
        return Err(SplitFlowError::ContractViolation(format!(
            "plain browser binary '{}' is forbidden for AppRuntimeKind::Electron",
            program
        )));
    }

    Ok(())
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

/// Synchronous fail-closed validation of interactive CDP `steps` (`DD-39-1`).
pub fn validate_probe_steps(
    runtime_kind: AppRuntimeKind,
    steps: &[ProbeActionStep],
) -> SplitFlowResult<()> {
    if steps.len() > MAX_PROBE_STEPS {
        return Err(SplitFlowError::ContractViolation(format!(
            "steps length {} exceeds maximum {MAX_PROBE_STEPS}",
            steps.len()
        )));
    }

    if !steps.is_empty() && !matches!(runtime_kind, AppRuntimeKind::Electron | AppRuntimeKind::Web)
    {
        return Err(SplitFlowError::ContractViolation(
            "interactive CDP 'steps' are only supported for 'electron' and 'web' runtimes".into(),
        ));
    }

    for (idx, step) in steps.iter().enumerate() {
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
            ProbeActionKind::WaitFor | ProbeActionKind::Click | ProbeActionKind::AssertVisible => {
                validate_step_selector(idx, step.selector.as_deref(), step.action)?;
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

/// Synchronous pre-dispatch validation of `IntegrationProbeSpec` (Gates 1 & 3 of `DD-1`).
pub fn validate_target_and_routes(
    spec: &IntegrationProbeSpec,
    canonical_worktree: &Path,
) -> SplitFlowResult<()> {
    validate_probe_steps(spec.runtime_kind, &spec.steps)?;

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
        if spec.runtime_kind == AppRuntimeKind::Electron {
            validate_electron_start_command(cmd)?;
        }
    }

    match spec.runtime_kind {
        AppRuntimeKind::Electron | AppRuntimeKind::Web | AppRuntimeKind::BackendService => {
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
