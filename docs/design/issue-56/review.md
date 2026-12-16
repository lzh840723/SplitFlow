# Independent Design Review: SplitFlow#56

- **Reviewer**: Cloud Brain (Read-Only Design Reviewer)
- **Verdict**: **APPROVED**

## Security & Fail-Closed Audit
1. **Input Validation (`-32602`)**: All new numeric bounds (`wait_seconds` in `0..=180`, `poll_interval_seconds` in `1..=60`, `tail_lines` in `0..=200`, `paths.len()` in `1..=20`), mutually exclusive `path`/`paths`, `auto_run_cli_probe=true` requiring `wait_seconds >= 1`, and per-item `validate_repo_relpath` are checked synchronously before spawning any subprocess or looking up adapters.
2. **No Shell / No Secret Leakage**: `gh_pr_wait_review` and `gh_repo_read(paths)` reuse `GhCliControlPlane::run_gh_json` (direct `Command::new`, no shell, 30s per-call timeout with `kill_on_drop(true)`).
3. **Bounded Runtime & Memory**:
   - Single overall deadline for `dispatch_coder_job(auto_run_cli_probe=true)` prevents double-waiting beyond `wait_seconds`.
   - Cumulative `max_bytes` budget in `gh_repo_read(paths)` prevents unbounded memory/response inflation across 20 files.
   - `notifications/progress` errors are swallowed gracefully so stateless JSON clients are never broken.
4. **Backward Compatibility**:
   - All new parameters are optional with legacy defaults (`wait_seconds=0`, `auto_run_cli_probe=false`, `paths=None`).
   - `GitHubControlPlaneAdapter::execute_gh_tool_with_progress` has a default implementation delegating to `execute_gh_tool`, preserving source compatibility for all mocks and adapters.
5. **Out-of-Scope Adherence**: No artificial turn-splitting or step caps introduced.
