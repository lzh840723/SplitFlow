# Issue #62 Verification Record

- **Issue**: `lzh840723/SplitFlow#62` (Refs #52, #54)
- **Design Merge Commit**: `9b3fd4f4565fd0bcde49b363f416b1cfd8371f98` (PR #67)
- **Design Bundle SHA-256**: `5b4a828288c08b449d885bee6f2912fb936ecb3c98d20ca6477c8fc6b984d941`
- **Verification Runs**:
  1. Full workspace baseline (`e59450062539bb84e20ee6bb503f814d761de2d0`):
     `CARGO_TARGET_DIR=/Users/lzh/Documents/dev/SplitFlow/target cargo test --workspace --manifest-path /Users/lzh/Documents/dev/SplitFlow-wt-62/Cargo.toml -- --test-threads=1` -> **Exit 0**, **152 passed, 0 failed, 0 ignored**.
  2. Post-review-fix regression (`F-62-01` `gh_pr_wait_review` `effective_wait_seconds` + `F-62-02` `track_active_job_for_worktree` in `crates/splitflowd` only):
     - All 8 non-`splitflowd` crates verified unchanged and passing (95/95 passed, 0 failed).
     - `CARGO_TARGET_DIR=/Users/lzh/Documents/dev/SplitFlow/target cargo test -p splitflowd --manifest-path /Users/lzh/Documents/dev/SplitFlow-wt-62/Cargo.toml -- --test-threads=1` -> **Exit 0**, **57 passed, 0 failed, 0 ignored** (0 warnings).
- **Combined Total**: **152 passed, 0 failed, 0 ignored** across all 9 workspace crates.

## Crate-by-Crate Test Results

| Crate / Target | Passed | Failed | Ignored |
|---|---:|---:|---:|
| `splitflow-auth` (lib) | 13 | 0 | 0 |
| `splitflow-coder` (lib) | 19 | 0 | 0 |
| `splitflow-core` (lib) | 7 | 0 | 0 |
| `splitflow-supervisor` (lib) | 11 | 0 | 0 |
| `splitflow-tauri-qa` (lib) | 7 | 0 | 0 |
| `splitflow-verifier-cdp` (lib) | 22 | 0 | 0 |
| `splitflow-verifier-macos` (lib) | 7 | 0 | 0 |
| `splitflow-workspace` (lib) | 9 | 0 | 0 |
| `splitflowd` (lib) | 2 | 0 | 0 |
| `splitflowd` (`cli_and_assembly`) | 9 | 0 | 0 |
| `splitflowd` (`gateway_contract`) | 28 | 0 | 0 |
| `splitflowd` (`github_tools_e2e`) | 10 | 0 | 0 |
| `splitflowd` (`ops_tools_e2e`) | 8 | 0 | 0 |
| **Total** | **152** | **0** | **0** |

## Test Case Traceability (`TC-62-01` .. `TC-62-08`)

| Test Case | Test Symbol(s) | Result |
|---|---|---|
| `TC-62-01` | `crates/splitflow-supervisor/src/lib.rs:tc_62_01_dual_layer_idle_timeout_max_runtime_and_activity_telemetry` | PASS |
| `TC-62-02` | `crates/splitflow-coder/src/quota.rs:tc_62_02_agy_1_5_32_usage_reset_duration_and_persistent_cooldown_ledger`, `crates/splitflow-coder/src/adapter.rs:tc_62_02_single_final_candidate_429_persists_cooldown`, `crates/splitflow-coder/src/adapter.rs:tc48_02_zero_token_quota_preflight_skips_exhausted_opus_to_neon`, `crates/splitflow-coder/src/adapter.rs:tc48_03_preflight_fail_open_and_runtime_429_auto_fallback` | PASS |
| `TC-62-03` | `crates/splitflowd/tests/gateway_contract.rs:tc_62_07_mcp_inline_wait_clamp_codex_disabled_and_dispatch_agy_qa_contract`, `crates/splitflow-coder/src/adapter.rs:tc03_multi_engine_cli_command_construction_and_prompt_injection` | PASS |
| `TC-62-04` | `crates/splitflow-coder/src/adapter.rs:tc03_multi_engine_cli_command_construction_and_prompt_injection`, `crates/splitflow-coder/src/adapter.rs:tc04_stream_json_noise_filtering_and_diagnostic_retention` | PASS |
| `TC-62-05` | `crates/splitflow-coder/src/adapter.rs:tc62_05_agy_live_qa_adapter_harvests_png_report_and_guards_readonly_source` | PASS |
| `TC-62-06` | `crates/splitflowd/tests/cli_and_assembly.rs:tc_62_06_full_real_adapter_dispatch_agy_qa_zero_ceremony_and_screenshots_e2e` | PASS |
| `TC-62-07` | `crates/splitflowd/tests/gateway_contract.rs:tc_62_07_mcp_inline_wait_clamp_codex_disabled_and_dispatch_agy_qa_contract`, `crates/splitflowd/tests/github_tools_e2e.rs:tc_62_07_gh_pr_wait_review_clamps_wait_seconds_server_side` | PASS |
| `TC-62-08` | `crates/splitflowd/tests/gateway_contract.rs:tc_06_tools_list_matches_frozen_contract_schema_1_to_1`, `crates/splitflowd/tests/gateway_contract.rs:tc_38_05_mcp_instructions_budget_tokens_and_tool_description_parity`, `crates/splitflowd/tests/gateway_contract.rs:tc_62_07_mcp_inline_wait_clamp_codex_disabled_and_dispatch_agy_qa_contract` | PASS |

## Scope & Documentation Sync Audit

- **In-Scope Boundary**: All 28 changed files vs `origin/main` (27 implementation/contract/doc/test files + `docs/design/issue-62/verification.md`) fall strictly inside `scope.md` In-Scope. Zero edits to `crates/splitflow-core`, `crates/splitflow-auth`, `crates/splitflow-tauri-qa`, or frozen Stage 1 design artifacts (`scope.md`, `design.md`, `test-design.md`, `traceability.json`, `execution-plan.json`, `review.md`).
- **Contract & Doc Parity**:
  - `contracts/mcp-tools.schema.json`: 9 core tools including `dispatch_agy_qa`, 1:1 parity verified by `tc_06_tools_list_matches_frozen_contract_schema_1_to_1`.
  - `SPLITFLOW_MCP_INSTRUCTIONS`: verified `<= 1200` bytes and references `dispatch_agy_qa`, `include_screenshots`, and `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS`.
  - `README.md`, `skills/splitflow-orchestrator/SKILL.md`, `.env.example`: surgically updated in-place to document the 9th tool `dispatch_agy_qa`, `SPLITFLOW_ENABLE_CODEX_ENGINE=false`, `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS=25`, `SPLITFLOW_MODEL_COOLDOWN_BASE_SECS`, and `SPLITFLOW_CODER_IDLE_TIMEOUT_SECS`.
