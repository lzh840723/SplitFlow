# Issue #48 Frozen Design: `agy` Model Priority Chain, 0-Token Quota Preflight & 429 Auto-Fallback

- **Issue**: `lzh840723/SplitFlow#48`
- **Target Crates / Files**:
  - `crates/splitflow-coder`
  - `crates/splitflow-supervisor`
  - `crates/splitflowd`
  - `contracts/mcp-tools.schema.json`
  - `README.md`
- **Out of Scope**:
  - No changes to frozen `splitflow-core` trait signatures (`CoderEngineAdapter`, `JobSupervisor`).
  - No cross-engine fallback (e.g., `agy` never falls back to `claude` or `codex` CLI).

---

## Architecture Overview

When `dispatch_coder_job` runs with `engine = agy`, SplitFlow resolves an ordered model priority chain:
1. **Default chain**: `["claude-opus-5-5-high", "gemini-4-neon-high"]` (overridable via `SPLITFLOW_AGY_MODEL_CHAIN` env var, or single-job override via `dispatch_coder_job.model_hint`).
2. **Pre-flight 0-Token quota check** (enabled by default via `SPLITFLOW_AGY_USAGE_PREFLIGHT=true`): before spawning `agy -p`, when `candidate_models.len() > 1`, `splitflow-coder` runs `agy usage --json` with a bounded 3s timeout. Any leading model whose inferred model group (`claude` / `gemini` / `gpt`) reports `0` remaining / `exhausted` is skipped immediately. Any preflight failure (binary unsupported, timeout, invalid JSON, or all models appearing exhausted) **fails open** so normal coding is never blocked.
3. **In-flight 429 / `RESOURCE_EXHAUSTED` fallback**: `splitflow-coder` passes the primary command plus ordered `fallback_candidates` and a pure `retry_on_failure` predicate to `CoderProcessSpawner` -> `UnixProcessSupervisor`. If an attempt exits naturally with non-zero status and its captured output contains unambiguous quota-exhaustion markers, the supervisor transitions to the next candidate **within the same `job_id` and remaining `max_runtime` budget**, appends a transition line to `output.log`, updates `snapshot.metadata` (`selected_model`, `attempted_models`, `fallback_events`), and runs `post_exit_hook` (Git diff boundary guard) **once** after the final attempt terminates.

---

## Detailed Design (`DD-48-1` .. `DD-48-4`)

### `DD-48-1`: Model Chain Configuration & Validation (`splitflow-coder`)

- Constants in `crates/splitflow-coder/src/config.rs` (re-exported in `lib.rs`):
  - `pub const DEFAULT_AGY_MODEL_CHAIN: &[&str] = &["claude-opus-5-5-high", "gemini-4-neon-high"];`
  - `pub const MAX_MODEL_CHAIN_LEN: usize = 8;`
  - `pub const DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS: u64 = 3_000;`
- Extend `CoderConfig`:
  - `pub agy_model_chain: Vec<String>` (default: `DEFAULT_AGY_MODEL_CHAIN` mapped to `String`)
  - `pub agy_usage_preflight: bool` (default: `true`)
  - `pub usage_preflight_timeout: Duration` (default: `Duration::from_millis(DEFAULT_USAGE_PREFLIGHT_TIMEOUT_MS)`)
- Helper `pub fn parse_model_chain(raw: &str) -> SplitFlowResult<Vec<String>>`:
  - If `raw.trim().is_empty()`, returns `Ok(Vec::new())` (explicitly disables forced `--model` flag).
  - Splits on `,`, trims each token; rejects any empty segment (e.g. `"a,,b"` or trailing comma).
  - Validates every token via `validate_hint_token(token, "agy_model_chain")` (blocks leading `-`, whitespace, control chars, disallowed symbols, length > 128).
  - Deduplicates preserving first-seen order; rejects resulting length `> MAX_MODEL_CHAIN_LEN` with `SplitFlowError::ContractViolation`.
- Export `pub fn validate_hint_token(hint: &str, field_name: &str) -> SplitFlowResult<()>` from `splitflow_coder` so `splitflowd` can validate `model_hint` synchronously before worktree lookup.
- Support `SPLITFLOW_AGY_MODEL_CHAIN` and `SPLITFLOW_AGY_USAGE_PREFLIGHT` in `CoderConfig::from_env()`.
- `build_engine_command` remains backwards-compatible: it reads `spec.model_hint` directly without mutating its signature.

### `DD-48-2`: 0-Token Quota Preflight & Runtime Quota Detector (`crates/splitflow-coder/src/quota.rs`)

- `pub fn infer_agy_model_group(model_slug: &str) -> Option<&'static str>`:
  - Case-insensitive match:
    - contains `"claude"` -> `Some("claude")`
    - contains `"gemini"` or `"neon"` or `"hydrogen"` or `"carbon"` -> `Some("gemini")`
    - contains `"gpt"` -> `Some("gpt")`
    - otherwise `None` (never skipped in preflight).
- `pub fn parse_agy_usage_exhausted_groups(raw_stdout: &str) -> BTreeSet<String>`:
  - Parses JSON output from `agy usage --json` (supports top-level array, object with `quotas`/`groups`/`limits`/`models` array, or map keyed by group name).
  - Extracts group identity from keys/fields (`group`, `model_group`, `name`, `label`, `family`, `models`, or parent map key) mapped to canonical `"claude"` / `"gemini"` / `"gpt"`.
  - Marks a group exhausted if ANY entry/window for that group has:
    - `exhausted == true`, OR
    - string `status` in `["exhausted", "depleted", "rate_limited"]` (case-insensitive), OR
    - numeric `remaining`, `remaining_percent`, `remaining_pct`, `percent_remaining`, `available` equal to `0` (`<= 0.0`), OR
    - numeric `used_percent`, `percent_used` `>= 100.0`.
  - Returns empty set on any parse failure (fail-open).
- `pub async fn probe_agy_exhausted_groups(agy_bin: &Path, cwd: &Path, env: &BTreeMap<String, String>, timeout: Duration) -> BTreeSet<String>`:
  - Spawns `Command::new(agy_bin).args(["usage", "--json"])` directly (no shell), `stdin(Stdio::null())`, `kill_on_drop(true)`, bounded by `timeout`.
  - On non-zero exit, spawn error, or timeout: returns empty set (fail-open).
- `pub fn resolve_agy_candidate_models(spec_model_hint: Option<&str>, config_chain: &[String], exhausted_groups: &BTreeSet<String>) -> (Vec<Option<String>>, Vec<String>)`:
  - If `spec_model_hint` is `Some(m)`: returns `(vec![Some(m.to_owned())], vec![])` (explicit per-job override never silently switches models).
  - If `config_chain.is_empty()`: returns `(vec![None], vec![])`.
  - Otherwise, if `config_chain.len() > 1`, partitions leading/candidate models whose inferred group is in `exhausted_groups` into `skipped`. If **every** model in `config_chain` would be skipped, fails open and returns all `config_chain` models with `skipped = vec![]`.
- `pub fn is_quota_exhausted_output(lines: &[String]) -> bool`:
  - Case-insensitive scan of captured attempt output lines. Returns `true` iff any line matches:
    - `"resource_exhausted"`
    - `"exhausted your capacity"`
    - `"quota exceeded"` / `"quota has been exceeded"` / `"out of quota"` / `"quota limit"` / `"weekly limit reached"` / `"five-hour limit"` / `"5-hour limit"`
    - `"http 429"` OR (`"429"` combined with `"quota"` or `"rate limit"` or `"too many requests"` or `"capacity"`).
  - Returns `false` for ordinary compilation, test, git, or auth (`401`/`403`) failures.

### `DD-48-3`: Same-`job_id` Fallback Supervision (`splitflow-supervisor` & `splitflow-coder`)

- Define `FallbackCommandCandidate { pub label: String, pub program: OsString, pub args: Vec<OsString> }` and `RetryOnFailurePredicate = Arc<dyn Fn(Option<i32>, &[String]) -> bool + Send + Sync>`.
- Add fields to `CoderSpawnRequest` (`crates/splitflow-coder/src/spawner.rs`) and `SpawnJobRequest` (`crates/splitflow-supervisor/src/supervisor.rs`):
  - `pub attempt_label: Option<String>` (primary candidate label, e.g. `"claude-opus-5-5-high"`)
  - `pub fallback_candidates: Vec<FallbackCommandCandidate>`
  - `pub retry_on_failure: Option<RetryOnFailurePredicate>`
- In `UnixProcessSupervisor::supervise_job` and `LocalTestSupervisor::spawn_coder_process`:
  - Track a single `overall_deadline = Instant::now() + max_runtime`.
  - Capture a bounded ring buffer (max 256 lines) of **raw** stdout/stderr lines for the current attempt (prior to or alongside `line_transform` so quota error strings are never lost by stream filtering).
  - On `TerminationTrigger::NaturalExit` with `provisional_status == JobStatus::Failed`:
    - Check `stop_rx.try_recv()` first; if a stop arrived, honor `JobStatus::Stopped` immediately without spawning a fallback.
    - Check if `next_candidate` exists, `retry_on_failure` returns `true`, and `overall_deadline > Instant::now()`.
    - If yes:
      - Log `[splitflow] model '<prev>' exhausted quota (exit_code=<code:?); falling back to '<next>'` to `output.log`.
      - Update `snapshot.metadata`:
        - `selected_model`: `next.label`
        - `attempted_models`: append `next.label`
        - `fallback_events`: append `{"from": prev_label, "to": next.label, "exit_code": exit_code, "reason": "quota_exhausted"}`
      - Spawn next candidate in a fresh Unix process group (`process_group(0)`), update `handle.lifecycle` to `LifecycleState::Active { pgid: new_pgid }` and `snapshot.metadata["pgid"] = json!(new_pgid)`, write `snapshot.json` (`JobStatus::Running`), notify `watch_tx`, and continue supervision loop with remaining time budget.
      - If spawning the fallback binary fails, fail closed with `spawn_error` metadata and proceed to terminal finalization.
  - Run `post_exit_hook` / `post_exit_audit` **exactly once** after the final attempt finishes, then transition to terminal status.
- In `HeadlessCoderAdapter::dispatch_coding`:
  - Populate `initial_metadata` with:
    - `selected_model` (if `Some(model)`)
    - `attempted_models` (initial `[selected_model]`)
    - `model_chain` (configured/effective candidate list)
    - `quota_preflight_skipped` (when non-empty)
  - Build primary `(program, args)` for candidate 0 and `FallbackCommandCandidate` entries for candidates `1..`, attaching `retry_on_failure = Some(Arc::new(|_code, lines| is_quota_exhausted_output(lines)))` when `fallback_candidates` is non-empty.

### `DD-48-4`: Gateway Config, MCP Contract & Documentation (`splitflowd`, `contracts/`, `README.md`)

- `DaemonConfig` (`crates/splitflowd/src/config.rs`):
  - `pub agy_model_chain: Vec<String>` from `SPLITFLOW_AGY_MODEL_CHAIN` (default: `["claude-opus-5-5-high", "gemini-4-neon-high"]`, validated via `splitflow_coder::parse_model_chain`).
  - `pub agy_usage_preflight: bool` from `SPLITFLOW_AGY_USAGE_PREFLIGHT` (default: `true`).
- `crates/splitflowd/src/assembly.rs`:
  - Wire `agy_model_chain` and `agy_usage_preflight` into `CoderConfig` for all registered adapters.
  - Forward `attempt_label`, `fallback_candidates`, and `retry_on_failure` in `SupervisorCoderSpawner::spawn_coder_process`.
- `crates/splitflowd/src/tools.rs` & `contracts/mcp-tools.schema.json`:
  - Add optional `#[serde(default)] pub model_hint: Option<String>` to `DispatchCoderJobArgs`.
  - Validate `args.model_hint` via `splitflow_coder::validate_hint_token` BEFORE worktree lookup -> return `-32602` (`ErrorData::invalid_params`) on violation.
  - Pass `model_hint: args.model_hint` into `CoderTaskSpec`.
  - Add `"model_hint"` property to `dispatch_coder_job` in both `build_tool_definitions()` and `contracts/mcp-tools.schema.json` (1:1 identical).
- `README.md`:
  - Document `SPLITFLOW_AGY_MODEL_CHAIN` (default `claude-opus-5-5-high,gemini-4-neon-high`) and `SPLITFLOW_AGY_USAGE_PREFLIGHT` (default `true`).
