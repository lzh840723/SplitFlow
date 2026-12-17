# Frozen Design Specification — Issue #62 (Converging #52 & #54)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#62` (`Refs #52`, `Refs #54`)
- **Title**: `feat(agy-qa,coder,supervisor): 新增 dispatch_agy_qa 本机 Antigravity 免改仓真机实测通道，落地持久化 429 冷却账本 (#54)、滑动空闲看门狗 (#52) 与网关等待钳制`
- **Base Commit (`main`)**: `3b1dc60cea18ef95d563f06dc0687842931a784f`

## 1. Problem Statement & Empirical Root Causes

Live telemetry from `job-1797466645332-aa1f73212888` and local `agy 1.5.32` CLI inspection on macOS revealed four concrete architectural gaps:

1. **No Direct Zero-Modification Local Antigravity Live-App QA Delegation**:
   - Cloud Gemini has no direct macOS GUI control. Track A `run_integration_probe(runtime_kind="tauri")` requires target repositories to embed `/__splitflow/v1/*` loopback hooks first, while `dispatch_local_gemini_gui` depends on AppleScript clipboard automation of `Gemini.app`.
   - Operators need a first-class Channel-2 MCP tool (`dispatch_agy_qa`) that delegates real-app launch, visible foreground macOS window walkthrough, native `screencapture` PNG harvesting, and structured bug reporting directly to local Mac `Antigravity (agy)` **without** requiring `dplan` frozen specs or modifying the target repository first.
2. **Repeated Cross-Job 429 Collisions (`#54`), `agy 1.5.32` Usage JSON Schema Drift & Retired `codex` Quota**:
   - `agy 1.5.32` `agy usage --json` nests quota data under `command.data.groups[]` with `"name": "Claude and GPT models"` and `"buckets": [{ "remaining_fraction": 0, "reset_time": "2026-12-23T03:03:53Z" }, { "disabled": true, "remaining_fraction": 1 }]`. Existing `quota.rs` missed `remaining_fraction` and failed to propagate multi-group labels, AND lacked `<state_dir>/model_cooldowns.json` persistence across jobs/restarts (including `AGY_ERROR` `Resets in 146h46m21s` parsing).
   - `codex` CLI has zero remaining/future quota and must be disabled by default (`SPLITFLOW_ENABLE_CODEX_ENGINE=false`) so accidental `engine="codex"` calls fail fast with an actionable `Unsupported` error.
3. **Headless `agy -p` Permission Deadlock, `stream-json` Log Blindness & Missing Sliding `idle_timeout` (`#52`)**:
   - `agy 1.5.32` requires `--dangerously-skip-permissions` (and `--disable-slash-commands`) when invoked non-interactively with `stdin=/dev/null`; omitting `--dangerously-skip-permissions` caused `gemini-4-neon-high` to block indefinitely on its first tool permission prompt.
   - `stream_filter.rs` dropped JSON events outside a narrow Claude/Codex allowlist, leaving `output.log` empty during Antigravity runs, and `UnixProcessSupervisor` lacked `#52`'s sliding `idle_timeout` + `max_runtime` dual watchdog and `raw_output_bytes` / `last_activity_at` live telemetry.
4. **Cloud Custom MCP ~45s Per-RPC Gateway Timeout**:
   - Long inline waits (`wait_seconds=60..180`) exceed Cloud Gemini's ~45s Custom MCP HTTP proxy deadline. `splitflowd` must clamp server-side blocking duration via `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` (default `25s`) while preserving `0..=180` wire schema compatibility.

## 2. Design Decisions

### DD-62-1: Local Antigravity Live-App QA Delegation (`dispatch_agy_qa` & `AgyLiveQaAdapter`)

1. **Core MCP Tool Contract (`dispatch_agy_qa`, Channel 2 `local_verification`, 9th Core Tool)**:
   - Input parameters (`DispatchAgyQaArgs`):
     - `repo: String` (required): Allowlisted repository name under `SPLITFLOW_REPO_ROOTS`.
     - `issue_number: Option<u64>` (optional, `>= 1` when present): Target issue worktree slot. When omitted, defaults to `DEFAULT_QA_WORKTREE_ISSUE_NUMBER = 999_999` (`../<repo>-wt-999999`) on branch `branch.unwrap_or("qa/splitflow-live-verify")` and auto-invokes `workspace_manager.prepare(...)` so callers can test `main` or any branch with **zero pre-ceremony and zero target-repo edits**. When `Some(n)` is provided, reuses cached `GatewayState::get_prepared_worktree(&repo, n)` or auto-prepares if `branch` is supplied.
     - `branch: Option<String>` (optional): Branch to prepare/checkout when auto-preparing the QA worktree.
     - `install_deps: bool` (default `true`): Forwarded to auto-prepare when preparing an uncached worktree.
     - `test_playbook: String` (required, non-blank, no NUL bytes): Step-by-step live app launch, UI/audio walkthrough, and bug-hunting instructions for local `Antigravity (agy)`.
     - `model_hint: Option<String>` (optional, validated via `validate_hint_token`): Per-job model override; when omitted, uses `SPLITFLOW_AGY_MODEL_CHAIN` + persistent `ModelCooldownLedger` + `agy usage --json` preflight + runtime 429 fallback.
     - `wait_seconds: u64` (default `0`, `0..=180`, clamped server-side by `mcp_max_inline_wait_seconds`).
     - `tail_lines: usize` (default `40`, `0..=200`).
2. **Process-Group Supervision, Desktop Unlock Preflight & Environment**:
   - Channel state directory: `<state_dir>/qa/<job_id>/` (`0o700`) with pre-created `<job_dir>/screenshots/` (`0o700`), supervised by a dedicated `UnixProcessSupervisor` registered under `JobChannelOwner::AgyQa` (`channel = "verifier_agy_qa"`, `engine = "agy_live_qa"`). All child app/server processes spawned by `agy` run inside its Unix `pgid` and are deterministically reaped on exit, timeout, or `stop_job`.
   - Desktop session preflight (`QaDesktopProbe` trait, production macOS implementation checking `/dev/console` ownership & `ioreg -n Root -d1 -a` `CGSSessionScreenIsLocked`/`IOConsoleLocked` when `require_unlocked_desktop=true`): fails fast with `SplitFlowError::Verifier` if the Mac screen is locked.
   - CLI invocation (direct `argv`, no shell):
     `agy -p <compiled_qa_prompt> --output-format stream-json --dangerously-skip-permissions --disable-slash-commands --add-dir <job_dir> [--model <candidate>]`
   - Environment: `CI=false` (ensuring native desktop/Tauri windows render visibly), `GIT_TERMINAL_PROMPT=0`, `SPLITFLOW_QA_JOB_DIR=<job_dir>`, `SPLITFLOW_QA_SCREENSHOT_DIR=<job_dir>/screenshots`, `SPLITFLOW_QA_REPORT_PATH=<job_dir>/qa-report.json`.
3. **Post-Exit Read-Only Tracked-Source Guard, Report Parsing & Screenshot Bridge**:
   - Pre-spawn captures `WorktreeBaseline::capture(&canonical_worktree)`. Post-exit runs `audit_post_run_changes(&canonical_worktree, &baseline, &[])` (`allowed_paths = []`, with `"out"` and `".vite"` added to `EXEMPT_IGNORED_BUILD_DIRS` alongside `"target"`, `"node_modules"`, `"dist"`, `"build"`). Any mutation to tracked files, `HEAD`, or non-exempt files forces `JobStatus::Failed` with `metadata["boundary_violations"]`.
   - Parses `<job_dir>/qa-report.json` (regular non-symlink file `<= 2 MiB` when written): extracts `verdict` (`"passed" | "failed"`), `summary`, `findings` (array), `ui_exceptions`, `console_errors`, and declared `screenshot_paths`, plus auto-discovers validated non-symlink 8-byte-PNG files (`<= 4 MiB`, sorted, up to 10) inside `<job_dir>/screenshots/`. Populates `JobSnapshot.{screenshot_paths, uncaught_exceptions, console_errors}` and `metadata.{qa_verdict, qa_summary, qa_findings, qa_report_present}`; downgrades `Succeeded -> Failed` if `verdict == "failed"`, `!ui_exceptions.is_empty()`, or `!console_errors.is_empty()`.
   - `load_terminal_screenshot_blocks` in `crates/splitflowd/src/tools.rs` maps `"verifier_agy_qa" => Some("qa")` so `poll_job(job_id, include_screenshots=true)` delivers inline MCP `ImageContent` (`image/png`) blocks directly to Cloud Gemini.

### DD-62-2: Persistent 429 Cooldown Ledger (`#54`), `agy 1.5.32` Usage Parser & Codex Disablement

1. **`ModelCooldownLedger` (`crates/splitflow-coder/src/quota.rs`)**:
   - Stored at `<state_dir>/model_cooldowns.json` (`0o600`, atomic `.model_cooldowns.json.tmp.<nonce>` + `sync_all` + `rename`, rejecting symlinks; corrupt or unreadable file fails open with empty map).
   - Keyed by canonical quota key (`infer_agy_model_group(model)` -> `"claude" | "gemini" | "gpt"`, or exact lowercased model slug when group is `None`):
     ```json
     {
       "version": 1,
       "entries": {
         "claude": {
           "cooldown_until_epoch_secs": 1797995033,
           "consecutive_exhaustions": 1,
           "reason": "quota_exhausted",
           "updated_at_epoch_secs": 1797466645
         }
       }
     }
     ```
   - **Duration Resolution**:
     - Parses explicit upstream reset windows from error output (`Resets in (\d+h)?(\d+m)?(\d+s)?`, case-insensitive, including inside `AGY_ERROR: {...}`) or ISO-8601 `reset_time` from `agy usage --json` (clamped to `[base_cooldown_secs, 14 * 86400]`).
     - When no explicit reset duration is present, applies capped exponential backoff: `min(max_cooldown_secs, base_cooldown_secs * 2^(consecutive_exhaustions - 1))` (`DEFAULT_MODEL_COOLDOWN_BASE_SECS = 300`, `DEFAULT_MODEL_COOLDOWN_MAX_SECS = 3600`, configurable via `SPLITFLOW_MODEL_COOLDOWN_BASE_SECS`).
   - **Candidate Resolution & `O(1)` Preflight Skip**:
     - Before spawning `agy` (when `model_hint` is `None` and `agy_model_chain.len() > 1`), consults `ModelCooldownLedger` at `now_epoch_secs`:
       - Active cooldown models are skipped (`metadata["cooldown_skipped_models"]`).
       - If every model before the final candidate is already skipped by the local cooldown ledger (leaving `<= 1` uncooled candidate), `agy usage --json` subprocess preflight is **skipped completely (`0ms`)**.
       - If all models in `agy_model_chain` are currently in cooldown (or exhausted), **Fails Open** by selecting the single candidate with the **earliest `cooldown_until_epoch_secs`** (tie-breaking by chain priority) so recovery is immediately detected without lockout.
   - **Runtime Update & Success Reset**:
     - `SpawnJobRequest` / `CoderSpawnRequest` adds an optional `attempt_outcome_hook: Option<AttemptOutcomeHook>` invoked on each attempt exit `(attempt_label, exit_code, captured_raw_lines, is_quota_exhausted)`:
       - When `is_quota_exhausted == true`, records/extends cooldown in `model_cooldowns.json` (using parsed `Resets in ...` or exponential backoff).
       - When `exit_code == Some(0)`, clears any cooldown entry for `attempt_label` in `model_cooldowns.json`.
2. **Real `agy 1.5.32` `usage --json` Schema Support**:
   - `extract_object_groups` collects **all** matching canonical groups in a string (so `"Claude and GPT models"` yields `{"claude", "gpt"}`), and `inspect_usage_node` propagates `BTreeSet<&'static str>` to nested `buckets` arrays.
   - `is_entry_exhausted` returns `false` when `"disabled": true`, and treats `"remaining_fraction" <= 0.0` as exhausted alongside existing `remaining*` / `used_percent` fields; any parsed `reset_time` RFC 3339 timestamp on an exhausted bucket is persisted to `ModelCooldownLedger`.
3. **Default `codex` Engine Disablement**:
   - `CoderConfig.enable_codex_engine: bool` (default `false`) and `DaemonConfig.enable_codex_engine: bool` (`SPLITFLOW_ENABLE_CODEX_ENGINE`, default `false`).
   - When `enable_codex_engine == false`, `assembly.rs` omits registering `CoderEngineKind::Codex` (and `HeadlessCoderAdapter::dispatch_coding` rejects `CoderEngineKind::Codex` with `SplitFlowError::Unsupported("codex engine is disabled by default (no quota; set SPLITFLOW_ENABLE_CODEX_ENGINE=true to re-enable); use engine='agy'")`). Note: `CoderConfig::default()` in unit-test library helpers keeps `enable_codex_engine: true` ONLY if needed? No — making `DaemonConfig` default `SPLITFLOW_ENABLE_CODEX_ENGINE=false` while `build_engine_command` remains a pure argv builder preserves `tc03` argv unit test AND enforces fail-closed `codex` rejection in both `DaemonConfig`/`assembly` and `HeadlessCoderAdapter` when `enable_codex_engine=false`!

### DD-62-3: Sliding `idle_timeout` + `max_runtime` (`#52`), `agy` Flags & `stream_filter.rs`

1. **Dual-Layer Watchdog (`crates/splitflow-supervisor`)**:
   - `SpawnJobRequest` adds:
     - `pub job_id: Option<String>` (validated via `validate_job_id` when `Some`),
     - `pub create_subdirs: Vec<String>` (e.g. `["screenshots"]`),
     - `pub idle_timeout: Option<Duration>` (when `Some(d)` with `d >= 50ms`, enforces sliding inactivity watchdog; `None` disables idle timeout),
     - `pub attempt_outcome_hook: Option<AttemptOutcomeHook>`.
   - `pump_stream` atomically increments `raw_output_bytes: AtomicU64` and updates `last_activity_mono_ms: AtomicU64` + `last_activity_epoch_ms: AtomicU64` on **every non-empty byte chunk** read from `stdout` or `stderr` (before `line_transform`).
   - `supervise_job` monitors both `overall_deadline = started + max_runtime` and sliding `idle_deadline = last_activity + idle_timeout` (resetting `last_activity` upon spawning a `fallback_candidate` while preserving `overall_deadline`):
     - On `idle_timeout` breach: terminates `-pgid`, sets `JobStatus::TimedOut`, `metadata["timeout_reason"] = "idle_timeout"`, and `metadata["idle_timeout_seconds"]` / `metadata["idle_elapsed_seconds"]`.
     - On `max_runtime` breach: terminates `-pgid`, sets `JobStatus::TimedOut`, `metadata["timeout_reason"] = "max_runtime"`.
   - `poll` and terminal snapshots populate `metadata["raw_output_bytes"]` and `metadata["last_activity_at"]` (RFC 3339 UTC) so callers always see live heartbeat activity even during silent thinking/tool phases.
2. **Non-Interactive `agy` CLI Flags (`crates/splitflow-coder/src/prompt.rs`)**:
   - `build_engine_command` for `CoderEngineKind::Agy` emits:
     `["-p", compiled_prompt, "--output-format", "stream-json", "--dangerously-skip-permissions", "--disable-slash-commands", ...optional --model / --effort]`.
3. **Antigravity / Gemini `stream-json` Condenser (`crates/splitflow-coder/src/stream_filter.rs`)**:
   - Recognizes `AGY_ERROR: {...}` prefixed lines and extracts concise `[error] <short_error|message>`.
   - Recognizes Antigravity/Gemini event shapes: `function_call` / `functionCall`, `function_response` / `functionResponse`, `tool_call` / `tool_calls`, `progress` / `status` / `step`, and assistant messages carrying `tool_calls` or `functionCall` parts.
   - Also teaches `quota::is_quota_exhausted_output` to strip leading `AGY_ERROR:` prefix before JSON error-event inspection and adds `"third-party quota reached"` to quota markers.

### DD-62-4: Server-Side MCP Inline-Wait Clamp & 1:1 Schema / Skill Sync

1. **`DaemonConfig.mcp_max_inline_wait_seconds`** (`SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS`, default `25`, range `1..=180`):
   - Wire input validation still accepts `wait_seconds` in `0..=180` (rejecting `> 180` with JSON-RPC `-32602`).
   - Whenever `wait_seconds > 0`, `effective_wait = args.wait_seconds.min(self.state.config.mcp_max_inline_wait_seconds)` bounds the actual server-side wait on `poll_job`, `dispatch_coder_job`, `run_integration_probe`, `dispatch_agy_qa`, and `gh_pr_wait_review`, recording `metadata["wait_clamped_to_seconds"]` when clamped.
2. **1:1 Contract & Documentation Sync**:
   - Update `contracts/mcp-tools.schema.json` (`tools` length `9`), `SPLITFLOW_MCP_INSTRUCTIONS` (`<= 1200` bytes, highlighting `dispatch_agy_qa` and `wait_seconds=25`), `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, and `README.md`.
