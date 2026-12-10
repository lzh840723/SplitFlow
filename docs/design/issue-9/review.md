# Issue #9 Independent Design Review (`design-reviewer`)

- **Reviewed Artifacts**:
  - `docs/design/issue-9/design.md`
  - `docs/design/issue-9/test-design.md`
  - `docs/design/issue-9/traceability.json`
- **Baseline Checked Against**:
  - `crates/splitflow-core/src/traits.rs` (`4dad6260`)
  - `crates/splitflow-core/src/error.rs` (`c9cc1d02`)
  - `.env.example` (`6f979724`)
  - `Cargo.toml` (`b8714139`)
- **Verdict**: **APPROVED**

---

## 1. Contract & Boundary Audit

1. **Trait Signature Compatibility (`PASS`)**:
   - `splitflow_core::AuthGuardAdapter` requires `async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String>` and `fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> serde_json::Value`.
   - `DD-1` and `DD-4` implement both methods without requiring any changes to `crates/splitflow-core`.
2. **Parallel Wave 1 Isolation (`PASS`)**:
   - Allowed paths touch only root `Cargo.toml` and `crates/splitflow-auth/**`. `crates/splitflowd` is untouched, preventing merge conflicts with Issue `#10`.
3. **Environment Variable Alignment (`PASS`)**:
   - All keys from `.env.example` Section 2 & 3 (`SPLITFLOW_INGRESS_MODE`, `SPLITFLOW_PUBLIC_BASE_URL`, `SPLITFLOW_AUTH_PROVIDER`, `GITHUB_OAUTH_CLIENT_ID`, `GITHUB_OAUTH_CLIENT_SECRET`, `SPLITFLOW_ALLOWED_GITHUB_USERS`, `SPLITFLOW_JWT_SIGNING_SECRET`) are mapped with explicit fail-closed rules (`DD-5`).

## 2. Security & Fail-Closed Audit

1. **No Raw GitHub Token Exposure (`PASS`)**:
   - `DD-3` uses the upstream GitHub access token strictly server-side to query `/user` login, discards it immediately, and mints a scoped SplitFlow HS256 JWT bound to `aud = "<base>/mcp"`.
2. **PKCE Downgrade & Replay Prevention (`PASS`)**:
   - `DD-2` rejects `plain` challenge method, enforces RFC 7636 character/length constraints, uses atomic `remove` for one-time state/code consumption, and caps pending session map size (`256`) against memory exhaustion.
3. **Public Tunnel Dev-Mode Downgrade Block (`PASS`)**:
   - `DD-5` and `TC-10` guarantee `local_bearer_dev_only` refuses initialization under `tailscale`, `cloudflare`, and `vps_relay`.
4. **JWT Algorithm Confusion & Revocation (`PASS`)**:
   - `DD-4` pins `Algorithm::HS256` explicitly and re-verifies `claims.sub` against the live allowlist (`TC-08`, `TC-09`).

## 3. Traceability & Independent Oracle Check

- Every requirement `REQ-1`..`REQ-5` maps cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-12` with zero orphan nodes.
- `TC-03` uses the official **RFC 7636 Appendix B** test vector rather than self-generated hashes; `TC-01` asserts exact JSON literals; `TC-08` tests a raw `alg: none` payload. Ready for PR submission and `dtask` handoff.
