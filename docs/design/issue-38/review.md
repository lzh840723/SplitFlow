# Issue #38 Independent Design Review (`review.md`)

- **Reviewer Role**: `design-reviewer` (Read-Only Contract, Security & Architecture Audit)
- **Reviewed Package**: `docs/design/issue-38/{design.md, test-design.md, traceability.json}`
- **Verdict**: **APPROVED (Frozen for `dtask`)**

## 1. Contract & Compatibility Audit

1. **Zero Breaking Changes to Frozen Core & Wire Schemas**: `crates/splitflow-core` requires zero changes. `contracts/mcp-tools.schema.json` keeps the exact 8 core tools and 9 optional `gh_*` tools with identical parameter schemas; updated `dispatch_coder_job` and `run_integration_probe` descriptions are synchronized 1:1 between `crates/splitflowd/src/tools.rs` and `contracts/mcp-tools.schema.json` so `tc_06_tools_list_matches_frozen_contract_schema_1_to_1` remains green.
2. **Backward-Compatible `WorktreePuritySnapshot` & `.splitflow/probe.json`**: `WorktreePuritySnapshot::capture` retains its exact signature while `capture_with_exemptions` powers `execute_probe_session`. Existing `.splitflow/probe.json` files without `exempt_ignored_paths` or `scenarios` deserialize cleanly via `#[serde(default)]`, and non-named `routes_or_scenarios` (such as `"--version"` or `"doctor --offline --json"`) continue appending to `cli.start_command` identically.
3. **`SPLITFLOW_MCP_INSTRUCTIONS` Budget Compliance**: Verified the updated workflow instructions fit within `<= 1,200` UTF-8 bytes while retaining every required token asserted by `tc_34_01_initialize_returns_workflow_instructions` plus Stage 4a/4b and same-turn `wait_seconds=25` polling rules.

## 2. Security & Fail-Closed Boundary Audit

1. **Gitignored-Only Exemption Boundary**: `EXEMPT_IGNORED_BUILD_DIRS` (including nested monorepo segments like `apps/*/out` and `*.tsbuildinfo`) and `.splitflow/probe.json` `exempt_ignored_paths` are strictly gated on `git status --porcelain=v1 -z -uall --ignored=matching` reporting `status_bytes == b"!!"`. Modified tracked files, staged index mutations, untracked non-ignored files (`??`), and `HEAD` OID shifts (`git commit` / `git reset`) are unconditionally flagged as worktree pollution (`JobStatus::Failed`).
2. **Symlink Traversal Prevention**: Every exempted `!!` path undergoes ancestor component and recursive directory `symlink_metadata` inspection; any symlink placed at or inside an exempt build directory (e.g., `out/leak -> /etc/passwd`) triggers `symlink_exempt_violations` and fails closed.
3. **Zero Arbitrary Shell Execution from Wire Arguments**: Named CLI `scenarios` execute pre-committed command arrays from `.splitflow/probe.json` inside the repository rather than evaluating raw shell strings from MCP wire arguments, preserving `run_integration_probe`'s execution confinement.
4. **Traceability Completeness**: `REQ-38-1..3` map completely to `DD-38-1..4` and independent oracles `TC-38-01..06` with zero dangling requirements or untested branches.
