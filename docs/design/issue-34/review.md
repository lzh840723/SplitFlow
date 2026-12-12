# Issue #34 Independent Design Review (`review.md`)

- **Reviewer Role**: `design-reviewer` (Read-Only Contract & Security Audit)
- **Reviewed Package**: `docs/design/issue-34/{design.md, test-design.md, traceability.json}`
- **Verdict**: **APPROVED (Frozen for `dtask`)**

## 1. Contract & Compatibility Audit

1. **Frozen Core Preservation**: Verified that `crates/splitflow-core` and all 6 domain crates (`splitflow-auth`, `splitflow-workspace`, `splitflow-supervisor`, `splitflow-coder`, `splitflow-verifier-cdp`, `splitflow-verifier-macos`) require zero modifications. `GitHubControlPlaneAdapter` is cleanly scoped to `crates/splitflowd`.
2. **Existing 8-Tool Contract Compatibility**: `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS` defaults to `false`, preserving `tools/list == 8` for existing `gateway_contract::tc_06` while `contracts/mcp-tools.schema.json` adds `wait_seconds` to `poll_job` and stores the 9 `gh_*` contracts under `"optionalGithubTools"`.
3. **RMCP 3.13 `ServerConfig.instructions` Compatibility**: `rmcp::model::ServerConfig` (`InitializeResult`) natively serializes `instructions: Option<String>`. Setting `info.instructions = Some(...)` in `SplitFlowMcpHandler::get_info()` works in both stateless JSON mode (`SPLITFLOW_MCP_STATEFUL_SESSIONS=false`, used by Gemini Custom MCP) and stateful SSE session mode.
4. **Gateway Timeout Safety for `poll_job.wait_seconds`**: Capping `wait_seconds` at `30` seconds keeps every Streamable HTTP `tools/call` well below Tailscale Funnel, Cloudflare Tunnel, and Gemini Custom MCP HTTP client timeouts (typically 60s–120s), while cutting polling turns by 10x–20x.

## 2. Security & Boundary Audit

1. **Zero Command Injection**: `GhCliControlPlane` executes `tokio::process::Command::new(&gh_bin)` with explicit `.args(...)` and JSON payloads piped via `--input -` (`Stdio::piped()`), never invoking a shell. Leading-dash flags (`-f`, `--help`) in `repo`, `owner`, or `branch` are rejected before process spawn.
2. **Owner Allowlist Enforcement (Fail-Closed)**: Public ingress (`ingress_mode != Local`) with `SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true` refuses to boot if both `SPLITFLOW_ALLOWED_GITHUB_OWNERS` and `SPLITFLOW_ALLOWED_GITHUB_USERS` are empty. At call time, every `gh_*` tool resolves and checks `owner` case-insensitively against the allowlist before touching `gh`, preventing cross-tenant repository access even if the local `gh` CLI token has broader scopes.
3. **Path Traversal Guard on `gh_branch_push`**: Rejects leading `/`, `..` components, and `.git` components so remote commits can only write valid repository-relative blobs.
4. **Traceability Completeness**: Every requirement `REQ-34-1`..`REQ-34-4` maps cleanly to `DD-34-1`..`DD-34-5` and independent test oracles `TC-34-01`..`TC-34-08` with zero dangling nodes.
