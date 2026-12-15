use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{SplitFlowError, SplitFlowResult};

/// Lifecycle states for asynchronous local execution jobs (`poll_job` / `stop_job`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Stopped,
    TimedOut,
}

/// Target host runtime kind for real-host integration smoke tests (`DAccept`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppRuntimeKind {
    Electron,
    Web,
    BackendService,
    Cli,
}

/// Pluggable headless coding CLI engine identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoderEngineKind {
    Agy,
    Claude,
    Codex,
    Custom,
}

/// Isolated Git worktree identity bound to a specific repository and issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorktreeContext {
    pub repo_name: String,
    pub issue_number: u64,
    pub branch_name: String,
    pub worktree_path: PathBuf,
    pub base_commit: String,
    pub head_commit: String,
}

/// Frozen coding contract passed to the headless coding engine (Channel 3).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CoderTaskSpec {
    pub worktree: WorktreeContext,
    /// Relative path to the approved design/spec document inside the worktree.
    pub spec_path: String,
    /// Strict relative file/directory prefixes the coding agent is allowed to modify.
    pub allowed_paths: Vec<String>,
    /// Concise deterministic implementation or targeted hotfix instruction.
    pub instruction: String,
    /// Optional deterministic verification commands executed after edits.
    #[serde(default)]
    pub test_commands: Vec<Vec<String>>,
    pub engine: CoderEngineKind,
    pub model_hint: Option<String>,
    pub effort_hint: Option<String>,
    pub max_runtime_seconds: u64,
}

impl CoderTaskSpec {
    /// Fail-closed validation before spawning any token-consuming coding agent.
    ///
    /// Guarantees:
    /// 1. `spec_path` is non-empty, relative, and stays inside the worktree.
    /// 2. `allowed_paths` is non-empty and free of wildcard/root/parent-escape paths.
    /// 3. `allowed_paths` never overlaps frozen `docs/design/` baselines or `spec_path`.
    pub fn validate_contract(&self) -> SplitFlowResult<()> {
        validate_safe_relpath(&self.spec_path, "spec_path")?;

        if self.instruction.trim().is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "instruction must not be empty".into(),
            ));
        }

        if self.allowed_paths.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "allowed_paths must contain at least one explicit relative path".into(),
            ));
        }

        let spec_norm = normalize_relpath(&self.spec_path);
        let frozen_design_prefix = Path::new("docs/design");

        for raw in &self.allowed_paths {
            validate_safe_relpath(raw, "allowed_paths")?;
            let candidate = normalize_relpath(raw);

            if candidate.starts_with(frozen_design_prefix)
                || frozen_design_prefix.starts_with(&candidate)
                || candidate.starts_with(&spec_norm)
                || spec_norm.starts_with(&candidate)
            {
                return Err(SplitFlowError::ContractViolation(format!(
                    "allowed_path '{}' overlaps frozen design baseline ('{}' or 'docs/design/')",
                    raw, self.spec_path
                )));
            }
        }

        Ok(())
    }
}

/// Supported interactive CDP action step types for Track A `IntegrationProbeSpec` (`DD-39-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeActionKind {
    Navigate,
    WaitFor,
    Click,
    Fill,
    PressKey,
    AssertVisible,
    AssertText,
    SleepMs,
    Screenshot,
}

/// Flat JSON-schema-friendly interactive CDP action step (`DD-39-1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeActionStep {
    pub action: ProbeActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Specification for Track A: 0-Agy-token deterministic CDP / process integration probe.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationProbeSpec {
    pub worktree: WorktreeContext,
    pub runtime_kind: AppRuntimeKind,
    pub start_command: Option<Vec<String>>,
    pub target_url_or_entry: Option<String>,
    #[serde(default)]
    pub routes_or_scenarios: Vec<String>,
    #[serde(default)]
    pub steps: Vec<ProbeActionStep>,
    pub capture_screenshots: bool,
    pub fail_on_console_error: bool,
    pub timeout_seconds: u64,
}

/// Specification for Track B: optional GUI bridge to local `Gemini for macOS`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GuiPlaybookSpec {
    pub worktree: WorktreeContext,
    pub test_playbook: String,
    pub report_relpath: String,
    pub timeout_seconds: u64,
}

/// Read-only workspace inspection payload returned by `workspace_inspect`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceInspection {
    pub repo_name: String,
    pub issue_number: Option<u64>,
    pub active_worktrees: Vec<String>,
    pub head_commit: Option<String>,
    pub diff_stat: Option<String>,
    pub log_tail: Vec<String>,
}

/// Non-blocking status snapshot returned to the Cloud Brain via `poll_job`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobSnapshot {
    pub job_id: String,
    pub channel: String,
    pub engine: String,
    pub status: JobStatus,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub modified_files: Vec<String>,
    #[serde(default)]
    pub screenshot_paths: Vec<String>,
    #[serde(default)]
    pub uncaught_exceptions: Vec<String>,
    #[serde(default)]
    pub console_errors: Vec<String>,
    #[serde(default)]
    pub log_tail: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, serde_json::Value>,
}

fn validate_safe_relpath(value: &str, field_name: &str) -> SplitFlowResult<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} cannot be empty or workspace root '.'"
        )));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} '{trimmed}' must be relative to the worktree"
        )));
    }
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "{field_name} '{trimmed}' contains disallowed path traversal component"
                )));
            }
        }
    }
    Ok(())
}

fn normalize_relpath(value: &str) -> PathBuf {
    Path::new(value.trim()).components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_worktree() -> WorktreeContext {
        WorktreeContext {
            repo_name: "DropZone".into(),
            issue_number: 18,
            branch_name: "feat/18-room-filter".into(),
            worktree_path: PathBuf::from("/tmp/DropZone-wt-18"),
            base_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            head_commit: "0123456789abcdef0123456789abcdef01234567".into(),
        }
    }

    fn valid_spec() -> CoderTaskSpec {
        CoderTaskSpec {
            worktree: fixture_worktree(),
            spec_path: "docs/design/issue-18/design.md".into(),
            allowed_paths: vec!["src/rooms".into(), "tests/rooms".into()],
            instruction: "Implement room filter per DD-1 and pass unit tests.".into(),
            test_commands: vec![vec!["pnpm".into(), "test".into()]],
            engine: CoderEngineKind::Agy,
            model_hint: None,
            effort_hint: None,
            max_runtime_seconds: 600,
        }
    }

    #[test]
    fn accepts_valid_frozen_contract() {
        assert!(valid_spec().validate_contract().is_ok());
    }

    #[test]
    fn rejects_empty_or_escaping_allowed_paths() {
        let mut empty = valid_spec();
        empty.allowed_paths.clear();
        assert!(empty.validate_contract().is_err());

        let mut escape = valid_spec();
        escape.allowed_paths = vec!["../secret".into()];
        assert!(escape.validate_contract().is_err());

        let mut root = valid_spec();
        root.allowed_paths = vec![".".into()];
        assert!(root.validate_contract().is_err());
    }

    #[test]
    fn rejects_writes_overlapping_frozen_design_baseline() {
        let mut overlap_dir = valid_spec();
        overlap_dir.allowed_paths = vec!["docs/design/issue-18".into()];
        assert!(overlap_dir.validate_contract().is_err());

        let mut overlap_parent = valid_spec();
        overlap_parent.allowed_paths = vec!["docs".into()];
        assert!(overlap_parent.validate_contract().is_err());
    }
}
