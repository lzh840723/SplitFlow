use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use uuid::Uuid;

pub const DEFAULT_STATE_DIR: &str = "~/.splitflow/jobs";
pub const DEFAULT_KILL_GRACE_PERIOD: Duration = Duration::from_secs(3);
pub const MIN_KILL_GRACE_PERIOD: Duration = Duration::from_millis(10);
pub const MAX_KILL_GRACE_PERIOD: Duration = Duration::from_secs(60);
pub const DEFAULT_POST_EXIT_HOOK_TIMEOUT: Duration = Duration::from_secs(15);
pub const MIN_POST_EXIT_HOOK_TIMEOUT: Duration = Duration::from_millis(50);
pub const MAX_JOB_ID_LEN: usize = 64;

/// User-supplied configuration for [`crate::UnixProcessSupervisor`].
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Root state directory (`SPLITFLOW_STATE_DIR`), default `~/.splitflow/jobs`.
    pub state_dir: PathBuf,
    /// Grace window between `SIGTERM` and `SIGKILL` (`10ms..=60s`), default `3s`.
    pub kill_grace_period: Duration,
    /// Timeout bounding pre-terminal `PostExitHook` execution (`>= 50ms`), default `15s`.
    pub post_exit_hook_timeout: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            state_dir: PathBuf::from(DEFAULT_STATE_DIR),
            kill_grace_period: DEFAULT_KILL_GRACE_PERIOD,
            post_exit_hook_timeout: DEFAULT_POST_EXIT_HOOK_TIMEOUT,
        }
    }
}

impl SupervisorConfig {
    /// Create a configuration using an explicit state directory and default timeouts.
    pub fn with_state_dir(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            ..Self::default()
        }
    }

    /// Load `SPLITFLOW_STATE_DIR` from the environment if set, falling back to [`DEFAULT_STATE_DIR`].
    pub fn from_env() -> Self {
        let state_dir = std::env::var_os("SPLITFLOW_STATE_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE_DIR));
        Self {
            state_dir,
            ..Self::default()
        }
    }

    /// Validate and canonicalize configuration (`DD-1`), creating `state_dir` (`0o700`) if absent.
    pub fn validate(&self) -> SplitFlowResult<ValidatedSupervisorConfig> {
        if self.kill_grace_period < MIN_KILL_GRACE_PERIOD
            || self.kill_grace_period > MAX_KILL_GRACE_PERIOD
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "kill_grace_period ({:?}) must be within {:?}..={:?}",
                self.kill_grace_period, MIN_KILL_GRACE_PERIOD, MAX_KILL_GRACE_PERIOD
            )));
        }

        if self.post_exit_hook_timeout < MIN_POST_EXIT_HOOK_TIMEOUT {
            return Err(SplitFlowError::ContractViolation(format!(
                "post_exit_hook_timeout ({:?}) must be >= {:?}",
                self.post_exit_hook_timeout, MIN_POST_EXIT_HOOK_TIMEOUT
            )));
        }

        let expanded = expand_state_dir(&self.state_dir)?;

        match std::fs::symlink_metadata(&expanded) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "state_dir '{}' must not be a symlink",
                        expanded.display()
                    )));
                }
                if !meta.is_dir() {
                    return Err(SplitFlowError::ContractViolation(format!(
                        "state_dir '{}' exists but is not a directory",
                        expanded.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&expanded)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&expanded, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Err(err) => return Err(SplitFlowError::Io(err)),
        }

        let canonical_state_dir = std::fs::canonicalize(&expanded)?;
        if !canonical_state_dir.is_dir() {
            return Err(SplitFlowError::ContractViolation(format!(
                "canonical state_dir '{}' is not a directory",
                canonical_state_dir.display()
            )));
        }

        Ok(ValidatedSupervisorConfig {
            state_dir: canonical_state_dir,
            kill_grace_period: self.kill_grace_period,
            post_exit_hook_timeout: self.post_exit_hook_timeout,
        })
    }
}

/// Validated, canonicalized supervisor configuration (`DD-1`).
#[derive(Debug, Clone)]
pub struct ValidatedSupervisorConfig {
    state_dir: PathBuf,
    kill_grace_period: Duration,
    post_exit_hook_timeout: Duration,
}

impl ValidatedSupervisorConfig {
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn kill_grace_period(&self) -> Duration {
        self.kill_grace_period
    }

    pub fn post_exit_hook_timeout(&self) -> Duration {
        self.post_exit_hook_timeout
    }
}

/// Expand leading `~` or `~/` using `HOME`; reject `~otheruser/...` or missing `HOME`.
fn expand_state_dir(raw: &Path) -> SplitFlowResult<PathBuf> {
    if raw.as_os_str().is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "state_dir must not be empty".into(),
        ));
    }

    if let Some(s) = raw.to_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "state_dir must not be empty or whitespace".into(),
            ));
        }
        if s == "~" {
            let home = std::env::var_os("HOME").filter(|v| !v.is_empty()).ok_or_else(|| {
                SplitFlowError::ContractViolation(
                    "cannot expand '~' in state_dir because HOME is unset".into(),
                )
            })?;
            return Ok(PathBuf::from(home));
        }
        if let Some(rest) = s.strip_prefix("~/") {
            let home = std::env::var_os("HOME").filter(|v| !v.is_empty()).ok_or_else(|| {
                SplitFlowError::ContractViolation(
                    "cannot expand '~/' in state_dir because HOME is unset".into(),
                )
            })?;
            return Ok(PathBuf::from(home).join(rest));
        }
        if s.starts_with('~') {
            return Err(SplitFlowError::ContractViolation(format!(
                "unsupported tilde user expansion in state_dir '{s}'"
            )));
        }
    }

    Ok(raw.to_path_buf())
}

/// Validate a `job_id` strictly against `^[a-zA-Z0-9_-]{1,64}$` (`DD-1`).
pub fn validate_job_id(job_id: &str) -> SplitFlowResult<()> {
    let bytes = job_id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_JOB_ID_LEN {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid job_id length ({}): must be 1..={MAX_JOB_ID_LEN} ASCII characters",
            bytes.len()
        )));
    }

    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "invalid job_id '{job_id}': only [A-Za-z0-9_-] characters are permitted"
        )));
    }

    Ok(())
}

/// Generate a globally unique `job_id` formatted as `job-<unix_epoch_ms>-<uuid_v4_simple_12>`.
pub fn generate_job_id() -> String {
    let ms = Utc::now().timestamp_millis();
    let simple = Uuid::new_v4().simple().to_string();
    format!("job-{ms}-{}", &simple[..12])
}

/// Current UTC timestamp formatted as RFC 3339 with millisecond precision.
pub fn now_rfc3339_ms() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
