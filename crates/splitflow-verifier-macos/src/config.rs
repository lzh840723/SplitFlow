use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use splitflow_core::{GuiPlaybookSpec, SplitFlowError, SplitFlowResult};
use tokio::process::Command;

pub const DEFAULT_APP_NAME: &str = "Gemini";
pub const DEFAULT_STATE_DIR: &str = "~/.splitflow/jobs";
pub const DEFAULT_OSASCRIPT_TIMEOUT_SECS: u64 = 15;
pub const DEFAULT_REPORT_POLL_INTERVAL_MS: u64 = 200;
pub const MIN_TIMEOUT_SECS: u64 = 1;
pub const MAX_TIMEOUT_SECS: u64 = 3600;
pub const MAX_APP_NAME_CHARS: usize = 64;

/// Runtime configuration for Track B `MacOsGeminiGuiVerifier` (`DD-1`).
#[derive(Debug, Clone)]
pub struct MacOsGuiVerifierConfig {
    pub enabled: bool,
    pub app_name: String,
    pub state_dir: PathBuf,
    pub canonical_state_dir: PathBuf,
    pub osascript_timeout: Duration,
    pub report_poll_interval: Duration,
}

impl MacOsGuiVerifierConfig {
    /// Load configuration from environment variables:
    /// - `SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE` (default `false`)
    /// - `SPLITFLOW_MACOS_GEMINI_APP_NAME` (default `"Gemini"`)
    /// - `SPLITFLOW_STATE_DIR` (default `"~/.splitflow/jobs"`)
    pub fn from_env() -> SplitFlowResult<Self> {
        let enabled = match std::env::var("SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE") {
            Ok(raw) => parse_bool_env("SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE", &raw)?,
            Err(_) => false,
        };

        let raw_app_name = std::env::var("SPLITFLOW_MACOS_GEMINI_APP_NAME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_APP_NAME.to_string());

        let raw_state_dir = std::env::var("SPLITFLOW_STATE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_STATE_DIR.to_string());
        let state_dir = expand_tilde(&raw_state_dir)?;

        Self::new(enabled, raw_app_name, state_dir)
    }

    /// Construct a validated configuration rooted at `state_dir`.
    pub fn new(
        enabled: bool,
        app_name: impl Into<String>,
        state_dir: PathBuf,
    ) -> SplitFlowResult<Self> {
        let app_name = validate_app_name(&app_name.into())?;
        let canonical_state_dir = prepare_state_dir(&state_dir)?;
        Ok(Self {
            enabled,
            app_name,
            state_dir,
            canonical_state_dir,
            osascript_timeout: Duration::from_secs(DEFAULT_OSASCRIPT_TIMEOUT_SECS),
            report_poll_interval: Duration::from_millis(DEFAULT_REPORT_POLL_INTERVAL_MS),
        })
    }

    /// Construct a configuration with the default app name (`"Gemini"`).
    pub fn with_state_dir(state_dir: PathBuf, enabled: bool) -> SplitFlowResult<Self> {
        Self::new(enabled, DEFAULT_APP_NAME, state_dir)
    }

    /// Override `app_name` with full validation.
    pub fn with_app_name(mut self, app_name: impl Into<String>) -> SplitFlowResult<Self> {
        self.app_name = validate_app_name(&app_name.into())?;
        Ok(self)
    }

    /// Override `osascript_timeout` (must be non-zero).
    pub fn with_osascript_timeout(mut self, timeout: Duration) -> SplitFlowResult<Self> {
        if timeout.is_zero() {
            return Err(SplitFlowError::ContractViolation(
                "osascript_timeout must be greater than zero".into(),
            ));
        }
        self.osascript_timeout = timeout;
        Ok(self)
    }

    /// Override `report_poll_interval` (must be non-zero).
    pub fn with_report_poll_interval(mut self, interval: Duration) -> SplitFlowResult<Self> {
        if interval.is_zero() {
            return Err(SplitFlowError::ContractViolation(
                "report_poll_interval must be greater than zero".into(),
            ));
        }
        self.report_poll_interval = interval;
        Ok(self)
    }
}

/// Validate `SPLITFLOW_MACOS_GEMINI_APP_NAME` (`DD-1`).
///
/// Must be trimmed non-empty, `1..=64` chars, containing no `'/'`, `'\\'`, `'\0'`,
/// control characters, or `".."`.
pub fn validate_app_name(raw: &str) -> SplitFlowResult<String> {
    let trimmed = raw.trim();
    let char_count = trimmed.chars().count();
    if char_count == 0 || char_count > MAX_APP_NAME_CHARS {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid app_name '{raw}': length must be 1..={MAX_APP_NAME_CHARS} characters"
        )));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains("..")
        || trimmed.chars().any(char::is_control)
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid app_name '{raw}': disallowed path separator, control char, or traversal sequence"
        )));
    }
    Ok(trimmed.to_string())
}

/// Validate `job_id` against `^[a-zA-Z0-9_-]{1,64}$` (`DD-4`).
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

/// Validate `GuiPlaybookSpec` fields before preflight (`DD-1`).
pub fn validate_gui_playbook_spec(spec: &GuiPlaybookSpec) -> SplitFlowResult<()> {
    if spec.test_playbook.trim().is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "test_playbook must not be empty".into(),
        ));
    }
    if spec.test_playbook.contains('\0') {
        return Err(SplitFlowError::ContractViolation(
            "test_playbook must not contain NUL bytes".into(),
        ));
    }
    if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&spec.timeout_seconds) {
        return Err(SplitFlowError::ContractViolation(format!(
            "timeout_seconds must be in {MIN_TIMEOUT_SECS}..={MAX_TIMEOUT_SECS}, got {}",
            spec.timeout_seconds
        )));
    }
    validate_optional_report_relpath(&spec.report_relpath)?;
    Ok(())
}

/// Validate `report_relpath` when non-empty against traversal, leading `/`, or NUL bytes (`DD-1`).
pub fn validate_optional_report_relpath(raw: &str) -> SplitFlowResult<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.contains('\0') {
        return Err(SplitFlowError::ContractViolation(
            "report_relpath must not contain NUL bytes".into(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(SplitFlowError::ContractViolation(format!(
            "report_relpath '{trimmed}' must be relative (no leading slash)"
        )));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "report_relpath '{trimmed}' must be relative"
        )));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "report_relpath '{trimmed}' contains disallowed path traversal component"
                )));
            }
        }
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
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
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

fn parse_bool_env(name: &str, raw: &str) -> SplitFlowResult<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "false" | "0" => Ok(false),
        "true" => Ok(true),
        other => Err(SplitFlowError::ContractViolation(format!(
            "invalid {name} '{other}': expected 'true' or 'false'"
        ))),
    }
}

pub(crate) fn expand_tilde(raw: &str) -> SplitFlowResult<PathBuf> {
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME").map_err(|_| {
            SplitFlowError::ContractViolation(
                "HOME environment variable is not set for '~' expansion".into(),
            )
        })?;
        if raw == "~" {
            Ok(PathBuf::from(home))
        } else {
            Ok(PathBuf::from(home).join(&raw[2..]))
        }
    } else {
        Ok(PathBuf::from(raw))
    }
}

fn home_dir_canonical() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .and_then(|h| fs::canonicalize(h).ok())
}

fn prepare_state_dir(state_dir: &Path) -> SplitFlowResult<PathBuf> {
    if let Ok(meta) = fs::symlink_metadata(state_dir) {
        if meta.file_type().is_symlink() {
            return Err(SplitFlowError::ContractViolation(format!(
                "state_dir '{}' must not be a symlink",
                state_dir.display()
            )));
        }
        if !meta.is_dir() {
            return Err(SplitFlowError::ContractViolation(format!(
                "state_dir '{}' exists and is not a directory",
                state_dir.display()
            )));
        }
    } else {
        fs::create_dir_all(state_dir)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    }

    let canonical = fs::canonicalize(state_dir)?;
    Ok(canonical)
}
