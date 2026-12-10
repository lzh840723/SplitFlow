# Issue #16 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-16/design.md`
  - `docs/design/issue-16/test-design.md`
  - `docs/design/issue-16/traceability.json`
- **Baseline Checked Against**:
  - `main` HEAD (`7671497d0b3828607e275b4668e2d6d188f59c28`, post-PR #29 `#15 dplan`)
  - `crates/splitflow-auth/src/lib.rs` (`SplitFlowAuthGuard`, OAuth 2.1 + PKCE S256 methods)
  - `crates/splitflow-workspace/src/lib.rs` (`GitWorkspaceManager`)
  - `crates/splitflow-supervisor/src/lib.rs` (`UnixProcessSupervisor`, `WebhookNotificationHook`)
  - `crates/splitflow-coder/src/lib.rs` (`HeadlessCoderAdapter`, `CoderProcessSpawner`)
  - `crates/splitflow-verifier-cdp/src/lib.rs` (`CdpProbeVerifier`, `StandaloneProbeSupervisor`)
  - `docs/design/issue-15/design.md` (`MacOsGeminiGuiVerifier`, `GuiJobSupervisor`)
  - `crates/splitflowd/src/{lib.rs, config.rs, state.rs, mcp_router.rs, tools.rs}`
- **Verdict**: **APPROVED** (including resolution of PR #30 Codex Review inline finding)

---

## 1. Cross-Crate Wiring & End-to-End Mobile Connectivity Audit

1. **Complete OAuth 2.1 HTTP Endpoint Wiring (`PASS`)**:
   - `DD-3` mounts `/.well-known/oauth-authorization-server`, `GET/POST /oauth/authorize`, `GET /oauth/callback`, `POST /oauth/token`, and `GET /healthz` so mobile/web Gemini Custom MCP clients can complete OAuth 2.1 PKCE S256 login end-to-end over Tailscale Funnel or Cloudflare Tunnel (`TC-02`, `TC-03`).
2. **Per-Channel State Partitioning & Ownership-Aware `CompositeJobSupervisor` (`PASS` — closes P1 on `DD-2`)**:
   - `DD-2` partitions `config.state_dir` into three disjoint `0o700` channel subdirectories (`<state_dir>/coder`, `<state_dir>/cdp`, `<state_dir>/gui`) AND tracks in-memory `JobChannelOwner` (`Coder`, `CdpProbe`, `MacOsGui`) at dispatch time.
   - `CompositeJobSupervisor::poll` and `stop` route active jobs in O(1) directly to their owning supervisor—preventing `StandaloneProbeSupervisor`'s disk fallback from intercepting a running coder job's `stop_job` or shutdown signal—and apply fail-closed stale-`RUNNING` crash reconciliation across all three channel subdirectories after daemon restarts (`TC-04`).
3. **100% Backward Compatibility with Existing `gateway_contract.rs` (`PASS`)**:
   - `build_router(state, cancellation_token)` and existing `DaemonConfig::from_lookup` 21-key behavior remain intact (`TC-08`).

## 2. Security & Deployment Safety Audit

1. **OAuth Consent XSS, CSRF, Cookie & Body-Size Hardening (`PASS`)**:
   - `DD-3` HTML-escapes all dynamic attributes on `/oauth/authorize`, sends strict CSP, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`, binds `browser_session_id` via `__Host-splitflow_oauth_sid` on HTTPS, and enforces a `16 KiB` body limit (`TC-03`).
2. **Plist XML Escaping, Non-Destructive Output & Secret Redaction (`PASS`)**:
   - `print-launchd` enforces absolute paths, XML-escapes `&`, `<`, `>`, `"`, `'`, and writes to `stdout` by default (`TC-06`, `TC-07`).
   - `splitflowd doctor` validates OAuth and webhook configs without ever emitting secret values in human or `--json` reports (`TC-05`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-08` with zero orphan nodes. Ready for merge into `main`.
