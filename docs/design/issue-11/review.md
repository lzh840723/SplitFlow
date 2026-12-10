# Issue #11 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-11/design.md`
  - `docs/design/issue-11/test-design.md`
  - `docs/design/issue-11/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`9f6b642a03c4aa19e6e360e27ec62849f5bd5e48`, post-PR #20)
  - `crates/splitflow-core/src/traits.rs`
  - `crates/splitflow-core/src/models.rs`
  - `crates/splitflow-core/src/error.rs`
  - `contracts/mcp-tools.schema.json`
  - `.env.example`
  - `Cargo.toml`
- **Verdict**: **APPROVED** (including resolution of all 3 PR #21 Codex Review inline findings)

---

## 1. Frozen Contract & Cross-Crate Compatibility Audit

1. **`WorkspaceManagerAdapter` Trait Parity (`PASS`)**:
   - `prepare`, `inspect`, and `cleanup` match the exact async signatures, parameter types, and return types (`WorktreeContext`, `WorkspaceInspection`, `serde_json::Value`) in `crates/splitflow-core/src/traits.rs` with zero changes to `splitflow-core`.
2. **Compatibility with `splitflowd` Issue #10 Gateway (`PASS`)**:
   - Baseline synchronized to `9f6b642a03c4aa19e6e360e27ec62849f5bd5e48` (post-PR #20). `DD-3` (`resolve_safe_branch_plan`, `TC-03`) guarantees lossless local branch-tip preservation across existing worktree reuse, missing-directory worktree recreation, and cross-branch worktree switching—never invoking `-B` unless the existing local branch tip is verified to be an ancestor of `origin/<branch>`.
3. **Parallel Crate Isolation (`PASS`)**:
   - `allowed_paths` touches only root `Cargo.toml` (`members` + `tempfile`) and `crates/splitflow-workspace/**`, avoiding any conflict with `crates/splitflowd` (`#10`) or Phase 2 crates (`#12`, `#13`).

## 2. Security & Fail-Closed Audit (Including PR #21 Review Closure)

1. **Lossless Local Branch-Tip Protection on Worktree Recreation & Switch (`PASS` — closes P1 on `DD-3`)**:
   - `resolve_safe_branch_plan` compares `refs/heads/<branch>` (`L`) against `refs/remotes/origin/<branch>` (`R`) across all creation and branch-switch paths. When `L` is ahead of `R` (or `R` is absent), `worktree add -- <path> <branch>` / `checkout <branch>` is used without `-B`; when `L` and `R` diverge, `prepare` fails closed (`TC-03`).
2. **Merge-Verified & Clean-Tree Guard Before Destructive Cleanup (`PASS` — closes P1 on `DD-5`)**:
   - `cleanup` fetches `origin`, verifies `git status --porcelain` is empty, removes `--force` from `git worktree remove`, and enforces `verify_merged_into_remote_base` (ancestor, `git cherry`, synthetic squash-commit `commit-tree` + `git cherry` for multi-commit GitHub Squash Merges, and 3-way `git merge-tree --write-tree` equivalence) before removing the worktree or running `git branch -D`. Unmerged and dirty worktrees are covered by explicit negative oracles (`TC-07(d)`, `TC-07(e)`).
3. **Post-Canonicalization `.git` Metadata & Symlink Escape Defense (`PASS` — closes P2 on `DD-4`)**:
   - `inspect` checks both raw components and post-`canonicalize()` relative components case-insensitively (`eq_ignore_ascii_case(".git")`) AND excludes `canonicalize(git-dir)` and `canonicalize(git-common-dir)`, blocking in-repository symlinks like `logs/git_alias -> ../.git` on both primary and linked worktrees (`TC-06(a)`).
4. **Git CLI Option Injection, Non-Interactive Hygiene & Bounded Log Memory (`PASS`)**:
   - Branch names starting with `'-'` are rejected (`TC-04`); `TokioCommandRunner` avoids shell invocation and sets `GIT_TERMINAL_PROMPT=0` and `CI=true`; `inspect` checks `is_file()` and bounds reads to a 1 MiB tail window (`DD-2`, `DD-4`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-08` with zero orphan nodes, verified offline against real temporary `git` repositories (`git init --bare` origin) and external `git` CLI ground-truth assertions.
