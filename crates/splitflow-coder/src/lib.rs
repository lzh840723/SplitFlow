//! # splitflow-coder
//!
//! Channel 3 controlled headless coding engine adapter (`agy -p`, `claude`, `codex`, `custom`)
//! and Channel 2 local `Antigravity (agy)` live application QA runner (`AgyLiveQaAdapter`) with:
//! - Dual pre-dispatch hard gates (contract validation, CLI option-injection protection,
//!   isolated linked `git worktree` confinement, and on-disk frozen spec verification);
//! - Persistent cross-job 429 Model Cooldown Ledger (`model_cooldowns.json`, `#54`);
//! - Deterministic compiled contract prompt & non-interactive `argv` engine strategy (no shell);
//! - Streaming `stream-json` event condenser preserving Antigravity/Gemini tool & diagnostic events;
//! - Un-bypassable Post-Run Git Diff & Ignored-File Boundary Guard.

pub mod adapter;
pub mod config;
pub mod diagnostics;
pub mod diff_guard;
pub mod prompt;
pub mod qa;
pub mod quota;
pub mod spawner;
pub mod stream_filter;

pub use adapter::HeadlessCoderAdapter;
pub use config::{
    parse_first_byte_timeout_seconds, parse_model_chain, validate_hint_token,
    validate_task_hygiene, verify_frozen_spec_on_disk, verify_isolated_worktree, CoderConfig,
    DEFAULT_AGY_MODEL_CHAIN, DEFAULT_CODER_IDLE_TIMEOUT_SECS, DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
    DEFAULT_MODEL_COOLDOWN_BASE_SECS, DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS, MAX_MODEL_CHAIN_LEN,
    MAX_RUNTIME_SECONDS,
};
pub use diagnostics::{
    diagnose_coder_outcome, extract_auth_expired_detail, verify_coder_executable, CoderDiagnostic,
    CoderDiagnosticCategory,
};
pub use diff_guard::{
    audit_post_run_changes, DiskFingerprint, PreEntryFingerprint, WorktreeBaseline,
    EXEMPT_IGNORED_BUILD_DIRS, MAX_NON_EXEMPT_IGNORED_ENTRIES,
};
pub use prompt::{build_engine_command, compile_contract_prompt};
pub use qa::{
    compile_qa_playbook_prompt, AgyLiveQaAdapter, AgyQaConfig, AgyQaFinding, AgyQaPostExitOutcome,
    AgyQaProcessSpawner, AgyQaReport, AgyQaSpawnRequest, AgyQaSpec, QaDesktopProbe,
    QaDesktopStatus, SystemMacOsQaDesktopProbe, QA_CHANNEL_NAME, QA_ENGINE_NAME,
    QA_REPORT_FILENAME, QA_VERIFIER_NAME,
};
pub use quota::{
    canonical_cooldown_key, infer_agy_model_group, infer_agy_model_groups_all,
    is_quota_exhausted_output, parse_agy_usage_exhausted_group_resets,
    parse_agy_usage_exhausted_groups, parse_quota_reset_duration_secs, probe_agy_exhausted_groups,
    probe_agy_preflight, probe_agy_usage_group_resets, resolve_agy_candidate_models,
    resolve_agy_candidates_with_cooldown, AgyPreflightOutcome, CooldownEntry, ModelCooldownLedger,
    ResolvedAgyModelPlan, DEFAULT_MODEL_COOLDOWN_MAX_SECS, MAX_UPSTREAM_RESET_COOLDOWN_SECS,
    MODEL_COOLDOWNS_FILENAME,
};
pub use spawner::{
    CoderAttemptOutcomeHook, CoderDiagnosticHook, CoderLineFilter, CoderPostExitAudit,
    CoderPostExitContext, CoderProcessSpawner, CoderSpawnRequest, FallbackCommandCandidate,
    LocalTestSupervisor, PostRunAuditOutcome, RetryOnFailurePredicate,
};
pub use stream_filter::condense_coder_output_line;
