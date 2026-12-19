use std::borrow::Cow;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ProgressNotificationParam,
    ProgressToken, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{Peer, RequestContext};
use rmcp::RoleServer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use splitflow_coder::AgyQaSpec;
use splitflow_core::{
    AppRuntimeKind, CoderEngineKind, CoderTaskSpec, GuiPlaybookSpec, IntegrationProbeSpec,
    JobSnapshot, JobStatus, ProbeActionStep, SplitFlowError, WorktreeContext,
};

use crate::github_tools::{
    build_github_tool_definitions, is_github_tool_name, validate_git_ref_or_branch,
    GhProgressCallback, GitHubToolError,
};
use crate::livekit_tools::{
    build_livekit_tool_definitions, is_livekit_tool_name, LiveKitToolError,
};
use crate::railway_tools::{
    build_railway_tool_definitions, is_railway_tool_name, RailwayToolError,
};
use crate::state::GatewayState;

/// Concise SplitFlow 5-stage workflow instructions injected via MCP
/// `InitializeResult.instructions` (`DD-34-1`, `DD-38-3`, `DD-39-4`, `DD-56-1`, `DD-59-5`, `DD-62-4`, `DD-73-04`, <= 1,200 bytes).
pub const SPLITFLOW_MCP_INSTRUCTIONS: &str = "\
SplitFlow 5-stage workflow (Cloud Brain + local macOS splitflowd):
1. Issue: align scope & AC, open structured GitHub Issue.
2. dplan: freeze docs/design/issue-<N>/{design.md,test-design.md,traceability.json,review.md} via docs PR (Refs #<N>) & merge.
3. dtask: workspace_prepare, then dispatch_coder_job (spec_path + allowed_paths; wait_seconds & auto_run_cli_probe) for code/unit-tests only (no full tests/builds in agy); open PR.
4. DAccept: review PR (gh_pr_wait_review), run Stage 4a run_integration_probe(cli) -> Stage 4b real-host probe (tauri/electron/web) or dispatch_agy_qa + poll_job(include_screenshots=true); hotfix on fail.
5. dclose: post summary, then gh_pr_merge(repo, pull_number, issue_number, close_issue=true) for one-step merge, cleanup & close.

Hard invariants:
- Frozen spec_path & allowed_paths (no docs/design/) required for dispatch_coder_job; use dispatch_agy_qa for zero-mod live app QA.
- Loop poll_job(wait_seconds=25, tail_lines=10) in-turn until terminal; never use timer subagents.
- Never merge/close until probes pass (uncaught_exceptions==[], console_errors==[]) & reviews resolve.
- Use built-in gh_* tools directly when listed.";

const _: () = assert!(SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200);

/// Reserved isolated worktree issue slot used by `dispatch_agy_qa` when `issue_number` is omitted (`DD-62-1`).
pub const DEFAULT_QA_WORKTREE_ISSUE_NUMBER: u64 = 999_999;

/// Default local branch name checked out from remote default branch for zero-ceremony QA runs (`DD-62-1`).
pub const DEFAULT_QA_BRANCH: &str = "qa/splitflow-live-verify";

/// Maximum wire-allowed `wait_seconds` for `poll_job` and inline waits (`DD-34-2`, `DD-56-1`).
pub const MAX_POLL_WAIT_SECONDS: u64 = 180;

/// Internal poll granularity in milliseconds for server-side waits (`DD-56-1`, `<200ms` wakeup).
pub const POLL_STEP_MILLIS: u64 = 100;

/// Best-effort MCP `notifications/progress` heartbeat interval in seconds (`DD-56-1`).
pub const PROGRESS_HEARTBEAT_INTERVAL_SECS: u64 = 15;

/// Default & maximum PNG screenshot attachment limits for `poll_job` (`DD-39-3`).
pub const DEFAULT_POLL_MAX_SCREENSHOTS: usize = 4;
pub const MAX_POLL_SCREENSHOTS_LIMIT: usize = 10;
pub const MAX_SINGLE_SCREENSHOT_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_TOTAL_SCREENSHOT_BYTES: u64 = 8 * 1024 * 1024;
const PNG_MAGIC_HEADER: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn default_true() -> bool {
    true
}

fn default_inspect_tail() -> usize {
    50
}

fn default_poll_tail() -> usize {
    40
}

fn default_max_screenshots() -> usize {
    DEFAULT_POLL_MAX_SCREENSHOTS
}

fn default_stop_reason() -> String {
    "user_requested".to_owned()
}

/// Wire runtime enum matching `contracts/mcp-tools.schema.json` 1:1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireRuntimeKind {
    Tauri,
    Electron,
    Web,
    BackendService,
    Cli,
}

impl From<WireRuntimeKind> for AppRuntimeKind {
    fn from(value: WireRuntimeKind) -> Self {
        match value {
            WireRuntimeKind::Tauri => AppRuntimeKind::Tauri,
            WireRuntimeKind::Electron => AppRuntimeKind::Electron,
            WireRuntimeKind::Web => AppRuntimeKind::Web,
            WireRuntimeKind::BackendService => AppRuntimeKind::BackendService,
            WireRuntimeKind::Cli => AppRuntimeKind::Cli,
        }
    }
}

/// Wire coder engine enum matching `contracts/mcp-tools.schema.json` strictly (`agy | claude | codex`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WireCoderEngine {
    #[default]
    Agy,
    Claude,
    Codex,
}

impl From<WireCoderEngine> for CoderEngineKind {
    fn from(value: WireCoderEngine) -> Self {
        match value {
            WireCoderEngine::Agy => CoderEngineKind::Agy,
            WireCoderEngine::Claude => CoderEngineKind::Claude,
            WireCoderEngine::Codex => CoderEngineKind::Codex,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspacePrepareArgs {
    pub repo: String,
    pub issue_number: u64,
    pub branch: String,
    #[serde(default = "default_true")]
    pub install_deps: bool,
    #[serde(default)]
    pub update_lockfile: bool,
    #[serde(default)]
    pub push_lockfile: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceInspectArgs {
    pub repo: String,
    pub issue_number: Option<u64>,
    pub log_relpath: Option<String>,
    #[serde(default = "default_inspect_tail")]
    pub tail_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceCleanupArgs {
    pub repo: String,
    pub issue_number: u64,
    #[serde(default = "default_true")]
    pub sync_main: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunIntegrationProbeArgs {
    pub repo: String,
    pub issue_number: u64,
    pub runtime_kind: WireRuntimeKind,
    #[serde(default)]
    pub routes_or_scenarios: Vec<String>,
    #[serde(default)]
    pub headless: Option<bool>,
    #[serde(default)]
    pub instances: Option<u8>,
    #[serde(default)]
    pub steps: Vec<ProbeActionStep>,
    #[serde(default = "default_true")]
    pub capture_screenshots: bool,
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default = "default_poll_tail")]
    pub tail_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DispatchAgyQaArgs {
    pub repo: String,
    #[serde(default)]
    pub issue_number: Option<u64>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default = "default_true")]
    pub install_deps: bool,
    pub test_playbook: String,
    #[serde(default)]
    pub model_hint: Option<String>,
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default = "default_poll_tail")]
    pub tail_lines: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DispatchLocalGeminiGuiArgs {
    pub repo: String,
    pub issue_number: u64,
    pub test_playbook: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DispatchCoderJobArgs {
    pub repo: String,
    pub issue_number: u64,
    pub spec_path: String,
    pub allowed_paths: Vec<String>,
    pub instruction: String,
    #[serde(default)]
    pub engine: WireCoderEngine,
    #[serde(default)]
    pub model_hint: Option<String>,
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default = "default_poll_tail")]
    pub tail_lines: usize,
    #[serde(default)]
    pub auto_run_cli_probe: bool,
    #[serde(default)]
    pub cli_probe_scenarios: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PollJobArgs {
    pub job_id: String,
    #[serde(default = "default_poll_tail")]
    pub tail_lines: usize,
    #[serde(default)]
    pub wait_seconds: u64,
    #[serde(default)]
    pub include_screenshots: bool,
    #[serde(default = "default_max_screenshots")]
    pub max_screenshots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StopJobArgs {
    pub job_id: String,
    #[serde(default = "default_stop_reason")]
    pub reason: String,
}

/// Build explicit MCP `ToolAnnotations` with all four boolean hint fields serialized (`DD-73-01`).
pub(crate) fn build_annotations(
    title: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
) -> rmcp::model::ToolAnnotations {
    serde_json::from_value(serde_json::json!({
        "title": title,
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": open_world,
    }))
    .expect("static ToolAnnotations JSON must deserialize cleanly")
}

fn schema_object(value: Value) -> Arc<JsonObject> {
    let map = value
        .as_object()
        .cloned()
        .expect("static MCP tool schema must be a JSON object");
    Arc::new(map)
}

/// Build the 9 standard three-channel MCP tool definitions aligned 1:1 with
/// `contracts/mcp-tools.schema.json`.
pub fn build_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("workspace_prepare"),
            Cow::Borrowed("Create or reuse an isolated sibling git worktree for an issue, optionally sync and push allowlisted dependency lockfiles on the feature branch (update_lockfile / push_lockfile, default false), install frozen dependencies, and verify pre-coding readiness (0 AI tokens)."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name." },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "branch": { "type": "string", "description": "Target feature branch name." },
                    "install_deps": { "type": "boolean", "default": true },
                    "update_lockfile": {
                        "type": "boolean",
                        "default": false,
                        "description": "Explicit opt-in (0 AI tokens): regenerate out-of-date lockfiles via allowlisted package managers, verify git diff touches only root lockfiles, and commit on the feature branch."
                    },
                    "push_lockfile": {
                        "type": "boolean",
                        "default": false,
                        "description": "Explicit opt-in (requires update_lockfile=true): push the verified lockfile-only commit to origin/<branch> (never main/master)."
                    }
                },
                "required": ["repo", "issue_number", "branch"]
            })),
        )
        .with_annotations(build_annotations(
            "Prepare Issue Worktree",
            false,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("workspace_inspect"),
            Cow::Borrowed("Read-only inspection of local worktrees, git diff summary, or specific local log files."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "log_relpath": { "type": "string", "description": "Optional relative log path inside the worktree." },
                    "tail_lines": { "type": "integer", "default": 50, "maximum": 200 }
                },
                "required": ["repo"]
            })),
        )
        .with_annotations(build_annotations(
            "Inspect Workspace",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("workspace_cleanup"),
            Cow::Borrowed("Reclaim an already-merged isolated issue worktree cache directory and fast-forward local main."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "sync_main": { "type": "boolean", "default": true }
                },
                "required": ["repo", "issue_number"]
            })),
        )
        .with_annotations(build_annotations(
            "Sync & Reclaim Merged Worktree",
            false,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("run_integration_probe"),
            Cow::Borrowed("Asynchronously run 0-Agy-token verification in the issue worktree: Stage 4a CLI test/build gates (runtime_kind='cli') or Stage 4b real application hosts (Tauri 2 loopback driver, Electron + CDP, Web, Backend) with optional visible foreground mode (headless=false), dual-instance peers (instances=1..=2), and interactive action steps, collecting logs, error assertions, and screenshots. Returns job_id immediately when wait_seconds=0, or waits up to wait_seconds (0..=180) and returns the JobSnapshot JSON directly."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "runtime_kind": { "type": "string", "enum": ["tauri", "electron", "web", "backend_service", "cli"] },
                    "routes_or_scenarios": { "type": "array", "items": { "type": "string" } },
                    "headless": { "type": "boolean", "description": "Optional foreground visibility override. Defaults to false (visible hardware-GPU desktop window) for tauri/electron and true for web." },
                    "instances": { "type": "integer", "minimum": 1, "maximum": 2, "default": 1, "description": "Number of isolated peer instances to launch (1..=2; supported on tauri/electron/web)." },
                    "steps": {
                        "type": "array",
                        "maxItems": 64,
                        "description": "Optional sequential interactive action steps (tauri/electron/web runtimes only).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": {
                                    "type": "string",
                                    "enum": ["navigate", "wait_for", "click", "dblclick", "hover", "drag", "fill", "press_key", "assert_visible", "assert_text", "assert_eval", "switch_window", "sleep_ms", "screenshot"]
                                },
                                "route": { "type": "string", "description": "Loopback route or URL for action='navigate'." },
                                "selector": { "type": "string", "description": "CSS selector for wait_for/click/dblclick/hover/drag/fill/press_key/assert_visible/assert_text/assert_eval." },
                                "value": { "type": "string", "description": "Input text for fill, key name for press_key, expected substring for assert_text, JS predicate expression for assert_eval, or target window label/title for switch_window." },
                                "dx": { "type": "number", "minimum": -10000, "maximum": 10000, "description": "Horizontal drag delta in pixels for action='drag' (-10000..=10000)." },
                                "dy": { "type": "number", "minimum": -10000, "maximum": 10000, "description": "Vertical drag delta in pixels for action='drag' (-10000..=10000)." },
                                "steps_count": { "type": "integer", "minimum": 1, "maximum": 120, "description": "Optional interpolation frames for action='drag' (1..=120, default 12)." },
                                "duration_ms": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "Optional gesture duration in ms for action='hover' (default 300) or action='drag' (default 240)." },
                                "instance": { "type": "integer", "minimum": 0, "maximum": 1, "description": "Optional 0-based target instance index when instances=2 (default 0)." },
                                "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 60000, "description": "Optional per-step timeout in ms (default 5000; sleep_ms max 30000)." },
                                "label": { "type": "string", "description": "Optional [A-Za-z0-9_-]{1,32} suffix for action='screenshot'." }
                            },
                            "required": ["action"]
                        }
                    },
                    "capture_screenshots": { "type": "boolean", "default": true },
                    "wait_seconds": {
                        "type": "integer",
                        "default": 0,
                        "minimum": 0,
                        "maximum": 180,
                        "description": "Optional inline wait duration in seconds (0..=180, clamped server-side by SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS). When 0, returns job_id immediately; when > 0, waits and returns JobSnapshot JSON."
                    },
                    "tail_lines": {
                        "type": "integer",
                        "default": 40,
                        "minimum": 0,
                        "maximum": 200,
                        "description": "Maximum log tail lines included when wait_seconds > 0 (0..=200)."
                    }
                },
                "required": ["repo", "issue_number", "runtime_kind"]
            })),
        )
        .with_annotations(build_annotations(
            "Run Integration Probe",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("dispatch_agy_qa"),
            Cow::Borrowed("Delegate live foreground application launch, interactive QA walkthrough, macOS screenshot capture, and structured bug/verification reporting directly to local Mac Antigravity (`agy`) inside an isolated read-only worktree—without requiring `dplan` frozen specs or target-repo code modifications first. Captured PNG screenshots can be retrieved inline via `poll_job(include_screenshots=true)`."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name." },
                    "issue_number": { "type": "integer", "minimum": 1, "description": "Optional target issue worktree slot. When omitted, auto-prepares an isolated QA worktree (issue slot 999999) from the remote default branch or 'branch'." },
                    "branch": { "type": "string", "description": "Optional git branch to prepare/checkout for QA (defaults to 'qa/splitflow-live-verify' when issue_number is omitted)." },
                    "install_deps": { "type": "boolean", "default": true, "description": "Whether to install frozen lockfile dependencies when auto-preparing the QA worktree." },
                    "test_playbook": { "type": "string", "description": "Step-by-step live app launch, UI/audio walkthrough, and bug-hunting instructions for local Mac Antigravity." },
                    "model_hint": { "type": "string", "description": "Optional per-job model override (e.g. 'gemini-4-neon-high'). When omitted, uses SPLITFLOW_AGY_MODEL_CHAIN with persistent 429 cooldown ledger and fallback." },
                    "wait_seconds": {
                        "type": "integer",
                        "default": 0,
                        "minimum": 0,
                        "maximum": 180,
                        "description": "Optional inline wait duration in seconds (0..=180, clamped server-side by SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS)."
                    },
                    "tail_lines": {
                        "type": "integer",
                        "default": 40,
                        "minimum": 0,
                        "maximum": 200,
                        "description": "Maximum log tail lines included when wait_seconds > 0 (0..=200)."
                    }
                },
                "required": ["repo", "test_playbook"]
            })),
        )
        .with_annotations(build_annotations(
            "Dispatch Live QA",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("dispatch_local_gemini_gui"),
            Cow::Borrowed("Optional GUI bridge: dispatch an exploratory integration/UI verification prompt to the local Gemini for macOS app and watch for its structured report file. Returns job_id immediately."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "test_playbook": { "type": "string", "description": "Step-by-step UI verification instructions for local Gemini.app." }
                },
                "required": ["repo", "issue_number", "test_playbook"]
            })),
        )
        .with_annotations(build_annotations(
            "Dispatch macOS GUI Playbook",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("dispatch_coder_job"),
            Cow::Borrowed("Asynchronously invoke the headless coding engine (default: Antigravity `agy -p`) inside the isolated issue worktree to author code and unit-test files only (full test suites and builds belong in run_integration_probe). Requires a frozen spec and explicit allowed_paths. Returns job_id immediately when wait_seconds=0, or waits up to wait_seconds (0..=180) with optional Stage 4a CLI probe chaining (auto_run_cli_probe) and returns JobSnapshot JSON directly."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "spec_path": { "type": "string", "description": "Relative path to the approved design/spec document inside the worktree." },
                    "allowed_paths": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "Strict relative file/directory prefixes the coding agent is permitted to modify."
                    },
                    "instruction": { "type": "string", "description": "Concise deterministic implementation or targeted hotfix instruction." },
                    "engine": { "type": "string", "enum": ["agy", "claude", "codex"], "default": "agy" },
                    "model_hint": {
                        "type": "string",
                        "description": "Optional per-job model override (e.g. 'claude-opus-5-5-high' or 'gemini-4-neon-high'). When omitted on agy, uses SPLITFLOW_AGY_MODEL_CHAIN with quota preflight and 429 fallback."
                    },
                    "wait_seconds": {
                        "type": "integer",
                        "default": 0,
                        "minimum": 0,
                        "maximum": 180,
                        "description": "Optional inline wait duration in seconds (0..=180, clamped server-side by SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS). When 0, returns job_id immediately; when > 0, waits and returns JobSnapshot JSON."
                    },
                    "tail_lines": {
                        "type": "integer",
                        "default": 40,
                        "minimum": 0,
                        "maximum": 200,
                        "description": "Maximum log tail lines included when wait_seconds > 0 (0..=200)."
                    },
                    "auto_run_cli_probe": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true (requires wait_seconds >= 1), automatically chains a Stage 4a CLI probe if the coder job finishes SUCCEEDED within the shared wait_seconds budget."
                    },
                    "cli_probe_scenarios": {
                        "type": "array",
                        "items": { "type": "string" },
                        "default": [],
                        "description": "Optional named CLI probe scenarios forwarded to routes_or_scenarios when auto_run_cli_probe=true."
                    }
                },
                "required": ["repo", "issue_number", "spec_path", "allowed_paths", "instruction"]
            })),
        )
        .with_annotations(build_annotations(
            "Dispatch Focused Coder Job",
            false,
            false,
            false,
            false,
        )),
        Tool::new(
            Cow::Borrowed("poll_job"),
            Cow::Borrowed("Poll the current status, modified files, error assertions, screenshots (optionally attached inline as MCP ImageContent on terminal snapshots), and log tail of an asynchronous coding or verification job."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "tail_lines": { "type": "integer", "default": 40, "maximum": 200 },
                    "wait_seconds": {
                        "type": "integer",
                        "default": 0,
                        "minimum": 0,
                        "maximum": 180,
                        "description": "Optional server-side long-poll duration in seconds (0..=180, clamped server-side by SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS) with MCP progress heartbeats every 15s before returning if the job is still QUEUED or RUNNING."
                    },
                    "include_screenshots": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true and the job has reached a terminal state, attach validated PNG screenshots inline as MCP ImageContent blocks."
                    },
                    "max_screenshots": {
                        "type": "integer",
                        "default": 4,
                        "minimum": 1,
                        "maximum": 10,
                        "description": "Maximum number of PNG ImageContent blocks to attach when include_screenshots=true (1..=10)."
                    }
                },
                "required": ["job_id"]
            })),
        )
        .with_annotations(build_annotations(
            "Poll Job Snapshot",
            true,
            false,
            true,
            false,
        )),
        Tool::new(
            Cow::Borrowed("stop_job"),
            Cow::Borrowed("Immediately terminate a running or runaway background job process group to conserve coding tokens and clean up spawned local servers."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "reason": { "type": "string", "default": "user_requested" }
                },
                "required": ["job_id"]
            })),
        )
        .with_annotations(build_annotations(
            "Stop Active Job",
            false,
            false,
            true,
            false,
        )),
    ]
}

#[derive(Clone)]
struct ProgressReporter {
    peer: Peer<RoleServer>,
    token: Option<ProgressToken>,
}

impl ProgressReporter {
    fn from_context(context: &RequestContext<RoleServer>) -> Self {
        Self {
            peer: context.peer.clone(),
            token: context.meta.get_progress_token(),
        }
    }

    fn has_token(&self) -> bool {
        self.token.is_some()
    }

    async fn report(&self, progress: f64, total: Option<f64>, message: impl Into<String>) {
        let Some(token) = self.token.clone() else {
            return;
        };
        let mut param = ProgressNotificationParam::new(token, progress).with_message(message);
        if let Some(total) = total {
            param = param.with_total(total);
        }
        if let Err(err) = self.peer.notify_progress(param).await {
            tracing::debug!(
                error = %err,
                "ignoring best-effort MCP notifications/progress delivery error"
            );
        }
    }
}

/// RMCP `ServerHandler` implementation exposing the 9 core SplitFlow three-channel tools
/// and (when enabled) the 10 built-in slim `gh_*` GitHub control-plane tools.
#[derive(Clone)]
pub struct SplitFlowMcpHandler {
    state: Arc<GatewayState>,
    tools: Arc<Vec<Tool>>,
}

impl SplitFlowMcpHandler {
    pub fn new(state: Arc<GatewayState>) -> Self {
        let mut tools = build_tool_definitions();
        if state.config.enable_builtin_github_tools
            || state.adapters.github_control_plane.is_some()
        {
            tools.extend(build_github_tool_definitions());
        }
        if state.config.enable_railway_tools || state.adapters.railway_ops.is_some() {
            tools.extend(build_railway_tool_definitions());
        }
        if state.config.enable_livekit_tools || state.adapters.livekit_ops.is_some() {
            tools.extend(build_livekit_tool_definitions());
        }
        Self {
            state,
            tools: Arc::new(tools),
        }
    }

    /// Clamp a non-zero wire `wait_seconds` (`0..=180`) to `config.mcp_max_inline_wait_seconds`
    /// (`DD-62-4`) so MCP RPCs return before Cloud Gemini's ~45s gateway deadline.
    fn clamp_effective_wait(&self, requested_wait_seconds: u64) -> (u64, bool) {
        let cap = self.state.config.mcp_max_inline_wait_seconds;
        if requested_wait_seconds > cap {
            (cap, true)
        } else {
            (requested_wait_seconds, false)
        }
    }

    async fn wait_for_job_snapshot_until(
        &self,
        job_id: &str,
        tail_lines: usize,
        deadline: Option<tokio::time::Instant>,
        total_wait_seconds: Option<f64>,
        progress: &ProgressReporter,
        label: &str,
    ) -> Result<JobSnapshot, SplitFlowError> {
        let mut snapshot = self
            .state
            .adapters
            .job_supervisor
            .poll(job_id, tail_lines)
            .await?;

        if let Some(deadline) = deadline {
            if !is_terminal_status(snapshot.status) {
                let wait_started = tokio::time::Instant::now();
                let heartbeat_interval = Duration::from_secs(PROGRESS_HEARTBEAT_INTERVAL_SECS);
                let mut next_heartbeat = wait_started + heartbeat_interval;

                while tokio::time::Instant::now() < deadline {
                    let now = tokio::time::Instant::now();
                    let remaining = deadline.saturating_duration_since(now);
                    if remaining.is_zero() {
                        break;
                    }
                    let step = std::cmp::min(Duration::from_millis(POLL_STEP_MILLIS), remaining);
                    tokio::time::sleep(step).await;

                    snapshot = self
                        .state
                        .adapters
                        .job_supervisor
                        .poll(job_id, tail_lines)
                        .await?;
                    if is_terminal_status(snapshot.status) {
                        break;
                    }

                    let after_poll = tokio::time::Instant::now();
                    if after_poll >= next_heartbeat {
                        let elapsed_secs = after_poll.duration_since(wait_started).as_secs_f64();
                        progress
                            .report(
                                elapsed_secs,
                                total_wait_seconds,
                                format!(
                                    "{label} {job_id} status={:?} ({:.0}s elapsed)",
                                    snapshot.status, elapsed_secs
                                ),
                            )
                            .await;
                        next_heartbeat = after_poll + heartbeat_interval;
                    }
                }
            }
        }

        if is_terminal_status(snapshot.status) {
            self.state.untrack_active_job(job_id);
        }

        Ok(snapshot)
    }

    async fn dispatch_tool(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let raw_args = Value::Object(arguments.unwrap_or_default());
        let progress = ProgressReporter::from_context(&context);

        match name {
            "workspace_prepare" => {
                let args: WorkspacePrepareArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;
                require_nonempty(&args.branch, "branch")?;
                if args.push_lockfile && !args.update_lockfile {
                    return Err(ErrorData::invalid_params(
                        "parameter 'push_lockfile=true' requires 'update_lockfile=true'",
                        None,
                    ));
                }

                match self
                    .state
                    .adapters
                    .workspace_manager
                    .prepare_with_lockfile_sync(
                        &args.repo,
                        args.issue_number,
                        &args.branch,
                        args.install_deps,
                        args.update_lockfile,
                        args.push_lockfile,
                    )
                    .await
                {
                    Ok(outcome) => {
                        self.state.record_prepared_worktree(outcome.worktree.clone());
                        ok_json(&outcome)
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "workspace_inspect" => {
                let args: WorkspaceInspectArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                if let Some(issue) = args.issue_number {
                    require_issue_number(issue)?;
                }
                require_tail_lines(args.tail_lines)?;

                match self
                    .state
                    .adapters
                    .workspace_manager
                    .inspect(
                        &args.repo,
                        args.issue_number,
                        args.log_relpath.as_deref(),
                        args.tail_lines,
                    )
                    .await
                {
                    Ok(inspection) => ok_json(&inspection),
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "workspace_cleanup" => {
                let args: WorkspaceCleanupArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;

                match self
                    .state
                    .adapters
                    .workspace_manager
                    .cleanup(&args.repo, args.issue_number, args.sync_main)
                    .await
                {
                    Ok(payload) => {
                        self.state
                            .remove_prepared_worktree(&args.repo, args.issue_number);
                        ok_json(&payload)
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "run_integration_probe" => {
                let args: RunIntegrationProbeArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;
                require_wait_seconds(args.wait_seconds)?;
                require_tail_lines(args.tail_lines)?;

                let runtime_kind: AppRuntimeKind = args.runtime_kind.into();
                if let Err(err) = splitflow_verifier_cdp::validate_probe_steps_with_instances(
                    runtime_kind,
                    &args.steps,
                    args.instances,
                ) {
                    return Err(ErrorData::invalid_params(err.to_string(), None));
                }

                let worktree = match self.state.get_prepared_worktree(&args.repo, args.issue_number)
                {
                    Ok(wt) => wt,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                let spec = IntegrationProbeSpec {
                    worktree,
                    runtime_kind,
                    start_command: None,
                    target_url_or_entry: None,
                    routes_or_scenarios: args.routes_or_scenarios,
                    steps: args.steps,
                    headless: args.headless,
                    instances: args.instances,
                    capture_screenshots: args.capture_screenshots,
                    fail_on_console_error: true,
                    timeout_seconds: self.state.config.probe_timeout_seconds,
                };

                match self.state.adapters.probe_verifier.dispatch_probe(spec).await {
                    Ok(job_id) => {
                        self.state.track_active_job_for_worktree(
                            job_id.clone(),
                            args.repo.clone(),
                            args.issue_number,
                        );
                        if args.wait_seconds == 0 {
                            ok_json(&json!({
                                "job_id": job_id,
                                "verifier": self.state.adapters.probe_verifier.verifier_name(),
                                "status": "QUEUED"
                            }))
                        } else {
                            let (effective_wait, clamped) =
                                self.clamp_effective_wait(args.wait_seconds);
                            let deadline = tokio::time::Instant::now()
                                + Duration::from_secs(effective_wait);
                            match self
                                .wait_for_job_snapshot_until(
                                    &job_id,
                                    args.tail_lines,
                                    Some(deadline),
                                    Some(effective_wait as f64),
                                    &progress,
                                    "probe",
                                )
                                .await
                            {
                                Ok(mut snapshot) => {
                                    if clamped {
                                        snapshot.metadata.insert(
                                            "wait_clamped_to_seconds".into(),
                                            json!(effective_wait),
                                        );
                                    }
                                    ok_json(&snapshot)
                                }
                                Err(err) => Ok(domain_error_result(err)),
                            }
                        }
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "dispatch_agy_qa" => {
                let args: DispatchAgyQaArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                if let Some(issue) = args.issue_number {
                    require_issue_number(issue)?;
                }
                if let Some(ref raw_branch) = args.branch {
                    if let Err(GitHubToolError::InvalidParams(msg)) =
                        validate_git_ref_or_branch(raw_branch, "branch")
                    {
                        return Err(ErrorData::invalid_params(msg, None));
                    }
                }
                require_nonempty(&args.test_playbook, "test_playbook")?;
                if args.test_playbook.contains('\0') {
                    return Err(ErrorData::invalid_params(
                        "parameter 'test_playbook' must not contain NUL bytes",
                        None,
                    ));
                }
                if let Some(ref model_hint) = args.model_hint {
                    if let Err(err) =
                        splitflow_coder::validate_hint_token(model_hint, "model_hint")
                    {
                        return Err(ErrorData::invalid_params(err.to_string(), None));
                    }
                }
                require_wait_seconds(args.wait_seconds)?;
                require_tail_lines(args.tail_lines)?;

                let Some(ref qa_verifier) = self.state.adapters.agy_qa_verifier else {
                    return Ok(domain_error_result(SplitFlowError::Unsupported(
                        "local Antigravity live QA verifier is not registered in this gateway"
                            .into(),
                    )));
                };

                let effective_issue = args.issue_number.unwrap_or(DEFAULT_QA_WORKTREE_ISSUE_NUMBER);
                let repo_lock = self.state.qa_repo_mutex(&args.repo);
                let _repo_guard = repo_lock.lock().await;

                // Fail-Closed if another non-terminal job is actively using this `(repo, issue)` worktree (`DD-62-1`).
                for tracked_id in self.state.active_jobs_for_worktree(&args.repo, effective_issue) {
                    match self.state.adapters.job_supervisor.poll(&tracked_id, 0).await {
                        Ok(snap) if is_terminal_status(snap.status) => {
                            self.state.untrack_active_job(&tracked_id);
                        }
                        Ok(_) => {
                            return Ok(domain_error_result(SplitFlowError::Worktree(format!(
                                "cannot mutate/reuse worktree repo='{}' issue={effective_issue} while job '{tracked_id}' is still running",
                                args.repo
                            ))));
                        }
                        Err(SplitFlowError::JobNotFound(_)) => {
                            self.state.untrack_active_job(&tracked_id);
                        }
                        Err(err) => return Ok(domain_error_result(err)),
                    }
                }

                let qa_ws = self.state.adapters.qa_workspace_manager();
                let worktree = match (args.issue_number, args.branch.as_deref()) {
                    (Some(issue), Some(branch)) => {
                        match qa_ws
                            .prepare(&args.repo, issue, branch, args.install_deps)
                            .await
                        {
                            Ok(wt) => {
                                self.state.record_prepared_worktree(wt.clone());
                                wt
                            }
                            Err(err) => return Ok(domain_error_result(err)),
                        }
                    }
                    (Some(issue), None) => {
                        match self.state.get_prepared_worktree(&args.repo, issue) {
                            Ok(wt) => wt,
                            Err(err) => return Ok(domain_error_result(err)),
                        }
                    }
                    (None, maybe_branch) => {
                        // Always prepare slot 999999 on dedicated `DEFAULT_QA_BRANCH` (`DD-62-1`),
                        // then deterministically align/fast-forward to the requested remote branch.
                        match qa_ws
                            .prepare(
                                &args.repo,
                                DEFAULT_QA_WORKTREE_ISSUE_NUMBER,
                                DEFAULT_QA_BRANCH,
                                args.install_deps,
                            )
                            .await
                        {
                            Ok(mut wt) => {
                                if wt.worktree_path.join(".git").exists() {
                                    match align_qa_worktree_to_remote(
                                        &wt.worktree_path,
                                        &wt.head_commit,
                                        maybe_branch,
                                    )
                                    .await
                                    {
                                        Ok(Some(new_sha)) => {
                                            wt.head_commit = new_sha.clone();
                                            wt.base_commit = new_sha;
                                            if args.install_deps {
                                                match qa_ws
                                                    .prepare(
                                                        &args.repo,
                                                        DEFAULT_QA_WORKTREE_ISSUE_NUMBER,
                                                        DEFAULT_QA_BRANCH,
                                                        true,
                                                    )
                                                    .await
                                                {
                                                    Ok(synced) => wt = synced,
                                                    Err(err) => {
                                                        return Ok(domain_error_result(err))
                                                    }
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(err) => return Ok(domain_error_result(err)),
                                    }
                                }
                                self.state.record_prepared_worktree(wt.clone());
                                wt
                            }
                            Err(err) => return Ok(domain_error_result(err)),
                        }
                    }
                };

                let spec = AgyQaSpec {
                    worktree,
                    test_playbook: args.test_playbook,
                    model_hint: args.model_hint,
                    timeout_seconds: self
                        .state
                        .config
                        .coder_max_runtime_seconds
                        .max(self.state.config.probe_timeout_seconds),
                };

                match qa_verifier.dispatch_agy_qa(spec).await {
                    Ok(job_id) => {
                        self.state.track_active_job_for_worktree(
                            job_id.clone(),
                            args.repo.clone(),
                            effective_issue,
                        );
                        drop(_repo_guard);
                        if args.wait_seconds == 0 {
                            ok_json(&json!({
                                "job_id": job_id,
                                "verifier": qa_verifier.verifier_name(),
                                "status": "QUEUED"
                            }))
                        } else {
                            let (effective_wait, clamped) =
                                self.clamp_effective_wait(args.wait_seconds);
                            let deadline = tokio::time::Instant::now()
                                + Duration::from_secs(effective_wait);
                            match self
                                .wait_for_job_snapshot_until(
                                    &job_id,
                                    args.tail_lines,
                                    Some(deadline),
                                    Some(effective_wait as f64),
                                    &progress,
                                    "agy_qa",
                                )
                                .await
                            {
                                Ok(mut snapshot) => {
                                    if clamped {
                                        snapshot.metadata.insert(
                                            "wait_clamped_to_seconds".into(),
                                            json!(effective_wait),
                                        );
                                    }
                                    ok_json(&snapshot)
                                }
                                Err(err) => Ok(domain_error_result(err)),
                            }
                        }
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "dispatch_local_gemini_gui" => {
                let args: DispatchLocalGeminiGuiArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;
                require_nonempty(&args.test_playbook, "test_playbook")?;

                if !self.state.config.enable_macos_gemini_bridge {
                    return Ok(domain_error_result(SplitFlowError::Unsupported(
                        "macos gemini gui bridge is disabled (SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE=false)"
                            .into(),
                    )));
                }

                let worktree = match self.state.get_prepared_worktree(&args.repo, args.issue_number)
                {
                    Ok(wt) => wt,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                let spec = GuiPlaybookSpec {
                    worktree,
                    test_playbook: args.test_playbook,
                    report_relpath: format!(".splitflow/gui-report-issue-{}.json", args.issue_number),
                    timeout_seconds: self.state.config.probe_timeout_seconds,
                };

                match self
                    .state
                    .adapters
                    .gui_verifier
                    .dispatch_gui_playbook(spec)
                    .await
                {
                    Ok(job_id) => {
                        self.state.track_active_job_for_worktree(
                            job_id.clone(),
                            args.repo.clone(),
                            args.issue_number,
                        );
                        ok_json(&json!({
                            "job_id": job_id,
                            "verifier": self.state.adapters.gui_verifier.verifier_name(),
                            "status": "QUEUED"
                        }))
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "dispatch_coder_job" => {
                let args: DispatchCoderJobArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;
                require_wait_seconds(args.wait_seconds)?;
                require_tail_lines(args.tail_lines)?;
                if args.auto_run_cli_probe && args.wait_seconds == 0 {
                    return Err(ErrorData::invalid_params(
                        "parameter 'auto_run_cli_probe=true' requires 'wait_seconds' >= 1",
                        None,
                    ));
                }

                let engine_kind: CoderEngineKind = args.engine.into();

                if let Some(ref model_hint) = args.model_hint {
                    if let Err(err) =
                        splitflow_coder::validate_hint_token(model_hint, "model_hint")
                    {
                        return Err(ErrorData::invalid_params(err.to_string(), None));
                    }
                }

                let placeholder_spec = CoderTaskSpec {
                    worktree: WorktreeContext {
                        repo_name: args.repo.clone(),
                        issue_number: args.issue_number,
                        branch_name: String::new(),
                        worktree_path: PathBuf::new(),
                        base_commit: String::new(),
                        head_commit: String::new(),
                    },
                    spec_path: args.spec_path.clone(),
                    allowed_paths: args.allowed_paths.clone(),
                    instruction: args.instruction.clone(),
                    test_commands: Vec::new(),
                    engine: engine_kind,
                    model_hint: args.model_hint,
                    effort_hint: None,
                    max_runtime_seconds: self.state.config.coder_max_runtime_seconds,
                };
                if let Err(SplitFlowError::ContractViolation(msg)) =
                    placeholder_spec.validate_contract()
                {
                    return Err(ErrorData::invalid_params(msg, None));
                }

                if engine_kind == CoderEngineKind::Codex && !self.state.config.enable_codex_engine {
                    return Ok(domain_error_result(SplitFlowError::Unsupported(
                        "codex engine is disabled by default (no remaining quota; set SPLITFLOW_ENABLE_CODEX_ENGINE=true to re-enable); use engine='agy'".into(),
                    )));
                }

                let worktree = match self.state.get_prepared_worktree(&args.repo, args.issue_number)
                {
                    Ok(wt) => wt,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                let Some(adapter) = self.state.adapters.coder_engine(engine_kind) else {
                    return Ok(domain_error_result(SplitFlowError::Unsupported(format!(
                        "coder engine '{engine_kind:?}' is not registered in this gateway"
                    ))));
                };

                let worktree_for_probe = worktree.clone();
                let spec = CoderTaskSpec {
                    worktree,
                    ..placeholder_spec
                };

                match adapter.dispatch_coding(spec).await {
                    Ok(job_id) => {
                        self.state.track_active_job_for_worktree(
                            job_id.clone(),
                            args.repo.clone(),
                            args.issue_number,
                        );
                        if args.wait_seconds == 0 {
                            return ok_json(&json!({
                                "job_id": job_id,
                                "engine": engine_kind,
                                "status": "QUEUED"
                            }));
                        }

                        let (effective_wait, clamped) =
                            self.clamp_effective_wait(args.wait_seconds);
                        let deadline =
                            tokio::time::Instant::now() + Duration::from_secs(effective_wait);
                        let total_wait = Some(effective_wait as f64);
                        let mut coder_snapshot = match self
                            .wait_for_job_snapshot_until(
                                &job_id,
                                args.tail_lines,
                                Some(deadline),
                                total_wait,
                                &progress,
                                "coder",
                            )
                            .await
                        {
                            Ok(snap) => snap,
                            Err(err) => return Ok(domain_error_result(err)),
                        };

                        if clamped {
                            coder_snapshot.metadata.insert(
                                "wait_clamped_to_seconds".into(),
                                json!(effective_wait),
                            );
                        }

                        if args.auto_run_cli_probe {
                            match coder_snapshot.status {
                                JobStatus::Succeeded => {
                                    let probe_spec = IntegrationProbeSpec {
                                        worktree: worktree_for_probe,
                                        runtime_kind: AppRuntimeKind::Cli,
                                        start_command: None,
                                        target_url_or_entry: None,
                                        routes_or_scenarios: args.cli_probe_scenarios,
                                        steps: Vec::new(),
                                        headless: None,
                                        instances: None,
                                        capture_screenshots: false,
                                        fail_on_console_error: true,
                                        timeout_seconds: self.state.config.probe_timeout_seconds,
                                    };
                                    match self
                                        .state
                                        .adapters
                                        .probe_verifier
                                        .dispatch_probe(probe_spec)
                                        .await
                                    {
                                        Ok(probe_job_id) => {
                                            self.state.track_active_job_for_worktree(
                                                probe_job_id.clone(),
                                                args.repo.clone(),
                                                args.issue_number,
                                            );
                                            coder_snapshot.metadata.insert(
                                                "cli_probe_triggered".into(),
                                                json!(true),
                                            );
                                            coder_snapshot.metadata.insert(
                                                "cli_probe_job_id".into(),
                                                json!(probe_job_id),
                                            );
                                            match self
                                                .wait_for_job_snapshot_until(
                                                    &probe_job_id,
                                                    args.tail_lines,
                                                    Some(deadline),
                                                    total_wait,
                                                    &progress,
                                                    "cli_probe",
                                                )
                                                .await
                                            {
                                                Ok(probe_snapshot) => {
                                                    match serde_json::to_value(&probe_snapshot) {
                                                        Ok(val) => {
                                                            coder_snapshot.metadata.insert(
                                                                "cli_probe_snapshot".into(),
                                                                val,
                                                            );
                                                        }
                                                        Err(err) => {
                                                            coder_snapshot.metadata.insert(
                                                                "cli_probe_error".into(),
                                                                json!(format!(
                                                                    "failed to serialize cli_probe_snapshot: {err}"
                                                                )),
                                                            );
                                                        }
                                                    }
                                                }
                                                Err(err) => {
                                                    coder_snapshot.metadata.insert(
                                                        "cli_probe_error".into(),
                                                        json!(err.to_string()),
                                                    );
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            coder_snapshot.metadata.insert(
                                                "cli_probe_triggered".into(),
                                                json!(false),
                                            );
                                            coder_snapshot.metadata.insert(
                                                "cli_probe_error".into(),
                                                json!(err.to_string()),
                                            );
                                        }
                                    }
                                }
                                JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut => {
                                    coder_snapshot
                                        .metadata
                                        .insert("cli_probe_triggered".into(), json!(false));
                                    coder_snapshot.metadata.insert(
                                        "cli_probe_skipped_reason".into(),
                                        json!("coder_job_not_succeeded"),
                                    );
                                }
                                JobStatus::Queued | JobStatus::Running => {
                                    coder_snapshot
                                        .metadata
                                        .insert("cli_probe_triggered".into(), json!(false));
                                    coder_snapshot.metadata.insert(
                                        "cli_probe_skipped_reason".into(),
                                        json!("wait_budget_exhausted"),
                                    );
                                }
                            }
                        }

                        ok_json(&coder_snapshot)
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "poll_job" => {
                let args: PollJobArgs = parse_args(raw_args)?;
                require_nonempty(&args.job_id, "job_id")?;
                require_tail_lines(args.tail_lines)?;
                require_wait_seconds(args.wait_seconds)?;
                if !(1..=MAX_POLL_SCREENSHOTS_LIMIT).contains(&args.max_screenshots) {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "parameter 'max_screenshots' ({}) must be in 1..={MAX_POLL_SCREENSHOTS_LIMIT}",
                            args.max_screenshots
                        ),
                        None,
                    ));
                }

                let (deadline, total_wait, clamped_to) = if args.wait_seconds > 0 {
                    let (effective_wait, clamped) = self.clamp_effective_wait(args.wait_seconds);
                    (
                        Some(tokio::time::Instant::now() + Duration::from_secs(effective_wait)),
                        Some(effective_wait as f64),
                        clamped.then_some(effective_wait),
                    )
                } else {
                    (None, None, None)
                };

                let mut snapshot = match self
                    .wait_for_job_snapshot_until(
                        &args.job_id,
                        args.tail_lines,
                        deadline,
                        total_wait,
                        &progress,
                        "poll_job",
                    )
                    .await
                {
                    Ok(snap) => snap,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                if let Some(clamped_secs) = clamped_to {
                    snapshot.metadata.insert(
                        "wait_clamped_to_seconds".into(),
                        json!(clamped_secs),
                    );
                }

                if args.include_screenshots && is_terminal_status(snapshot.status) {
                    let image_blocks = load_terminal_screenshot_blocks(
                        &self.state.config.state_dir,
                        &mut snapshot,
                        args.max_screenshots,
                    );
                    let serialized = serde_json::to_string(&snapshot).map_err(|err| {
                        ErrorData::internal_error(
                            format!("failed to serialize tool result: {err}"),
                            None,
                        )
                    })?;
                    let mut blocks = Vec::with_capacity(1 + image_blocks.len());
                    blocks.push(ContentBlock::text(serialized));
                    blocks.extend(image_blocks);
                    Ok(CallToolResult::success(blocks))
                } else {
                    ok_json(&snapshot)
                }
            }
            "stop_job" => {
                let args: StopJobArgs = parse_args(raw_args)?;
                require_nonempty(&args.job_id, "job_id")?;
                require_nonempty(&args.reason, "reason")?;

                match self
                    .state
                    .adapters
                    .job_supervisor
                    .stop(&args.job_id, &args.reason)
                    .await
                {
                    Ok(snapshot) => {
                        self.state.untrack_active_job(&args.job_id);
                        ok_json(&snapshot)
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            tool_name if is_github_tool_name(tool_name) => {
                let Some(gh) = &self.state.adapters.github_control_plane else {
                    return Err(ErrorData::invalid_params(
                        format!("unknown MCP tool '{tool_name}'"),
                        None,
                    ));
                };
                let merge_cleanup_ctx = if tool_name == "gh_pr_merge" {
                    let repo = raw_args
                        .get("repo")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned);
                    let issue_number = raw_args.get("issue_number").and_then(Value::as_u64);
                    let sync_main = raw_args
                        .get("sync_main")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    match (repo, issue_number) {
                        (Some(repo), Some(issue_num)) if issue_num >= 1 => {
                            Some((repo, issue_num, sync_main))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let gh_progress: Option<GhProgressCallback> = if progress.has_token() {
                    let reporter = progress.clone();
                    Some(Arc::new(move |prog: f64, total: Option<f64>, msg: String| {
                        let reporter = reporter.clone();
                        Box::pin(async move {
                            reporter.report(prog, total, msg).await;
                        }) as Pin<Box<dyn Future<Output = ()> + Send>>
                    }))
                } else {
                    None
                };
                match gh
                    .execute_gh_tool_with_progress(tool_name, raw_args, gh_progress)
                    .await
                {
                    Ok(mut val) => {
                        if let Some((repo, issue_num, sync_main)) = merge_cleanup_ctx {
                            if val.get("merged").and_then(Value::as_bool) == Some(true)
                                && self.state.config.auto_cleanup_on_merge
                            {
                                let mut busy_error: Option<String> = None;
                                for tracked_id in
                                    self.state.active_jobs_for_worktree(&repo, issue_num)
                                {
                                    match self
                                        .state
                                        .adapters
                                        .job_supervisor
                                        .poll(&tracked_id, 0)
                                        .await
                                    {
                                        Ok(snap) if is_terminal_status(snap.status) => {
                                            self.state.untrack_active_job(&tracked_id);
                                        }
                                        Ok(_) => {
                                            busy_error = Some(format!(
                                                "cannot cleanup worktree repo='{repo}' issue={issue_num} while job '{tracked_id}' is still running"
                                            ));
                                            break;
                                        }
                                        Err(SplitFlowError::JobNotFound(_)) => {
                                            self.state.untrack_active_job(&tracked_id);
                                        }
                                        Err(err) => {
                                            busy_error = Some(err.to_string());
                                            break;
                                        }
                                    }
                                }

                                if let Some(err_msg) = busy_error {
                                    if let Some(obj) = val.as_object_mut() {
                                        obj.insert(
                                            "workspace_cleanup_error".to_owned(),
                                            json!(err_msg),
                                        );
                                    }
                                } else {
                                    let verified_head_sha = val
                                        .get("pr_head_sha")
                                        .and_then(Value::as_str)
                                        .map(ToOwned::to_owned);
                                    match self
                                        .state
                                        .adapters
                                        .workspace_manager
                                        .cleanup_verified_pr_merge(
                                            &repo,
                                            issue_num,
                                            sync_main,
                                            verified_head_sha.as_deref(),
                                        )
                                        .await
                                    {
                                        Ok(cleanup_payload) => {
                                            self.state.remove_prepared_worktree(&repo, issue_num);
                                            if let Some(obj) = val.as_object_mut() {
                                                obj.insert(
                                                    "workspace_cleanup".to_owned(),
                                                    cleanup_payload,
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            if let Some(obj) = val.as_object_mut() {
                                                obj.insert(
                                                    "workspace_cleanup_error".to_owned(),
                                                    json!(err.to_string()),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        ok_json(&val)
                    }
                    Err(GitHubToolError::InvalidParams(msg)) => {
                        Err(ErrorData::invalid_params(msg, None))
                    }
                    Err(GitHubToolError::Domain(err)) => Ok(domain_error_result(err)),
                }
            }
            tool_name if is_railway_tool_name(tool_name) => {
                let Some(railway) = &self.state.adapters.railway_ops else {
                    return Err(ErrorData::invalid_params(
                        format!("unknown MCP tool '{tool_name}'"),
                        None,
                    ));
                };
                match railway.execute_railway_tool(tool_name, raw_args).await {
                    Ok(val) => ok_json(&val),
                    Err(RailwayToolError::InvalidParams(msg)) => {
                        Err(ErrorData::invalid_params(msg, None))
                    }
                    Err(RailwayToolError::Domain(err)) => Ok(domain_error_result(err)),
                }
            }
            tool_name if is_livekit_tool_name(tool_name) => {
                let Some(livekit) = &self.state.adapters.livekit_ops else {
                    return Err(ErrorData::invalid_params(
                        format!("unknown MCP tool '{tool_name}'"),
                        None,
                    ));
                };
                match livekit.execute_livekit_tool(tool_name, raw_args).await {
                    Ok(val) => ok_json(&val),
                    Err(LiveKitToolError::InvalidParams(msg)) => {
                        Err(ErrorData::invalid_params(msg, None))
                    }
                    Err(LiveKitToolError::Domain(err)) => Ok(domain_error_result(err)),
                }
            }
            unknown => Err(ErrorData::invalid_params(
                format!("unknown MCP tool '{unknown}'"),
                None,
            )),
        }
    }
}

impl ServerHandler for SplitFlowMcpHandler {
    fn get_info(&self) -> ServerConfig {
        tracing::info!("mcp get_info called");
        let mut info = ServerConfig::default();
        info.server_info = Implementation::new("splitflowd", env!("CARGO_PKG_VERSION"));
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.instructions = Some(SPLITFLOW_MCP_INSTRUCTIONS.to_owned());
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        tracing::info!(tool_count = self.tools.len(), "mcp list_tools called");
        Ok(ListToolsResult {
            tools: (*self.tools).clone(),
            ..Default::default()
        })
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = self
            .dispatch_tool(request.name.as_ref(), request.arguments, context)
            .await?;
        Ok(CallToolResponse::from(result))
    }
}

fn is_terminal_status(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut
    )
}

fn parse_args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, ErrorData> {
    serde_json::from_value(value)
        .map_err(|err| ErrorData::invalid_params(format!("invalid tool arguments: {err}"), None))
}

fn require_nonempty(value: &str, field: &str) -> Result<(), ErrorData> {
    if value.trim().is_empty() {
        return Err(ErrorData::invalid_params(
            format!("parameter '{field}' must not be blank"),
            None,
        ));
    }
    Ok(())
}

fn require_issue_number(issue_number: u64) -> Result<(), ErrorData> {
    if issue_number == 0 {
        return Err(ErrorData::invalid_params(
            "parameter 'issue_number' must be >= 1",
            None,
        ));
    }
    Ok(())
}

fn require_tail_lines(tail_lines: usize) -> Result<(), ErrorData> {
    if tail_lines > 200 {
        return Err(ErrorData::invalid_params(
            format!("parameter 'tail_lines' ({tail_lines}) exceeds maximum 200"),
            None,
        ));
    }
    Ok(())
}

fn require_wait_seconds(wait_seconds: u64) -> Result<(), ErrorData> {
    if wait_seconds > MAX_POLL_WAIT_SECONDS {
        return Err(ErrorData::invalid_params(
            format!(
                "parameter 'wait_seconds' ({wait_seconds}) exceeds maximum {MAX_POLL_WAIT_SECONDS}"
            ),
            None,
        ));
    }
    Ok(())
}

fn ok_json<T: Serialize>(value: &T) -> Result<CallToolResult, ErrorData> {
    let serialized = serde_json::to_string(value)
        .map_err(|err| ErrorData::internal_error(format!("failed to serialize tool result: {err}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(serialized)]))
}

fn check_real_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        .unwrap_or(false)
}

/// Terminal-only sandboxed PNG loader for `poll_job(include_screenshots=true)` (`DD-39-3`, `DD-62-1`).
fn load_terminal_screenshot_blocks(
    state_dir: &Path,
    snapshot: &mut JobSnapshot,
    max_screenshots: usize,
) -> Vec<ContentBlock> {
    let Some(channel_subdir) = (match snapshot.channel.as_str() {
        "verifier_cdp" => Some("cdp"),
        "verifier_macos_gui" => Some("gui"),
        "verifier_agy_qa" => Some("qa"),
        _ => None,
    }) else {
        snapshot
            .metadata
            .insert("attached_screenshot_count".into(), json!(0));
        return Vec::new();
    };

    if snapshot.job_id.is_empty()
        || !snapshot
            .job_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        snapshot
            .metadata
            .insert("attached_screenshot_count".into(), json!(0));
        if !snapshot.screenshot_paths.is_empty() {
            snapshot.metadata.insert(
                "skipped_screenshot_count".into(),
                json!(snapshot.screenshot_paths.len()),
            );
        }
        return Vec::new();
    }

    let channel_dir = state_dir.join(channel_subdir);
    let job_dir = channel_dir.join(&snapshot.job_id);
    let screenshots_dir = job_dir.join("screenshots");

    let allowed_dir = if check_real_non_symlink_dir(state_dir)
        && check_real_non_symlink_dir(&channel_dir)
        && check_real_non_symlink_dir(&job_dir)
        && check_real_non_symlink_dir(&screenshots_dir)
    {
        match fs::canonicalize(&screenshots_dir) {
            Ok(dir) => dir,
            Err(_) => {
                snapshot
                    .metadata
                    .insert("attached_screenshot_count".into(), json!(0));
                if !snapshot.screenshot_paths.is_empty() {
                    snapshot.metadata.insert(
                        "skipped_screenshot_count".into(),
                        json!(snapshot.screenshot_paths.len()),
                    );
                }
                return Vec::new();
            }
        }
    } else {
        snapshot
            .metadata
            .insert("attached_screenshot_count".into(), json!(0));
        if !snapshot.screenshot_paths.is_empty() {
            snapshot.metadata.insert(
                "skipped_screenshot_count".into(),
                json!(snapshot.screenshot_paths.len()),
            );
        }
        return Vec::new();
    };

    let mut image_blocks: Vec<ContentBlock> = Vec::new();
    let mut skipped_count: usize = 0;
    let mut omitted_count: usize = 0;
    let mut cumulative_bytes: u64 = 0;
    let mut budget_exhausted = false;

    for raw_path in &snapshot.screenshot_paths {
        if budget_exhausted || image_blocks.len() >= max_screenshots {
            omitted_count += 1;
            continue;
        }

        let path = Path::new(raw_path);
        let candidate = if path.is_absolute() {
            path.to_path_buf()
        } else {
            job_dir.join(path)
        };

        let meta = match fs::symlink_metadata(&candidate) {
            Ok(m)
                if !m.file_type().is_symlink()
                    && m.is_file()
                    && m.len() >= PNG_MAGIC_HEADER.len() as u64
                    && m.len() <= MAX_SINGLE_SCREENSHOT_BYTES =>
            {
                m
            }
            _ => {
                skipped_count += 1;
                continue;
            }
        };

        let real_path = match fs::canonicalize(&candidate) {
            Ok(rp) if rp.starts_with(&allowed_dir) => rp,
            _ => {
                skipped_count += 1;
                continue;
            }
        };

        if cumulative_bytes.saturating_add(meta.len()) > MAX_TOTAL_SCREENSHOT_BYTES {
            budget_exhausted = true;
            omitted_count += 1;
            continue;
        }

        let bytes = match fs::read(&real_path) {
            Ok(b)
                if b.len() >= PNG_MAGIC_HEADER.len()
                    && (b.len() as u64) <= MAX_SINGLE_SCREENSHOT_BYTES
                    && &b[..8] == PNG_MAGIC_HEADER =>
            {
                b
            }
            _ => {
                skipped_count += 1;
                continue;
            }
        };

        if cumulative_bytes.saturating_add(bytes.len() as u64) > MAX_TOTAL_SCREENSHOT_BYTES {
            budget_exhausted = true;
            omitted_count += 1;
            continue;
        }

        cumulative_bytes += bytes.len() as u64;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        image_blocks.push(ContentBlock::image(b64, "image/png"));
    }

    snapshot
        .metadata
        .insert("attached_screenshot_count".into(), json!(image_blocks.len()));
    if skipped_count > 0 {
        snapshot
            .metadata
            .insert("skipped_screenshot_count".into(), json!(skipped_count));
    }
    if omitted_count > 0 {
        snapshot
            .metadata
            .insert("omitted_screenshot_count".into(), json!(omitted_count));
    }

    image_blocks
}

fn domain_error_result(err: SplitFlowError) -> CallToolResult {
    let error_kind = match &err {
        SplitFlowError::Unauthorized(_) => "unauthorized",
        SplitFlowError::NonLoopbackBindForbidden(_) => "non_loopback_bind_forbidden",
        SplitFlowError::ContractViolation(_) => "contract_violation",
        SplitFlowError::Worktree(_) => "worktree",
        SplitFlowError::JobNotFound(_) => "job_not_found",
        SplitFlowError::ProcessSupervision(_) => "process_supervision",
        SplitFlowError::Verifier(_) => "verifier",
        SplitFlowError::Unsupported(_) => "unsupported",
        SplitFlowError::Io(_) => "io",
    };
    let payload = json!({
        "error": error_kind,
        "message": err.to_string(),
    });
    CallToolResult::error(vec![ContentBlock::text(payload.to_string())])
}

/// Deterministically align a zero-ceremony QA worktree (`qa/splitflow-live-verify`)
/// to the latest requested remote branch (or remote default branch when `branch` is `None`),
/// failing closed if `branch` does not exist on `origin` or if the worktree is dirty (`DD-62-1`).
async fn align_qa_worktree_to_remote(
    worktree_path: &Path,
    current_head: &str,
    requested_branch: Option<&str>,
) -> Result<Option<String>, SplitFlowError> {
    let target_sha = match requested_branch {
        Some(branch) => {
            let rev = format!("refs/remotes/origin/{branch}^{{commit}}");
            git_rev_parse_opt(worktree_path, &rev).await?.ok_or_else(|| {
                SplitFlowError::Worktree(format!(
                    "remote branch 'origin/{branch}' not found after git fetch; refusing to fall back to default branch"
                ))
            })?
        }
        None => {
            let mut resolved = None;
            for candidate in [
                "refs/remotes/origin/HEAD^{commit}",
                "refs/remotes/origin/main^{commit}",
                "refs/remotes/origin/master^{commit}",
            ] {
                if let Some(sha) = git_rev_parse_opt(worktree_path, candidate).await? {
                    resolved = Some(sha);
                    break;
                }
            }
            resolved.ok_or_else(|| {
                SplitFlowError::Worktree(
                    "unable to resolve remote default branch ref (origin/HEAD, origin/main, origin/master)"
                        .into(),
                )
            })?
        }
    };

    if target_sha == current_head {
        return Ok(None);
    }

    let status_out = run_qa_git(worktree_path, &["status", "--porcelain"]).await?;
    if !status_out.trim().is_empty() {
        return Err(SplitFlowError::Worktree(format!(
            "QA worktree '{}' has uncommitted or untracked changes; refusing fast-forward alignment",
            worktree_path.display()
        )));
    }

    run_qa_git(
        worktree_path,
        &["checkout", "-B", DEFAULT_QA_BRANCH, &target_sha],
    )
    .await?;

    Ok(Some(target_sha))
}

async fn git_rev_parse_opt(
    worktree_path: &Path,
    rev: &str,
) -> Result<Option<String>, SplitFlowError> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["rev-parse", "--verify", "--quiet", rev])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to invoke git rev-parse: {err}")))?;

    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(Some(sha))
    } else {
        Ok(None)
    }
}

async fn run_qa_git(worktree_path: &Path, args: &[&str]) -> Result<String, SplitFlowError> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|err| SplitFlowError::Worktree(format!("failed to invoke git {args:?}: {err}")))?;

    if !output.status.success() {
        return Err(SplitFlowError::Worktree(format!(
            "git {:?} failed (exit {:?}): {}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
