# Issue #38 Detailed Design (`design.md`)

- **Issue**: `lzh840723/SplitFlow#38` — `feat(verifier,orchestrator): Phase 1 — 剥离 agy 全量测试与构建职责，建立 Stage 4 0-Agy-Token CLI 构建/单测门禁`
- **Baseline Commit**: `30b014dd22cae5fe0345451b9c34da2ed0ca68f7`
- **Status**: Frozen (`dplan`)

## 1. Requirements & Scope Summary

- **`REQ-38-1` (Gitignored Build Output Exemption & Source/HEAD Purity Guard)**: Allow Stage 4a `run_integration_probe(runtime_kind="cli")` to run full-repository test and build pipelines that emit `.gitignore`-ignored build artifacts (including monorepo nested `out/`, `dist/`, `build/`, `*.tsbuildinfo`, and explicit `.splitflow/probe.json` `exempt_ignored_paths`) without triggering false-positive `worktree_polluted_files` failures, while strictly failing closed on any tracked file mutation, staged/HEAD commit mutation, non-ignored untracked file creation, or symlink escape.
- **`REQ-38-2` (Named CLI Probe Scenarios & Node/Monorepo Zero-Config Fallback)**: Support deterministic named CLI scenarios (`scenarios` map in `.splitflow/probe.json`, e.g. `"test"`, `"verify"`) alongside backward-compatible flag scenarios, plus automatic `package.json` (`pnpm`/`yarn`/`bun`/`npm`) script resolution when `Cargo.toml` is absent, and configure `SplitFlow`'s own `.splitflow/probe.json` `"test"` scenario (`cargo test --workspace`).
- **`REQ-38-3` (Workflow Contract & Skill Sync — Decouple `agy` Full Tests + Same-Turn Long-Polling)**: Update `SPLITFLOW_MCP_INSTRUCTIONS` (`<= 1,200` bytes), `contracts/mcp-tools.schema.json` / `tools.rs` descriptions, `skills/splitflow-orchestrator/SKILL.md`, and `README.md` so Stage 3 (`dtask`) restricts `agy` to authoring code and unit-test source files only (no full-suite test runs or release builds), Stage 4 (`DAccept`) enforces `Stage 4a (0-Token CLI Test/Build Probe) -> Stage 4b (0-Token Host Runtime Probe)`, and polling stays inside the same user turn (`poll_job(wait_seconds=25, tail_lines=10)`) without subagent turn-yielding.

## 2. Detailed Design Decisions

### `DD-38-1`: Worktree Purity Hardening with Monorepo & `.splitflow/probe.json` Gitignored Build Exemptions

**Target Files**:
- `crates/splitflow-verifier-cdp/src/process_guard.rs`
- `crates/splitflow-verifier-cdp/src/launcher.rs`
- `crates/splitflow-verifier-cdp/src/verifier.rs`
- `crates/splitflow-verifier-cdp/src/lib.rs`

**Specifications**:
1. **Expanded Default Exempt Build Artifacts (`process_guard.rs`)**:
   - Add `"out"` to `EXEMPT_IGNORED_BUILD_DIRS` (covering Electron-Vite / Next static / desktop bundle directories alongside `"target"`, `"node_modules"`, `"dist"`, `"build"`, `".next"`, `".turbo"`, `".parcel-cache"`, `"__pycache__"`, `".pytest_cache"`, `".mypy_cache"`, `".ruff_cache"`, `"coverage"`).
   - Replace root-only matching (`rel_path.split('/').next()`) with segment-aware matching across all path segments of `rel_path` (`rel_path.split('/').any(|seg| EXEMPT_IGNORED_BUILD_DIRS.contains(&seg))`) plus gitignored TypeScript incremental cache files (`rel_path.rsplit('/').next().unwrap_or(rel_path).ends_with(".tsbuildinfo")`).
   - **Critical Invariant**: Exemption predicates are evaluated **exclusively** inside the `status_bytes == b"!!"` branch of `git status --porcelain=v1 -z -uall --ignored=matching`. Any tracked file (`M`, `A`, `D`, `R`, `C`, `U`) or non-ignored untracked file (`??`) is **never** exempt, even if placed under a path named `out` or `dist`.
2. **Custom `exempt_ignored_paths` in `.splitflow/probe.json` (`launcher.rs` & `process_guard.rs`)**:
   - Add `#[serde(default)] exempt_ignored_paths: Vec<String>` to both `ProbeJsonFile` and `ProbeJsonEntry`.
   - Validate every entry via `pub fn validate_exempt_ignored_path(raw: &str) -> SplitFlowResult<String>`:
     - Trim check: must be non-empty without leading/trailing whitespace, no leading `/`, no `\`, no control chars;
     - Normalize optional trailing `/` (`trim_end_matches('/')`), ensure non-empty after stripping;
     - Every `/`-separated segment must be non-empty and must not be `"."`, `".."`, or `".git"`;
     - Invalid entries return `SplitFlowError::ContractViolation(...)`.
   - Merge root `parsed.exempt_ignored_paths` and runtime-scoped `scoped.exempt_ignored_paths` into `ProbeJsonEntry.exempt_ignored_paths` (deduplicated in deterministic order) and expose `pub fn load_exempt_ignored_paths(canonical_worktree: &Path, runtime_kind: AppRuntimeKind) -> SplitFlowResult<Vec<String>>`.
   - A gitignored (`!!`) `rel_path` matches a custom prefix `p` iff `rel_path == p || rel_path.starts_with(&format!("{p}/"))`.
3. **Symlink Escape & `HEAD` Commit Tamper Detection (`process_guard.rs` & `verifier.rs`)**:
   - Store `pre_head: String` (from `git -C <canonical_worktree> rev-parse HEAD`) and `custom_exempt_paths: Vec<String>` inside `WorktreePuritySnapshot`.
   - Preserve `WorktreePuritySnapshot::capture(canonical_worktree)` (delegating to `capture_with_exemptions(canonical_worktree, &[])`) and add `pub async fn capture_with_exemptions(canonical_worktree: &Path, custom_exempt_paths: &[String]) -> SplitFlowResult<Self>`.
   - If `post_head != self.pre_head`, `detect_polluted_files` records `format!("HEAD ({} -> {})", self.pre_head, post_head)` so rogue `git commit` / `git reset` during a probe fails closed.
   - For every exempted `!!` path, check all prefix components from `canonical_worktree` to `full_path` with `fs::symlink_metadata` and recursively inspect directory entries inside `full_path` (without following symlinks): if any symlink is encountered at or beneath the exempt path, push its worktree-relative path into `symlink_exempt_violations` so `detect_polluted_files` marks the job `FAILED`.
   - In `verifier.rs` (`execute_probe_session`), resolve `load_exempt_ignored_paths(&canonical_worktree, spec.runtime_kind)` prior to `capture_with_exemptions`; on `Err(err)`, immediately transition snapshot to `JobStatus::Failed` with `failure_reason` without spawning processes.

### `DD-38-2`: Named CLI Scenarios & Node/Monorepo Script Auto-Detection

**Target Files**:
- `crates/splitflow-verifier-cdp/src/launcher.rs`
- `.splitflow/probe.json`

**Specifications**:
1. **Named `scenarios` Map in `.splitflow/probe.json`**:
   - Add `#[serde(default)] scenarios: BTreeMap<String, Vec<String>>` to `ProbeJsonFile` and `ProbeJsonEntry` (merging root map with runtime-scoped `scoped.scenarios`, where runtime-scoped keys override root keys).
   - Validate every scenario `(key, cmd)` in `load_probe_json`: `key` must be trimmed non-empty without whitespace/control characters; `cmd` must be non-empty with non-empty `cmd[0].trim()`, returning `SplitFlowError::ContractViolation` otherwise.
   - In `run_cli_probe`:
     - When `spec.routes_or_scenarios` is non-empty, iterate each entry `raw_scenario`:
       - If `let Some(named_cmd) = probe_json.scenarios.get(raw_scenario.trim())`: spawn `&named_cmd[0]` with `&named_cmd[1..]` directly.
       - Otherwise: require `base_cmd` (`start_command`) and execute `&base_cmd[0]` with `base_cmd[1..] + raw_scenario.split_whitespace()` (100% backward-compatible with `--help`, `doctor --offline --json`, etc.).
     - Note: When all requested `routes_or_scenarios` match entries in `probe_json.scenarios`, `run_cli_probe` succeeds even if `base_cmd` (`start_command`) is `None`.
2. **Node/Monorepo `package.json` Fallback for `AppRuntimeKind::Cli`**:
   - In `resolve_start_command`, when `spec.runtime_kind == AppRuntimeKind::Cli` and `Cargo.toml` does not exist:
     - Check `find_package_json_script(canonical_worktree, &["verify:release", "verify", "test"])`.
     - Detect package manager binary in `canonical_worktree`: `pnpm-lock.yaml` -> `"pnpm"`, `yarn.lock` -> `"yarn"`, `bun.lockb` or `bun.lock` -> `"bun"`, otherwise `"npm"`.
     - Return `Ok(Some(vec![pm.into(), "run".into(), script]))`.
3. **Self-Hosting `.splitflow/probe.json` Update**:
   - Add `"scenarios": { "test": ["/bin/sh", "-c", "PATH=\"$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\" cargo test --workspace"] }` under `"cli"` in `.splitflow/probe.json` while keeping `"start_command"` intact.

### `DD-38-3`: MCP `SPLITFLOW_MCP_INSTRUCTIONS` & Tool Description Sync

**Target Files**:
- `crates/splitflowd/src/tools.rs`
- `contracts/mcp-tools.schema.json`
- `crates/splitflowd/tests/gateway_contract.rs`

**Specifications**:
1. Update `SPLITFLOW_MCP_INSTRUCTIONS` in `crates/splitflowd/src/tools.rs` (`<= 1,200` UTF-8 bytes, retaining tokens `dplan`, `dtask`, `DAccept`, `dclose`, `allowed_paths`, `wait_seconds`, `gh_*`) to encode:
   - `dtask`: coder authors code & unit-test files only (forbidding full-repo test suites or release builds inside `dispatch_coder_job`);
   - `DAccept`: 0-Agy-token two-step gate (`Stage 4a` `run_integration_probe` `cli` full test/build gate -> `Stage 4b` real-host runtime probe);
   - Same-turn long-polling: loop `poll_job(wait_seconds=25, tail_lines=10)` in the same user turn until terminal state without yielding to background timer subagents.
2. Update `dispatch_coder_job` and `run_integration_probe` descriptions identically in `crates/splitflowd/src/tools.rs` and `contracts/mcp-tools.schema.json` so `tc_06_tools_list_matches_frozen_contract_schema_1_to_1` passes 1:1:
   - `dispatch_coder_job`: `"Asynchronously invoke the headless coding engine (default: Antigravity `agy -p`) inside the isolated issue worktree to author code and unit-test files only (full test suites and builds belong in run_integration_probe). Requires a frozen spec and explicit allowed_paths. Returns job_id immediately."`
   - `run_integration_probe`: `"Asynchronously run 0-Agy-token verification in the issue worktree: Stage 4a CLI test/build gates (runtime_kind='cli') or Stage 4b real application hosts (Electron + CDP, Headless Web, Backend), collecting logs, error assertions, and screenshots. Returns job_id immediately."`
3. Extend `gateway_contract.rs` (`TC-38-05`) to assert the new `SPLITFLOW_MCP_INSTRUCTIONS` invariants (`<= 1200` bytes, contains `"Stage 4a"`, `"Stage 4b"`, `"wait_seconds=25"`).

### `DD-38-4`: `skills/splitflow-orchestrator/SKILL.md` & `README.md` Workflow Sync

**Target Files**:
- `skills/splitflow-orchestrator/SKILL.md`
- `README.md`

**Specifications**:
1. Update `skills/splitflow-orchestrator/SKILL.md`:
   - Frontmatter `description`: include auto-triggering rules for `@Splitflowd`, `splitflow`, `/splitflow`, `DropZone#xxx`, `SplitFlow#xxx`, `开单`, `dplan`, `dtask`, `DAccept`, `dclose`.
   - Principle 1 & Stage 3 (`dtask`): explicitly prohibit asking `agy` to run full-repository test suites (`pnpm verify:release`, `cargo test --workspace`) or production bundling; `agy` writes implementation + unit-test source files (at most a fast single-file syntax/test check), commits, and pushes immediately.
   - Principle 3 & Stage 4 (`DAccept`): establish **Stage 4a (`run_integration_probe(runtime_kind="cli")` 0-Agy-Token full test & build gate)** -> **Stage 4b (`run_integration_probe(runtime_kind="electron"|"web"|"backend_service")` 0-Agy-Token real-host probe)**; on failure, Cloud Brain reads log tail, pinpoints exact file/symbol, and dispatches a narrow-`allowed_paths` hotfix.
   - Principle 4: enforce same-turn continuous server-side long-polling `poll_job(job_id, wait_seconds=25, tail_lines=10)` (up to 20–24 iterations = 8–10 minutes in-turn) and strictly forbid `invoke_subagent` timer wakeups that strip Custom MCP OAuth tokens.
2. Update `README.md` workflow overview to reflect the Stage 3 pure-compiler coding boundary and Stage 4a/4b 0-Agy-token verification split.
