# Issue #10 Test Design & Independent Oracles — `splitflowd`

- **Issue**: `#10`
- **Target Command**: `cargo test -p splitflowd`
- **Oracle Rule**: All assertions MUST verify against external ground-truth artifacts (`../../contracts/mcp-tools.schema.json`, RFC 9728 / JSON-RPC 2.0 literal payloads, HTTP status codes, and recorded mock call logs). Generating expected schemas or headers from `splitflowd`'s own helper functions in tests is prohibited.

---

## 1. Independent Oracles

### 1.1 Frozen Contract File Oracle (`contracts/mcp-tools.schema.json`)
- Tests read `../../contracts/mcp-tools.schema.json` directly from disk and assert:
  - Exact 8 tool names set:
    `["workspace_prepare", "workspace_inspect", "workspace_cleanup", "run_integration_probe", "dispatch_local_gemini_gui", "dispatch_coder_job", "poll_job", "stop_job"]`.
  - For every tool exposed via MCP `tools/list`, its exported `inputSchema` `required` array, property keys, and `dispatch_coder_job.properties.engine.enum` (`["agy", "claude", "codex"]`) match the frozen JSON file 1:1.

### 1.2 RFC 9728 Challenge & Metadata Wire Oracles (Default & Non-Default `mcp_path`)
- **Default `/mcp` Oracle** (`SPLITFLOW_PUBLIC_BASE_URL = "https://mac-mini.tail99.ts.net/"`, `SPLITFLOW_MCP_PATH = "/mcp"`):
  - **Expected `401` `WWW-Authenticate` Header Substring**:
    `Bearer resource_metadata="https://mac-mini.tail99.ts.net/.well-known/oauth-protected-resource/mcp"`
  - **Expected `GET /.well-known/oauth-protected-resource` & `GET /.well-known/oauth-protected-resource/mcp` JSON `"resource"` Field**:
    `"https://mac-mini.tail99.ts.net/mcp"`.
- **Non-Default `/v1/mcp` Alignment Oracle** (`SPLITFLOW_PUBLIC_BASE_URL = "https://mac-mini.tail99.ts.net/"`, `SPLITFLOW_MCP_PATH = "/v1/mcp"`, even when `MockAuthGuard::oauth_protected_resource_metadata` returns `"resource": "https://mac-mini.tail99.ts.net/mcp"`):
  - **Expected `GET /.well-known/oauth-protected-resource` & `GET /.well-known/oauth-protected-resource/v1/mcp` JSON `"resource"` Field**:
    `"https://mac-mini.tail99.ts.net/v1/mcp"` (while `GET /.well-known/oauth-protected-resource/mcp` returns `404 Not Found`).
  - **Expected `401` `WWW-Authenticate` Header Substring on `POST /v1/mcp`**:
    `Bearer resource_metadata="https://mac-mini.tail99.ts.net/.well-known/oauth-protected-resource/v1/mcp"`.

### 1.3 JSON-RPC 2.0 / MCP Wire Error Code Oracles
- Invalid parameters or frozen spec violations (`issue_number: 0`, `tail_lines: 201`, `allowed_paths: ["../escape"]`, `allowed_paths: ["docs/design/issue-10"]`) MUST yield JSON-RPC error code **`-32602`** (`Invalid params`) and **0 invocations** on the underlying mock adapter.
- Runtime domain errors (`JobNotFound`, unprepared worktree, disabled macOS GUI bridge) MUST yield HTTP `200` JSON-RPC result with MCP `"isError": true`.

---

## 2. Test Case Matrix (`TC`)

| TC ID | Covers (`REQ` / `DD`) | Category | Scenario & Input | Independent Expected Result (Oracle) |
| :--- | :--- | :--- | :--- | :--- |
| `TC-01` | `REQ-1`, `DD-1` | Normal / Redaction | Parse full `.env.example`-shaped key map via `DaemonConfig::from_lookup` (`127.0.0.1`, `::1`, `~/Projects` with `HOME=/Users/tester`, secrets populated) and inspect `format!("{config:?}")`. | Config parses cleanly; `~/` expands to `/Users/tester/Projects`; `Debug` output contains `"[REDACTED]"` and does **not** contain raw secret substrings. |
| `TC-02` | `REQ-1`, `DD-1` | Security / Fail-Closed | Pass (a) `SPLITFLOW_HOST=0.0.0.0`, `::`, `192.168.1.5`, `"localhost"`; (b) `SPLITFLOW_INGRESS_MODE=tailscale` with `http://...` URL or `SPLITFLOW_AUTH_PROVIDER=local_bearer_dev_only`; (c) `SPLITFLOW_INGRESS_MODE=tailscale` with `SPLITFLOW_REQUIRE_FROZEN_SPEC=false`; (d) invalid `SPLITFLOW_MCP_PATH` (`"/"`, `"mcp"`, `"/.well-known/x"`). | (a) returns `Err(SplitFlowError::NonLoopbackBindForbidden(_))`; (b), (c), and (d) all return `Err(SplitFlowError::ContractViolation(_))`. |
| `TC-03` | `REQ-3`, `DD-4` | Normal (HTTP Wire) | Send unauthenticated `GET /.well-known/oauth-protected-resource` and `GET /.well-known/oauth-protected-resource/mcp` under default `SPLITFLOW_MCP_PATH=/mcp`. | Both return HTTP `200 OK`, `content-type` containing `application/json`, and exact metadata JSON literal with `"resource": "https://mac-mini.tail99.ts.net/mcp"`. |
| `TC-04` | `REQ-3`, `DD-4` | Security (HTTP Wire) | Send `POST /mcp`, `GET /mcp`, and `DELETE /mcp` with (a) no `Authorization` header, (b) `Basic abc`, (c) `Bearer ` (empty), (d) rejected token `"bad-secret-token"`. | All requests return HTTP `401 Unauthorized` with the exact `WWW-Authenticate` header from Section 1.2; response body/headers never contain `"bad-secret-token"`; zero MCP handler calls execute. |
| `TC-05` | `REQ-3`, `DD-4` | Security (Origin & Session Hijack) | (a) Send `POST /mcp` with valid Bearer token but `Origin: https://evil.example` (or `Origin: null`); (b) Initialize MCP session as `"lzh840723"` receiving `Mcp-Session-Id: S1`, then send `POST /mcp` with `Mcp-Session-Id: S1` using a valid token belonging to `"alice"`. | Both (a) and (b) are rejected with HTTP **`403 Forbidden`**. |
| `TC-06` | `REQ-2`, `REQ-5`, `DD-3`, `DD-4` | Contract Parity (MCP `tools/list`) | Perform authenticated MCP Streamable HTTP `initialize` + `notifications/initialized` + `tools/list`, then compare returned tools against `../../contracts/mcp-tools.schema.json`. | Returned tool count is `8`; every tool name, required field set, property key set, and `engine` enum (`["agy", "claude", "codex"]`) matches `contracts/mcp-tools.schema.json` exactly. |
| `TC-07` | `REQ-2`, `REQ-5`, `DD-2`, `DD-3` | Normal (Channel 1 Tools) | Over authenticated `/mcp`, call `workspace_prepare` (`repo: "SplitFlow"`, `issue_number: 10`, `branch: "feat/10"`), `workspace_inspect` (default `tail_lines`), and `workspace_cleanup`. | Mock `WorkspaceManagerAdapter` records exact arguments (`install_deps == true`, `tail_lines == 50`, `sync_main == true`); `prepared_worktrees` caches context on `prepare` and evicts it on `cleanup`. |
| `TC-08` | `REQ-2`, `REQ-5`, `DD-2`, `DD-3` | Normal & Error (Channel 2 Tools) | (a) Call `run_integration_probe` before `workspace_prepare` -> fails closed (`isError: true`); (b) After `workspace_prepare`, call `run_integration_probe` (`runtime_kind: "electron"`) -> dispatches to `probe_verifier` and tracks `job_id`; (c) Call `dispatch_local_gemini_gui` with `enable_macos_gemini_bridge=false` -> `isError: true`, and with `true` -> dispatches to `gui_verifier`. | Matches all expected `isError` / `job_id` outcomes; Track A and Track B invoke their distinct `LocalVerifierAdapter` instances. |
| `TC-09` | `REQ-2`, `REQ-5`, `DD-2`, `DD-3` | Normal & Security (Channel 3 + `validate_contract`) | (a) Call `dispatch_coder_job` with `allowed_paths: ["../outside"]` or `["docs/design/issue-10"]` or `[]`, or `issue_number: 0`, or `poll_job` with `tail_lines: 201`; (b) After `workspace_prepare`, call `dispatch_coder_job` with valid `spec_path: "docs/design/issue-9/design.md"` and `allowed_paths: ["crates/splitflow-auth"]`, then `poll_job` and `stop_job`. | All inputs in (a) fail with JSON-RPC **`-32602`** and **0 calls** to `MockCoderEngine`; (b) invokes `MockCoderEngine` (`engine == Agy`, default `poll_job` `tail_lines == 40`, default `stop_job` `reason == "user_requested"`). |
| `TC-10` | `REQ-4`, `REQ-5`, `DD-2`, `DD-5` | Lifecycle / Graceful Shutdown | Bind real `TcpListener` on `127.0.0.1:0`, run `serve_gateway_with_shutdown` with a `oneshot` shutdown trigger. Dispatch two jobs `job-running` and `job-done`; `poll_job("job-done")` returns `JobStatus::Succeeded` (evicting it from `active_jobs`), while `job-running` stays `Running`. Trigger shutdown signal and await server exit. | Server exits cleanly within 1s; `MockJobSupervisor` records `stop("job-running", "daemon_shutdown")` exactly once, does **not** call `stop` for `"job-done"`, and `MockShutdownHook::on_shutdown` runs once. |
| `TC-11` | `REQ-1`, `REQ-3`, `REQ-5`, `DD-1`, `DD-4` | Boundary / Custom `mcp_path` Wire Parity | Configure gateway with non-default `SPLITFLOW_MCP_PATH="/v1/mcp"` while `MockAuthGuard::oauth_protected_resource_metadata` returns hardcoded `"resource": "https://mac-mini.tail99.ts.net/mcp"`. Probe `GET /.well-known/oauth-protected-resource`, `GET /.well-known/oauth-protected-resource/v1/mcp`, `GET /.well-known/oauth-protected-resource/mcp`, unauthenticated `POST /v1/mcp`, and authenticated `POST /v1/mcp` (`initialize`). | Both active discovery routes overwrite `"resource"` to `"https://mac-mini.tail99.ts.net/v1/mcp"` (`200 OK`); `/mcp` discovery returns `404`; unauthenticated `POST /v1/mcp` returns `401` pointing to `.../.well-known/oauth-protected-resource/v1/mcp`; authenticated `POST /v1/mcp` succeeds. |
