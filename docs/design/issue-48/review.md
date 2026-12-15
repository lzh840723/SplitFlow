# Issue #48 Independent Design Review (`dplan`)

- **Reviewer Role**: Read-only Architecture, Security & Verification Reviewer
- **Verdict**: **APPROVED**

## Review Checklist
1. **Architecture & Decoupling**:
   - `splitflow-core` frozen traits remain untouched.
   - Retry/fallback orchestration lives cleanly inside `UnixProcessSupervisor::supervise_job` (and `LocalTestSupervisor` for offline tests) using generic `FallbackCommandCandidate` + `RetryOnFailurePredicate`, keeping `splitflow-supervisor` decoupled from `agy`-specific error semantics.
   - Single `job_id`, single `overall_deadline`, and single `post_exit_hook` execution guarantee clean MCP polling semantics and atomic post-run diff auditing.
2. **Security & Injection Prevention**:
   - Every model slug in `SPLITFLOW_AGY_MODEL_CHAIN` and `dispatch_coder_job.model_hint` is validated via `validate_hint_token` (rejecting leading `-`, whitespace, shell metacharacters, and >128 chars), and passed strictly as `OsString` argv tokens without shell invocation.
   - Preflight `agy usage --json` runs with `Stdio::null()` stdin, `kill_on_drop(true)`, and a strict 3s timeout, failing open on error so it cannot DoS or wedge coding dispatches.
3. **Reliability & Edge Cases**:
   - Raw output lines are buffered per attempt before stream filtering so quota-exhaustion errors emitted on stderr or non-standard JSON lines are reliably detected.
   - `stop_rx.try_recv()` is checked before spawning any fallback candidate so user `stop_job` cancellation is never overridden by a retry.
   - Ordinary compilation/test/auth failures return `false` from `is_quota_exhausted_output`, preventing wasted fallback runs on real code errors.
4. **Contract & Backwards Compatibility**:
   - `dispatch_coder_job.model_hint` is optional (`#[serde(default)]`), keeping all existing MCP callers 100% compatible.
   - Non-`agy` engines (`claude`, `codex`, `custom`) are unaffected.
