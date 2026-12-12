# Issue #34 Design Specification (`dplan`): Single-MCP Built-in Slim GitHub Toolset, MCP Instructions & `poll_job` Long-Polling

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#34` (`feat(splitflowd): single-MCP built-in slim GitHub toolset, MCP instructions & poll_job long-polling`)
- **Baseline Commit**: `0253f0ececcba9e43d37702810f1531c67912057`
- **Frozen Core Invariant**: `crates/splitflow-core` and sibling channel crates (`splitflow-auth`, `splitflow-workspace`, `splitflow-supervisor`, `splitflow-coder`, `splitflow-verifier-cdp`, `splitflow-verifier-macos`) remain **untouched**. All changes live in `crates/splitflowd/`, `contracts/mcp-tools.schema.json`, `.env.example`, `skills/splitflow-orchestrator/SKILL.md`, `deploy/README.md`, and `README.md`.

---

## 1. Requirements & Architecture Goals

| Req ID | Requirement Summary |
| :--- | :--- |
| `REQ-34-1` | Inject concise SplitFlow 5-stage workflow instructions via MCP `InitializeResult.instructions` (`ServerConfig.instructions`) so mounting `@Splitflowd` works out-of-the-box without requiring manual skill selection. |
| `REQ-34-2` | Add optional server-side short long-polling `wait_seconds` (`0..=30`, default `0`) to `poll_job` to eliminate empty cloud polling turns and prevent premature context compaction. |
| `REQ-34-3` | Provide an opt-in built-in slim GitHub control plane (`Channel 0`, `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true`, default `false` for backward compatibility with existing 8-tool contract tests) exposing 9 compact `gh_*` tools backed by the local `gh` CLI (`SPLITFLOW_GH_BIN`) with strict `owner` allowlist enforcement and zero shell interpolation. |
| `REQ-34-4` | Extend `splitflowd doctor` (`local_toolchains`) to validate `SPLITFLOW_GH_BIN` when `enable_builtin_github_tools == true`, and update `.env.example`, `skills/splitflow-orchestrator/SKILL.md`, `deploy/README.md`, and `README.md`. |

---

## 2. Detailed Design (`DD`)

### `DD-34-1`: MCP Protocol `InitializeResult.instructions` (`crates/splitflowd/src/tools.rs`)

1. Define a public constant `SPLITFLOW_MCP_INSTRUCTIONS: &str` in `crates/splitflowd/src/tools.rs` (kept under 1,200 bytes for minimal context overhead):
   - Summarizes the 5-stage SplitFlow V-model (`Stage 1 Issue -> Stage 2 dplan frozen docs PR -> Stage 3 workspace_prepare + dispatch_coder_job -> Stage 4 run_integration_probe 0-Agy-token verification -> Stage 5 merge + workspace_cleanup + close`).
   - States the three hard invariants:
     1. Never invoke `dispatch_coder_job` without a frozen `spec_path` (`docs/design/issue-<N>/design.md`) and non-empty `allowed_paths` (excluding `docs/design/`).
     2. Prefer `poll_job` with `wait_seconds` (`15..=25`) to wait server-side instead of rapid polling loops.
     3. Never merge or close an issue until `run_integration_probe` reports `uncaught_exceptions == []` and `console_errors == []` and all PR review threads are resolved.
     4. When built-in `gh_*` tools are listed in `tools/list`, use them directly for all GitHub Issue/Repo/Branch/PR operations without needing a separate GitHub MCP server.
2. In `SplitFlowMcpHandler::get_info(&self) -> ServerConfig`:
   - Set `info.instructions = Some(SPLITFLOW_MCP_INSTRUCTIONS.to_owned());` (or `into()` matching `rmcp` 3.13 `ServerConfig.instructions: Option<String>`).

### `DD-34-2`: `poll_job` Server-Side Long-Polling (`wait_seconds`)

1. Update `PollJobArgs` in `crates/splitflowd/src/tools.rs`:
   ```rust
   #[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
   pub struct PollJobArgs {
       pub job_id: String,
       #[serde(default = "default_poll_tail")]
       pub tail_lines: usize,
       #[serde(default)]
       pub wait_seconds: u64,
   }
   ```
2. Update `poll_job` input schema in both `crates/splitflowd/src/tools.rs` (`build_core_tool_definitions`) and `contracts/mcp-tools.schema.json`:
   - Add property `"wait_seconds": { "type": "integer", "default": 0, "minimum": 0, "maximum": 30, "description": "Optional server-side long-poll duration in seconds (0..=30) before returning if the job is still QUEUED or RUNNING." }`.
   - `"required"` remains `["job_id"]`.
3. Validation & Execution Semantics in `SplitFlowMcpHandler::dispatch_tool("poll_job")`:
   - Validate `args.wait_seconds <= 30`; if `args.wait_seconds > 30`, return JSON-RPC Invalid Params (`ErrorData::invalid_params("parameter 'wait_seconds' (...) exceeds maximum 30", None)`).
   - Perform initial `self.state.adapters.job_supervisor.poll(&args.job_id, args.tail_lines).await`.
   - If `Err(err)` -> return `Ok(domain_error_result(err))` immediately without sleeping.
   - Define helper `is_terminal_status(status: JobStatus) -> bool` matching `JobStatus::Succeeded | JobStatus::Failed | JobStatus::Stopped | JobStatus::TimedOut`.
   - If `!is_terminal_status(snapshot.status)` and `args.wait_seconds > 0`:
     - Compute `deadline = tokio::time::Instant::now() + Duration::from_secs(args.wait_seconds)`.
     - Loop while `tokio::time::Instant::now() < deadline`:
       - Sleep `min(Duration::from_millis(250), deadline.saturating_duration_since(Instant::now()))`.
       - Re-poll `self.state.adapters.job_supervisor.poll(&args.job_id, args.tail_lines).await`.
       - On `Ok(next_snap)`: update `snapshot = next_snap`; if `is_terminal_status(snapshot.status)`, break immediately.
       - On `Err(err)`: return `Ok(domain_error_result(err))`.
   - If `is_terminal_status(snapshot.status)`, call `self.state.untrack_active_job(&args.job_id)`.
   - Return `ok_json(&snapshot)`.

### `DD-34-3`: Configuration Extensions (`crates/splitflowd/src/config.rs` & `.env.example`)

Extend `DaemonConfig` with Section 8 (`Built-in Slim GitHub Control Plane — Channel 0`):

| Env Var | Field in `DaemonConfig` | Type | Default | Validation Rule |
| :--- | :--- | :--- | :--- | :--- |
| `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS` | `enable_builtin_github_tools` | `bool` | `false` | `parse_bool(..., false)` |
| `SPLITFLOW_GH_BIN` | `gh_bin` | `PathBuf` | `PathBuf::from("gh")` | `expand_tilde_path` |
| `SPLITFLOW_GITHUB_DEFAULT_OWNER` | `github_default_owner` | `Option<String>` | `None` (falls back at runtime to single entry in `allowed_github_owners` if `len == 1`) | If set, must match `^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})$` and be present in `effective_allowed_github_owners()` when allowlist is non-empty |
| `SPLITFLOW_ALLOWED_GITHUB_OWNERS` | `allowed_github_owners` | `Vec<String>` | Empty -> defaults to `allowed_github_users.clone()` | Comma-separated GitHub user/org names; each entry validated with `validate_github_identifier`. **Fail-closed rule**: when `enable_builtin_github_tools == true` and `ingress_mode != IngressMode::Local`, the effective `allowed_github_owners` list MUST be non-empty (otherwise `ContractViolation`). |

Add helper method on `DaemonConfig`:
- `pub fn effective_allowed_github_owners(&self) -> Vec<String>`: returns `self.allowed_github_owners` if non-empty, else `self.allowed_github_users.clone()`.
- `pub fn resolve_github_owner(&self, explicit_owner: Option<&str>) -> SplitFlowResult<String>`:
  1. Determine candidate: non-blank `explicit_owner`, else `self.github_default_owner.as_deref()`, else if `effective_allowed_github_owners().len() == 1` use that single owner, else return `SplitFlowError::ContractViolation("parameter 'owner' is required when multiple or zero GitHub owners are configured".into())`.
  2. Validate identifier characters (`[A-Za-z0-9_.-]`, non-empty, no `/`, no `..`, max 39 chars).
  3. If `!effective_allowed_github_owners().is_empty()`, verify candidate matches an entry case-insensitively (`eq_ignore_ascii_case`); otherwise return `SplitFlowError::Unauthorized(format!("GitHub owner '{candidate}' is not in SPLITFLOW_ALLOWED_GITHUB_OWNERS"))`.

### `DD-34-4`: Pluggable Built-in Slim GitHub Control Plane (`crates/splitflowd/src/github_tools.rs`)

Create a dedicated module `crates/splitflowd/src/github_tools.rs` (re-exported in `crates/splitflowd/src/lib.rs`) keeping `splitflow-core` untouched:

#### 1. Adapter Trait & CLI Implementation
- Define `#[async_trait] pub trait GitHubControlPlaneAdapter: Send + Sync`:
  - `async fn execute_gh_tool(&self, tool_name: &str, args: Value) -> Result<Value, GitHubToolError>;`
  - Error enum `GitHubToolError`:
    - `InvalidParams(String)` -> maps to JSON-RPC `-32602` (`ErrorData::invalid_params`)
    - `Domain(SplitFlowError)` -> maps to `domain_error_result(err)` (`isError: true` structured JSON)
- Store `pub github_control_plane: Option<Arc<dyn GitHubControlPlaneAdapter>>` on `GatewayAdapters` (default `None` in existing 8-tool mock tests via a helper or field initialization; update `GatewayAdapters` construction sites in `assembly.rs` and `tests/gateway_contract.rs`).
- When `config.enable_builtin_github_tools == true`, `build_production_adapters_with_auth_guard` constructs `Some(Arc::new(GhCliControlPlane::new(&config)))`; when `false`, sets `None`.
- `SplitFlowMcpHandler::new(state)` builds the 8 core tools, and **if `state.config.enable_builtin_github_tools` (or `state.adapters.github_control_plane.is_some()`)**, appends the 9 `gh_*` tool definitions (total 17 tools).

#### 2. Subprocess Execution Safety (`GhCliControlPlane`)
- Invokes `tokio::process::Command::new(&self.gh_bin)` directly with `.args(...)` (`Stdio::piped()`, `stdin` piped when JSON payload is sent via `--input -`), **never** invoking `sh -c`.
- Enforces a 30-second timeout (`tokio::time::timeout(Duration::from_secs(30), ...)`), killing the child process on timeout (`kill_on_drop(true)`).
- Strict input validation helpers:
  - `validate_owner` (via `DaemonConfig::resolve_github_owner` + allowlist check)
  - `validate_repo_name`: non-empty, `<= 100` chars, only `[A-Za-z0-9_.-]`, must not be `"."` or `".."`.
  - `validate_git_ref_or_branch`: non-empty, `<= 200` chars, must not start with `-`, must not contain `..`, whitespace, `\0`, `~`, `^`, `:`, `?`, `*`, `[`, `\`.
  - `validate_repo_relpath`: relative path (allow `""` or `"/"` normalized to `""` only for `gh_repo_read` root directory listing; for `gh_branch_push`, must be non-empty relative file path without leading `/`, `..` segments, or `.git` segments).

#### 3. Exact Specification of the 9 Slim `gh_*` Tools

All 9 tools accept `owner` as **optional** (`Option<String>`) so single-user setups (`SPLITFLOW_ALLOWED_GITHUB_USERS=lzh840723`) don't even have to pass `owner` every time! `repo` is always required.

1. **`gh_issue_list`**
   - **Purpose**: List or filter repository issues (compact fields only: `number`, `title`, `state`, `labels`, `updatedAt`, `url`).
   - **Input**: `repo` (req), `owner` (opt), `state` (`"open" | "closed" | "all"`, default `"open"`), `search` (opt string), `limit` (integer `1..=50`, default `20`).
   - **`gh` Invocation**: `gh issue list -R <owner>/<repo> --state <state> --limit <limit> --json number,title,state,labels,updatedAt,url` (+ `--search <search>` if non-empty).

2. **`gh_issue_read`**
   - **Purpose**: Read a single issue's body, state, labels, and optionally its comments.
   - **Input**: `repo` (req), `issue_number` (req integer `>= 1`), `owner` (opt), `include_comments` (bool, default `true`).
   - **`gh` Invocation**: `gh issue view <N> -R <owner>/<repo> --json number,title,state,stateReason,body,labels,url,createdAt,updatedAt[,comments]`.

3. **`gh_issue_write`**
   - **Purpose**: Create a new issue or update an existing issue (title, body, state `open | closed`, `state_reason` `completed | not_planned`, labels).
   - **Input**: `repo` (req), `action` (req `"create" | "update"`), `owner` (opt), `issue_number` (req when `action == "update"`), `title` (req when `action == "create"`, opt on update), `body` (opt), `state` (opt `"open" | "closed"`), `state_reason` (opt `"completed" | "not_planned"`), `labels` (opt `Vec<String>`).
   - **`gh` Invocation**:
     - `create`: `gh api repos/<owner>/<repo>/issues --method POST --input -` with JSON `{ title, body, labels }`, returning `{ number, html_url, state, title }`.
     - `update`: `gh api repos/<owner>/<repo>/issues/<N> --method PATCH --input -` with JSON containing provided fields (`title`, `body`, `state`, `state_reason`, `labels`), returning `{ number, html_url, state, state_reason, title }`.

4. **`gh_issue_comment`**
   - **Purpose**: Post a comment on an issue or pull request.
   - **Input**: `repo` (req), `issue_number` (req `>= 1`), `body` (req non-empty), `owner` (opt).
   - **`gh` Invocation**: `gh api repos/<owner>/<repo>/issues/<N>/comments --method POST --input -` with `{ "body": body }`, returning `{ id, html_url }`.

5. **`gh_repo_read`**
   - **Purpose**: Read a text file (decoded UTF-8 directly inline, eliminating multi-step download workarounds!) or list a directory from GitHub at an optional ref/branch/SHA.
   - **Input**: `repo` (req), `path` (opt string, default `""`), `ref_name` (opt string), `owner` (opt), `max_bytes` (integer `1024..=262144`, default `131072`).
   - **`gh` Invocation**: `gh api repos/<owner>/<repo>/contents/<url_encoded_path>[?ref=<url_encoded_ref>]` (`--method GET`).
     - If response is a JSON Array (directory): map entries to compact `{ name, path, kind: type, size, sha }`.
     - If response is a JSON Object with `"type": "file"`: base64-decode `"content"` (ignoring `\n`), convert UTF-8 (lossy or error if binary), truncate at UTF-8 char boundary if exceeding `max_bytes` with `"truncated": true`, and return `{ path, sha, size, truncated, content }`.

6. **`gh_branch_push`**
   - **Purpose**: Atomic multi-file commit & branch creation/update in **one** tool call (replaces separate `create_branch` + `push_files` round-trips during `dplan`!).
   - **Input**: `repo` (req), `branch` (req), `message` (req non-empty), `files` (req non-empty array of `{ path: String, content: String }`), `base_branch` (opt, default `"main"`), `create_branch` (bool, default `true`), `owner` (opt).
   - **`gh` Git Data API Sequence** (pure REST via `gh api ...`):
     1. Resolve target ref: `GET repos/<owner>/<repo>/git/ref/heads/<branch>`.
        - If found: `parent_sha = object.sha`, `branch_exists = true`.
        - If 404 / not found and `create_branch == true`: `GET repos/<owner>/<repo>/git/ref/heads/<base_branch>` -> `parent_sha = object.sha`, `branch_exists = false`. (If `create_branch == false`, fail closed).
     2. Fetch parent commit to obtain `base_tree_sha`: `GET repos/<owner>/<repo>/git/commits/<parent_sha>` -> `tree.sha`.
     3. Create blobs or inline tree entries: `POST repos/<owner>/<repo>/git/trees` (`--input -`) with `{ "base_tree": base_tree_sha, "tree": files.map(|f| { path, mode: "100644", type: "blob", content: f.content }) }` -> `new_tree_sha`.
     4. Create commit: `POST repos/<owner>/<repo>/git/commits` (`--input -`) with `{ "message": message, "tree": new_tree_sha, "parents": [parent_sha] }` -> `commit_sha`.
     5. Update or create ref:
        - If `branch_exists`: `PATCH repos/<owner>/<repo>/git/refs/heads/<branch>` with `{ "sha": commit_sha, "force": false }`.
        - Else: `POST repos/<owner>/<repo>/git/refs` with `{ "ref": format!("refs/heads/{branch}"), "sha": commit_sha }`.
     6. Return `{ branch, commit_sha, created_branch: !branch_exists, file_count: files.len() }`.

7. **`gh_pr_create`**
   - **Purpose**: Create a pull request.
   - **Input**: `repo` (req), `title` (req), `head` (req), `base` (opt, default `"main"`), `body` (opt, default `""`), `draft` (opt bool, default `false`), `owner` (opt).
   - **`gh` Invocation**: `POST repos/<owner>/<repo>/pulls` (`--input -`) with `{ title, head, base, body, draft }`, returning `{ number, html_url, state, head_sha: head.sha }`.

8. **`gh_pr_read`**
   - **Purpose**: Consolidated PR inspection for `DAccept` in **one** call (metadata + mergeability + review comments/reviews + optional bounded diff), replacing 3–4 separate `pull_request_read` calls!
   - **Input**: `repo` (req), `pull_number` (req `>= 1`), `include_diff` (bool, default `true`), `include_reviews` (bool, default `true`), `max_diff_bytes` (integer `1024..=262144`, default `65536`), `owner` (opt).
   - **`gh` Invocation**:
     - `GET repos/<owner>/<repo>/pulls/<PR>` -> extract `{ number, title, state, merged, mergeable, mergeable_state, head_ref, head_sha, base_ref, additions, deletions, changed_files, html_url, body }`.
     - If `include_reviews`: `GET repos/<owner>/<repo>/pulls/<PR>/reviews` & `GET repos/<owner>/<repo>/pulls/<PR>/comments` -> compact `{ reviews: [...], review_comments: [...] }`.
     - If `include_diff`: `gh pr diff <PR> -R <owner>/<repo>` -> UTF-8 string truncated at `max_diff_bytes` with `diff_truncated: bool`.

9. **`gh_pr_merge`**
   - **Purpose**: Merge a pull request (`squash` default) during `dplan` or `dclose`.
   - **Input**: `repo` (req), `pull_number` (req `>= 1`), `merge_method` (`"squash" | "merge" | "rebase"`, default `"squash"`), `commit_title` (opt), `commit_message` (opt), `expected_head_sha` (opt), `delete_branch` (bool, default `true`), `owner` (opt).
   - **`gh` Invocation**:
     - `PUT repos/<owner>/<repo>/pulls/<PR>/merge` (`--input -`) with `{ merge_method, commit_title?, commit_message?, sha?: expected_head_sha }`.
     - If merge succeeds and `delete_branch == true`: look up `head.ref` (if not `main`/`master`) via `GET repos/<owner>/<repo>/pulls/<PR>` and best-effort `DELETE repos/<owner>/<repo>/git/refs/heads/<head_ref>` (ignore 404/422 if already auto-deleted by GitHub).
     - Return `{ merged, sha, message, pull_number }`.

### `DD-34-5`: `splitflowd doctor` Toolchain Check (`crates/splitflowd/src/doctor.rs`)

In `check_local_toolchains(config: &DaemonConfig)`:
- When `config.enable_builtin_github_tools == true`:
  - Check `resolve_executable(&config.gh_bin)`.
  - If found: push `format!("gh({})", config.gh_bin.display())` to `ok_bins`.
  - If missing/not executable: push `format!("built-in GitHub CLI 'gh' not found or not executable at '{}' (required when SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true)", config.gh_bin.display())` to `failures`.
- When `config.enable_builtin_github_tools == false`: do not fail if `gh` is absent (keeps existing doctor unit/integration tests hermetic).

---

## 3. Allowed Paths & Modification Inventory

| File Path | Action | Summary |
| :--- | :--- | :--- |
| `contracts/mcp-tools.schema.json` | Modify | Add `wait_seconds` optional property to `poll_job` (`core` 8 tools); add top-level `"optionalGithubTools"` array documenting the 9 opt-in `gh_*` tool schemas without breaking `"tools"` 8-item core array. |
| `.env.example` | Modify | Add Section 8 (`SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS`, `SPLITFLOW_GH_BIN`, `SPLITFLOW_GITHUB_DEFAULT_OWNER`, `SPLITFLOW_ALLOWED_GITHUB_OWNERS`). |
| `crates/splitflowd/src/config.rs` | Modify | Parse & validate Section 8 fields, `effective_allowed_github_owners()`, `resolve_github_owner()`. |
| `crates/splitflowd/src/github_tools.rs` | Create | `GitHubControlPlaneAdapter`, `GhCliControlPlane`, input sanitizers, 9 `gh_*` tool schemas & handlers. |
| `crates/splitflowd/src/state.rs` | Modify | Add `pub github_control_plane: Option<Arc<dyn GitHubControlPlaneAdapter>>` to `GatewayAdapters`. |
| `crates/splitflowd/src/assembly.rs` | Modify | Wire `GhCliControlPlane` when `config.enable_builtin_github_tools` is `true`. |
| `crates/splitflowd/src/tools.rs` | Modify | Set `SPLITFLOW_MCP_INSTRUCTIONS` in `get_info()`, implement `poll_job.wait_seconds` long-polling, register & dispatch `gh_*` tools when `github_control_plane.is_some()`. |
| `crates/splitflowd/src/doctor.rs` | Modify | Verify `gh_bin` executable when `enable_builtin_github_tools == true`. |
| `crates/splitflowd/src/lib.rs` | Modify | Export `github_tools` types and `SPLITFLOW_MCP_INSTRUCTIONS`. |
| `crates/splitflowd/tests/gateway_contract.rs` | Modify | Update `GatewayAdapters` test fixture (`github_control_plane: None`), verify `initialize` `instructions`, add `wait_seconds` long-poll test & 17-tool schema parity test. |
| `crates/splitflowd/tests/github_tools_e2e.rs` | Create | End-to-end tests for all 9 `gh_*` tools using a deterministic local fake `gh` executable script, plus owner allowlist rejection (`Unauthorized`) and path traversal rejection (`-32602`). |
| `skills/splitflow-orchestrator/SKILL.md` | Modify | Sync auto-trigger description, single-MCP `gh_*` primary routing table, and `poll_job(wait_seconds=20)` guidance. |
| `deploy/README.md` & `README.md` | Modify | Document single-MCP mode (`SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true` + `gh auth status`). |
