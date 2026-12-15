# Issue #48 Independent Test Design & Oracles (`TC-48-01` .. `TC-48-06`)

All test cases below verify independent expected outcomes without coupling to private implementation details.

## `TC-48-01`: Model Chain Parsing & Injection Hygiene (`DD-48-1`)
- **Location**: `crates/splitflow-coder/src/adapter.rs` (or `quota.rs` unit tests)
- **Scenario**:
  1. `CoderConfig::default().agy_model_chain` equals `["claude-opus-5-5-high", "gemini-4-neon-high"]` and `agy_usage_preflight == true`.
  2. `parse_model_chain("claude-opus-5-5-high, gemini-4-neon-high , claude-opus-5-5-high")` returns `["claude-opus-5-5-high", "gemini-4-neon-high"]` (trimmed & deduplicated preserving order).
  3. `parse_model_chain("")` returns `Ok(vec![])`.
  4. `parse_model_chain("--yolo,gemini-4-neon-high")`, `parse_model_chain("claude-opus-5-5-high,,gemini-4-neon-high")`, `parse_model_chain("bad;rm -rf /")`, and a 9-element chain all return `Err(SplitFlowError::ContractViolation(_))`.

## `TC-48-02`: 0-Token Quota Preflight Skips Exhausted Opus 5.5 -> Neon (`DD-48-2`)
- **Location**: `crates/splitflow-coder/src/adapter.rs`
- **Scenario**:
  - Fake `agy` binary:
    - When invoked with `usage --json`: prints JSON indicating Claude group `remaining_percent: 0` and Gemini group `remaining_percent: 85`, exits `0`.
    - When invoked with `-p ... --model gemini-4-neon-high`: modifies an allowed file and exits `0`.
    - When invoked with `--model claude-opus-5-5-high`: exits `99` (must NOT be called).
- **Expected Oracle**:
  - Job finishes `JobStatus::Succeeded` (`exit_code: Some(0)`).
  - Witness file proves `agy` was invoked with `--model gemini-4-neon-high` and NEVER invoked with `claude-opus-5-5-high`.
  - `snapshot.metadata["selected_model"] == "gemini-4-neon-high"`.
  - `snapshot.metadata["quota_preflight_skipped"] == ["claude-opus-5-5-high"]`.

## `TC-48-03`: Preflight Fail-Open & Runtime 429/`RESOURCE_EXHAUSTED` Auto-Fallback (`DD-48-2`, `DD-48-3`)
- **Location**: `crates/splitflow-coder/src/adapter.rs` AND `crates/splitflow-supervisor/src/lib.rs`
- **Scenario**:
  - Fake `agy` binary:
    - When invoked with `usage --json`: exits `1` (simulating unavailable usage command -> fail-open).
    - First coding attempt (`--model claude-opus-5-5-high`): prints `transport error (ResourceExhausted, HTTP 429): You have exhausted your capacity on this model.` to stderr and exits `1`.
    - Second coding attempt (`--model gemini-4-neon-high`): modifies allowed file `src/coder/mod.rs` and exits `0`.
- **Expected Oracle**:
  - Single `job_id` transitions to `JobStatus::Succeeded` (`exit_code: Some(0)`).
  - `snapshot.metadata["selected_model"] == "gemini-4-neon-high"`.
  - `snapshot.metadata["attempted_models"] == ["claude-opus-5-5-high", "gemini-4-neon-high"]`.
  - `snapshot.metadata["fallback_events"]` has length `1` with `from == "claude-opus-5-5-high"`, `to == "gemini-4-neon-high"`, `reason == "quota_exhausted"`.
  - Post-exit diff guard runs once and reports `src/coder/mod.rs` in `modified_files`.

## `TC-48-04`: Non-Quota Failure Does NOT Trigger Fallback (`DD-48-2`, `DD-48-3`)
- **Location**: `crates/splitflow-coder/src/adapter.rs`
- **Scenario**:
  - Fake `agy` binary fails on `--model claude-opus-5-5-high` with `error[E0425]: cannot find value` (exit code `1`), and records invocation count.
- **Expected Oracle**:
  - Job finishes `JobStatus::Failed` (`exit_code: Some(1)`).
  - `gemini-4-neon-high` is NEVER invoked (`attempted_models == ["claude-opus-5-5-high"]`, no `fallback_events`).

## `TC-48-05`: Supervisor Stop & Remaining-Budget Isolation During Fallback (`DD-48-3`)
- **Location**: `crates/splitflow-supervisor/src/lib.rs`
- **Scenario**:
  1. Primary command prints `RESOURCE_EXHAUSTED` and exits `1`; fallback command succeeds -> single `job_id` succeeds, `post_exit_hook` invoked exactly once, `fallback_events` recorded in persisted `snapshot.json`.
  2. Primary command sleeps and receives `stop()` -> `JobStatus::Stopped`, fallback command is NEVER spawned.

## `TC-48-06`: Gateway `dispatch_coder_job.model_hint` Validation, `DaemonConfig` & Schema Parity (`DD-48-4`)
- **Location**: `crates/splitflowd/tests/gateway_contract.rs` & `crates/splitflowd/src/config.rs`
- **Scenario**:
  1. `dispatch_coder_job` with `model_hint: "--dangerously-skip-permissions"` returns JSON-RPC `-32602` (`INVALID_PARAMS`) synchronously before worktree lookup.
  2. `dispatch_coder_job` with `model_hint: "gemini-4-neon-high"` forwards `spec.model_hint == Some("gemini-4-neon-high")` to the registered coder adapter.
  3. `DaemonConfig` defaults `agy_model_chain` to `["claude-opus-5-5-high", "gemini-4-neon-high"]` and `agy_usage_preflight` to `true`, and parses custom `SPLITFLOW_AGY_MODEL_CHAIN` / `SPLITFLOW_AGY_USAGE_PREFLIGHT`.
  4. Existing `tc_06` contract parity test passes 1:1 between `build_tool_definitions()` and `contracts/mcp-tools.schema.json`.
