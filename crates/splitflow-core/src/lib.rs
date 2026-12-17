//! # splitflow-core
//!
//! Core domain models, fail-closed contract validation, and pluggable adapter traits
//! for the **SplitFlow** Cloud-to-Mac MCP orchestrator.
//!
//! SplitFlow decouples:
//! 1. **Channel 1 (`WorkspaceManagerAdapter`)**: 0-token deterministic `git worktree` isolation & gates.
//! 2. **Channel 2 (`LocalVerifierAdapter`)**: 0-Agy-token real-host integration probes (Electron CDP / Headless Web) & optional `Gemini for macOS` GUI bridge.
//! 3. **Channel 3 (`CoderEngineAdapter`)**: Strictly scoped headless coding execution (`agy -p`, `claude`, `codex`) bound to frozen specs and `allowed_paths`.

pub mod error;
pub mod models;
pub mod traits;

pub use error::{SplitFlowError, SplitFlowResult};
pub use models::{
    AppRuntimeKind, CoderEngineKind, CoderTaskSpec, GuiPlaybookSpec, IntegrationProbeSpec,
    JobSnapshot, JobStatus, ProbeActionKind, ProbeActionStep, WorkspaceInspection,
    WorkspacePrepareOutcome, WorktreeContext,
};
pub use traits::{
    AuthGuardAdapter, CoderEngineAdapter, JobSupervisor, LocalVerifierAdapter,
    NotificationHookAdapter, WorkspaceManagerAdapter,
};
