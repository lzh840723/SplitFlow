//! # splitflow-coder
//!
//! Channel 3 controlled headless coding engine adapter (`agy -p`, `claude`, `codex`, `custom`)
//! with:
//! - Dual pre-dispatch hard gates (contract validation, CLI option-injection protection,
//!   isolated linked `git worktree` confinement, and on-disk frozen spec verification);
//! - Deterministic compiled contract prompt & direct `argv` engine strategy (no shell);
//! - Streaming `stream-json` event condenser suppressing verbose context echoes;
//! - Un-bypassable Post-Run Git Diff & Ignored-File Boundary Guard forcing `JobStatus::Failed`
//!   on any out-of-bounds write, rename, commit, or escaping symlink;
//! - Trait-decoupled [`CoderProcessSpawner`] + in-crate [`LocalTestSupervisor`] for parallel
//!   independence from `splitflow-supervisor`.

pub mod adapter;
pub mod config;
pub mod diff_guard;
pub mod prompt;
pub mod quota;
pub mod spawner;
pub mod stream_filter;

pub use adapter::HeadlessCoderAdapter;
pub use config::{
    parse_model_chain, validate_hint_token, validate_task_hygiene, verify_frozen_spec_on_disk,
    verify_isolated_worktree, CoderConfig, DEFAULT_AGY_MODEL_CHAIN,
    DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS, MAX_MODEL_CHAIN_LEN, MAX_RUNTIME_SECONDS,
};
pub use diff_guard::{
    audit_post_run_changes, DiskFingerprint, PreEntryFingerprint, WorktreeBaseline,
    EXEMPT_IGNORED_BUILD_DIRS, MAX_NON_EXEMPT_IGNORED_ENTRIES,
};
pub use prompt::{build_engine_command, compile_contract_prompt};
pub use quota::{
    infer_agy_model_group, is_quota_exhausted_output, parse_agy_usage_exhausted_groups,
    probe_agy_exhausted_groups, resolve_agy_candidate_models,
};
pub use spawner::{
    CoderLineFilter, CoderPostExitAudit, CoderProcessSpawner, CoderSpawnRequest,
    FallbackCommandCandidate, LocalTestSupervisor, PostRunAuditOutcome, RetryOnFailurePredicate,
};
pub use stream_filter::condense_coder_output_line;
