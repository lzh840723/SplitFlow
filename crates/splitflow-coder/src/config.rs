use std::path::{Path, PathBuf};

use splitflow_core::{CoderEngineKind, CoderTaskSpec, SplitFlowError, SplitFlowResult};
use tokio::process::Command;

/// Maximum permitted runtime for a single headless coding job (2 hours).
pub const MAX_RUNTIME_SECONDS: u64 = 7200;

/// Configuration for [`crate::HeadlessCoderAdapter`] (`DD-1`).
#[derive(Debug, Clone)]
pub struct CoderConfig {
    pub engine: CoderEngineKind,
    pub agy_bin: PathBuf,
    pub claude_bin: PathBuf,
    pub codex_bin: PathBuf,
    pub custom_bin: Option<PathBuf>,
    pub custom_args: Vec<String>,
    pub require_frozen_spec: bool,
}

impl Default for CoderConfig {
    fn default() -> Self {
        Self {
            engine: CoderEngineKind::Agy,
            agy_bin: PathBuf::from("agy"),
            claude_bin: PathBuf::from("claude"),
            codex_bin: PathBuf::from("codex"),
            custom_bin: None,
            custom_args: Vec::new(),
            require_frozen_spec: true,
        }
    }
}

impl CoderConfig {
    /// Load configuration from environment variables (`SPLITFLOW_CODER_ENGINE`,
    /// `SPLITFLOW_AGY_BIN`, `SPLITFLOW_CLAUDE_BIN`, `SPLITFLOW_CODEX_BIN`,
    /// `SPLITFLOW_REQUIRE_FROZEN_SPEC`).
    pub fn from_env() -> SplitFlowResult<Self> {
        let mut cfg = Self::default();

        if let Ok(raw_engine) = std::env::var("SPLITFLOW_CODER_ENGINE") {
            let trimmed = raw_engine.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                cfg.engine = match trimmed.as_str() {
                    "agy" => CoderEngineKind::Agy,
                    "claude" => CoderEngineKind::Claude,
                    "codex" => CoderEngineKind::Codex,
                    "custom" => CoderEngineKind::Custom,
                    other => {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "unsupported SPLITFLOW_CODER_ENGINE value '{other}'"
                        )));
                    }
                };
            }
        }

        if let Ok(bin) = std::env::var("SPLITFLOW_AGY_BIN") {
            if !bin.trim().is_empty() {
                cfg.agy_bin = PathBuf::from(bin.trim());
            }
        }
        if let Ok(bin) = std::env::var("SPLITFLOW_CLAUDE_BIN") {
            if !bin.trim().is_empty() {
                cfg.claude_bin = PathBuf::from(bin.trim());
            }
        }
        if let Ok(bin) = std::env::var("SPLITFLOW_CODEX_BIN") {
            if !bin.trim().is_empty() {
                cfg.codex_bin = PathBuf::from(bin.trim());
            }
        }
        if let Ok(raw_req) = std::env::var("SPLITFLOW_REQUIRE_FROZEN_SPEC") {
            let trimmed = raw_req.trim().to_ascii_lowercase();
            if !trimmed.is_empty() {
                cfg.require_frozen_spec = match trimmed.as_str() {
                    "true" | "1" | "yes" => true,
                    "false" | "0" | "no" => false,
                    other => {
                        return Err(SplitFlowError::ContractViolation(format!(
                            "invalid SPLITFLOW_REQUIRE_FROZEN_SPEC boolean '{other}'"
                        )));
                    }
                };
            }
        }

        Ok(cfg)
    }
}

/// Gate 1 (`DD-1`): Validate `CoderTaskSpec` contract, runtime bounds, hint
/// option-injection safety, and `test_commands` hygiene.
pub fn validate_task_hygiene(spec: &CoderTaskSpec) -> SplitFlowResult<()> {
    spec.validate_contract()?;

    if spec.max_runtime_seconds < 1 || spec.max_runtime_seconds > MAX_RUNTIME_SECONDS {
        return Err(SplitFlowError::ContractViolation(format!(
            "max_runtime_seconds must be within 1..={MAX_RUNTIME_SECONDS}, got {}",
            spec.max_runtime_seconds
        )));
    }

    if let Some(model) = &spec.model_hint {
        validate_hint_token(model, "model_hint")?;
    }
    if let Some(effort) = &spec.effort_hint {
        validate_hint_token(effort, "effort_hint")?;
        if spec.engine == CoderEngineKind::Codex {
            validate_codex_effort_token(effort)?;
        }
    }

    for (idx, cmd) in spec.test_commands.iter().enumerate() {
        if cmd.is_empty() || cmd[0].trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(format!(
                "test_commands[{idx}] must be non-empty with a non-blank program token"
            )));
        }
    }

    Ok(())
}

pub(crate) fn validate_hint_token(hint: &str, field_name: &str) -> SplitFlowResult<()> {
    if hint != hint.trim() {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} must not have leading or trailing whitespace"
        )));
    }
    if hint.is_empty() || hint.len() > 128 {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} length must be within 1..=128"
        )));
    }
    if hint.starts_with('-') {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} '{hint}' must not start with '-' (CLI flag injection blocked)"
        )));
    }
    if !hint
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} '{hint}' contains disallowed characters"
        )));
    }
    Ok(())
}

pub(crate) fn validate_codex_effort_token(effort: &str) -> SplitFlowResult<()> {
    if effort.is_empty()
        || !effort
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "codex effort_hint '{effort}' must match ^[a-zA-Z0-9_-]+$"
        )));
    }
    Ok(())
}

/// Gate 2 (`DD-1`): Verify `worktree_path` is a real, non-symlink, isolated linked
/// `git worktree` root (never `/`, `$HOME`, an ancestor of `$HOME`, a subdirectory,
/// or a primary Git repository working tree).
pub async fn verify_isolated_worktree(worktree_path: &Path) -> SplitFlowResult<PathBuf> {
    if !worktree_path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must be an absolute path",
            worktree_path.display()
        )));
    }

    let sym_meta = std::fs::symlink_metadata(worktree_path).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' does not exist or is unreadable: {err}",
            worktree_path.display()
        ))
    })?;
    if sym_meta.file_type().is_symlink() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must not be a symlink",
            worktree_path.display()
        )));
    }

    let canonical_worktree = std::fs::canonicalize(worktree_path).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize worktree_path '{}': {err}",
            worktree_path.display()
        ))
    })?;
    if !canonical_worktree.is_dir() {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' is not a directory",
            canonical_worktree.display()
        )));
    }

    // Root and $HOME lockout
    if canonical_worktree == Path::new("/") {
        return Err(SplitFlowError::ContractViolation(
            "refusing to run headless coder inside filesystem root '/'".into(),
        ));
    }

    if let Some(home_os) = std::env::var_os("HOME") {
        let home_path = Path::new(&home_os);
        if worktree_path == home_path {
            return Err(SplitFlowError::ContractViolation(
                "refusing to run headless coder inside $HOME".into(),
            ));
        }
        if let Ok(canonical_home) = std::fs::canonicalize(home_path) {
            if canonical_worktree == canonical_home || canonical_home.starts_with(&canonical_worktree)
            {
                return Err(SplitFlowError::ContractViolation(
                    "refusing to run headless coder inside $HOME or an ancestor of $HOME".into(),
                ));
            }
        }
    }

    // Linked git worktree proof (primary workspace lockout)
    let output = Command::new("git")
        .arg("-C")
        .arg(&canonical_worktree)
        .args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-dir",
            "--git-common-dir",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|err| {
            SplitFlowError::ContractViolation(format!(
                "failed to execute git rev-parse in worktree '{}': {err}",
                canonical_worktree.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' is not a valid git worktree: {}",
            canonical_worktree.display(),
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8(output.stdout).map_err(|err| {
        SplitFlowError::ContractViolation(format!("non-UTF-8 git rev-parse output: {err}"))
    })?;
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != 3 {
        return Err(SplitFlowError::ContractViolation(format!(
            "unexpected git rev-parse output (expected 3 lines, got {})",
            lines.len()
        )));
    }

    let canonical_toplevel = std::fs::canonicalize(lines[0]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git toplevel '{}': {err}",
            lines[0]
        ))
    })?;
    let canonical_git_dir = std::fs::canonicalize(lines[1]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git-dir '{}': {err}",
            lines[1]
        ))
    })?;
    let canonical_git_common_dir = std::fs::canonicalize(lines[2]).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to canonicalize git-common-dir '{}': {err}",
            lines[2]
        ))
    })?;

    if canonical_toplevel != canonical_worktree {
        return Err(SplitFlowError::ContractViolation(format!(
            "worktree_path '{}' must be the git worktree root (toplevel is '{}')",
            canonical_worktree.display(),
            canonical_toplevel.display()
        )));
    }

    if canonical_git_dir == canonical_git_common_dir {
        return Err(SplitFlowError::ContractViolation(
            "refusing to run headless coder inside primary git workspace; isolated git worktree required".into(),
        ));
    }

    Ok(canonical_worktree)
}

/// Gate 3 (`DD-1`): Verify the frozen specification file exists on disk inside
/// `canonical_worktree` as a non-empty regular file (no symlink escapes).
pub fn verify_frozen_spec_on_disk(
    canonical_worktree: &Path,
    spec_path: &str,
) -> SplitFlowResult<PathBuf> {
    let trimmed = spec_path.trim();
    let candidate = canonical_worktree.join(trimmed);

    let canonical_spec = std::fs::canonicalize(&candidate).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "frozen spec '{}' is missing or unreadable in worktree: {err}",
            trimmed
        ))
    })?;

    if !canonical_spec.starts_with(canonical_worktree) {
        return Err(SplitFlowError::ContractViolation(format!(
            "frozen spec '{}' escapes worktree boundary via symlink",
            trimmed
        )));
    }

    let meta = std::fs::metadata(&canonical_spec).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to stat frozen spec '{}': {err}",
            trimmed
        ))
    })?;
    if !meta.is_file() {
        return Err(SplitFlowError::ContractViolation(format!(
            "frozen spec '{}' must be a regular file",
            trimmed
        )));
    }

    let content = std::fs::read_to_string(&canonical_spec).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "failed to read frozen spec '{}': {err}",
            trimmed
        ))
    })?;
    if content.trim().is_empty() {
        return Err(SplitFlowError::ContractViolation(format!(
            "frozen spec '{}' is empty or whitespace-only",
            trimmed
        )));
    }

    Ok(canonical_spec)
}
