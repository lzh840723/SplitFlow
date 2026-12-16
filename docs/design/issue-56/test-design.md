# Test Design & Independent Oracle: SplitFlow#56

## Test Cases

### TC-56-01: `poll_job` 180s Cap, `<200ms` Early Wakeup & SSE Keep-Alive
- **Scope**: `crates/splitflowd/tests/gateway_contract.rs` (`tc_34_02`, `tc_34_03`, plus `tc_56_01_poll_job_180s_cap_fast_wakeup_and_progress_token`)
- **Independent Oracle**:
  - `tools/list` reports `poll_job.inputSchema.properties.wait_seconds.maximum == 180`.
  - `poll_job` with `wait_seconds: 181` returns JSON-RPC `-32602`.
  - `poll_job` with `wait_seconds: 180` and `_meta.progressToken` on a job transitioning `RUNNING -> SUCCEEDED` returns `status == "SUCCEEDED"` in `< 500ms` (with single 100ms step wakeup `< 200ms` after transition) and succeeds without error in both stateless JSON and stateful SSE modes.

### TC-56-02: `dispatch_coder_job` & `run_integration_probe` Inline `wait_seconds`
- **Scope**: `crates/splitflowd/tests/gateway_contract.rs` (`tc_56_02_dispatch_and_probe_inline_wait_seconds`)
- **Independent Oracle**:
  - Omitting `wait_seconds` (or `wait_seconds: 0`) preserves legacy immediate JSON (`{"job_id", "engine"|"verifier", "status": "QUEUED"}`).
  - `wait_seconds: 181` or `tail_lines: 201` returns JSON-RPC `-32602` with 0 adapter calls.
  - `dispatch_coder_job(wait_seconds=5)` on a job transitioning `RUNNING -> SUCCEEDED` returns a full `JobSnapshot` with `status == "SUCCEEDED"` and evicts the job from `active_jobs`.
  - `run_integration_probe(runtime_kind="cli", wait_seconds=5)` on a job transitioning `RUNNING -> SUCCEEDED` returns a full `JobSnapshot` with `status == "SUCCEEDED"`.

### TC-56-03: `dispatch_coder_job(auto_run_cli_probe=true)` Chaining & Failure Isolation
- **Scope**: `crates/splitflowd/tests/gateway_contract.rs` (`tc_56_03_dispatch_coder_auto_run_cli_probe`)
- **Independent Oracle**:
  - `auto_run_cli_probe: true` with `wait_seconds: 0` (or omitted) returns JSON-RPC `-32602` and invokes neither coder nor probe adapter.
  - When coder job transitions to `SUCCEEDED` within `wait_seconds`, `probe_verifier.dispatch_probe` is invoked once with `runtime_kind == AppRuntimeKind::Cli` and `routes_or_scenarios == cli_probe_scenarios`; returned snapshot contains `metadata.cli_probe_triggered == true`, `metadata.cli_probe_job_id`, and `metadata.cli_probe_snapshot.status == "SUCCEEDED"`.
  - When coder job transitions to `FAILED` (or `STOPPED`), `probe_verifier.dispatch_probe` is NOT called (`0` invocations) and `metadata.cli_probe_triggered == false`, `metadata.cli_probe_skipped_reason == "coder_job_not_succeeded"`.
  - When coder job stays `RUNNING` past `wait_seconds`, `probe_verifier.dispatch_probe` is NOT called and `metadata.cli_probe_skipped_reason == "wait_budget_exhausted"`.

### TC-56-04: `gh_repo_read` Batch `paths` Mode, Budget Truncation & Error Isolation
- **Scope**: `crates/splitflowd/tests/github_tools_e2e.rs` (`tc_56_04_gh_repo_read_batch_paths_budget_and_isolation`)
- **Independent Oracle**:
  - Providing both `path` and `paths`, empty `paths: []`, `paths.len() > 20`, or traversal entry `../secret` in `paths` returns JSON-RPC `-32602` with `0` `gh` invocations.
  - Batch call with `["hello.txt", "missing.txt", "second.txt"]` returns `kind == "batch"` and 3 entries in order: `hello.txt` (`ok: true`, decoded UTF-8), `missing.txt` (`ok: false`, non-empty `error`), `second.txt` (`ok: true`, decoded UTF-8).
  - Small `max_bytes` enforces cumulative byte budget across files, sets `truncated: true`, and marks remaining files `omitted_due_to_budget: true` once budget hits 0.

### TC-56-05: `gh_pr_wait_review` Blocking Poll, Reviewer Filter & Timeout
- **Scope**: `crates/splitflowd/tests/github_tools_e2e.rs` (`tc_56_05_gh_pr_wait_review_polling_and_filtering`)
- **Independent Oracle**:
  - `wait_seconds: 181` or `poll_interval_seconds: 0` returns JSON-RPC `-32602` with `0` `gh` invocations.
  - Against fake `gh` that returns empty reviews on poll 1 and a new review from `chatgpt-codex-connector[bot]` (`id: 902`) on poll 2: calling `gh_pr_wait_review(pull_number=38, reviewer="chatgpt-codex-connector", since_review_id=901, wait_seconds=5, poll_interval_seconds=1)` returns `matched == true`, `timed_out == false`, `polls_executed == 2`, and `matched_reviews.len() == 1` (`id == 902`).
  - When no new review arrives within `wait_seconds=1, poll_interval_seconds=1`, returns `matched == false`, `timed_out == true`, `pr_closed == false`.

### TC-56-06: 18-Tool Contract Schema Parity & Full Workspace Regression Gate
- **Scope**: `crates/splitflowd/tests/gateway_contract.rs` (`tc_06`) + `crates/splitflowd/tests/github_tools_e2e.rs` (`tc_34_05`) + `cargo test --workspace`
- **Independent Oracle**:
  - `contracts/mcp-tools.schema.json` has 8 core tools + 10 `optionalGithubTools` = 18 tools matching `tools/list` 1:1 on `name`, `required`, and `properties`.
  - `cargo test --workspace` exits `0` with all tests passing.
