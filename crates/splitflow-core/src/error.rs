use thiserror::Error;

/// Unified result alias for SplitFlow core contracts and adapters.
pub type SplitFlowResult<T> = Result<T, SplitFlowError>;

/// Fail-closed error taxonomy across authentication, workspace isolation,
/// frozen-spec validation, and background process group supervision.
#[derive(Debug, Error)]
pub enum SplitFlowError {
    #[error("authentication rejected: {0}")]
    Unauthorized(String),

    #[error("security guardrail violation: refusing to bind non-loopback host '{0}'")]
    NonLoopbackBindForbidden(String),

    #[error("frozen spec contract rejected: {0}")]
    ContractViolation(String),

    #[error("git worktree isolation error: {0}")]
    Worktree(String),

    #[error("job '{0}' not found")]
    JobNotFound(String),

    #[error("process supervision failure: {0}")]
    ProcessSupervision(String),

    #[error("local verifier error: {0}")]
    Verifier(String),

    #[error("adapter unsupported operation: {0}")]
    Unsupported(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
