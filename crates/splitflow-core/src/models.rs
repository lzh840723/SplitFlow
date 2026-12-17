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
    Tauri,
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

fn is_false(value: &bool) -> bool {
    !*value
}

/// Result returned by `workspace_prepare` (`DD-44-01`).
///
/// Flattens [`WorktreeContext`] and omits lockfile sync fields when inactive so default
/// `update_lockfile=false` responses remain byte-for-byte identical to [`WorktreeContext`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspacePrepareOutcome {
    #[serde(flatten)]
    pub worktree: WorktreeContext,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updated_lockfiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lockfile_commit: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lockfile_pushed: bool,
}

impl WorkspacePrepareOutcome {
    pub fn from_worktree(worktree: WorktreeContext) -> Self {
        Self {
            worktree,
            updated_lockfiles: Vec::new(),
            lockfile_commit: None,
            lockfile_pushed: false,
        }
    }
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

/// Supported interactive CDP / Tauri action step types for Track A `IntegrationProbeSpec` (`DD-39-1`, `DD-59-3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProbeActionKind {
    Navigate,
    WaitFor,
    Click,
    #[serde(rename = "dblclick")]
    DblClick,
    Hover,
    Drag,
    Fill,
    PressKey,
    AssertVisible,
    AssertText,
    AssertEval,
    SwitchWindow,
    SleepMs,
    Screenshot,
}

/// Flat JSON-schema-friendly interactive CDP / Tauri action step (`DD-39-1`, `DD-59-3`, `DD-59-4`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProbeActionStep {
    pub action: ProbeActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dx: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl ProbeActionStep {
    pub fn new(action: ProbeActionKind) -> Self {
        Self {
            action,
            route: None,
            selector: None,
            value: None,
            dx: None,
            dy: None,
            steps_count: None,
            duration_ms: None,
            instance: None,
            timeout_ms: None,
            label: None,
        }
    }
}

/// Specification for Track A: 0-Agy-token deterministic CDP / Tauri / process integration probe.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headless: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instances: Option<u8>,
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

    #[test]
    fn serializes_and_deserializes_tauri_runtime_kind() {
        let json = serde_json::to_string(&AppRuntimeKind::Tauri).unwrap();
        assert_eq!(json, "\"tauri\"");

        let parsed: AppRuntimeKind = serde_json::from_str("\"tauri\"").unwrap();
        assert_eq!(parsed, AppRuntimeKind::Tauri);
    }

    #[test]
    fn serializes_and_deserializes_extended_probe_action_kinds() {
        let cases = [
            (ProbeActionKind::DblClick, "\"dblclick\""),
            (ProbeActionKind::Hover, "\"hover\""),
            (ProbeActionKind::Drag, "\"drag\""),
            (ProbeActionKind::AssertEval, "\"assert_eval\""),
            (ProbeActionKind::SwitchWindow, "\"switch_window\""),
        ];

        for (kind, expected_json) in cases {
            let serialized = serde_json::to_string(&kind).unwrap();
            assert_eq!(serialized, expected_json);

            let deserialized: ProbeActionKind = serde_json::from_str(expected_json).unwrap();
            assert_eq!(deserialized, kind);
        }
    }

    #[test]
    fn probe_action_step_new_and_drag_fields_round_trip() {
        let minimal = ProbeActionStep::new(ProbeActionKind::DblClick);
        let minimal_json = serde_json::to_value(&minimal).unwrap();
        assert_eq!(minimal_json, serde_json::json!({ "action": "dblclick" }));
        let minimal_roundtrip: ProbeActionStep = serde_json::from_value(minimal_json).unwrap();
        assert_eq!(minimal_roundtrip, minimal);

        let mut drag = ProbeActionStep::new(ProbeActionKind::Drag);
        drag.selector = Some("#platter".into());
        drag.dx = Some(120.5);
        drag.dy = Some(-15.25);
        drag.steps_count = Some(6);
        drag.duration_ms = Some(60);
        drag.instance = Some(1);
        drag.label = Some("scratch".into());

        let drag_value = serde_json::to_value(&drag).unwrap();
        assert_eq!(
            drag_value,
            serde_json::json!({
                "action": "drag",
                "selector": "#platter",
                "dx": 120.5,
                "dy": -15.25,
                "steps_count": 6,
                "duration_ms": 60,
                "instance": 1,
                "label": "scratch"
            })
        );

        let drag_roundtrip: ProbeActionStep = serde_json::from_value(drag_value).unwrap();
        assert_eq!(drag_roundtrip, drag);
    }

    #[test]
    fn integration_probe_spec_backward_compatible_without_headless_and_instances() {
        let legacy_json = serde_json::json!({
            "worktree": fixture_worktree(),
            "runtime_kind": "web",
            "start_command": null,
            "target_url_or_entry": "http://127.0.0.1:3000",
            "routes_or_scenarios": ["/"],
            "steps": [
                {
                    "action": "click",
                    "selector": "#submit"
                }
            ],
            "capture_screenshots": true,
            "fail_on_console_error": true,
            "timeout_seconds": 60
        });

        let parsed: IntegrationProbeSpec = serde_json::from_value(legacy_json).unwrap();
        assert_eq!(parsed.runtime_kind, AppRuntimeKind::Web);
        assert_eq!(parsed.headless, None);
        assert_eq!(parsed.instances, None);
        assert_eq!(parsed.steps.len(), 1);
        assert_eq!(parsed.steps[0].action, ProbeActionKind::Click);
        assert_eq!(parsed.steps[0].dx, None);
        assert_eq!(parsed.steps[0].instance, None);

        let reserialized = serde_json::to_value(&parsed).unwrap();
        assert!(reserialized.get("headless").is_none());
        assert!(reserialized.get("instances").is_none());

        let tauri_json = serde_json::json!({
            "worktree": fixture_worktree(),
            "runtime_kind": "tauri",
            "start_command": ["cargo", "run", "--manifest-path", "src-tauri/Cargo.toml"],
            "target_url_or_entry": null,
            "headless": false,
            "instances": 2,
            "capture_screenshots": true,
            "fail_on_console_error": true,
            "timeout_seconds": 120
        });
        let tauri_spec: IntegrationProbeSpec = serde_json::from_value(tauri_json).unwrap();
        assert_eq!(tauri_spec.runtime_kind, AppRuntimeKind::Tauri);
        assert_eq!(tauri_spec.headless, Some(false));
        assert_eq!(tauri_spec.instances, Some(2));
    }

    #[test]
    fn workspace_prepare_outcome_preserves_wire_parity_when_lockfile_sync_inactive() {
        let wt = fixture_worktree();
        let plain = WorkspacePrepareOutcome::from_worktree(wt.clone());
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            serde_json::to_value(&wt).unwrap()
        );

        let synced = WorkspacePrepareOutcome {
            worktree: wt,
            updated_lockfiles: vec!["pnpm-lock.yaml".into()],
            lockfile_commit: Some("fedcba9876543210fedcba9876543210fedcba98".into()),
            lockfile_pushed: true,
        };
        let val = serde_json::to_value(&synced).unwrap();
        assert_eq!(val["updated_lockfiles"], serde_json::json!(["pnpm-lock.yaml"]));
        assert_eq!(
            val["lockfile_commit"],
            serde_json::json!("fedcba9876543210fedcba9876543210fedcba98")
        );
        assert_eq!(val["lockfile_pushed"], serde_json::json!(true));
        let roundtrip: WorkspacePrepareOutcome = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip, synced);
    }
}
