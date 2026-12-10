# Issue #11 Detailed Design — `splitflow-workspace`

- **Issue**: `#11` — `feat(splitflow-workspace): 0-Token 隔离 Git Worktree 场地管理与前置门禁 Crate`
- **Target Crate**: `crates/splitflow-workspace`
- **Baseline Commit**: `07f5b07cb6d9ee5f77e0c2bacfb61613cdf1899d`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `"crates/splitflow-workspace"` in `[workspace.members]` and add `tempfile = "3"` to `[workspace.dependencies]`)
- `crates/splitflow-workspace/Cargo.toml`
- `crates/splitflow-workspace/src/lib.rs`
- `crates/splitflow-workspace/src/config.rs`
- `crates/splitflow-workspace/src/paths.rs`
- `crates/splitflow-workspace/src/runner.rs`
- `crates/splitflow-workspace/src/manager.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**` (`WorkspaceManagerAdapter`, `WorktreeContext`, `WorkspaceInspection`, `SplitFlowError`)
- `crates/splitflow-auth/**`
- `crates/splitflowd/**` (runtime CLI assembly belongs to Issue `#16`)
- `contracts/mcp-tools.schema.json`
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 | Allowlist repository resolution under `SPLITFLOW_REPO_ROOTS` with `canonicalize()` containment checks rejecting `..`, absolute paths, multi-segment names, and symlink escapes for both `repo_name` and `log_relpath`. |
| `REQ-2` | AC-2 | Deterministic 0-Token `prepare`: async `git fetch --prune origin`, sibling `git worktree` creation or safe clean reuse/reset per `SPLITFLOW_WORKTREE_PREFIX`, exact 40-hex `base_commit` & `head_commit` resolution, frozen lockfile dependency installation (`Cargo.lock`, `pnpm-lock.yaml`, `package-lock.json`, `uv.lock`), and optional `SPLITFLOW_WORKFLOW_CHECKER_BIN` gate. |
| `REQ-3` | AC-3 | Zero-side-effect `inspect`: read active worktrees, target `HEAD` SHA, `git diff --stat HEAD`, and bounded tail (`<= 200` lines) of an in-bounds regular log file. |
| `REQ-4` | AC-4 | Fail-closed `cleanup`: verify target belongs to `issue_number` as a linked Git worktree (never deleting the primary workspace or unregistered directories), remove temporary worktree & temporary local branch, run `git worktree prune`, and when `sync_main == true` fast-forward the primary workspace default branch via `git pull --ff-only`. |
| `REQ-5` | AC-5 | Deterministic offline unit and integration tests using `tempfile` and real local Git repositories (including bare `origin`) verifying `prepare -> inspect -> cleanup`, symlink escape rejection, and primary worktree anti-deletion protection (`cargo test -p splitflow-workspace`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Fail-Closed Configuration, Canonical Allowlist Roots & Symlink Containment (`config.rs`, `paths.rs`)
- **Configuration Struct (`WorkspaceConfig` -> `ValidatedWorkspaceConfig`)**:
  - `repo_roots: Vec<PathBuf>` (`SPLITFLOW_REPO_ROOTS`): must contain at least one path. During `validate_and_build()`, every root MUST exist on disk, be a directory, and be canonicalized once via `std::fs::canonicalize()` into `canonical_repo_roots: Vec<PathBuf>` (resolving OS-level directory aliases such as macOS `/var` -> `/private/var` upfront). Missing or non-directory roots fail closed with `SplitFlowError::ContractViolation`.
  - `worktree_prefix: String` (`SPLITFLOW_WORKTREE_PREFIX`, default `"../{repo}-wt-{issue}"`): trimmed string must be non-empty, relative (`!Path::new(p).is_absolute()`), free of NUL bytes, and MUST contain both literal placeholders `"{repo}"` and `"{issue}"`. Missing either placeholder fails closed with `SplitFlowError::ContractViolation` (preventing templates like `"../{repo}"` that collide with the primary repository directory).
  - `workflow_checker_bin: Option<PathBuf>` (`SPLITFLOW_WORKFLOW_CHECKER_BIN`): when `Some`, must canonicalize to an existing regular executable file (`is_file()`, and on Unix `(mode & 0o111) != 0`), else fail closed with `SplitFlowError::ContractViolation`.
  - `command_timeout: Duration` (default `Duration::from_secs(300)`, must be `>= 1s`).
- **Repository Resolution (`resolve_allowlisted_repo`)**:
  1. `repo_name` must equal `repo_name.trim()`, be non-empty, contain no `/` or `\` or NUL, and consist of exactly one `Component::Normal` segment (rejecting `.`, `..`, `"a/b"`, `"/abs"` with `SplitFlowError::ContractViolation`).
  2. Scan all `canonical_repo_roots`:
     - Check `candidate = canonical_root.join(repo_name)` via `std::fs::symlink_metadata(&candidate)`.
     - If `candidate` exists (file, directory, or symlink): call `canonical_repo = std::fs::canonicalize(&candidate)` (broken symlink -> `SplitFlowError::ContractViolation`).
     - **Symlink Escape Gate**: require `canonical_repo.starts_with(&canonical_root) && canonical_repo != canonical_root`. If a symlink points outside `canonical_root`, immediately return `Err(SplitFlowError::ContractViolation(...))` without falling back to subsequent roots.
     - Collect all matching `(canonical_root, canonical_repo)` pairs. If `matches.is_empty()` -> `Err(SplitFlowError::Worktree(format!("repository '{repo_name}' not found in SPLITFLOW_REPO_ROOTS")))`. If `matches.len() > 1` -> `Err(SplitFlowError::Worktree(format!("ambiguous repository '{repo_name}' found in multiple SPLITFLOW_REPO_ROOTS")))`.
  3. **Primary Git Working Tree Verification**:
     - Confirm `git -C <canonical_repo> rev-parse --is-inside-work-tree` outputs `"true"`, and confirm `canonicalize(git-dir) == canonicalize(git-common-dir)` (rejecting bare repos or linked worktrees masquerading as a root repository with `SplitFlowError::Worktree`).
- **Derived Worktree Path Resolution (`resolve_issue_worktree_path`)**:
  1. Require `issue_number >= 1` (`0` -> `SplitFlowError::ContractViolation`).
  2. Render `rendered = worktree_prefix.replace("{repo}", repo_name).replace("{issue}", &issue_number.to_string())`.
  3. Lexically normalize `canonical_repo.join(&rendered)` (resolving `.` and `..` components without following leaf symlinks) into `(lexical_parent, leaf_name)`.
  4. Require `lexical_parent` to exist and canonicalize to `canonical_parent = std::fs::canonicalize(&lexical_parent)?`. Construct `target_path = canonical_parent.join(leaf_name)`.
  5. **Containment & Anti-Overlap Invariants**:
     - `canonical_parent.starts_with(&canonical_root)` MUST hold (blocks `worktree_prefix` like `"../../../tmp/{repo}-{issue}"` escaping the allowlisted root).
     - `target_path != canonical_repo && !target_path.starts_with(&canonical_repo) && !canonical_repo.starts_with(&target_path)` MUST hold (blocks nesting worktrees inside the primary repo or targeting the primary repo itself).
     - If `std::fs::symlink_metadata(&target_path)` succeeds: if `meta.file_type().is_symlink()`, immediately fail closed with `SplitFlowError::ContractViolation` (blocks pre-planted leaf symlink attacks); otherwise verify `std::fs::canonicalize(&target_path)? == target_path`.

### `DD-2`: Subprocess Abstraction & Non-Interactive Hygiene (`runner.rs`)
- **`CommandRunner` Trait**:
  ```rust
  #[derive(Debug, Clone)]
  pub struct CommandOutput {
      pub status_code: Option<i32>,
      pub stdout: String,
      pub stderr: String,
  }

  #[async_trait]
  pub trait CommandRunner: Send + Sync {
      async fn run(
          &self,
          program: &OsStr,
          args: &[OsString],
          cwd: &Path,
          timeout: Duration,
      ) -> SplitFlowResult<CommandOutput>;
  }
  ```
- **Production `TokioCommandRunner`**:
  - Spawns `tokio::process::Command::new(program)` directly (never invoking a shell `sh -c`), with `args(args)`, `current_dir(cwd)`, `stdin(Stdio::null())`, `stdout(Stdio::piped())`, `stderr(Stdio::piped())`, `kill_on_drop(true)`, and environment overrides `GIT_TERMINAL_PROMPT="0"` and `CI="true"` so neither `git` nor package managers (`pnpm`, `npm`, `uv`) ever block on interactive prompts.
  - Enforces `tokio::time::timeout(timeout, child.wait_with_output())`, mapping timeouts or spawn failures to `SplitFlowError::Worktree`.

### `DD-3`: Isolated Worktree Preparation, Lockfile Install & Pre-Coding Gate (`manager.rs::prepare`)
- **Per-Repository Async Serialization**:
  - `GitWorkspaceManager` holds `repo_locks: Mutex<BTreeMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>` keyed by `canonical_repo`, preventing concurrent `prepare` / `cleanup` races on shared `.git/worktrees` metadata and remote refs.
- **Branch Name Validation (`validate_branch_name`)**:
  - Must be non-empty, equal to `branch_name.trim()`, must NOT start with `'-'` (blocks Git CLI flag injection), must NOT equal `"HEAD"`, must NOT start with `"refs/"`, and must pass `git -C <canonical_repo> check-ref-format --branch <branch_name>`. Violations return `SplitFlowError::ContractViolation`.
  - Must NOT equal the primary working tree's currently checked-out branch (queried via `git -C <canonical_repo> symbolic-ref --quiet --short HEAD`); attempting to check out the primary branch in an issue worktree returns `SplitFlowError::ContractViolation`.
- **Fetch & Default Base Ref Resolution**:
  1. Execute `git -C <canonical_repo> fetch --prune origin` (failing closed with `SplitFlowError::Worktree` if `origin` is missing or fetch exits non-zero).
  2. Resolve `<default_base_ref>` in order:
     - `git -C <canonical_repo> symbolic-ref --quiet --short refs/remotes/origin/HEAD` (when valid commit),
     - else `refs/remotes/origin/main` (if exists),
     - else `refs/remotes/origin/master` (if exists),
     - else `refs/remotes/origin/<primary_checked_out_branch>` (if exists),
     - else fail closed with `SplitFlowError::Worktree`.
- **Worktree Creation or Safe Clean Reuse/Reset**:
  - **If `target_path` does not exist**:
    1. Run `git -C <canonical_repo> worktree prune`.
    2. If `refs/remotes/origin/<branch_name>` exists: `git -C <canonical_repo> worktree add -B <branch_name> -- <target_path> refs/remotes/origin/<branch_name>` (provided `<branch_name>` is not checked out in another worktree; if checked out elsewhere, fail closed with `SplitFlowError::Worktree`).
    3. Else if local `refs/heads/<branch_name>` exists: `git -C <canonical_repo> worktree add -- <target_path> <branch_name>`.
    4. Else: `git -C <canonical_repo> worktree add -b <branch_name> -- <target_path> <default_base_ref>`.
  - **If `target_path` already exists**:
    1. Parse `git -C <canonical_repo> worktree list --porcelain` and verify `target_path` matches a linked worktree entry (index `>= 1`) of `canonical_repo`; if unregistered, fail closed with `SplitFlowError::Worktree` (never overwriting unrelated directories).
    2. Check `git -C <target_path> status --porcelain`: if non-empty, fail closed with `SplitFlowError::Worktree` to protect uncommitted work.
    3. If currently checked out on `branch_name`:
       - When `refs/remotes/origin/<branch_name>` exists: if `HEAD` is an ancestor of `origin/<branch_name>`, fast-forward via `git -C <target_path> merge --ff-only refs/remotes/origin/<branch_name>`; if `origin/<branch_name>` is an ancestor of `HEAD` (unpushed local commits), keep `HEAD` intact (idempotent re-prepare); if diverged, fail closed with `SplitFlowError::Worktree`.
    4. If checked out on a different branch (or detached):
       - Verify current `HEAD` is an ancestor of `<default_base_ref>` or some `refs/remotes/origin/*` ref (`git branch -r --contains HEAD` non-empty) so unpushed local commits are never orphaned; otherwise fail closed with `SplitFlowError::Worktree`.
       - Reset/switch to `branch_name` starting at `refs/remotes/origin/<branch_name>` (if remote branch exists) or `<default_base_ref>` via `git -C <target_path> checkout -B <branch_name> <start_point>`.
- **Exact 40-Hex Commit Resolution**:
  - `head_commit`: `git -C <target_path> rev-parse --verify HEAD^{commit}` (assert 40 lowercase ASCII hex chars).
  - `base_commit`: `git -C <target_path> merge-base <default_base_ref> HEAD` (fallback to `<default_base_ref>` SHA only if no common ancestor; assert 40 lowercase ASCII hex chars).
- **Frozen Lockfile Dependency Installation (`if install_deps == true`)**:
  - Helper `verify_safe_worktree_file(worktree, filename)`: checks `symlink_metadata`; if absent returns `Ok(false)`; if present, canonicalizes and requires `canonical.starts_with(worktree)` and `metadata.is_file()` (escaping symlinks fail closed with `SplitFlowError::ContractViolation`).
  - Dispatch table executed sequentially in `cwd = target_path` (any non-zero exit fails closed with `SplitFlowError::Worktree`):
    1. `Cargo.lock` -> `cargo fetch --locked`
    2. `pnpm-lock.yaml` -> `pnpm install --frozen-lockfile` (else if `package-lock.json` -> `npm ci`)
    3. `uv.lock` -> `uv sync --frozen`
- **Optional Workflow Gate (`if let Some(checker) = &config.workflow_checker_bin`)**:
  - Execute `<checker> --worktree <target_path> --issue <issue_number> --repo <repo_name>` in `cwd = target_path`; non-zero exit returns `Err(SplitFlowError::ContractViolation(...))`.

### `DD-4`: Zero-Side-Effect Inspection & Bounded Log Tail (`manager.rs::inspect`)
- **Read-Only Guarantee**: `inspect` performs zero writes, zero `git fetch`, and zero `git worktree prune` calls.
- **Active Worktrees Discovery**:
  - Parse `git -C <canonical_repo> worktree list --porcelain` stanzas into deterministic strings `"<worktree_path> [<branch_short_or_DETACHED>]"` preserving Git's primary-first ordering.
- **Target Worktree Selection**:
  - `issue_number == Some(0)` -> `Err(SplitFlowError::ContractViolation)`.
  - `issue_number == None` -> target is `canonical_repo`.
  - `issue_number == Some(n)` -> compute `target_path` via `DD-1` (rejecting pre-planted symlinks). If `target_path` does not exist:
    - If `log_relpath.is_some()` -> `Err(SplitFlowError::Worktree("cannot read log_relpath: issue worktree does not exist".into()))`.
    - Else -> return `Ok(WorkspaceInspection { repo_name, issue_number: Some(n), active_worktrees, head_commit: None, diff_stat: None, log_tail: vec![] })`.
  - If `target_path` exists, verify it appears in the parsed `git worktree list --porcelain` stanzas of `canonical_repo` (else fail closed with `SplitFlowError::Worktree`).
- **Git Metadata & Safe Bounded Log Reader**:
  - `head_commit`: `Some(sha)` from `git -C <target_dir> rev-parse --verify HEAD^{commit}`.
  - `diff_stat`: `Some(stat)` from `git -C <target_dir> diff --stat HEAD` (trimmed).
  - `log_tail` (when `log_relpath == Some(raw_rel)`):
    1. Require non-empty relative path composed solely of `Component::Normal` segments whose first segment is NOT `".git"` (rejecting `..`, `.`, `/abs`, and `.git/config` reads with `SplitFlowError::ContractViolation`).
    2. Resolve `candidate = target_dir.join(raw_rel)`; check `canonical_log = std::fs::canonicalize(&candidate)` (missing file -> `SplitFlowError::Worktree`; if `!canonical_log.starts_with(&target_dir)` -> `SplitFlowError::ContractViolation` catching both leaf and intermediate directory symlink escapes).
    3. Verify `std::fs::metadata(&canonical_log)?.is_file()` (rejecting directories, FIFOs, sockets, or device nodes with `SplitFlowError::ContractViolation`).
    4. Cap `limit = tail_lines.min(200)`. If `limit == 0`, return `vec![]`. Otherwise seek to `file_len.saturating_sub(1024 * 1024)` (max 1 MiB tail window), read to EOF, decode via `String::from_utf8_lossy`, split lines (stripping trailing `\r`), and return the last `limit` lines.

### `DD-5`: Fail-Closed Worktree Cleanup & Primary Branch Fast-Forward (`manager.rs::cleanup`)
- **Primary Workspace Anti-Deletion Guard**:
  1. Resolve `(canonical_root, canonical_repo)` and `target_path` via `DD-1` (which already enforces `issue_number >= 1`, containment inside `canonical_root`, and `target_path != canonical_repo`).
  2. Parse `git -C <canonical_repo> worktree list --porcelain`. Stanza `0` is the primary repository worktree; verify `target_path` does NOT match stanza `0`!
- **Verified Linked Worktree Removal & Branch Pruning**:
  - Determine `primary_branch: Option<String>` currently checked out in `canonical_repo` (`git symbolic-ref --quiet --short HEAD`) and `<default_branch>` name stripped from `<default_base_ref>` (e.g. `"main"` / `"master"`).
  - **If `target_path` exists on disk**:
    - Look up `target_path` among linked worktree stanzas (`index >= 1`) of `canonical_repo`. If absent, **fail closed** with `SplitFlowError::Worktree` without deleting anything!
    - Extract `linked_branch: Option<String>` from the stanza (`branch refs/heads/<bname>`).
    - Execute `git -C <canonical_repo> worktree remove --force -- <target_path>`.
    - Execute `git -C <canonical_repo> worktree prune`.
    - If `linked_branch` is `Some(b)` and `b` is NOT in `{primary_branch, default_branch, "main", "master"}`, execute `git -C <canonical_repo> branch -D -- <b>` (using `-D` because GitHub Squash Merges produce a new commit SHA on `origin/main` rather than preserving the feature branch SHA in ancestry).
  - **If `target_path` does not exist on disk**:
    - Execute `git -C <canonical_repo> worktree prune` (`worktree_removed = false`, `deleted_branch = null`).
- **Fast-Forward Main Sync (`if sync_main == true`)**:
  - Require `primary_branch` in `canonical_repo` to be `Some(branch)` (not detached HEAD) and equal to the resolved default branch name (if `canonical_repo` is checked out on a non-default branch, fail closed with `SplitFlowError::Worktree` rather than pulling into the wrong branch).
  - Execute `git -C <canonical_repo> pull --ff-only origin <branch>` (fails closed with `SplitFlowError::Worktree` if local `main` diverged or has conflicting uncommitted edits).
- **Return Payload**:
  ```json
  {
    "repo_name": "SplitFlow",
    "issue_number": 11,
    "worktree_path": "/canonical/root/SplitFlow-wt-11",
    "worktree_removed": true,
    "deleted_branch": "feat/11-workspace",
    "pruned": true,
    "synced_main": true,
    "main_head_commit": "0123456789abcdef0123456789abcdef01234567"
  }
  ```

### `DD-6`: Crate Dependencies & Zero-Conflict Workspace Layout
- Root `Cargo.toml`:
  - Add `"crates/splitflow-workspace"` to `[workspace.members]`.
  - Add `tempfile = "3"` to `[workspace.dependencies]`.
- `crates/splitflow-workspace/Cargo.toml`:
  - `[dependencies]`: `async-trait`, `serde`, `serde_json`, `splitflow-core`, `tokio` (`process`, `sync`, `time`, `fs`, `io-util`), `tracing`.
  - `[dev-dependencies]`: `tempfile`, `tokio` (`macros`, `rt-multi-thread`).
