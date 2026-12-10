# Issue #13 Detailed Design — `splitflow-coder`

- **Issue**: `#13` — `feat(splitflow-coder): Antigravity (agy -p) 无头纯编码引擎适配器与越界写入审计 Crate`
- **Target Crate**: `crates/splitflow-coder`
- **Baseline Commit**: `3ad4afb172bb3d5d6db12dbbc54d08175f00e53c`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `"crates/splitflow-coder"` in `[workspace.members]`)
- `crates/splitflow-coder/Cargo.toml`
- `crates/splitflow-coder/src/lib.rs`
- `crates/splitflow-coder/src/config.rs`
- `crates/splitflow-coder/src/prompt.rs`
- `crates/splitflow-coder/src/stream_filter.rs`
- `crates/splitflow-coder/src/diff_guard.rs`
- `crates/splitflow-coder/src/spawner.rs`
- `crates/splitflow-coder/src/adapter.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/**` (`CoderEngineAdapter`, `CoderTaskSpec`, `CoderEngineKind`, `JobSupervisor`, `JobSnapshot`, `JobStatus`, `WorktreeContext`, `SplitFlowError`)
- `crates/splitflow-auth/**`
- `crates/splitflow-workspace/**`
- `crates/splitflowd/**` (runtime CLI wiring with `splitflow-supervisor` belongs to Issue `#16`)
- `contracts/mcp-tools.schema.json` (`dispatch_coder_job`)
- `.env.example`
- `docs/design/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 & Out-of-Scope Guard | Dual pre-dispatch hard gate: (1) `spec.validate_contract()`, `max_runtime_seconds` & CLI flag-injection checks, and linked-worktree confinement rejecting `$HOME`, `/`, symlinks, and primary Git working trees; (2) when `SPLITFLOW_REQUIRE_FROZEN_SPEC=true`, verify `spec_path` exists on disk inside the worktree as a non-empty regular file (0 tokens consumed on rejection). |
| `REQ-2` | AC-2 | Multi-engine headless CLI command construction (`Agy` default `agy -p <prompt> --output-format stream-json`, plus `Claude`, `Codex`, and `Custom` strategies) injecting a deterministic compiled contract prompt (`spec_path`, `allowed_paths`, `test_commands`, frozen-baseline prohibition) with `current_dir` locked to `canonical_worktree`. |
| `REQ-3` | AC-3 | Streaming `stream-json` event condenser (`condense_coder_output_line`) extracting concise tool actions, command/test exit summaries, and errors while dropping verbose token deltas and raw context echoes. |
| `REQ-4` | AC-4 | Un-bypassable Post-Run Git Diff Guard capturing pre-run `HEAD` & file SHA-256 baselines (including non-exempt `.gitignore`-ignored files like `.env`, `*.pem`, `*.key`), collecting post-run uncommitted (`git status --porcelain=v1 -z -uall --ignored=matching`) and committed (`--no-renames` across `<pre_head>..<post_head>`) file touches into `modified_files`, rejecting non-fast-forward history rewrites or escaping symlinks, and forcing `JobStatus::Failed` on any path outside component-wise `allowed_paths`. |
| `REQ-5` | AC-5 | Trait-decoupled process spawning (`CoderProcessSpawner` + in-crate `LocalTestSupervisor` implementing `JobSupervisor` for parallel independence from `#12`) and offline `tempfile` Git worktree + fake shell-script integration tests (`cargo test -p splitflow-coder`). |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Dual Pre-Dispatch Gate & Linked-Worktree Confinement (`config.rs`, `adapter.rs`)
- **`CoderConfig`**:
  - `engine: CoderEngineKind` (`SPLITFLOW_CODER_ENGINE`, default `CoderEngineKind::Agy`)
  - `agy_bin: PathBuf` (`SPLITFLOW_AGY_BIN`, default `PathBuf::from("agy")`)
  - `claude_bin: PathBuf` (default `PathBuf::from("claude")`)
  - `codex_bin: PathBuf` (default `PathBuf::from("codex")`)
  - `custom_bin: Option<PathBuf>` (default `None`)
  - `custom_args: Vec<String>` (default `Vec::new()`)
  - `require_frozen_spec: bool` (`SPLITFLOW_REQUIRE_FROZEN_SPEC`, default `true`)
- **Gate 1 — Contract, Hint & Runtime Hygiene**:
  1. Call `spec.validate_contract()?` (enforces relative non-empty `spec_path`, non-empty `instruction`, non-empty relative `allowed_paths`, and zero overlap with `docs/design/` or `spec_path`).
  2. Require `spec.max_runtime_seconds >= 1 && spec.max_runtime_seconds <= 7200` (else `SplitFlowError::ContractViolation`).
  3. Validate optional `spec.model_hint` and `spec.effort_hint`: when `Some(h)`, `h` must equal `h.trim()`, be `1..=128` ASCII chars matching `[a-zA-Z0-9._:/-]`, and MUST NOT start with `'-'` (blocking CLI option injection such as `"--dangerously-skip-permissions"` with `SplitFlowError::ContractViolation`).
  4. Validate `spec.test_commands`: every inner command vector in `spec.test_commands` must be non-empty with a non-blank program token (else `SplitFlowError::ContractViolation`).
- **Gate 2 — Isolated Linked Worktree Confinement (Forbidding `$HOME` & Primary Workspaces)**:
  1. `spec.worktree.worktree_path` MUST be an absolute path (`is_absolute()`), exist on disk, and NOT be a symlink (`!std::fs::symlink_metadata(&wt)?.file_type().is_symlink()`); canonicalize via `canonical_worktree = std::fs::canonicalize(&wt)?` (`is_dir()`, else `SplitFlowError::ContractViolation`).
  2. **Root & `$HOME` Lockout**: reject `canonical_worktree == Path::new("/")`. If `std::env::var_os("HOME")` is present, reject `wt == Path::new(&home)` and (if `home` canonicalizes) `canonical_worktree == canonical_home` (and any ancestor of `canonical_home`, i.e., `canonical_home.starts_with(&canonical_worktree)`) with `SplitFlowError::ContractViolation`.
  3. **Linked `git worktree` Proof (Primary Workspace Lockout)**:
     - Run `git -C <canonical_worktree> rev-parse --path-format=absolute --show-toplevel --git-dir --git-common-dir` (`GIT_TERMINAL_PROMPT=0`). Non-zero exit -> `SplitFlowError::ContractViolation`.
     - Canonicalize all 3 returned paths:
       - Require `canonical_toplevel == canonical_worktree` (rejects dispatching inside a subdirectory).
       - Require `canonical_git_dir != canonical_git_common_dir` (in a primary Git repository working tree, `git-dir == git-common-dir`; in an isolated `git worktree`, `git-dir` points to `<common>/.git/worktrees/<name>` != `git-common-dir`). If equal, fail closed with `SplitFlowError::ContractViolation("refusing to run headless coder inside primary git workspace; isolated git worktree required".into())`.
- **Gate 3 — On-Disk Frozen Specification Verification (`if config.require_frozen_spec`)**:
  - Resolve `spec_candidate = canonical_worktree.join(spec.spec_path.trim())`.
  - Canonicalize `canonical_spec = std::fs::canonicalize(&spec_candidate)` (missing file -> `SplitFlowError::ContractViolation`), require `canonical_spec.starts_with(&canonical_worktree)` (blocks symlink escapes out of the worktree), verify `std::fs::metadata(&canonical_spec)?.is_file()`, and verify `std::fs::read_to_string(&canonical_spec)?.trim()` is non-empty (empty/whitespace-only spec -> `SplitFlowError::ContractViolation`).

### `DD-2`: Deterministic Prompt Compilation & Multi-Engine Command Strategy (`prompt.rs`, `adapter.rs`)
- **Compiled Contract Prompt (`compile_contract_prompt(&CoderTaskSpec) -> String`)**:
  - Produces a deterministic structured prompt (no timestamps or random nonces, making tests 100% reproducible) containing:
    1. `[SPLITFLOW FROZEN CODING CONTRACT]` header with `repo_name`, `issue_number`, and `branch_name`.
    2. `FROZEN_SPEC_PATH`: exact `spec.spec_path` (plus sibling `test-design.md` / `traceability.json` notice when located under the same parent directory).
    3. `STRICT_ALLOWED_PATHS`: bullet list of normalized `spec.allowed_paths`, paired with explicit rules: *"You MUST ONLY create, modify, or delete files under `STRICT_ALLOWED_PATHS`. Modifying `docs/design/**`, `FROZEN_SPEC_PATH`, or any path (including ignored secret/config files) outside `STRICT_ALLOWED_PATHS` will automatically fail the job in the Post-Run Git Diff Guard."*
    4. `VERIFICATION_COMMANDS`: rendered `spec.test_commands` (when non-empty) that must pass before exit.
    5. `TASK_INSTRUCTION`: `spec.instruction.trim()`.
- **Multi-Engine Argv Strategy (`build_engine_command(&CoderConfig, &CoderTaskSpec, &str) -> SplitFlowResult<(OsString, Vec<OsString>)>`)**:
  - Never invokes a shell (`sh -c`); constructs direct `OsString` argv with `cwd = canonical_worktree` and environment overrides `GIT_TERMINAL_PROMPT="0"` and `CI="true"`:
    1. **`CoderEngineKind::Agy`**:
       - Program: `config.agy_bin`
       - Base args: `["-p", compiled_prompt, "--output-format", "stream-json"]`
       - Appends `["--model", model]` if `spec.model_hint` is `Some(model)`, and `["--effort", effort]` if `spec.effort_hint` is `Some(effort)`.
    2. **`CoderEngineKind::Claude`**:
       - Program: `config.claude_bin`
       - Base args: `["-p", compiled_prompt, "--output-format", "stream-json", "--verbose"]`
       - Appends `["--model", model]` and `["--effort", effort]` when present.
    3. **`CoderEngineKind::Codex`**:
       - Program: `config.codex_bin`
       - Base args: `["exec", "--json"]`
       - Appends `["--model", model]` if `model_hint` is `Some(model)`, `["-c", format!("model_reasoning_effort=\"{effort}\"")]` if `effort_hint` is `Some(effort)` (requiring `effort` to match `^[a-zA-Z0-9_-]+$`, else `ContractViolation`), and finally `[compiled_prompt]`.
    4. **`CoderEngineKind::Custom`**:
       - Requires `config.custom_bin` to be `Some(bin)` (if `None`, returns `Err(SplitFlowError::Unsupported("custom coder engine binary is not configured".into()))`).
       - Substitutes `"{prompt}"` in `config.custom_args` if present, otherwise appends `compiled_prompt` as the final argument.

### `DD-3`: `stream-json` Event Extraction & Context-Echo Suppression (`stream_filter.rs`)
- **Pure Stateless Line Transformer (`condense_coder_output_line(raw: &str) -> Option<String>`)**:
  - Trims trailing `\r`/`\n`. Empty/whitespace-only lines return `None`.
  - **JSON Event Path** (when `trimmed.starts_with('{')` and `serde_json::from_str::<Value>(trimmed)` yields `Value::Object(obj)`):
    1. **Drop High-Volume Noise / Context Echoes (`return None`)**:
       - Event `type` in `{"content_block_delta", "content_block_start", "content_block_stop", "message_start", "message_delta", "message_stop", "assistant_delta", "token_delta", "text_delta", "thinking_delta", "reasoning_delta", "system", "system_prompt", "context", "context_window", "thread.started", "turn.started", "ping", "heartbeat"}`.
       - `type == "assistant"` / `"message"` blocks that contain only intermediate prose/thinking and zero `"tool_use"` items.
    2. **Extract Concise Action & Verification Summaries (each single-line, whitespace-collapsed, capped at `320` chars)**:
       - **Tool Call**: top-level `type` in `{"tool_use", "tool_call"}` or nested `message.content[]` / `content[]` item with `type == "tool_use"`, or Codex `item.type` in `{"command_execution", "file_change"}` (`type == "item.started"`):
         - Emit `"[tool] <name_or_kind>: <compact_target_or_cmd>"` (extracting `"command"`, `"path"`, `"file_path"`, or compact keys—never echoing full file `content` payloads!).
       - **Tool / Command / Test Result**: `type == "tool_result"` or Codex `type == "item.completed"` with `item.type in {"command_execution", "file_change"}`:
         - Extract `exit_code` / `is_error` / `status` and a 1-line preview (`<= 160` chars) of output, emitting `"[result] <label> (status=<ok|err|exit_code>): <preview>"`.
       - **Error Event**: `type == "error"` or `level == "error"` or `is_error == true`:
         - Emit `"[error] <message_preview>"`.
       - **Final Result Summary**: `type` in `{"result", "final", "turn.completed"}`:
         - Emit `"[done] <result_or_usage_summary>"`.
       - **Fallback Unknown JSON Object**: return `None` unless `"error"` field is non-null (preventing multi-kilobyte unrecognized JSON dumps from bloating `output.log`).
  - **Plain-Text / `stderr` Diagnostic Path** (non-JSON lines, e.g. `rustc` errors, `test result: ok.`, CLI startup errors):
    - Return `Some(truncate_single_line(trimmed, 320))` so compiler and test diagnostics are always preserved.

### `DD-4`: Un-Bypassable Post-Run Git Diff & Ignored-File Boundary Guard (`diff_guard.rs`)
- **Protected Ignored Files vs. Build-Output Directory Exemptions**:
  - `.gitignore` commonly ignores high-risk config and secret files (`.env`, `.env.local`, `*.pem`, `*.key`) alongside compiler/test build caches (`target/`, `node_modules/`).
  - Both pre-run baseline capture and post-run status scanning run **`git -C <canonical_worktree> status --porcelain=v1 -z -uall --ignored=matching`**, which emits individual ignored files (`!! .env`, `!! sub/dev.key`) while collapsing ignored directories into single `!! <dir>/` tokens without walking massive build caches:
    - **Exempt Build-Cache Directory Names (`EXEMPT_IGNORED_BUILD_DIRS`)**: `{"target", "node_modules", ".next", "dist", "build", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".turbo", ".parcel-cache", "coverage"}`.
    - When an ignored entry `!! <entry>` has any path component matching `EXEMPT_IGNORED_BUILD_DIRS`: verify `canonical_worktree.join(entry.trim_end_matches('/'))` is **not** a symlink (`symlink_metadata` check; if a symlink was planted at `target -> /outside`, record it as a violation!), and otherwise **exempt** it so legitimate `cargo test` / `pnpm test` / `pytest` runs during coding never fail the boundary guard.
    - For **all non-exempt ignored entries `!! <entry>`**:
      - If `<entry>` is a file or symlink (e.g., `.env`, `.env.local`, `certs/server.key`), include `<entry>` directly in the fingerprinted inventory.
      - If `<entry>` ends with `'/'` (a non-exempt ignored directory such as `secrets/` or `.vscode/`), recursively enumerate its entries without following symlinks (bounded to `4,096` entries; exceeding the cap fails closed in post-run audit) and fingerprint every leaf file/symlink inside it.
- **Pre-Spawn Worktree Baseline (`WorktreeBaseline::capture(&canonical_worktree)`)**:
  - Executed right before spawning the headless CLI so Stage 4 narrow hotfixes on worktrees with pre-existing dirty/ignored files only audit changes **made during this job**, while catching any mutation to pre-existing files or new commits:
    1. `pre_head`: 40-hex SHA from `git -C <canonical_worktree> rev-parse --verify HEAD^{commit}`.
    2. `pre_status`: scan `git -C <canonical_worktree> status --porcelain=v1 -z -uall --ignored=matching` (expanding non-exempt ignored directories per above, and collecting both `orig_path` and `new_path` for `R`/`C` entries). For every pre-existing dirty, untracked, or non-exempt ignored relative path `p`, record `PreEntryFingerprint { index_stage_oid: Option<String>, disk_state: DiskFingerprint }` where `DiskFingerprint` is `Missing`, `Symlink(PathBuf)`, `RegularFile { len: u64, sha256: [u8; 32] }`, or `Other`.
- **Post-Run Audit (`audit_post_run_changes(&canonical_worktree, &baseline, &allowed_paths) -> PostRunAuditOutcome`)**:
  - **Fail-Closed Git Integrity Check**:
    - If `canonical_worktree` is missing, `.git` was tampered with, or any `git` audit command exits non-zero, immediately return `PostRunAuditOutcome { passed: false, modified_files, violations: vec!["git worktree integrity check failed after coder exit".into()] }`.
  - **History-Rewrite Lockout & Rename-Safe Committed Touch Collection**:
    - Read `post_head = git -C <canonical_worktree> rev-parse --verify HEAD^{commit}`.
    - If `post_head != baseline.pre_head`:
      - Verify `git -C <canonical_worktree> merge-base --is-ancestor <pre_head> <post_head>` exits `0`. If `pre_head` is NOT an ancestor of `post_head` (e.g. CLI ran `git reset --hard`, `git commit --amend`, or switched branches), **fail closed** (`passed = false`, recording history-rewrite violation).
      - Collect all paths touched across `<pre_head>..<post_head>` with **rename detection disabled (`--no-renames`)** via **both**:
        - `git -C <canonical_worktree> diff --no-renames --name-only -z <pre_head> <post_head>`, and
        - `git -C <canonical_worktree> log --no-renames --name-only --pretty=format: -z <pre_head>..<post_head>`.
        Disabling rename detection guarantees that a committed move such as `git mv docs/design/issue-13/design.md src/design.md` emits **both** the deleted forbidden source path (`docs/design/issue-13/design.md`) and the added destination path (`src/design.md`), preventing rename-into-allowed-dir bypasses as well as intermediate modify-then-revert commits.
  - **Uncommitted, Untracked & Protected-Ignored Touch Collection**:
    - Scan current `git -C <canonical_worktree> status --porcelain=v1 -z -uall --ignored=matching` (collecting both `orig_path` and `new_path` for `R`/`C`, exempting non-symlink `EXEMPT_IGNORED_BUILD_DIRS`, and expanding non-exempt ignored entries).
    - Union current candidate paths with `baseline.pre_status.keys()`. Include path `p` in `modified_files` if `p` was touched in `<pre_head>..<post_head>` OR its current `(index_stage_oid, disk_state)` differs from `baseline.pre_status.get(p)` (for paths absent from `baseline.pre_status`, any presence in the current post-run scan means newly created/modified).
    - Sort and deduplicate `modified_files: Vec<String>`.
  - **Component-Wise Allowlist & Symlink Containment Audit**:
    - Normalize each `allowed` entry in `spec.allowed_paths` into a clean relative `PathBuf` of `Component::Normal` segments.
    - For every `rel_str` in `&modified_files`:
      1. `rel_path = Path::new(rel_str)` must be relative, consist solely of `Component::Normal` segments, MUST NOT start with `Path::new("docs/design")`, and MUST satisfy `rel_path.starts_with(&allowed_prefix)` (**component-wise `Path::starts_with`**, never string prefix—so `"src/rooms_evil/a.rs"` does NOT match `"src/rooms"`!) for at least one `allowed_prefix`.
      2. **Symlink Target Escape Check**: if `full = canonical_worktree.join(rel_path)` exists via `std::fs::symlink_metadata(&full)`, if `meta.file_type().is_symlink()` (or resolves through an intermediate symlink), `std::fs::canonicalize(&full)` MUST succeed and satisfy `canonical_target.starts_with(&canonical_worktree)` and `!canonical_target.starts_with(canonical_worktree.join("docs/design"))` (blocking broken or escaping symlinks planted inside `allowed_paths`).
      3. Any violation appends `rel_str` (with reason) to `violations`.
    - If `!violations.is_empty()`, `passed = false` -> forces terminal job status to `JobStatus::Failed` even when CLI exit code was `0`, recording `metadata["boundary_violations"] = json!(violations)`.

### `DD-5`: Decoupled `CoderProcessSpawner` Port & Standalone `LocalTestSupervisor` (`spawner.rs`, `adapter.rs`)
- **Decoupled Spawner Trait (Zero Direct Crate Coupling to `#12`)**:
  ```rust
  pub struct PostRunAuditOutcome {
      pub passed: bool,
      pub modified_files: Vec<String>,
      pub violations: Vec<String>,
  }

  pub type CoderLineFilter = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

  pub type CoderPostExitAudit = Box<
      dyn FnOnce(Option<i32>) -> Pin<Box<dyn Future<Output = PostRunAuditOutcome> + Send>>
          + Send,
  >;

  pub struct CoderSpawnRequest {
      pub engine: CoderEngineKind,
      pub program: OsString,
      pub args: Vec<OsString>,
      pub cwd: PathBuf,
      pub env: BTreeMap<String, String>,
      pub max_runtime: Duration,
      pub initial_metadata: BTreeMap<String, serde_json::Value>,
      pub line_filter: CoderLineFilter,
      pub post_exit_audit: CoderPostExitAudit,
  }

  #[async_trait]
  pub trait CoderProcessSpawner: Send + Sync {
      async fn spawn_coder_process(&self, req: CoderSpawnRequest) -> SplitFlowResult<String>;
  }
  ```
  - Matches `#12` (`splitflow-supervisor` `SpawnJobRequest` + `PostExitHook`) 1-to-1 so `#16` (`splitflowd`) bridges `UnixProcessSupervisor` in a thin adapter without touching `splitflow-coder`.
- **`HeadlessCoderAdapter<S: CoderProcessSpawner>`**:
  - Implements `splitflow_core::CoderEngineAdapter`:
    - `engine_kind(&self) -> CoderEngineKind` returns `self.config.engine`.
    - `dispatch_coding(&self, spec: CoderTaskSpec) -> SplitFlowResult<String>` runs Gates 1–3 (`DD-1`), captures `WorktreeBaseline` (`DD-4`), compiles prompt & argv (`DD-2` using `spec.engine`), attaches `condense_coder_output_line` (`DD-3`) and `audit_post_run_changes` (`DD-4`), and delegates to `self.spawner.spawn_coder_process(req).await`.
- **In-Crate `LocalTestSupervisor` (`spawner.rs`)**:
  - Lightweight reference `CoderProcessSpawner` + `splitflow_core::JobSupervisor` using `tokio::process::Command` (`current_dir(&req.cwd)`, `kill_on_drop(true)`, `tokio::time::timeout`), holding `JobStatus::Running` until `post_exit_audit` finishes, overriding `JobStatus::Succeeded` -> `JobStatus::Failed` when `!audit.passed`, and populating `snapshot.modified_files`, `snapshot.log_tail`, and `snapshot.metadata["boundary_violations"]`.

### `DD-6`: Workspace Dependencies & Crate Structure
- Root `Cargo.toml`:
  - Add `"crates/splitflow-coder"` to `[workspace.members]` (all required dependencies `async-trait`, `serde`, `serde_json`, `sha2`, `splitflow-core`, `tempfile`, `tokio`, `tracing` are already available in `[workspace.dependencies]`; zero new third-party crates needed!).
- `crates/splitflow-coder/Cargo.toml`:
  - `[dependencies]`: `async-trait`, `serde`, `serde_json`, `sha2`, `splitflow-core`, `tokio` (`fs`, `io-util`, `macros`, `process`, `rt`, `sync`, `time`), `tracing`.
  - `[dev-dependencies]`: `tempfile`, `tokio` (`macros`, `rt-multi-thread`).
