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
- **Verdict**: **APPROVED** (including resolution of both PR #24 Codex Review inline findings)

---

## 1. Frozen Contract & Cross-Crate Parallelism Audit

1. **`CoderEngineAdapter` Trait Parity (`PASS`)**:
   - `engine_kind(&self) -> CoderEngineKind` and `dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String>` match `crates/splitflow-core/src/traits.rs` and `crates/splitflowd/src/tools.rs` (`lines 444-505`) verbatim with zero changes to `splitflow-core`.
2. **True Parallel Independence from `#12` (`splitflow-supervisor`) (`PASS`)**:
   - `crates/splitflow-coder` depends only on `splitflow-core` and workspace standard libraries (zero new external Cargo dependencies), abstracting process spawning behind `CoderProcessSpawner` whose signature aligns 1-to-1 with `#12`'s `SpawnJobRequest` (`line_transform` + `PostExitHook`) for effortless wiring in `#16`, while `LocalTestSupervisor` allows `cargo test -p splitflow-coder` to build and execute immediately on `main` (`3ad4afb`).

## 2. Security & Bypass-Resistance Audit (Including PR #24 Review Closure)

1. **Linked-Worktree Proof Blocking Primary Workspace & `$HOME` (`PASS`)**:
   - `DD-1` verifies `canonicalize(git-dir) != canonicalize(git-common-dir)` and `canonicalize(show-toplevel) == canonical_worktree`, deterministically rejecting primary Git working trees, subdirectories, symlinks, `/`, and `$HOME` before any token-consuming CLI process is spawned (`TC-02`).
2. **Committed Rename Source Auditing via `--no-renames` (`PASS` — closes P1 on `DD-4`)**:
   - Both `git diff --no-renames --name-only -z <pre_head> <post_head>` and `git log --no-renames --name-only --pretty=format: -z <pre_head>..<post_head>` disable Git's default rename collapsing, guaranteeing that moving a frozen file into an allowed directory (`git mv docs/design/issue-13/design.md src/coder/design.md && git commit`) records the deleted forbidden source path and forces `JobStatus::Failed` (`TC-07(b)`).
3. **Protected `.gitignore`-Ignored Secret/Config Auditing with Build-Cache Exemptions (`PASS` — closes P2 on `DD-4`)**:
   - Both `WorktreeBaseline::capture` and post-run auditing scan `git status --porcelain=v1 -z -uall --ignored=matching`: non-symlink build caches (`target`, `node_modules`, `dist`, etc.) are exempted in O(1) without walking thousands of build artifacts (`TC-05`), whereas creating or mutating ignored config/secret files (`.env`, `.env.*`, `*.pem`, `*.key`, `secrets/`) outside `allowed_paths` is fingerprinted and forces `JobStatus::Failed` (`TC-06(d)`, `TC-08`).
4. **String-Prefix Collision, Symlink Escape & Narrow Hotfix Compatibility (`PASS`)**:
   - Component-wise `Path::starts_with` rejects `"src/coder_evil"` against `"src/coder"`, touched symlinks must canonicalize inside `canonical_worktree` outside `docs/design/`, and SHA-256 pre-run baselines preserve untouched pre-existing dirty/ignored files during Stage 4 hotfixes (`TC-06`, `TC-08`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-09` with zero orphan nodes. Ready for merge into `main`.
