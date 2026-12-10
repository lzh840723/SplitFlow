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
- **Verdict**: **APPROVED**

---

## 1. Cross-Crate Wiring & End-to-End Mobile Connectivity Audit

1. **Complete OAuth 2.1 HTTP Endpoint Wiring (`PASS`)**:
   - `SplitFlowAuthGuard` (`#9`) implemented the 4-step OAuth 2.1 PKCE S256 + confused-deputy consent logic, while `splitflowd` (`#10`) only mounted `/.well-known/oauth-protected-resource` and `{mcp_path}`. `DD-3` mounts `/.well-known/oauth-authorization-server`, `GET/POST /oauth/authorize`, `GET /oauth/callback`, `POST /oauth/token`, and `GET /healthz` so mobile/web Gemini Custom MCP clients can complete OAuth login end-to-end over Tailscale Funnel or Cloudflare Tunnel (`TC-02`, `TC-03`).
2. **Unified `CompositeJobSupervisor` Across All 3 Async Channels (`PASS`)**:
   - `SupervisorCoderSpawner` bridges `splitflow-coder` (`CoderProcessSpawner`) directly onto `splitflow-supervisor` (`UnixProcessSupervisor`), while `CompositeJobSupervisor` routes `poll_job` and `stop_job` seamlessly across `CdpProbeVerifier`, `MacOsGeminiGuiVerifier`, and `UnixProcessSupervisor` (with deduplicated terminal `NotificationHookAdapter` dispatch and `ShutdownHook` reclamation, `TC-02`, `TC-04`).
3. **100% Backward Compatibility with Existing `gateway_contract.rs` (`PASS`)**:
   - `build_router(state, cancellation_token)` and existing `DaemonConfig::from_lookup` 21-key behavior remain intact, while `build_router_with_oauth` and optional companion env keys extend `splitflowd serve` cleanly (`TC-08`).

## 2. Security & Deployment Safety Audit

1. **OAuth Consent XSS, CSRF, Cookie & Body-Size Hardening (`PASS`)**:
   - `DD-3` HTML-escapes all dynamic attributes on `/oauth/authorize`, sends strict CSP (`default-src 'none'; form-action 'self'; frame-ancestors 'none'`), `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-store`, binds `browser_session_id` via `__Host-splitflow_oauth_sid` (`HttpOnly; Secure; SameSite=Lax; Path=/`) on HTTPS, and enforces a `16 KiB` body limit (`TC-03`).
2. **Plist XML Escaping, Non-Destructive Output & Secret Redaction (`PASS`)**:
   - `print-launchd` enforces absolute paths, XML-escapes `&`, `<`, `>`, `"`, `'`, and writes to `stdout` by default without modifying `/Library/LaunchDaemons` or global tunnel configs (`TC-06`, `TC-07`).
   - `splitflowd doctor` validates OAuth and webhook configs without ever emitting secret values in human or `--json` reports (`TC-05`).

## 3. Traceability & Independent Oracle Check

- All requirements `REQ-1`..`REQ-5` trace cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-08` with zero orphan nodes. Ready for PR submission.
