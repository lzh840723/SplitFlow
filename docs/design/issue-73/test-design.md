# Test Design & Independent Oracle: SplitFlow#73

## Test Strategy & Commands
- **Verification Gates**:
  1. `cargo test -p splitflow-workspace`
  2. `cargo test -p splitflowd`
  3. `cargo test --workspace`
- **Pass Criteria**: All unit, contract, and E2E tests exit `0` with zero skipped assertions.

## Test Cases

### `TC-73-01`: All 26 MCP Tools Advertise Explicit `ToolAnnotations` & Match `contracts/mcp-tools.schema.json` 1:1 (`REQ-73-01`, `REQ-73-04` / `DD-73-01`, `DD-73-04`)
- **Scope**: `crates/splitflowd/tests/gateway_contract.rs` (`tc_06`, plus `tc_73_01_all_26_tools_expose_explicit_annotations_and_contract_parity`) & `crates/splitflowd/tests/github_tools_e2e.rs` (`tc_34_05`)
- **Independent Oracle**:
  1. With `enable_builtin_github_tools=true`, `enable_railway_tools=true`, and `enable_livekit_tools=true`, `tools/list` returns exactly **26** tools (`9 + 10 + 4 + 3`).
  2. For every single returned tool:
     - `tool["annotations"]` is a JSON object (never `null` or missing);
     - `title` is a non-empty string;
     - `readOnlyHint`, `destructiveHint`, `idempotentHint`, and `openWorldHint` are ALL explicit booleans (`is_boolean() == true`).
  3. Exact risk-tier oracle assertions:
     - Read-only set (`workspace_inspect`, `poll_job`, `gh_issue_list`, `gh_issue_read`, `gh_repo_read`, `gh_pr_read`, `gh_pr_wait_review`, `railway_status`, `railway_variables_list`, `livekit_project_list`, `livekit_room_list` — 11 tools): `readOnlyHint == true && destructiveHint == false && idempotentHint == true && openWorldHint == false`.
     - Closed-domain dev workflow set (`workspace_prepare`, `workspace_cleanup`, `run_integration_probe`, `dispatch_agy_qa`, `dispatch_local_gemini_gui`, `dispatch_coder_job`, `stop_job`, `gh_issue_write`, `gh_issue_comment`, `gh_branch_push`, `gh_pr_create`, `gh_pr_merge` — 12 tools): `readOnlyHint == false && destructiveHint == false && openWorldHint == false`.
     - Production / mutating ops set (`railway_deploy`, `railway_variables`, `livekit_room` — 3 tools): `readOnlyHint == false && destructiveHint == true`, with `openWorldHint == true` ONLY on `railway_deploy`.
  4. `contracts/mcp-tools.schema.json` arrays (`tools`, `optionalGithubTools`, `optionalRailwayTools`, `optionalLivekitTools`) match `tools/list` 1:1 on `name`, `description`, `inputSchema`, and `annotations`.

### `TC-73-02`: Decoupled Read-Only Ops Tools `railway_variables_list` & `livekit_room_list` (`REQ-73-02` / `DD-73-02`)
- **Scope**: `crates/splitflowd/tests/ops_tools_e2e.rs` (`tc_73_02_readonly_ops_tools_decoupled_and_redacted`)
- **Independent Oracle**:
  1. When `enable_railway_tools=false` and `enable_livekit_tools=false`, neither `railway_variables_list` nor `livekit_room_list` is registered.
  2. `railway_variables_list({ "repo": "demo-app" })` invokes `railway variables --json` and returns `{ "repo": "demo-app", "keys": ["LIVEKIT_API_SECRET", "PORT"], "count": 2 }` with zero secret values leaked.
  3. `livekit_room_list({})` defaults `action` to `"list"` and runs `lk room list`; `livekit_room_list({ "action": "participants", "room": "room-1" })` runs `lk room participants list room-1` with secret redaction.
  4. Calling `livekit_room_list({ "action": "delete", "room": "room-1" })` is rejected with `LiveKitToolError::InvalidParams` (JSON-RPC `-32602`) and spawns **0** `lk` subprocesses.

### `TC-73-03`: Opaque-ID `gh_pr_merge` One-Step Closeout (Auto Remote Branch Cleanup, Local Worktree Cleanup & Issue Close) (`REQ-73-03` / `DD-73-03`)
- **Scope**: `crates/splitflowd/tests/github_tools_e2e.rs` (`tc_73_03_opaque_id_pr_merge_auto_worktree_cleanup_and_issue_close`)
- **Independent Oracle**:
  1. Validation fail-closed:
     - `gh_pr_merge({ "repo": "SplitFlow", "pull_number": 35, "close_issue": true })` (missing `issue_number`) returns JSON-RPC `-32602` with **0** `gh` invocations.
     - `gh_pr_merge({ "repo": "SplitFlow", "pull_number": 35, "issue_number": 0 })` returns JSON-RPC `-32602` with **0** `gh` invocations.
  2. Pure Opaque-ID call `gh_pr_merge({ "repo": "SplitFlow", "pull_number": 35, "issue_number": 99, "close_issue": true })` (omitting `delete_branch`, `commit_title`, and `commit_message`):
     - Fetches `GET repos/lzh840723/SplitFlow/pulls/35` capturing `pr_head_sha == "commit-sha-34"`;
     - Merges via `PUT repos/lzh840723/SplitFlow/pulls/35/merge` with `{"merge_method":"squash"}`;
     - Automatically deletes remote branch ref `DELETE repos/lzh840723/SplitFlow/git/refs/heads/docs/34-dplan` via default `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=true`;
     - Automatically closes issue `#99` via `PATCH repos/lzh840723/SplitFlow/issues/99` (`state="closed"`, `state_reason="completed"`);
     - Automatically invokes `workspace_manager.cleanup_verified_pr_merge("SplitFlow", 99, true, Some("commit-sha-34"))` and evicts prepared worktree `(SplitFlow, 99)` from `GatewayState`;
     - Response JSON includes `"merged": true`, `"pr_head_sha": "commit-sha-34"`, `"issue_closed": true`, and `"workspace_cleanup"`.
  3. Setting `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=false` disables automatic remote branch deletion (unless `delete_branch: true` is explicitly passed) and skips automatic `workspace_cleanup` on `gh_pr_merge`.

### `TC-73-04`: Multi-Commit Squash-Merge Worktree Cleanup When `origin/main` Advanced Before & After Squash (`REQ-73-03` / `DD-73-03`)
- **Scope**: `crates/splitflow-workspace` unit/integration tests (`crates/splitflow-workspace/src/lib.rs` or `tests/`)
- **Independent Oracle**:
  1. Set up a real temporary bare `origin` repo + primary `main` repo + linked issue worktree `../demo-wt-73` on branch `feat/73`:
     - Commit 2 separate commits (`c1`, `c2`) on `feat/73` (`tip = c2`).
     - Advance `origin/main` with an unrelated commit `m1` on another file.
     - Simulate GitHub Squash Merge of `feat/73` onto `origin/main` (creating single squash commit `s1` on `origin/main` whose tree combines `m1` and `c1+c2`), followed by another subsequent commit `m2` on `origin/main`!
  2. Standalone `workspace_manager.cleanup("demo", 73, true)` (with `verified_merged_head_sha = None`) succeeds via Stage E first-parent squash-tree equivalence (`worktree_removed == true`, `deleted_branch == Some("feat/73")`, `main_head_commit == m2`).
  3. `cleanup_verified_pr_merge("demo", 73, true, Some(&tip))` also succeeds when `tip` matches `verified_merged_head_sha`, **and** still fails closed (`Err(SplitFlowError::Worktree(_))`) if the worktree has uncommitted/untracked dirty files or if `verified_merged_head_sha` does not match an unmerged `tip`.

### `TC-73-05`: `DaemonConfig` `SPLITFLOW_AUTO_CLEANUP_ON_MERGE` Parsing & `SPLITFLOW_MCP_INSTRUCTIONS` Invariants (`REQ-73-03`, `REQ-73-04` / `DD-73-03`, `DD-73-04`)
- **Scope**: `crates/splitflowd/src/config.rs` & `crates/splitflowd/tests/gateway_contract.rs` (`tc_34_01`)
- **Independent Oracle**:
  - `DaemonConfig` defaults `auto_cleanup_on_merge` to `true`, parses `"false"` -> `false`, and rejects `"invalid"` with `SplitFlowError::ContractViolation`.
  - `SPLITFLOW_MCP_INSTRUCTIONS.len() <= 1200` and contains all required workflow tokens.
