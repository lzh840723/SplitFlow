# Issue #13 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-13/design.md`
  - `docs/design/issue-13/test-design.md`
  - `docs/design/issue-13/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`3ad4afb172bb3d5d6db12dbbc54d08175f00e53c`, post-PR #22 `#12 dplan`)
  - `crates/splitflow-core/src/traits.rs` (`CoderEngineAdapter`, `JobSupervisor`)
  - `crates/splitflow-core/src/models.rs` (`CoderTaskSpec`, `CoderEngineKind`, `JobSnapshot`, `JobStatus`)
  - `crates/splitflow-core/src/error.rs` (`SplitFlowError`)
  - `crates/splitflowd/src/tools.rs` (`dispatch_coder_job` gateway contract)
  - `docs/design/issue-12/design.md` (`SpawnJobRequest` & `PostExitHook` compatibility)
  - `contracts/mcp-tools.schema.json` & `.env.example`
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Cross-Crate Parallelism Audit

1. **`CoderEngineAdapter` Trait Parity (`PASS`)**:
   - `engine_kind(&self) -> CoderEngineKind` and `dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String>` match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 444-505`) verbatim with zero changes to `splitflow-core`.
2. **True Parallel Independence from `#12` (`splitflow-supervisor`) (`PASS`)**:
   - `crates/splitflow-coder` depends only on `splitflow-core` and workspace standard libraries (requiring zero new external Cargo dependencies), abstracting process spawning behind `CoderProcessSpawner` whose signature aligns 1-to-1 with `#12`'s `SpawnJobRequest` (`line_transform` + `PostExitHook`) for effortless wiring in `#16`, while `LocalTestSupervisor` allows `cargo test -p splitflow-coder` to build and execute immediately on `main` (`3ad4afb`) while `#12` is being coded in parallel.

## 2. Security & Bypass-Resistance Audit

1. **Linked-Worktree Proof Blocking Primary Workspace & `$HOME` (`PASS`)**:
   - `DD-1` verifies `canonicalize(git-dir) != canonicalize(git-common-dir)` and `canonicalize(show-toplevel) == canonical_worktree`, deterministically rejecting primary Git working trees, subdirectories, symlinks, `/`, and `$HOME` before any token-consuming CLI process is spawned (`TC-02`).
2. **CLI Flag Injection & Symlinked `spec_path` Defense (`PASS`)**:
   - `model_hint` and `effort_hint` reject leading `'-'` and unsafe characters, and `SPLITFLOW_REQUIRE_FROZEN_SPEC=true` canonicalizes `spec_path` to confirm it stays inside `canonical_worktree` and is a non-empty regular file (`TC-01`, `TC-03`).
3. **Un-Bypassable Post-Run Git Diff Guard (`PASS`)**:
   - Closes four subtle bypass vectors:
     - **Commit bypass**: audits `<pre_head>..<post_head>` (`git diff` + `git log --name-only`) and rejects non-fast-forward `HEAD` rewrites (`!is_ancestor`), so running `git commit` or `git reset` cannot hide out-of-bounds edits (`TC-07`).
     - **Untracked directory & quoting bypass**: uses `git status --porcelain=v1 -z -uall` and inspects both source and destination paths of renames/copies (`TC-06(a)`).
     - **String-prefix collision & symlink escape**: uses component-wise `Path::starts_with` (rejecting `"src/coder_evil"` against `"src/coder"`) and verifies touched symlinks resolve inside `canonical_worktree` outside `docs/design/` (`TC-06(b)(c)`).
     - **Stage 4 narrow hotfix compatibility**: fingerprints pre-existing dirty files via SHA-256 (`WorktreeBaseline`) so untouched pre-existing edits outside a narrow hotfix `allowed_paths` are preserved without false positives while any mutation to them is caught (`TC-08`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-09` with zero orphan nodes. Ready for PR submission.
