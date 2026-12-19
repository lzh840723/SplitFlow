# Design Specification: SplitFlow#73

## 1. Identity & Scope
- **Repository / Issue**: `lzh840723/SplitFlow#73` — `feat(mcp,splitflowd): 显式配齐全局 ToolAnnotations 与纯标识符原子收尾，消除 Gemini 运行时确认弹窗打断`
- **Baseline Commit**: `main @ bfb4d58a29a171364193afb1386ef37bed32b70e`
- **Status**: `FROZEN` (`dplan`)
- **Target Files**:
  - `crates/splitflow-core/src/traits.rs`
  - `crates/splitflow-workspace/src/manager.rs`
  - `crates/splitflowd/src/config.rs`
  - `crates/splitflowd/src/tools.rs`
  - `crates/splitflowd/src/github_tools.rs`
  - `crates/splitflowd/src/railway_tools.rs`
  - `crates/splitflowd/src/livekit_tools.rs`
  - `crates/splitflowd/tests/gateway_contract.rs`
  - `crates/splitflowd/tests/github_tools_e2e.rs`
  - `crates/splitflowd/tests/ops_tools_e2e.rs`
  - `contracts/mcp-tools.schema.json`
  - `skills/splitflow-orchestrator/SKILL.md`
  - `.env.example`
  - `README.md`

## 2. Requirements & Acceptance Criteria Mapping
| REQ | Source | Acceptance Criteria |
| :--- | :--- | :--- |
| `REQ-73-01` | Issue #73 AC-1 | All 26 MCP tools (9 core + 10 GitHub + 4 Railway + 3 LiveKit) carry explicit `annotations` (`title`, `readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) in `tools/list`; zero tools omit boolean hint fields. |
| `REQ-73-02` | Issue #73 AC-2 | Add dedicated read-only tools `railway_variables_list` and `livekit_room_list` with `readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false`, keeping `railway_variables` and `livekit_room` backward-compatible. |
| `REQ-73-03` | Issue #73 AC-3 | `gh_pr_merge` supports Opaque-ID one-step closeout (`{ repo, pull_number, issue_number?, close_issue?, sync_main? }`) with `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=true` default, neutral declarative descriptions, pre-merge `pr_head_sha` capture, multi-commit squash-merge local worktree cleanup (even when `origin/main` advanced), local `main` fast-forward, and optional issue completion. |
| `REQ-73-04` | Issue #73 AC-4 | `contracts/mcp-tools.schema.json`, Rust tool definitions, `SPLITFLOW_MCP_INSTRUCTIONS` (`<= 1200` bytes), `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, and `README.md` match 1:1 and `cargo test --workspace` passes. |

## 3. Detailed Design Decisions

### `DD-73-01`: Explicit `rmcp::model::ToolAnnotations` Helper & Complete 26-Tool Matrix (`REQ-73-01`)
- Add a shared helper in `crates/splitflowd/src/tools.rs`:
  ```rust
  pub(crate) fn build_annotations(
      title: &'static str,
      read_only: bool,
      destructive: bool,
      idempotent: bool,
      open_world: bool,
  ) -> rmcp::model::ToolAnnotations {
      serde_json::from_value(serde_json::json!({
          "title": title,
          "readOnlyHint": read_only,
          "destructiveHint": destructive,
          "idempotentHint": idempotent,
          "openWorldHint": open_world,
      }))
      .expect("static ToolAnnotations JSON must deserialize cleanly")
  }
  ```
  Attach `.with_annotations(build_annotations(...))` (and `.with_title(title)` if desired, keeping `annotations.title` always populated) to every `Tool::new(...)` across `tools.rs`, `github_tools.rs`, `railway_tools.rs`, and `livekit_tools.rs`.
- **Exact Wire `annotations` Table**:
  1. **Read-Only Query & Long-Poll Tools (`readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false`)** — 11 tools total:
     - Core: `workspace_inspect` (`"Inspect Workspace"`), `poll_job` (`"Poll Job Snapshot"`)
     - GitHub: `gh_issue_list` (`"List Issues"`), `gh_issue_read` (`"Read Issue"`), `gh_repo_read` (`"Read Repository Files"`), `gh_pr_read` (`"Read Pull Request"`), `gh_pr_wait_review` (`"Wait for PR Review"`)
     - Railway: `railway_status` (`"Inspect Railway Status"`), `railway_variables_list` (`"List Railway Variable Keys"`)
     - LiveKit: `livekit_project_list` (`"List LiveKit Projects"`), `livekit_room_list` (`"Inspect LiveKit Rooms"`)
  2. **Closed-Domain Reversible Development Workflow Tools (`readOnlyHint: false, destructiveHint: false, openWorldHint: false`)** — 12 tools total:
     - `workspace_prepare` (`"Prepare Issue Worktree"`, `idempotentHint: true`)
     - `workspace_cleanup` (`"Sync & Reclaim Merged Worktree"`, `idempotentHint: true`)
     - `run_integration_probe` (`"Run Integration Probe"`, `idempotentHint: false`)
     - `dispatch_agy_qa` (`"Dispatch Live QA"`, `idempotentHint: false`)
     - `dispatch_local_gemini_gui` (`"Dispatch macOS GUI Playbook"`, `idempotentHint: false`)
     - `dispatch_coder_job` (`"Dispatch Focused Coder Job"`, `idempotentHint: false`)
     - `stop_job` (`"Stop Active Job"`, `idempotentHint: true`)
     - `gh_issue_write` (`"Create or Update Issue"`, `idempotentHint: false`)
     - `gh_issue_comment` (`"Post Issue Comment"`, `idempotentHint: false`)
     - `gh_branch_push` (`"Commit Files to Branch"`, `idempotentHint: true`)
     - `gh_pr_create` (`"Create Pull Request"`, `idempotentHint: false`)
     - `gh_pr_merge` (`"Land Pull Request"`, `idempotentHint: false`)
  3. **Production / Mutating Ops Tools (`readOnlyHint: false, destructiveHint: true`)** — 3 tools total:
     - `railway_deploy` (`"Deploy Railway Service"`, `idempotentHint: false, openWorldHint: true`)
     - `railway_variables` (`"Manage Railway Variables"`, `idempotentHint: true, openWorldHint: false`)
     - `livekit_room` (`"Manage LiveKit Room"`, `idempotentHint: false, openWorldHint: false`)
- **Declarative Schema Hygiene**:
  - Update `workspace_cleanup` description to:
    `"Reclaim an already-merged isolated issue worktree cache directory and fast-forward local main."`
  - Update `gh_pr_merge` description to:
    `"Land an approved pull request into its base branch (squash default), with optional server-side local issue workspace sync and issue completion."`
  - Update `gh_pr_merge.inputSchema.properties.delete_branch.description` to:
    `"Optional server-side head ref cleanup override (defaults to SPLITFLOW_AUTO_CLEANUP_ON_MERGE; omit for standard workflows)."`

### `DD-73-02`: Decoupled Read-Only Ops Inspection Tools (`REQ-73-02`)
- **Railway (`crates/splitflowd/src/railway_tools.rs`)**:
  - Expand `RAILWAY_TOOL_NAMES` from 3 to 4: `["railway_deploy", "railway_status", "railway_variables_list", "railway_variables"]`.
  - `railway_variables_list`:
    - Description: `"Read-only listing of Railway variable key names only (values are never returned) for a confined local repository."`
    - `inputSchema`: `required: ["repo"]`, `properties`: `repo` (`string`), `service` (`string`, optional), `environment` (`string`, optional).
    - Handler: Reuse the exact `list` logic of `handle_variables` (validating `repo`, `service`, `environment`, resolving confined repo dir, running `railway variables --json`, returning `{ "repo", "keys", "count" }` with zero secret values).
- **LiveKit (`crates/splitflowd/src/livekit_tools.rs`)**:
  - Expand `LIVEKIT_TOOL_NAMES` from 2 to 3: `["livekit_project_list", "livekit_room_list", "livekit_room"]`.
  - `livekit_room_list`:
    - Description: `"Read-only inspection of LiveKit rooms or room participants via local `lk room` CLI (`list` or `participants`) with strict identifier validation and secret redaction."`
    - `inputSchema`: `required: []` (all optional; `action` defaults to `"list"`), `properties`:
      - `action`: `{ "type": "string", "enum": ["list", "participants"], "default": "list" }`
      - `project`: `{ "type": "string", "description": "Optional LiveKit project name passed via --project." }`
      - `room`: `{ "type": "string", "description": "Target LiveKit room name (required when action is 'participants')." }`
    - Handler: Validate `action` is strictly `"list"` or `"participants"` (any other value such as `"delete"` returns `LiveKitToolError::InvalidParams` -> JSON-RPC `-32602` with 0 `lk` invocations), then delegate to the shared read-only `lk room list` / `lk room participants list` execution and secret redaction.

### `DD-73-03`: Opaque-ID One-Step PR Closeout & Multi-Commit Squash Worktree Alignment (`REQ-73-03`)
- **Configuration (`crates/splitflowd/src/config.rs` & `.env.example`)**:
  - Add `pub auto_cleanup_on_merge: bool` to `DaemonConfig` (Section 8), parsed via `parse_bool(..., "SPLITFLOW_AUTO_CLEANUP_ON_MERGE", true)` (default `true`).
  - Document `SPLITFLOW_AUTO_CLEANUP_ON_MERGE=true` in `.env.example` Section 8.
- **Extended `gh_pr_merge` Input Contract (`crates/splitflowd/src/github_tools.rs`)**:
  - Keep `required: ["repo", "pull_number"]`.
  - Optional properties on `gh_pr_merge`:
    - `owner`: `string`
    - `repo`: `string`
    - `pull_number`: `integer` (`minimum: 1`)
    - `merge_method`: `string` (`enum: ["squash", "merge", "rebase"]`, `default: "squash"`)
    - `commit_title`: `string`
    - `commit_message`: `string`
    - `expected_head_sha`: `string`
    - `delete_branch`: `boolean` (`default: true`; in `GhPrMergeArgs`, `delete_branch: Option<bool>` resolved as `args.delete_branch.unwrap_or(self.config.auto_cleanup_on_merge)`)
    - `issue_number`: `integer` (`minimum: 1`, optional — `"Optional associated issue number for automatic server-side local worktree sync/reclamation upon merge."`)
    - `close_issue`: `boolean` (`default: false` — `"When true (requires issue_number), automatically mark the associated issue closed (completed) after merge succeeds."`)
    - `sync_main`: `boolean` (`default: true` — `"When issue_number is provided, fast-forward local primary branch after worktree reclamation."`)
  - **Upfront Fail-Closed Validation (JSON-RPC `-32602` before any `gh` subprocess)**:
    - If `args.issue_number == Some(0)` -> `InvalidParams("parameter 'issue_number' must be >= 1")`.
    - If `args.close_issue && args.issue_number.is_none()` -> `InvalidParams("parameter 'close_issue=true' requires 'issue_number'")`.
- **Pre-Merge `pr_head_sha` Capture & Optional Issue Close (`GhCliControlPlane::handle_pr_merge`)**:
  1. Fetch `GET repos/{owner}/{repo}/pulls/{pull_number}` **before** `PUT .../merge` (best-effort or standard `run_gh_json`; if `GET` succeeds, extract `pr_head_sha`, `pr_head_ref`, and `is_same_repo`; if `GET` is unmocked in a minimal stub, fall back cleanly after `PUT`). Wait: in `FakeGhHarness` (`crates/splitflowd/tests/github_tools_e2e.rs`), `pulls/35`, `pulls/36`, `pulls/37` ALL already define `GET:repos/lzh840723/SplitFlow/pulls/{35,36,37}` returning `head.sha`, `head.ref`, and `head.repo`! Fetching `GET pulls/{pull_number}` once before `PUT pulls/{pull_number}/merge` not only captures `pr_head_sha` before ref deletion, it ALSO saves any redundant post-merge `GET pulls/{pull_number}` call!
  2. Execute `PUT repos/{owner}/{repo}/pulls/{pull_number}/merge`.
  3. If `merged && effective_delete_branch && is_same_repo && head_ref not in ["main", "master"]`: best-effort `DELETE repos/{owner}/{repo}/git/refs/heads/{valid_ref}` (unchanged fork-safe behavior).
  4. If `merged && args.close_issue` (with `issue_number = Some(issue_num)`):
     - Execute `PATCH repos/{owner}/{repo}/issues/{issue_num}` with `{ "state": "closed", "state_reason": "completed" }`.
     - Record `"issue_closed": true` (or `"issue_close_error": err.to_string()` if the close call fails after merge already succeeded, so the caller gets full truthful partial-completion telemetry without hiding `"merged": true`!).
  5. Include `"pr_head_sha"` (when available) alongside `"merged"`, `"sha"`, `"message"`, `"pull_number"` (and `"issue_number"`, `"issue_closed"` when `issue_number` was supplied).
- **Gateway-Level Automatic Local Worktree Cleanup Orchestration (`crates/splitflowd/src/tools.rs`)**:
  - In `SplitFlowMcpHandler::dispatch_tool`, when `tool_name == "gh_pr_merge"`:
    - Inspect parsed `repo`, `issue_number: Option<u64>`, `sync_main: bool` (default `true`) from arguments before forwarding to `gh.execute_gh_tool_with_progress`.
    - When `gh` returns `Ok(mut val)` with `val["merged"] == json!(true)`:
      - If `let Some(issue_num) = issue_number` and `self.state.config.auto_cleanup_on_merge`:
        - Refuse cleanup if any non-terminal active job is still running on `(repo, issue_num)` (reusing the same active-job check as `dispatch_agy_qa`, reporting `"workspace_cleanup_error"` if busy).
        - Extract `verified_head_sha = val.get("pr_head_sha").and_then(Value::as_str)`.
        - Invoke `self.state.adapters.workspace_manager.cleanup_verified_pr_merge(&repo, issue_num, sync_main, verified_head_sha).await`:
          - On `Ok(cleanup_payload)`: call `self.state.remove_prepared_worktree(&repo, issue_num)` and insert `"workspace_cleanup": cleanup_payload` into `val`.
          - On `Err(err)`: insert `"workspace_cleanup_error": err.to_string()` into `val` (preserving `"merged": true` so the model sees both the successful PR merge and any local cleanup diagnostic).
- **Squash-Merge Aware Worktree Cleanup (`crates/splitflow-core/src/traits.rs` & `crates/splitflow-workspace/src/manager.rs`)**:
  - In `WorkspaceManagerAdapter` (`crates/splitflow-core/src/traits.rs`), add default method:
    ```rust
    async fn cleanup_verified_pr_merge(
        &self,
        repo_name: &str,
        issue_number: u64,
        sync_main: bool,
        _verified_merged_head_sha: Option<&str>,
    ) -> SplitFlowResult<serde_json::Value> {
        self.cleanup(repo_name, issue_number, sync_main).await
    }
    ```
  - Override `cleanup_verified_pr_merge` on `GitWorkspaceManager` (`crates/splitflow-workspace/src/manager.rs`):
    - Keep 100% of existing path confinement, repo mutex, primary-repo check, `git fetch --prune origin`, linked-worktree check, and **`git status --porcelain` clean-tree check** (uncommitted/untracked changes ALWAYS fail closed!).
    - When verifying `tip` is merged:
      1. If `verified_merged_head_sha` is `Some(expected)` (valid 40-hex) and `tip.eq_ignore_ascii_case(expected)`, accept immediately as merged (cryptographic SHA match against the PR `head.sha` just merged by `gh_pr_merge`).
      2. Otherwise invoke `verify_merged_into_remote_base(&resolved.canonical_repo, &default_base_ref, &tip)`.
  - Enhance `GitWorkspaceManager::verify_merged_into_remote_base` with **Stage E (Historical First-Parent Squash-Tree Equivalence)** right before returning `Err`:
    - Query up to the last 20 first-parent commits on `default_base_ref` (`git log --first-parent -n 20 --format=%H:%P:%T <default_base_ref>`).
    - For each single-parent commit `(commit_sha, parent_sha, tree_sha)` where `parent_sha` is a single 40-hex SHA:
      - Run `git merge-tree --write-tree <parent_sha> <tip>`; if it exits `0` and the first output line equals `tree_sha`, return `Ok(())`!
    - This guarantees even standalone `workspace_cleanup(repo, issue_number)` succeeds cleanly when a multi-commit feature branch was squash-merged onto an advanced `origin/main` AND subsequent commits landed on `origin/main` afterward, while still rejecting any unmerged commit whose changes are not in `default_base_ref`!

### `DD-73-04`: Contract Schema, Instructions, Skill & Docs Parity (`REQ-73-04`)
- **`contracts/mcp-tools.schema.json`**:
  - Add `"annotations"` object (`title`, `readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) to all 9 entries in `"tools"` and all 10 entries in `"optionalGithubTools"`.
  - Add `"optionalRailwayTools"` (4 tools with `inputSchema` and `annotations`) and `"optionalLivekitTools"` (3 tools with `inputSchema` and `annotations`).
  - Update `gh_pr_merge` and `workspace_cleanup` descriptions & `gh_pr_merge` optional properties (`issue_number`, `close_issue`, `sync_main`) 1:1.
- **`SPLITFLOW_MCP_INSTRUCTIONS` (`crates/splitflowd/src/tools.rs`)**:
  - Update step `5. dclose` hint to recommend `gh_pr_merge(repo, pull_number, issue_number, close_issue=true)` Opaque-ID one-step closeout, keeping byte length strictly `<= 1200` and preserving all tokens checked by `tc_34_01` (`dplan`, `dtask`, `DAccept`, `dclose`, `allowed_paths`, `wait_seconds`, `gh_*`).
- **`skills/splitflow-orchestrator/SKILL.md` & `README.md`**:
  - Update Stage 5 (`dclose`) to use Opaque-ID `gh_pr_merge(repo, pull_number, issue_number, close_issue=true)` (omitting `delete_branch=true` and redundant `commit_title`) after `gh_issue_comment`, and document the 26-tool `ToolAnnotations` safety matrix and `railway_variables_list` / `livekit_room_list`.
