# Issue #10 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-10/design.md`
  - `docs/design/issue-10/test-design.md`
  - `docs/design/issue-10/traceability.json`
- **Baseline Checked Against**:
  - `crates/splitflow-core/src/traits.rs` (`4dad6260`)
  - `crates/splitflow-core/src/models.rs` (`6b29ff87`)
  - `contracts/mcp-tools.schema.json` (`c7ad01cc`)
  - `.env.example` (`6f979724`)
  - `crates/splitflowd/src/main.rs` (`d690c4b7`)
  - `docs/design/issue-9/design.md` (`c2cd9b88`)
- **Inline PR Review Resolutions (PR #18)**:
  - **P2 Canonical Protected-Resource Metadata for Custom `SPLITFLOW_MCP_PATH` (`discussion_r4868938186`)**: Addressed in `DD-4` and `TC-11`. Because `AuthGuardAdapter::oauth_protected_resource_metadata` only accepts `public_base_url` (and `splitflow-auth` defaults `"resource"` to `"<base>/mcp"`), `splitflowd` explicitly validates that the returned value is a JSON Object (failing closed with `500` otherwise) and overwrites `"resource"` with `format!("{}{}", config.public_base_url, config.mcp_path)`, keeping discovery metadata, `WWW-Authenticate` challenges, and the mounted MCP endpoint 100% consistent across custom paths without altering `splitflow-core`.
- **Verdict**: **APPROVED**

---

## 1. Frozen Contract & Parallel Isolation Audit

1. **Zero Drift from `splitflow-core` & `mcp-tools.schema.json` (`PASS`)**:
   - All six core traits (`AuthGuardAdapter`, `WorkspaceManagerAdapter`, `LocalVerifierAdapter`, `CoderEngineAdapter`, `JobSupervisor`, `NotificationHookAdapter`) are consumed via `Arc<dyn ...>` without modifying `crates/splitflow-core`.
   - `DD-3` introduces `WireCoderEngine` (`agy | claude | codex`) so the exported JSON Schema for `dispatch_coder_job` matches `contracts/mcp-tools.schema.json` verbatim rather than leaking `CoderEngineKind::Custom` onto the wire (`TC-06`).
2. **Parallel Wave 1 Compatibility (`PASS`)**:
   - `allowed_paths` is confined strictly to root `Cargo.toml` and `crates/splitflowd/**`, avoiding any overlap with `crates/splitflow-auth` (`#9`), `crates/splitflow-workspace` (`#11`), or `crates/splitflow-supervisor` (`#12`).

## 2. Security & Fail-Closed Audit

1. **Loopback & DNS-Rebinding / Cross-Origin Defense (`PASS`)**:
   - `DD-1` rejects non-loopback IPs and hostnames (`"localhost"`) at config load time (`TC-02`).
   - `DD-4` inspects any browser-supplied `Origin` header on `/mcp` and rejects cross-origin or `"null"` origins with `403 Forbidden` before MCP execution (`TC-05`).
2. **RFC 9728 Path-Aware Discovery, Canonical `resource` Override & Token Redaction (`PASS`)**:
   - Exposing both `/.well-known/oauth-protected-resource` and `/.well-known/oauth-protected-resource{mcp_path}` with gateway-enforced `"resource": "<public_base_url><mcp_path>"` guarantees consistency across default and custom `SPLITFLOW_MCP_PATH` settings (`TC-03`, `TC-11`).
   - `401 Unauthorized` responses attach the matching `WWW-Authenticate` header without echoing invalid tokens, and config `Debug` redacts secrets (`TC-01`, `TC-04`).
3. **Streamable HTTP `Mcp-Session-Id` Principal Binding (`PASS`)**:
   - `DD-4` binds every issued `Mcp-Session-Id` to the verified `principal_id` and blocks cross-principal session reuse with `403 Forbidden` (`TC-05`).
4. **Fail-Closed Worktree, Frozen Spec & Standalone Binary Defaults (`PASS`)**:
   - `dispatch_coder_job` enforces `CoderTaskSpec::validate_contract()` prior to adapter execution (`TC-09`), unprepared `(repo, issue_number)` dispatches fail closed instead of inventing fake `WorktreeContext` metadata (`TC-08`), and the Phase 1 standalone `main.rs` uses a fail-closed `UnconfiguredAuthGuard` so an un-assembled binary never exposes unauthenticated tools.

## 3. Lifecycle & Independent Oracle Check

- `DD-5` and `TC-10` verify active `job_id` tracking and `JobSupervisor::stop(job_id, "daemon_shutdown")` reclamation upon shutdown without stopping already-completed jobs.
- `REQ-1`..`REQ-5` map cleanly to `DD-1`..`DD-5` and `TC-01`..`TC-11`, anchored directly to `contracts/mcp-tools.schema.json` on disk and literal wire expectations. Ready for merge and `dtask` handoff.
