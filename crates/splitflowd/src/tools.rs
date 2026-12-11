use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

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
    JobStatus, SplitFlowError, WorktreeContext,
};

use crate::state::GatewayState;

fn default_true() -> bool {
    true
}

fn default_inspect_tail() -> usize {
    50
}

fn default_poll_tail() -> usize {
    40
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

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RunIntegrationProbeArgs {
    pub repo: String,
    pub issue_number: u64,
    pub runtime_kind: WireRuntimeKind,
    #[serde(default)]
    pub routes_or_scenarios: Vec<String>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PollJobArgs {
    pub job_id: String,
    #[serde(default = "default_poll_tail")]
    pub tail_lines: usize,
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
            Cow::Borrowed("Asynchronously launch the real application host (Electron + CDP, Headless Web, Backend, or CLI) in the issue worktree, collect console/process logs and UI screenshots without consuming Antigravity tokens. Returns job_id immediately."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string" },
                    "issue_number": { "type": "integer", "minimum": 1 },
                    "runtime_kind": { "type": "string", "enum": ["electron", "web", "backend_service", "cli"] },
                    "routes_or_scenarios": { "type": "array", "items": { "type": "string" } },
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
            Cow::Borrowed("Asynchronously invoke the headless coding engine (default: Antigravity `agy -p`) inside the isolated issue worktree. Requires a frozen spec and explicit allowed_paths. Returns job_id immediately."),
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
                    "engine": { "type": "string", "enum": ["agy", "claude", "codex"], "default": "agy" }
                },
                "required": ["repo", "issue_number", "spec_path", "allowed_paths", "instruction"]
            })),
        ),
        Tool::new(
            Cow::Borrowed("poll_job"),
            Cow::Borrowed("Poll the current status, modified files, error assertions, screenshots, and log tail of an asynchronous coding or verification job."),
            schema_object(json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "tail_lines": { "type": "integer", "default": 40, "maximum": 200 }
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

/// RMCP `ServerHandler` implementation exposing all 8 SplitFlow three-channel tools.
#[derive(Clone)]
pub struct SplitFlowMcpHandler {
    state: Arc<GatewayState>,
    tools: Arc<Vec<Tool>>,
}

impl SplitFlowMcpHandler {
    pub fn new(state: Arc<GatewayState>) -> Self {
        Self {
            state,
            tools: Arc::new(build_tool_definitions()),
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

                let worktree = match self.state.get_prepared_worktree(&args.repo, args.issue_number)
                {
                    Ok(wt) => wt,
                    Err(err) => return Ok(domain_error_result(err)),
                };

                let spec = IntegrationProbeSpec {
                    worktree,
                    runtime_kind: args.runtime_kind.into(),
                    start_command: None,
                    target_url_or_entry: None,
                    routes_or_scenarios: args.routes_or_scenarios,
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
                    model_hint: None,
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

                match self
                    .state
                    .adapters
                    .job_supervisor
                    .poll(&args.job_id, args.tail_lines)
                    .await
                {
                    Ok(snapshot) => {
                        if matches!(
                            snapshot.status,
                            JobStatus::Succeeded
                                | JobStatus::Failed
                                | JobStatus::Stopped
                                | JobStatus::TimedOut
                        ) {
                            self.state.untrack_active_job(&args.job_id);
                        }
                        ok_json(&snapshot)
                    }
                    Err(err) => Ok(domain_error_result(err)),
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
