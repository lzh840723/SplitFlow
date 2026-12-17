# Test Design & Independent Oracles — Issue #62 (Converging #52 & #54)

All test cases construct **independent expected oracles** without delegating ground-truth computation to the implementation under test.

## Test Matrix

### TC-62-01: Dual-Layer `idle_timeout` vs `max_runtime` Watchdog & Live Byte Telemetry (`DD-62-3`, `#52`)
- **Target**: `crates/splitflow-supervisor`
- **Scenarios & Independent Oracles**:
  1. **Active heartbeat outlives single `idle_timeout` window**: `idle_timeout = 180ms`, `max_runtime = 2s`; child emits 4 lines spaced `90ms` apart (`360ms > 180ms`) even when `line_transform` drops intermediate lines (`None`) -> `status == JobStatus::Succeeded`, `metadata["raw_output_bytes"].as_u64() > 0`, `metadata["last_activity_at"]` is non-empty RFC 3339 string.
  2. **Silent hang tripped by `idle_timeout`**: `idle_timeout = 150ms`, `max_runtime = 5s`; child prints `"START"` then `sleep 30` (with grandchild witness PID) -> terminates in `< 1.5s`, `status == JobStatus::TimedOut`, `metadata["timeout_reason"] == "idle_timeout"`, grandchild PID reaped.
  3. **Infinite noisy loop tripped by `max_runtime`**: `idle_timeout = 500ms`, `max_runtime = 220ms`; child prints continuously every `30ms` -> terminates near `220ms`, `status == JobStatus::TimedOut`, `metadata["timeout_reason"] == "max_runtime"`.
  4. **Fallback resets `idle_timeout` timer**: primary exits immediately with 429; fallback emits chunks within `idle_timeout` -> `status == JobStatus::Succeeded`.

### TC-62-02: Persistent `ModelCooldownLedger`, `Resets in XhYmZs` & `agy 1.5.32` `usage --json` (`DD-62-2`, `#54`)
- **Target**: `crates/splitflow-coder/src/quota.rs` & `adapter.rs`
- **Scenarios & Independent Oracles**:
  1. **Real `agy 1.5.32` `usage --json` payload**: verbatim JSON with `"Claude and GPT models"` (`remaining_fraction: 0`, `reset_time: "2026-12-23T03:03:53Z"`, plus second bucket `disabled: true, remaining_fraction: 1`) and `"Gemini Models"` (`remaining_fraction: 0.5668`) -> returns exhausted groups `{"claude", "gpt"}` (and NOT `"gemini"`).
  2. **`AGY_ERROR` `Resets in 146h46m21s` duration parser**: exact arithmetic oracle `146*3600 + 46*60 + 21 == 528_381` seconds.
  3. **Cross-job & cross-restart persistence (`0o600`)**: Job A hits `AGY_ERROR` 429 on `claude-opus-5-5-high` and falls back to `gemini-4-neon-high`; inspect `<state_dir>/model_cooldowns.json` permissions (`mode & 0o777 == 0o600`); instantiate fresh `HeadlessCoderAdapter` for Job B -> `claude-opus-5-5-high` AND `agy usage --json` are skipped in `O(1)` (`0` `usage` calls, `0` `claude` spawns), `metadata["cooldown_skipped_models"] == ["claude-opus-5-5-high"]`.
  4. **Exponential backoff, success reset, corrupt JSON self-heal & all-cooled Fail-Open**:
     - Consecutive 429s without explicit reset string scale `300s -> 600s -> 1200s` capped at `3600s`; clean `exit 0` removes cooldown entry.
     - Corrupt `model_cooldowns.json` (`"{broken"`) fails open without error and overwrites cleanly on next write.
     - When both `claude-opus-5-5-high` (`until = T+900`) and `gemini-4-neon-high` (`until = T+120`) are in cooldown, Fail-Open picks earliest-expiring `gemini-4-neon-high`.

### TC-62-03: `codex` Default Disablement Guard (`DD-62-2`)
- **Target**: `crates/splitflowd/src/{config.rs,assembly.rs}` & `crates/splitflow-coder`
- **Independent Oracle**:
  - Default `DaemonConfig` sets `enable_codex_engine == false`; `dispatch_coder_job` with `engine: "codex"` returns MCP domain error `isError: true` (`"unsupported"`) mentioning `SPLITFLOW_ENABLE_CODEX_ENGINE` with `0` subprocesses spawned. Setting `SPLITFLOW_ENABLE_CODEX_ENGINE=true` re-enables registration.

### TC-62-04: Non-Interactive `agy` CLI Flags & Antigravity `stream-json` Condenser (`DD-62-3`)
- **Target**: `crates/splitflow-coder/src/{prompt.rs,stream_filter.rs}`
- **Independent Oracle**:
  - `build_engine_command` for `CoderEngineKind::Agy` includes `"--dangerously-skip-permissions"` and `"--disable-slash-commands"`.
  - `condense_coder_output_line` formats `AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED..."}` as `[error] RESOURCE_EXHAUSTED...`, formats Gemini/Antigravity `functionCall` / `tool_call` / `progress` events concisely (`<= 320` chars, suppressing file content payloads), and still drops `content_block_delta` / `thinking_delta` noise (`None`).

### TC-62-05: `AgyLiveQaAdapter` E2E — Clean Live Walkthrough, PNG Harvesting & Read-Only Source Guard (`DD-62-1`)
- **Target**: `crates/splitflow-coder/src/qa.rs` & `crates/splitflow-supervisor`
- **Scenarios & Independent Oracles**:
  1. **Happy-path QA run**: fake `agy` verifies `CI=false`, `--dangerously-skip-permissions`, `--add-dir <job_dir>`, writes valid PNG to `$SPLITFLOW_QA_SCREENSHOT_DIR/01-deck.png` and `qa-report.json` (`verdict: "passed"`, 1 finding) + touches gitignored `target/qa-cache` -> `JobStatus::Succeeded`, `screenshot_paths` contains canonical `01-deck.png`, `metadata["qa_findings"]` preserved, worktree git status clean.
  2. **Tracked source mutation blocked (Fail-Closed)**: fake `agy` appends to tracked `src/coder/mod.rs` and writes `verdict: "passed"` -> post-exit guard overrides to `JobStatus::Failed` with `metadata["boundary_violations"]` listing `src/coder/mod.rs`.
  3. **Locked macOS desktop preflight**: injected `QaDesktopProbe` reporting `screen_locked: true` fails fast with `SplitFlowError::Verifier` before spawning `agy`.

### TC-62-06: MCP `dispatch_agy_qa` Zero-Ceremony Auto-Worktree & `poll_job(include_screenshots=true)` Bridge (`DD-62-1`)
- **Target**: `crates/splitflowd/src/{tools.rs,assembly.rs}` & `crates/splitflowd/tests/{gateway_contract.rs,cli_and_assembly.rs}`
- **Independent Oracle**:
  - Calling `dispatch_agy_qa(repo="DemoRepo", test_playbook="Launch app and check splash")` **without** prior `workspace_prepare` or `issue_number` auto-prepares isolated worktree (`issue_number = 999999`, branch `"qa/splitflow-live-verify"`), runs QA job under `<state_dir>/qa/<job_id>/`, and `poll_job(job_id, include_screenshots=true)` returns 1 JSON text block + 1 `image/png` `ImageContent` block matching exact PNG bytes!

### TC-62-07: Server-Side `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` Clamp (`DD-62-4`)
- **Target**: `crates/splitflowd/src/{config.rs,tools.rs}`
- **Independent Oracle**:
  - Default `cfg.mcp_max_inline_wait_seconds == 25`.
  - Configuring `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS=1` and calling `poll_job(job_id="job-still-running", wait_seconds=120)` returns HTTP 200 `RUNNING` snapshot in `< 2.5s` (never blocking 120s and never returning `-32602`), with `metadata["wait_clamped_to_seconds"] == 1`.

### TC-62-08: 9-Core-Tool Schema Parity & `SPLITFLOW_MCP_INSTRUCTIONS <= 1200` Bytes (`DD-62-4`)
- **Target**: `contracts/mcp-tools.schema.json`, `crates/splitflowd/src/tools.rs`, `skills/splitflow-orchestrator/SKILL.md`
- **Independent Oracle**:
  - `tools/list` matches `contracts/mcp-tools.schema.json` (`9` core tools; `19` tools when `enable_builtin_github_tools=true`) 1:1 on `name`, `description`, and `inputSchema`; `SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200`.
