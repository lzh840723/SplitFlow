# Design Specification: SplitFlow#56

- **Issue**: `lzh840723/SplitFlow#56` — `feat(mcp,splitflowd): MCP 长轮询进度心跳（120s+）、派单首等与复合工具以压缩单回合工具步数`
- **Status**: FROZEN (`dplan`)
- **Target Crates / Files**:
  - `crates/splitflowd/src/mcp_router.rs`
  - `crates/splitflowd/src/tools.rs`
  - `crates/splitflowd/src/github_tools.rs`
  - `crates/splitflowd/tests/gateway_contract.rs`
  - `crates/splitflowd/tests/github_tools_e2e.rs`
  - `contracts/mcp-tools.schema.json`
  - `README.md`

## 1. Problem Statement & Design Goals

During multi-stage Cloud Brain orchestration (`dplan -> dtask -> DAccept -> dclose`, including Codex reviews and hotfix cycles), single-turn tool-call limits (120 steps/turn) are frequently exhausted by:
1. High-frequency `poll_job(wait_seconds=25)` polling (2.4 steps/min).
2. Cloud-side polling loops over `gh_pr_read` waiting for automated PR reviews.
3. Per-file `gh_repo_read` calls when loading baseline context.
4. Extra round-trips between `dispatch_coder_job` / `run_integration_probe` and subsequent `poll_job` or Stage 4a CLI probe invocation.

Without restricting total orchestration steps or forcing artificial turn splits, this design compresses single-turn tool calls by 60%–75% while maintaining 100% backward compatibility for all existing tool calls.

## 2. Detailed Design Decisions

### DD-56-1: MCP Progress Heartbeats & 180s `poll_job` Long-Polling (`<200ms` Wakeup)
- **SSE Keep-Alive (`crates/splitflowd/src/mcp_router.rs`)**:
  - Explicitly set `http_config.sse_keep_alive = Some(Duration::from_secs(15));` on `StreamableHttpServerConfig` so SSE responses emit periodic keep-alive comments every 15 seconds to prevent Tailscale/Cloudflare/proxy idle timeouts.
- **Long-Poll Cap & Poll Granularity (`crates/splitflowd/src/tools.rs`)**:
  - Raise `MAX_POLL_WAIT_SECONDS` from `30` to `180` (`0..=180`; values `> 180` return JSON-RPC `-32602`).
  - Reduce internal job polling sleep step from `250ms` to `100ms` (`POLL_STEP_MILLIS = 100`) so jobs entering terminal states (`Succeeded`, `Failed`, `Stopped`, `TimedOut`) return within `<200ms`.
  - Add `PROGRESS_HEARTBEAT_INTERVAL_SECS: u64 = 15`.
- **Best-Effort MCP `notifications/progress` Reporter**:
  - Forward `RequestContext<RoleServer>` from `SplitFlowMcpHandler::call_tool` into `dispatch_tool`.
  - Extract an optional `ProgressReporter` holding `peer: rmcp::Peer<RoleServer>` and `token: Option<rmcp::model::ProgressToken>` (from `context.meta.get_progress_token()`).
  - During any blocking server-side wait (`poll_job`, `dispatch_coder_job(wait_seconds > 0)`, `run_integration_probe(wait_seconds > 0)`, `gh_pr_wait_review`), emit `peer.notify_progress(ProgressNotificationParam { progress_token, progress, total, message })` every 15 seconds when a `progress_token` is present. Transport errors on notification delivery are logged at `debug` level and ignored so stateless JSON-response clients never fail.
- **Workflow Instructions (`SPLITFLOW_MCP_INSTRUCTIONS`)**:
  - Update the long-poll guidance in `SPLITFLOW_MCP_INSTRUCTIONS` to reference `poll_job(wait_seconds=120, tail_lines=10)` and `gh_pr_wait_review` while keeping total byte length `<= 1200` and preserving all required tokens (`dplan`, `dtask`, `DAccept`, `dclose`, `allowed_paths`, `wait_seconds`, `gh_*`).

### DD-56-2: Optional Inline Initial Wait (`wait_seconds`) on `dispatch_coder_job` & `run_integration_probe`
- **Arguments**:
  - Add optional fields to both `DispatchCoderJobArgs` and `RunIntegrationProbeArgs`:
    - `wait_seconds: u64` (default `0`, valid `0..=180`)
    - `tail_lines: usize` (default `40`, valid `0..=200`)
  - Validate `wait_seconds <= MAX_POLL_WAIT_SECONDS` and `tail_lines <= 200` synchronously before worktree/engine lookup; violations return JSON-RPC `-32602`.
- **Behavior**:
  - When `wait_seconds == 0` (or omitted): return the exact legacy immediate JSON (`{"job_id", "engine"|"verifier", "status": "QUEUED"}`).
  - When `wait_seconds > 0`: reuse the shared `wait_for_job_snapshot_until(...)` helper (with 100ms poll granularity and 15s MCP progress heartbeats) and return the resulting `JobSnapshot` JSON directly, calling `state.untrack_active_job(&job_id)` when terminal.

### DD-56-3: Optional Automatic Stage 4a CLI Probe Chaining on `dispatch_coder_job`
- **Arguments**:
  - Add optional fields to `DispatchCoderJobArgs`:
    - `auto_run_cli_probe: bool` (default `false`)
    - `cli_probe_scenarios: Vec<String>` (default `[]`)
- **Fail-Closed Validation**:
  - If `auto_run_cli_probe == true && wait_seconds == 0`, return JSON-RPC `-32602` (`parameter 'auto_run_cli_probe=true' requires 'wait_seconds' >= 1`).
- **Execution Semantics**:
  - Establish a single overall `deadline = Instant::now() + Duration::from_secs(args.wait_seconds)` so the HTTP call never exceeds `wait_seconds`.
  - Wait for the coder job until terminal or `deadline`.
  - **If coder job status == `JobStatus::Succeeded`**:
    - Construct `IntegrationProbeSpec` with `worktree`, `runtime_kind: AppRuntimeKind::Cli`, `start_command: None`, `target_url_or_entry: None`, `routes_or_scenarios: args.cli_probe_scenarios`, `steps: Vec::new()`, `capture_screenshots: false`, `fail_on_console_error: true`, `timeout_seconds: self.state.config.probe_timeout_seconds`.
    - Dispatch via `self.state.adapters.probe_verifier.dispatch_probe(spec)`.
    - On `Ok(probe_job_id)`: track `probe_job_id` in `active_jobs`, wait for `probe_job_id` up to the remaining `deadline` (untracking if terminal), and attach to `coder_snapshot.metadata`:
      - `"cli_probe_triggered": true`
      - `"cli_probe_job_id": probe_job_id`
      - `"cli_probe_snapshot": probe_snapshot`
    - On `Err(err)`: attach `"cli_probe_triggered": false` and `"cli_probe_error": err.to_string()`.
  - **If coder job status is `Failed | Stopped | TimedOut`**:
    - Do NOT invoke `probe_verifier`; attach `"cli_probe_triggered": false` and `"cli_probe_skipped_reason": "coder_job_not_succeeded"`.
  - **If coder job is still `Queued | Running` at `deadline`**:
    - Do NOT invoke `probe_verifier`; attach `"cli_probe_triggered": false` and `"cli_probe_skipped_reason": "wait_budget_exhausted"`.

### DD-56-4: Batch Multi-File Read Mode (`paths`) in `gh_repo_read`
- **Arguments (`crates/splitflowd/src/github_tools.rs`)**:
  - Extend `GhRepoReadArgs` with optional `paths: Option<Vec<String>>` (default `None`).
  - Constant `MAX_BATCH_REPO_READ_PATHS: usize = 20`.
- **Upfront Fail-Closed Validation (JSON-RPC `-32602` before any `gh` spawn)**:
  - If `paths` is `None`: keep 100% existing single-`path` behavior (file or directory listing).
  - If `paths` is `Some(list)`:
    - Reject if `!args.path.trim().is_empty()` (`cannot specify both 'path' and 'paths'`).
    - Reject if `list.is_empty()` or `list.len() > MAX_BATCH_REPO_READ_PATHS`.
    - Validate every path in `list` with `validate_repo_relpath(p, false, "paths[]")`.
- **Cumulative Budget & Per-File Error Isolation**:
  - Track `remaining_budget = args.max_bytes`, `total_bytes = 0`, `any_truncated = false`.
  - Iterate paths in request order:
    - If `remaining_budget == 0`: push `{ "path": p, "ok": true, "truncated": true, "omitted_due_to_budget": true, "content": "" }`, set `any_truncated = true`, and skip spawning `gh`.
    - Otherwise fetch `repos/{owner}/{repo}/contents/{encoded_path}` (with `?ref=` when `ref_name` is set), decode base64 UTF-8, truncate to `remaining_budget`, decrement `remaining_budget`, increment `total_bytes`, and push `{ "path", "ok": true, "sha", "size", "truncated", "content" }`.
    - If any single file fails (404, directory entry, non-UTF-8 binary, or `gh` error): push `{ "path": p, "ok": false, "error": err_msg }` and continue reading remaining files.
  - Response shape:
    ```json
    {
      "kind": "batch",
      "ref_name": "main",
      "max_bytes": 131072,
      "total_bytes": 4096,
      "truncated": false,
      "files": [ ... ]
    }
    ```

### DD-56-5: Local Blocking PR Review Waiter (`gh_pr_wait_review`)
- **Tool Registration**:
  - Add `"gh_pr_wait_review"` to `GITHUB_TOOL_NAMES` (10 built-in GitHub tools; 18 total when enabled with 8 core tools).
  - Add a default trait method `execute_gh_tool_with_progress(&self, tool_name: &str, args: Value, progress: Option<GhProgressCallback>) -> Result<Value, GitHubToolError>` on `GitHubControlPlaneAdapter` delegating to `execute_gh_tool` by default so external/test adapters stay source-compatible; override it in `GhCliControlPlane`.
- **Arguments**:
  - `repo: String` (required), `pull_number: u64` (required, `>= 1`), `owner: Option<String>`
  - `reviewer: Option<String>` (optional login filter; case-insensitive exact match against `login` or `login.strip_suffix("[bot]")`, rejects control chars)
  - `since_review_id: Option<u64>`
  - `since_comment_id: Option<u64>`
  - `since_timestamp: Option<String>` (optional ISO-8601 UTC string; rejects control chars)
  - `wait_seconds: u64` (default `120`, `0..=180`)
  - `poll_interval_seconds: u64` (default `15`, `1..=60`)
- **Matching & Polling Semantics**:
  - Each poll fetches PR metadata (`GET repos/{owner}/{repo}/pulls/{n}`), paginated reviews (`--paginate --slurp`), and paginated review comments (`--paginate --slurp`).
  - Filter reviews and review comments by `reviewer` (if provided).
  - Newness predicate:
    - Reviews: `since_review_id` (`id > since_review_id`) else `since_timestamp` (`submitted_at > since_timestamp`) else any matching review.
    - Review comments: `since_comment_id` (`id > since_comment_id`) else `since_timestamp` (`created_at > since_timestamp`) else any matching review comment.
  - Early exit conditions:
    1. `!matched_reviews.is_empty() || !matched_review_comments.is_empty()` -> `matched: true, timed_out: false, pr_closed: false`
    2. PR `state != "open"` or `merged == true` -> `matched: false, timed_out: false, pr_closed: true`
    3. `wait_seconds == 0` or overall deadline reached -> `matched: false, timed_out: true, pr_closed: false`
  - Between polls, invoke `GhProgressCallback` (bridged to MCP `notifications/progress`) and sleep `min(poll_interval_seconds, remaining)`.
  - Return structured JSON containing `number`, `state`, `merged`, `mergeable`, `mergeable_state`, `head_sha`, `matched`, `timed_out`, `pr_closed`, `polls_executed`, `elapsed_ms`, `matched_reviews`, `matched_review_comments`, `reviews`, `review_comments`.

## 3. Contract & Documentation Parity
- Update `contracts/mcp-tools.schema.json` to match `tools.rs` and `github_tools.rs` 1:1.
- Update `README.md` Section 5.1 and 5.1.1 to document 180s long-polling with progress heartbeats, inline `wait_seconds`, `auto_run_cli_probe`, `gh_repo_read(paths)`, and `gh_pr_wait_review`.

## 4. Out of Scope
- No artificial turn-splitting or step caps in cloud orchestration.
- No breaking changes to existing tool calls when new optional parameters are omitted.
