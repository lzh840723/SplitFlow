# Issue #73 Authorized Scope (`dplan` / `dflow`)

- **Repository**: `lzh840723/SplitFlow`
- **Issue**: `#73` — `feat(mcp,splitflowd): 显式配齐全局 ToolAnnotations 与纯标识符原子收尾，消除 Gemini 运行时确认弹窗打断`
- **Baseline Commit**: `bfb4d58a29a171364193afb1386ef37bed32b70e` (`main`)
- **Authorization Source**: User confirmed in mobile Gemini session (`@Splitflowd 好，但我希望我的开发流程尽量顺畅，不需要经常我同意，最好就不要发出这个请求，中断我的工作流`).
- **Allow Merge**: `true`

## Requirements & Acceptance Criteria
- `REQ-73-01` (AC-1): Every MCP tool returned by `tools/list` across core (9), GitHub control plane (10), Railway ops (4), and LiveKit ops (3) MUST attach a non-empty `rmcp::model::ToolAnnotations` object with explicit boolean values for `readOnlyHint`, `destructiveHint`, `idempotentHint`, and `openWorldHint` (plus human-readable `title`), never relying on omitted defaults (`destructiveHint: true` / `openWorldHint: true`).
- `REQ-73-02` (AC-2): Decouple read-only ops inspection from mutating ops by exposing dedicated read-only tools `railway_variables_list` (`readOnlyHint: true`) and `livekit_room_list` (`readOnlyHint: true`) while preserving backward compatibility of `railway_variables` and `livekit_room`.
- `REQ-73-03` (AC-3): Support pure Opaque-ID one-step closeout in `gh_pr_merge` (`{ repo, pull_number, issue_number?, close_issue?, sync_main? }`) backed by `DaemonConfig.auto_cleanup_on_merge` (`SPLITFLOW_AUTO_CLEANUP_ON_MERGE`, default `true`) and neutral declarative descriptions without deletion-triggering prompt requirements; automatically reclaim the remote feature branch ref, deterministically clean up multi-commit squash-merged local worktrees (even when `origin/main` advanced), fast-forward local `main`, and optionally close `issue_number`.
- `REQ-73-04` (AC-4): Synchronize `contracts/mcp-tools.schema.json` (including `"annotations"`, `"optionalRailwayTools"`, and `"optionalLivekitTools"`), `crates/splitflowd`, `crates/splitflow-workspace`, `crates/splitflow-core`, `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, and `README.md` 1:1, with `cargo test --workspace` passing 100%.

## In-Scope / Out-of-Scope
- **In-Scope**: `crates/splitflow-core/src/traits.rs`, `crates/splitflow-workspace/src/manager.rs`, `crates/splitflowd/src/{config,tools,github_tools,railway_tools,livekit_tools}.rs`, `crates/splitflowd/tests/{gateway_contract,github_tools_e2e,ops_tools_e2e}.rs`, `contracts/mcp-tools.schema.json`, `skills/splitflow-orchestrator/SKILL.md`, `.env.example`, `README.md`, `docs/design/issue-73/**`.
- **Out-of-Scope**: Breaking legacy optional parameters on existing tools; weakening `SPLITFLOW_ALLOWED_GITHUB_USERS`, `repo_roots` canonical path confinement, clean-worktree `git status --porcelain` protection, or Stage 4a/4b verification gates.
