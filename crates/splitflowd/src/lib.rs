//! # splitflowd
//!
//! SplitFlow macOS local MCP daemon: Axum + RMCP Streamable HTTP gateway skeleton,
//! fail-closed `.env` configuration loader, RFC 9728 / Bearer / Origin / Session
//! security middleware, three-channel 8-tool dispatcher, and graceful shutdown.

pub mod auth_middleware;
pub mod config;
pub mod mcp_router;
pub mod shutdown;
pub mod state;
pub mod tools;

pub use config::{
    AuthProviderKind, DaemonConfig, DefaultVerifierKind, IngressMode, NotifyProviderKind,
    RedactedSecret,
};
pub use mcp_router::build_router;
pub use shutdown::{
    os_shutdown_signal, reclaim_active_jobs, serve_gateway_with_shutdown, ShutdownHook,
};
pub use state::{CoderEngineKey, GatewayAdapters, GatewayState};
pub use tools::{
    build_tool_definitions, DispatchCoderJobArgs, DispatchLocalGeminiGuiArgs, PollJobArgs,
    RunIntegrationProbeArgs, SplitFlowMcpHandler, StopJobArgs, WireCoderEngine, WireRuntimeKind,
    WorkspaceCleanupArgs, WorkspaceInspectArgs, WorkspacePrepareArgs,
};
