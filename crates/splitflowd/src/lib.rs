//! # splitflowd
//!
//! SplitFlow macOS local MCP daemon: Axum + RMCP Streamable HTTP gateway,
//! full adapter assembly, OAuth 2.1 HTTP endpoints, `doctor` self-check,
//! XML-escaped `launchd` plist generator, and graceful shutdown.

pub mod assembly;
pub mod auth_middleware;
pub mod cli;
pub mod config;
pub mod doctor;
pub mod github_tools;
pub mod launchd;
pub mod livekit_tools;
pub mod mcp_router;
pub mod oauth_routes;
pub mod railway_tools;
pub mod shutdown;
pub mod state;
pub mod tools;

pub use assembly::{
    build_auth_config, build_notification_hook, build_production_adapters,
    build_production_adapters_with_auth_guard, ensure_channel_state_dir, CompositeJobSupervisor,
    CompositeShutdownHook, JobChannelOwner, JobOwnerRegistry, OwnedVerifierWrapper,
    SupervisorCoderSpawner, SupervisorQaSpawner,
};
pub use cli::{load_env_file, CliCommand, SplitFlowCli};
pub use config::{
    AuthProviderKind, DaemonConfig, DefaultVerifierKind, IngressMode, NotifyProviderKind,
    RedactedSecret, DEFAULT_MCP_MAX_INLINE_WAIT_SECONDS,
};
pub use doctor::{
    run_doctor, run_doctor_from_lookup, CheckSeverity, DoctorCheck, DoctorReport,
};
pub use github_tools::{
    build_github_tool_definitions, is_github_tool_name, validate_git_ref_or_branch,
    validate_repo_name, validate_repo_relpath, GhCliControlPlane, GhProgressCallback,
    GitHubControlPlaneAdapter, GitHubToolError, DEFAULT_PR_POLL_INTERVAL_SECONDS,
    DEFAULT_PR_WAIT_SECONDS, GITHUB_TOOL_NAMES, GH_CLI_TIMEOUT_SECONDS, MAX_BATCH_REPO_READ_PATHS,
    MAX_PR_POLL_INTERVAL_SECONDS, MAX_PR_WAIT_SECONDS,
};
pub use launchd::{render_launchd_plist, write_launchd_plist, xml_escape, LaunchdOptions};
pub use livekit_tools::{
    build_livekit_tool_definitions, is_livekit_tool_name, LiveKitCliOps, LiveKitOpsAdapter,
    LiveKitToolError, LIVEKIT_TOOL_NAMES,
};
pub use mcp_router::{
    build_router, build_router_with_oauth, serve_gateway_with_oauth_and_shutdown,
};
pub use oauth_routes::{build_oauth_and_health_routes, html_escape};
pub use railway_tools::{
    build_railway_tool_definitions, is_railway_tool_name, RailwayCliOps, RailwayOpsAdapter,
    RailwayToolError, RAILWAY_TOOL_NAMES,
};
pub use shutdown::{
    os_shutdown_signal, reclaim_active_jobs, serve_gateway_with_shutdown, ShutdownHook,
};
pub use state::{AgyQaVerifierAdapter, CoderEngineKey, GatewayAdapters, GatewayState};
pub use tools::{
    build_tool_definitions, DispatchAgyQaArgs, DispatchCoderJobArgs, DispatchLocalGeminiGuiArgs,
    PollJobArgs, RunIntegrationProbeArgs, SplitFlowMcpHandler, StopJobArgs, WireCoderEngine,
    WireRuntimeKind, WorkspaceCleanupArgs, WorkspaceInspectArgs, WorkspacePrepareArgs,
    DEFAULT_POLL_MAX_SCREENSHOTS, DEFAULT_QA_BRANCH, DEFAULT_QA_WORKTREE_ISSUE_NUMBER,
    MAX_POLL_SCREENSHOTS_LIMIT, MAX_POLL_WAIT_SECONDS, MAX_SINGLE_SCREENSHOT_BYTES,
    MAX_TOTAL_SCREENSHOT_BYTES, POLL_STEP_MILLIS, PROGRESS_HEARTBEAT_INTERVAL_SECS,
    SPLITFLOW_MCP_INSTRUCTIONS,
};
