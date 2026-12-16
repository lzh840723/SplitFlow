use std::path::{Path, PathBuf};
use std::time::Duration;

use splitflow_core::{SplitFlowError, SplitFlowResult};

/// Default sibling worktree path template relative to the primary repository.
pub const DEFAULT_WORKTREE_PREFIX: &str = "../{repo}-wt-{issue}";

/// Default per-subprocess execution timeout in seconds.
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Default fail-fast timeout (in seconds) for filesystem probes against allowlisted repo roots
/// (guards against macOS TCC modal hangs after binary rebuilds, `DD-59-5`).
pub const DEFAULT_FS_PROBE_TIMEOUT_SECS: u64 = 4;

/// Unvalidated configuration for [`crate::GitWorkspaceManager`].
#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    /// Allowlisted root directories containing local Git repositories (`SPLITFLOW_REPO_ROOTS`).
    pub repo_roots: Vec<PathBuf>,
    /// Sibling worktree relative path template containing `{repo}` and `{issue}` (`SPLITFLOW_WORKTREE_PREFIX`).
    pub worktree_prefix: String,
    /// Optional executable pre-coding workflow checker binary (`SPLITFLOW_WORKFLOW_CHECKER_BIN`).
    pub workflow_checker_bin: Option<PathBuf>,
    /// Per-subprocess timeout (must be >= 1s).
    pub command_timeout: Duration,
}

impl WorkspaceConfig {
    /// Construct a configuration with default worktree prefix and command timeout.
    pub fn new(repo_roots: Vec<PathBuf>) -> Self {
        Self {
            repo_roots,
            worktree_prefix: DEFAULT_WORKTREE_PREFIX.to_string(),
            workflow_checker_bin: None,
            command_timeout: Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
        }
    }

    /// Load configuration from environment variables (`SPLITFLOW_REPO_ROOTS`,
    /// `SPLITFLOW_WORKTREE_PREFIX`, `SPLITFLOW_WORKFLOW_CHECKER_BIN`).
    pub fn from_env() -> SplitFlowResult<Self> {
        let raw_roots = std::env::var("SPLITFLOW_REPO_ROOTS").map_err(|_| {
            SplitFlowError::ContractViolation(
                "SPLITFLOW_REPO_ROOTS environment variable is not set".into(),
            )
        })?;

        let repo_roots: Vec<PathBuf> = raw_roots
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_tilde)
            .collect();

        let worktree_prefix = std::env::var("SPLITFLOW_WORKTREE_PREFIX")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WORKTREE_PREFIX.to_string());

        let workflow_checker_bin = std::env::var("SPLITFLOW_WORKFLOW_CHECKER_BIN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|s| expand_tilde(&s));

        Ok(Self {
            repo_roots,
            worktree_prefix,
            workflow_checker_bin,
            command_timeout: Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
        })
    }

    /// Validate all invariants and canonicalize allowlist roots upfront (fail-closed).
    pub fn validate_and_build(self) -> SplitFlowResult<ValidatedWorkspaceConfig> {
        if self.repo_roots.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SPLITFLOW_REPO_ROOTS must contain at least one directory".into(),
            ));
        }

        let mut canonical_repo_roots = Vec::with_capacity(self.repo_roots.len());
        for root in &self.repo_roots {
            let meta = std::fs::metadata(root).map_err(|e| {
                SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_REPO_ROOTS entry '{}' is not accessible: {e}",
                    root.display()
                ))
            })?;
            if !meta.is_dir() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_REPO_ROOTS entry '{}' is not a directory",
                    root.display()
                )));
            }
            let canonical = std::fs::canonicalize(root).map_err(|e| {
                SplitFlowError::ContractViolation(format!(
                    "failed to canonicalize SPLITFLOW_REPO_ROOTS entry '{}': {e}",
                    root.display()
                ))
            })?;
            if !canonical_repo_roots.contains(&canonical) {
                canonical_repo_roots.push(canonical);
            }
        }

        let trimmed_prefix = self.worktree_prefix.trim();
        if trimmed_prefix.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SPLITFLOW_WORKTREE_PREFIX must not be empty".into(),
            ));
        }
        if trimmed_prefix.contains('\0') {
            return Err(SplitFlowError::ContractViolation(
                "SPLITFLOW_WORKTREE_PREFIX must not contain NUL bytes".into(),
            ));
        }
        if Path::new(trimmed_prefix).is_absolute() {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_WORKTREE_PREFIX '{trimmed_prefix}' must be a relative path"
            )));
        }
        if !trimmed_prefix.contains("{repo}") || !trimmed_prefix.contains("{issue}") {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_WORKTREE_PREFIX '{trimmed_prefix}' must contain both '{{repo}}' and '{{issue}}' placeholders"
            )));
        }

        let workflow_checker_bin = match self.workflow_checker_bin {
            Some(bin) => {
                let canonical = std::fs::canonicalize(&bin).map_err(|e| {
                    SplitFlowError::ContractViolation(format!(
                        "SPLITFLOW_WORKFLOW_CHECKER_BIN '{}' cannot be canonicalized: {e}",
                        bin.display()
                    ))
                })?;
                let meta = std::fs::metadata(&canonical).map_err(|e| {
                    SplitFlowError::ContractViolation(format!(
                        "SPLITFLOW_WORKFLOW_CHECKER_BIN '{}' metadata unreadable: {e}",
                        canonical.display()
                    ))
                })?;
                if !meta.is_file() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "SPLITFLOW_WORKFLOW_CHECKER_BIN '{}' is not a regular file",
                        canonical.display()
                    )));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) == 0 {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "SPLITFLOW_WORKFLOW_CHECKER_BIN '{}' is not executable",
                            canonical.display()
                        )));
                    }
                }
                Some(canonical)
            }
            None => None,
        };

        if self.command_timeout < Duration::from_secs(1) {
            return Err(SplitFlowError::ContractViolation(
                "command_timeout must be at least 1 second".into(),
            ));
        }

        Ok(ValidatedWorkspaceConfig {
            canonical_repo_roots,
            worktree_prefix: trimmed_prefix.to_string(),
            workflow_checker_bin,
            command_timeout: self.command_timeout,
            fs_probe_timeout: Duration::from_secs(DEFAULT_FS_PROBE_TIMEOUT_SECS),
        })
    }
}

/// Validated, canonicalized configuration used by [`crate::GitWorkspaceManager`].
#[derive(Debug, Clone)]
pub struct ValidatedWorkspaceConfig {
    canonical_repo_roots: Vec<PathBuf>,
    worktree_prefix: String,
    workflow_checker_bin: Option<PathBuf>,
    command_timeout: Duration,
    fs_probe_timeout: Duration,
}

impl ValidatedWorkspaceConfig {
    pub fn canonical_repo_roots(&self) -> &[PathBuf] {
        &self.canonical_repo_roots
    }

    pub fn worktree_prefix(&self) -> &str {
        &self.worktree_prefix
    }

    pub fn workflow_checker_bin(&self) -> Option<&Path> {
        self.workflow_checker_bin.as_deref()
    }

    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    /// Override the fail-fast filesystem probe timeout (defaults to
    /// [`DEFAULT_FS_PROBE_TIMEOUT_SECS`] seconds).
    pub fn with_fs_probe_timeout(mut self, timeout: Duration) -> Self {
        self.fs_probe_timeout = timeout;
        self
    }

    /// Fail-fast timeout applied to allowlisted repository filesystem probes.
    pub fn fs_probe_timeout(&self) -> Duration {
        self.fs_probe_timeout
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    PathBuf::from(raw)
}
