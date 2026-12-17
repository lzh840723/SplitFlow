# Issue #44 Authorized Scope (`dflow` v3)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#44` — `feat(workspace): 支持 0-Token 受控更新与推送依赖锁文件（解除云端新增依赖后的 --frozen-lockfile 阻塞）`
- **Issue URL**: `https://github.com/lzh840723/SplitFlow/issues/44`
- **Baseline Commit**: `46198c46cdf8a9e2922f0538803fd4c21c9377ff` (`main`)
- **Authorization Source**: User explicitly invoked `/dflow 44` in Antigravity conversation `06a8d4e4-3f77-4f1f-b6c5-f8e8d8bd92a5` on `2026-12-18T08:01:28+09:00` (exact user prompt: `/dflow 44`, without `--no-merge`).
- **Allow Merge**: `true` (explicit continuous `dflow` invocation authorizes docs-only PR merge, implementation PR merge after all checks & independent reviews pass, Issue #44 closure, and safe cleanup of owned worktrees/branches; does NOT authorize production deployment).

## Original Issue Problem & Constraints (Pinned from `SplitFlow#44`)

1. **GitHub API / MCP whole-file push ceiling**: `gh_branch_push` / `push_files` requires full file contents rather than patches; large lockfiles (e.g., 168 KB `pnpm-lock.yaml` in `DropZone#203` after adding `livekit-client@^2.9.1`) exceed single tool-call output budgets and contain cryptographic integrity hashes that an LLM cannot synthesize by hand.
2. **Hardcoded `--frozen-lockfile` in `workspace_prepare`**: When a feature branch updates `package.json` or `Cargo.toml` without a matching lockfile update, `workspace_prepare(install_deps=true)` fails closed on `--frozen-lockfile` / `--locked`, leaving `splitflowd` with no 0-Token controlled path to resolve, validate, commit, and push lockfiles.
3. **Lack of fast startup diagnostics & fallback when headless coder CLIs hang**: When `dispatch_coder_job` spawns `agy` / `codex` / `claude` and the subprocess hangs with zero output, Cloud Brain waits out the full `max_runtime` window without structured diagnostics distinguishing CLI auth expiry, stdin / interactive prompt blocking, or network timeouts.

## Requirements & Acceptance Criteria

- **`REQ-44-01` (AC-1 — Explicit Opt-In 0-Token Lockfile Sync & Push Contract)**:
  Extend `workspace_prepare` (and underlying `WorkspaceManagerAdapter` / `GitWorkspaceManager` + `contracts/mcp-tools.schema.json`) with explicit opt-in boolean flags `update_lockfile` (default `false`) and `push_lockfile` (default `false`). Default calls keep 100% fail-closed `--frozen-lockfile` behavior; `push_lockfile=true` with `update_lockfile=false` must be rejected fail-closed (`-32602` / `ContractViolation`). When Cloud Brain pushes `package.json` or `Cargo.toml` edits via `gh_branch_push`, a single `workspace_prepare(..., update_lockfile=true, push_lockfile=true)` call completes local lockfile generation, allowlist validation, git commit, remote push, dependency installation, and `GatewayState` `head_commit` cache update with 0 AI tokens so Stage 4a/4b probes can run immediately.
- **`REQ-44-02` (AC-2 — Allowlisted Package Manager Execution & Fail-Closed Diff/Branch Guard)**:
  Auto-detect and run allowlisted non-interactive package manager lockfile commands (`cargo generate-lockfile`, `pnpm install --no-frozen-lockfile --ignore-scripts`, `npm install --package-lock-only --ignore-scripts`, `yarn install --ignore-scripts`). Enforce `git status --porcelain=v1 -z -uall` audit after execution: **strictly allow changes ONLY to root lockfiles in `["Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"]`** (regular non-symlink files inside worktree). Immediately reject commit/push (fail-closed) if target branch is `main`, `master`, primary repo branch, or remote default branch, OR if any source, config, subdirectory, deleted, renamed, or symlinked file is touched.
- **`REQ-44-03` (AC-3 — Headless Coder Startup Self-Check & First-Byte Timeout)**:
  Add pre-spawn CLI startup self-check (binary existence/executability verification for `agy`/`claude`/`codex`/`custom` + `agy usage --json` auth-expiry fast failure) and configurable subprocess `first_byte_timeout` (`SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS`, default `60s`, `0` = disabled) in `splitflow-supervisor` / `splitflow-coder` so zero-output hangs terminate the Unix process group (`-pgid`) promptly with `timeout_reason = "first_byte_timeout"` instead of burning the entire `max_runtime` window.
- **`REQ-44-04` (AC-4 — Actionable Coder Hang/Failure Diagnostics & Contract Parity)**:
  Classify non-succeeded coder runs into deterministic diagnostic categories (`auth_expired`, `stdin_or_interactive_blocked`, `network_timeout`, `quota_exhausted`), surface `metadata["coder_diagnostic"]` + `metadata["raw_output_bytes"]` + `[splitflow:diagnostic]` log tail entry pointing to remediation / 0-Token lockfile fallback, maintain 1:1 `contracts/mcp-tools.schema.json` and project doc alignment, and pass `cargo test --workspace`.

## In-Scope / Out-of-Scope

- **In-Scope**:
  - `crates/splitflow-core/src/{models.rs,traits.rs,lib.rs}`
  - `crates/splitflow-workspace/src/{manager.rs,lib.rs}`
  - `crates/splitflow-supervisor/src/{supervisor.rs,lib.rs}`
  - `crates/splitflow-coder/src/{config.rs,diagnostics.rs,quota.rs,spawner.rs,adapter.rs,lib.rs}`
  - `crates/splitflowd/src/{config.rs,assembly.rs,tools.rs}` and `crates/splitflowd/tests/gateway_contract.rs`
  - `contracts/mcp-tools.schema.json`, `.env.example`, `README.md`, `skills/splitflow-orchestrator/SKILL.md`
  - `docs/design/issue-44/**`
- **Out-of-Scope**:
  - Modifying Issue #62's in-flight worktrees (`SplitFlow-wt-62`, `SplitFlow-wt-62-docs`) or introducing new MCP tool names beyond the 8 core tools on `main`.
  - Arbitrary user-supplied shell or package-manager commands during lockfile sync.
  - Force-pushing (`git push --force`) or auto-committing any file outside `["Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"]`.
  - Production daemon restart or live tunnel deployment.
