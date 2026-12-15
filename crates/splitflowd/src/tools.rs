use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::RequestContext;
use rmcp::RoleServer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use splitflow_core::{
    AppRuntimeKind, CoderEngineKind, CoderTaskSpec, GuiPlaybookSpec, IntegrationProbeSpec,
    JobSnapshot, JobStatus, ProbeActionStep, SplitFlowError, WorktreeContext,
};

use crate::github_tools::{
    build_github_tool_definitions, is_github_tool_name, GitHubToolError,
};
use crate::livekit_tools::{
    build_livekit_tool_definitions, is_livekit_tool_name, LiveKitToolError,
};
use crate::railway_tools::{
    build_railway_tool_definitions, is_railway_tool_name, RailwayToolError,
};
use crate::state::GatewayState;

/// Concise SplitFlow 5-stage workflow instructions injected via MCP
/// `InitializeResult.instructions` (`DD-34-1`, `DD-38-3`, `DD-39-4`, <= 1,200 bytes).
pub const SPLITFLOW_MCP_INSTRUCTIONS: &str = "\
SplitFlow 5-stage workflow (Cloud Brain + local macOS splitflowd):
1. Issue: align scope & AC, open structured GitHub Issue.
2. dplan: freeze docs/design/issue-<N>/{design.md,test-design.md,traceability.json,review.md} via docs-only PR (Refs #<N>) and merge.
3. dtask: workspace_prepare, then dispatch_coder_job (frozen spec_path + allowed_paths) to author code & unit-test files only (no full-repo tests/builds in agy); open PR.
4. DAccept (0 Agy tokens): review PR, run Stage 4a run_integration_probe(cli) test/build gate -> Stage 4b real-host probe (steps + poll_job(include_screenshots=true) for UI visual check); narrow hotfix + re-probe on failure.
5. dclose: squash-merge PR, workspace_cleanup, post summary, close Issue.

Hard invariants:
- Require frozen spec_path (docs/design/issue-<N>/design.md) and non-empty allowed_paths (excluding docs/design/) for dispatch_coder_job.
- Loop poll_job(wait_seconds=25, tail_lines=10) in the same user turn until terminal state; never yield to background timer subagents.
- Never merge/close until probes pass (uncaught_exceptions==[], console_errors==[]) and reviews resolve.
- Use built-in gh_* tools directly when listed in tools/list.";

const _: () = assert!(SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200);

/// Maximum allowed `wait_seconds` for `poll_job` server-side long-polling (`DD-34-2`).
pub const MAX_POLL_WAIT_SECONDS: u64 = 30;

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
    Electron,
    Web,
    BackendService,
    Cli,
}

impl From<WireRuntimeKind> for AppRuntimeKind {
    fn from(value: WireRuntimeKind) -> Self {
        match value {
            WireRuntimeKind::Electron => AppRuntimeKind::Electron,
            WireRuntimeKind::Web => AppRuntimeKind::Web,
            WireRuntimeKind::BackendService => AppRuntimeKind::BackendService,
            WireRuntimeKind::Cli => AppRuntimeKind::Cli,
        }
    }
}

/// Wire coder engine enum matching `contracts/mcp-tools.schema.json` strictly
/// (`agy | claude | codex`, never leaking `CoderEngineKind::Custom` onto the wire).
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
    pub steps: Vec<ProbeActionStep>,
    #[serde(default = "default_true")]
    pub capture_screenshots: bool,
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

fn schema_object(value: Value) -> Arc<JsonObject> {
    let map = value
        .as_object()
        .cloned()
        .expect("static MCP tool schema must be a JSON object");
    Arc::new(map)
}

/// Build the 8 standard three-channel MCP tool definitions aligned 1:1 with
/// `contracts/mcp-tools.schema.json`.
pub fn build_tool_definitions() -> Vec<Tool> {
    vec![
        Tool::new(
            Cow::Borrowed("workspace_prepare"),
            Cow::Borrowed("Create or reuse an isolated sibling git worktree for an issue, install frozen dependencies, and verify pre-coding readiness (0 AI tokens)."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Local repository directory name." },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "branch": { "type": "string", "description": "Target feature branch name." },
                    "install_deps": { "type": "boolean", "default": true }
                },
                "required": ["repo", "issue_number", "branch"]
            })),
        ),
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
        ),
        Tool::new(
            Cow::Borrowed("workspace_cleanup"),
            Cow::Borrowed("Remove the isolated issue worktree and temporary local branch after remote PR merge, then fast-forward local main."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "sync_main": { "type": "boolean", "default": true }
                },
                "required": ["repo", "issue_number"]
            })),
        ),
        Tool::new(
            Cow::Borrowed("run_integration_probe"),
            Cow::Borrowed("Asynchronously run 0-Agy-token verification in the issue worktree: Stage 4a CLI test/build gates (runtime_kind='cli') or Stage 4b real application hosts (Electron + CDP, Headless Web, Backend) with optional interactive CDP action steps, collecting logs, error assertions, and screenshots. Returns job_id immediately."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "runtime_kind": { "type": "string", "enum": ["electron", "web", "backend_service", "cli"] },
                    "routes_or_scenarios": { "type": "array", "items": { "type": "string" } },
                    "steps": {
                        "type": "array",
                        "maxItems": 64,
                        "description": "Optional sequential interactive CDP action steps (electron/web runtimes only).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": {
                                    "type": "string",
                                    "enum": ["navigate", "wait_for", "click", "fill", "press_key", "assert_visible", "assert_text", "sleep_ms", "screenshot"]
                                },
                                "route": { "type": "string", "description": "Loopback route or URL for action='navigate'." },
                                "selector": { "type": "string", "description": "CSS selector for wait_for/click/fill/press_key/assert_visible/assert_text." },
                                "value": { "type": "string", "description": "Input text for fill, key name for press_key, or expected substring for assert_text." },
                                "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 60000, "description": "Optional per-step timeout in ms (default 5000; sleep_ms max 30000)." },
                                "label": { "type": "string", "description": "Optional [A-Za-z0-9_-]{1,32} suffix for action='screenshot'." }
                            },
                            "required": ["action"]
                        }
                    },
                    "capture_screenshots": { "type": "boolean", "default": true }
                },
                "required": ["repo", "issue_number", "runtime_kind"]
            })),
        ),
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
        ),
        Tool::new(
            Cow::Borrowed("dispatch_coder_job"),
            Cow::Borrowed("Asynchronously invoke the headless coding engine (default: Antigravity `agy -p`) inside the isolated issue worktree to author code and unit-test files only (full test suites and builds belong in run_integration_probe). Requires a frozen spec and explicit allowed_paths. Returns job_id immediately."),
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
                    }
                },
                "required": ["repo", "issue_number", "spec_path", "allowed_paths", "instruction"]
            })),
        ),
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
                        "maximum": 30,
                        "description": "Optional server-side long-poll duration in seconds (0..=30) before returning if the job is still QUEUED or RUNNING."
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
        ),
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
        ),
    ]
}

/// RMCP `ServerHandler` implementation exposing the 8 core SplitFlow three-channel tools
/// and (when enabled) the 9 built-in slim `gh_*` GitHub control-plane tools.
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

    async fn dispatch_tool(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ErrorData> {
        let raw_args = Value::Object(arguments.unwrap_or_default());

        match name {
            "workspace_prepare" => {
                let args: WorkspacePrepareArgs = parse_args(raw_args)?;
                require_nonempty(&args.repo, "repo")?;
                require_issue_number(args.issue_number)?;
                require_nonempty(&args.branch, "branch")?;

                match self
                    .state
                    .adapters
                    .workspace_manager
                    .prepare(&args.repo, args.issue_number, &args.branch, args.install_deps)
                    .await
                {
                    Ok(ctx) => {
                        self.state.record_prepared_worktree(ctx.clone());
                        ok_json(&ctx)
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

                let runtime_kind: AppRuntimeKind = args.runtime_kind.into();
                if let Err(err) =
                    splitflow_verifier_cdp::validate_probe_steps(runtime_kind, &args.steps)
                {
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
                    capture_screenshots: args.capture_screenshots,
                    fail_on_console_error: true,
                    timeout_seconds: self.state.config.probe_timeout_seconds,
                };

                match self.state.adapters.probe_verifier.dispatch_probe(spec).await {
                    Ok(job_id) => {
                        self.state.track_active_job(job_id.clone());
                        ok_json(&json!({
                            "job_id": job_id,
                            "verifier": self.state.adapters.probe_verifier.verifier_name(),
                            "status": "QUEUED"
                        }))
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
                        self.state.track_active_job(job_id.clone());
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

                let engine_kind: CoderEngineKind = args.engine.into();

                if let Some(ref model_hint) = args.model_hint {
                    if let Err(err) =
                        splitflow_coder::validate_hint_token(model_hint, "model_hint")
                    {
                        return Err(ErrorData::invalid_params(err.to_string(), None));
                    }
                }

                // Evaluate CoderTaskSpec::validate_contract() BEFORE worktree or engine lookup
                // so malformed/escaping allowed_paths or docs/design/ overlaps always return -32602.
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

                let spec = CoderTaskSpec {
                    worktree,
                    ..placeholder_spec
                };

                match adapter.dispatch_coding(spec).await {
                    Ok(job_id) => {
                        self.state.track_active_job(job_id.clone());
                        ok_json(&json!({
                            "job_id": job_id,
                            "engine": engine_kind,
                            "status": "QUEUED"
                        }))
                    }
                    Err(err) => Ok(domain_error_result(err)),
                }
            }
            "poll_job" => {
                let args: PollJobArgs = parse_args(raw_args)?;
                require_nonempty(&args.job_id, "job_id")?;
                require_tail_lines(args.tail_lines)?;
                if args.wait_seconds > MAX_POLL_WAIT_SECONDS {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "parameter 'wait_seconds' ({}) exceeds maximum {MAX_POLL_WAIT_SECONDS}",
                            args.wait_seconds
                        ),
                        None,
                    ));
                }
                if !(1..=MAX_POLL_SCREENSHOTS_LIMIT).contains(&args.max_screenshots) {
                    return Err(ErrorData::invalid_params(
                        format!(
                            "parameter 'max_screenshots' ({}) must be in 1..={MAX_POLL_SCREENSHOTS_LIMIT}",
                            args.max_screenshots
                        ),
                        None,
                    ));
                }

                let mut snapshot = match self
                    .state
                    .adapters
                    .job_supervisor
                    .poll(&args.job_id, args.tail_lines)
                    .await
                {
                    Ok(snap) => snap,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                if !is_terminal_status(snapshot.status) && args.wait_seconds > 0 {
                    let deadline =
                        tokio::time::Instant::now() + Duration::from_secs(args.wait_seconds);
                    while tokio::time::Instant::now() < deadline {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        let step = std::cmp::min(Duration::from_millis(250), remaining);
                        tokio::time::sleep(step).await;
                        match self
                            .state
                            .adapters
                            .job_supervisor
                            .poll(&args.job_id, args.tail_lines)
                            .await
                        {
                            Ok(next_snap) => {
                                snapshot = next_snap;
                                if is_terminal_status(snapshot.status) {
                                    break;
                                }
                            }
                            Err(err) => return Ok(domain_error_result(err)),
                        }
                    }
                }

                if is_terminal_status(snapshot.status) {
                    self.state.untrack_active_job(&args.job_id);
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
                match gh.execute_gh_tool(tool_name, raw_args).await {
                    Ok(val) => ok_json(&val),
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
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = self
            .dispatch_tool(request.name.as_ref(), request.arguments)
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

/// Terminal-only sandboxed PNG loader for `poll_job(include_screenshots=true)` (`DD-39-3`).
fn load_terminal_screenshot_blocks(
    state_dir: &Path,
    snapshot: &mut JobSnapshot,
    max_screenshots: usize,
) -> Vec<ContentBlock> {
    let Some(channel_subdir) = (match snapshot.channel.as_str() {
        "verifier_cdp" => Some("cdp"),
        "verifier_macos_gui" => Some("gui"),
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
