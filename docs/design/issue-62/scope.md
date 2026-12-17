# Issue #62 Authorized Scope (`dflow` v3)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#62` — `feat(agy-qa,coder,supervisor): 新增 dispatch_agy_qa 本机 Antigravity 免改仓真机实测通道，落地持久化 429 冷却账本 (#54)、滑动空闲看门狗 (#52) 与网关等待钳制`
- **Converged Related Issues**: `Refs #52` (`idle_timeout` + `max_runtime` dual watchdog), `Refs #54` (cross-job persistent `model_cooldowns.json` ledger) — Note: workflow authorization strictly covers `Issue #62` only (`dflow` rule: batch/related references do not expand close authorization to other Issues unless explicitly requested).
- **Baseline Commit (`main`)**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff`
- **Historical Context**: Supersedes and normalizes initial non-v3 draft merged in PR `#63` (`e2fd0f3490062c5e2cf54ed128da29d6daed2846`) onto current `main` (`46198c4`) with `dflow` v3 `scope.md`, machine-checked `traceability.json`, `execution-plan.json`, and independent subagent `design-reviewer` audit.
- **Authorization Source**: User explicitly invoked `/dflow 62` in Antigravity conversation `5796da24-330d-4340-b951-5831a94151b3` on `2026-12-18T07:56:49+09:00` (verbatim command: `/dflow 62`).
- **Allow Merge**: `true` (explicit `dflow` continuous mode without `--no-merge`; authorizes pure-docs PR merge & cleanup, implementation PR creation, post-gate merge, Issue `#62` close, and safe cleanup of proven Issue `#62` worktrees/branches; does not authorize production deployment or live trading).

## Requirements & Acceptance Criteria (from Issue #62)

- `REQ-62-01` (**AC-1 — 本机 `Antigravity (agy)` 免改仓真机实测闭环 `dispatch_agy_qa`**):
  - Expose `dispatch_agy_qa` as the 9th core MCP tool in Channel 2 without requiring prior `docs/design/` specs or target-repository code edits.
  - When `issue_number` is omitted, automatically prepare and fast-forward a dedicated isolated QA worktree (`../<repo>-wt-999999`, default branch `qa/splitflow-live-verify` tracking the latest remote default branch, or tracking `origin/<branch>` when `branch` is specified); when `issue_number` is provided, reuse the corresponding isolated worktree (or prepare it if `branch` is also supplied).
  - Run local `agy` in a visible macOS desktop environment (`CI=false` + macOS console/screen-lock preflight), injecting `SPLITFLOW_QA_JOB_DIR`, `SPLITFLOW_QA_SCREENSHOT_DIR`, and `SPLITFLOW_QA_REPORT_PATH` under `<state_dir>/qa/<job_id>/`.
  - Harvest `<state_dir>/qa/<job_id>/screenshots/*.png` and mandatory `qa-report.json`; Fail-Closed (`JobStatus::Failed`) if `qa-report.json` is missing/malformed/failed, if `ui_exceptions` or `console_errors` are non-empty, or if tracked source / non-exempt files in the target worktree were mutated (`allowed_paths = []`).
  - Calling `poll_job(include_screenshots=true)` on a terminal `verifier_agy_qa` job returns validated inline PNG `ImageContent` blocks.

- `REQ-62-02` (**AC-2 — 跨任务持久化模型冷却账本 (`#54`) 与 `codex` 默认停用**):
  - Persist 429 / `RESOURCE_EXHAUSTED` cooldowns (including `AGY_ERROR: {...}` with `Resets in XhYmZs` and `agy 1.5.32` `agy usage --json` `remaining_fraction` / `reset_time`) atomically at `0o600` in `<state_dir>/model_cooldowns.json`.
  - During active cooldown windows, subsequent `dispatch_coder_job` and `dispatch_agy_qa` calls skip cooled models in `O(1)` (avoiding repeated 429 hits and skipping redundant `agy usage --json` subprocess spawns when `<= 1` uncooled candidate remains), recording `metadata["cooldown_skipped_models"]`.
  - When all models in `SPLITFLOW_AGY_MODEL_CHAIN` are in cooldown, Fail-Open by picking the candidate with the earliest `cooldown_until_epoch_secs`; automatically clear the model's cooldown entry upon clean `exit 0` completion; self-heal (Fail-Open) if `model_cooldowns.json` is corrupt.
  - Disable `codex` engine by default (`SPLITFLOW_ENABLE_CODEX_ENGINE=false`), rejecting `engine="codex"` fail-fast with a clear `Unsupported` message unless explicitly enabled.

- `REQ-62-03` (**AC-3 — 滑动空闲看门狗 (`#52`)、无头非交互参数与流日志可见性**):
  - Extend `UnixProcessSupervisor` with sliding `idle_timeout` + hard `max_runtime` dual-layer timeout supervision: ongoing `stdout`/`stderr` byte output extends `idle_timeout` up to `max_runtime`; silence exceeding `idle_timeout` cascades `SIGTERM -> SIGKILL` to `-pgid` and sets `JobStatus::TimedOut` with `metadata["timeout_reason"] = "idle_timeout"` (`"max_runtime"` for hard cap), resetting the idle timer across `fallback_candidates` transitions while sharing remaining `max_runtime`.
  - Expose live `metadata["raw_output_bytes"]` and `metadata["last_activity_at"]` (RFC 3339 UTC) on running and terminal snapshots.
  - Pass non-interactive flags (`--dangerously-skip-permissions`, `--disable-slash-commands`) to headless `agy -p` invocations, and upgrade `stream_filter.rs` to condense Antigravity/Gemini `stream-json` tool calls, tool responses, progress events, and `AGY_ERROR: {...}` diagnostics without silent log blindness.

- `REQ-62-04` (**AC-4 — 服务端内联等待安全钳制与 1:1 契约门禁**):
  - Add `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` (default `25`, range `1..=180`) to clamp server-side blocking waits across long-poll/inline-wait MCP tools below Cloud Gemini's ~45s Custom MCP HTTP proxy deadline while preserving `0..=180` wire input schema compatibility.
  - Keep `SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200` bytes, enforce 1:1 parity between `tools/list` and `contracts/mcp-tools.schema.json` across all 9 core tools, synchronize `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, and `README.md` surgical updates, and pass `cargo test --workspace`.

## In-Scope / Out-of-Scope

- **In-Scope**:
  - `Cargo.lock` (incidental workspace lockfile sync when crate dependencies change)
  - `crates/splitflow-supervisor/src/{config.rs,supervisor.rs,lib.rs}`
  - `crates/splitflow-coder/Cargo.toml` and `crates/splitflow-coder/src/{lib.rs,config.rs,diff_guard.rs,prompt.rs,qa.rs,quota.rs,spawner.rs,stream_filter.rs,adapter.rs}`
  - `crates/splitflowd/src/{lib.rs,config.rs,state.rs,assembly.rs,doctor.rs,tools.rs,github_tools.rs}` and `crates/splitflowd/tests/{cli_and_assembly.rs,gateway_contract.rs,github_tools_e2e.rs,ops_tools_e2e.rs}`
  - `contracts/mcp-tools.schema.json`, `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, `README.md`, `docs/design/issue-62/**`
- **Out-of-Scope**:
  - Mutating frozen public traits or enum signatures in `crates/splitflow-core` (`WorkspaceManagerAdapter`, `LocalVerifierAdapter`, `CoderEngineAdapter`, `JobSupervisor`, `JobStatus`).
  - Modifying `crates/splitflow-auth` OAuth 2.1 authentication flows.
  - Closing separate Issues `#52` or `#54` without explicit user authorization for those Issue numbers.
