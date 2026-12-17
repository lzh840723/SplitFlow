# Independent Design Review — Issue #62 (`dplan`)

- **Reviewer Role**: `design-reviewer` (read-only contract & security audit)
- **Verdict**: **APPROVED**

## Audit Checklist

1. **Frozen `splitflow-core` Trait Stability**:
   - Verified: `WorkspaceManagerAdapter`, `LocalVerifierAdapter`, `CoderEngineAdapter`, `JobSupervisor`, and `JobStatus` remain 100% binary- and source-compatible. `AgyQaVerifierAdapter` is added cleanly without mutating frozen traits, and `timeout_reason` / `qa_findings` / `cooldown_skipped_models` travel through `JobSnapshot.metadata`.
2. **Process-Group Cleanup & Worktree Safety for `dispatch_agy_qa`**:
   - Verified: Routing `AgyLiveQaAdapter` through a dedicated `UnixProcessSupervisor` on `<state_dir>/qa` guarantees that any native Tauri binary, `cargo run`, or Vite dev server spawned by `agy` inherits `pgid` and is swept with `SIGTERM -> SIGKILL` (`WNOWAIT` leader anchor) on exit, `idle_timeout`, `max_runtime`, or `stop_job`.
   - Verified: Auto-preparing `../<repo>-wt-999999` (`qa/splitflow-live-verify`) isolates live app builds from the user's primary working tree, while `audit_post_run_changes(..., &[])` fails closed if `agy` mutates any tracked or non-exempt repository file.
3. **Security & Symlink Containment**:
   - Verified: `model_cooldowns.json` uses `ensure_not_symlink`, `0o600` permissions, and same-directory temp file + `sync_all` + `rename`. `load_terminal_screenshot_blocks` enforces canonical containment under `<state_dir>/qa/<job_id>/screenshots/`, non-symlink regular file checks, 8-byte PNG signature validation, and `4 MiB` / `8 MiB` size caps.
4. **Backward Compatibility & Test Suite Alignment**:
   - Verified: Keeping wire `wait_seconds` `maximum: 180` while clamping server-side blocking sleep to `SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS` (default `25s`) prevents `-32602` regressions on callers sending `wait_seconds=120` while eliminating ~45s Cloud MCP gateway disconnects.
   - Verified: `REQ-62-1..4 -> DD-62-1..4 -> TC-62-01..08` has 100% forward and backward coverage with zero dangling nodes.
