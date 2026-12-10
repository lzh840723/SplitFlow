# Issue #11 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-11/design.md`
  - `docs/design/issue-11/test-design.md`
  - `docs/design/issue-11/traceability.json`
- **Baseline Checked Against**:
  - `crates/splitflow-core/src/traits.rs` (`4dad6260`)
  - `crates/splitflow-core/src/models.rs` (`6b29ff87`)
  - `crates/splitflow-core/src/error.rs` (`c9cc1d02`)
  - `contracts/mcp-tools.schema.json` (`c7ad01cc`)
  - `.env.example` (`6f979724`)
  - `Cargo.toml` (`07f5b07c`)
  - `docs/design/issue-10/design.md` (`f19a7bd3`)
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Cross-Crate Compatibility Audit

1. **`WorkspaceManagerAdapter` Trait Parity (`PASS`)**:
   - `prepare`, `inspect`, and `cleanup` match the exact async signatures, parameter types, and return types (`WorktreeContext`, `WorkspaceInspection`, `serde_json::Value`) in `crates/splitflow-core/src/traits.rs` with zero changes to `splitflow-core`.
2. **Compatibility with `splitflowd` Issue #10 Gateway Cache (`PASS`)**:
   - In Issue `#10` (`DD-2`), a restarted `splitflowd` daemon prompts the Cloud Brain to re-invoke `workspace_prepare` on an already-created issue worktree. `DD-3` (`TC-03`) handles existing clean worktrees idempotently—preserving unpushed local commits on the same branch while refusing to silently clobber dirty worktrees.
3. **Parallel Crate Isolation (`PASS`)**:
   - `allowed_paths` touches only root `Cargo.toml` and `crates/splitflow-workspace/**`, avoiding any file overlap with `crates/splitflowd` (`#10`) or Phase 2 crates (`#12`, `#13`).

## 2. Security & Fail-Closed Audit

1. **macOS `/private/var` Alias Safe Canonicalization & Symlink Escape Defense (`PASS`)**:
   - `DD-1` canonicalizes `SPLITFLOW_REPO_ROOTS` at initialization so macOS `/var/folders` -> `/private/var/folders` temp roots work reliably while any symlinked repository, pre-planted worktree symlink, escaping lockfile symlink, or leaf/intermediate directory symlink in `log_relpath` is deterministically blocked (`TC-01`, `TC-06`, `TC-07`).
2. **Primary Workspace Anti-Deletion & Squash-Merge Cleanup Compatibility (`PASS`)**:
   - Defense-in-depth prevents primary workspace destruction at three layers: (a) `worktree_prefix` must contain both `"{repo}"` and `"{issue}"`, (b) `target_path` cannot equal or overlap `canonical_repo`, and (c) `cleanup` verifies `target_path` is a linked worktree (`stanza >= 1`) in `git worktree list --porcelain` and never stanza `0` (`TC-07`).
   - Using `git branch -D -- <branch>` (guarded by excluding `main`, `master`, `primary_branch`, and `default_branch`) cleanly removes local branches after GitHub Squash Merges (`TC-02`).
3. **Git CLI Option Injection, Non-Interactive Daemon Safety & O(1) Log Memory (`PASS`)**:
   - Branch names starting with `'-'` are rejected before `git` invocation (`TC-04`); `TokioCommandRunner` passes `OsString` arrays without a shell and sets `GIT_TERMINAL_PROMPT=0` and `CI=true`; `inspect` verifies `is_file()` (avoiding FIFO hangs) and bounds log reads to a 1 MiB tail window (`DD-2`, `DD-4`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-08` with zero orphan nodes.
- Tests verify against real local `git` repositories (`git init --bare` origin) and external `git` CLI ground-truth checks. Ready for PR submission.
