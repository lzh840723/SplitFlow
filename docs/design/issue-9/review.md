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
- **Inline PR Review Resolutions (PR #17)**:
  - **P1 Confused-Deputy OAuth Proxy Protection (`discussion_r4868813106`)**: Addressed in `DD-2`, `DD-3`, `DD-5`, and `TC-13` by enforcing exact `allowed_redirect_uris` (and optional `allowed_client_ids`) registration checks plus a mandatory two-step `PendingConsentChallenge` + CSRF-verified `approve_authorization` gate before minting `PendingUpstreamAuth` or redirecting to GitHub.
  - **P2 Deterministic Injected-Clock JWT Expiration (`discussion_r4868813113`)**: Addressed in `DD-4` and `TC-07` by setting `jsonwebtoken::Validation.validate_exp = false` (while retaining `required_spec_claims` for `exp`/`iss`/`sub`/`aud` and HS256 verification) and checking `claims.exp <= clock.now_unix_secs()` exclusively against the injected `Clock`.
- **Verdict**: **APPROVED**

---

## 1. Contract & Boundary Audit

1. **Trait Signature Compatibility (`PASS`)**:
   - `splitflow_core::AuthGuardAdapter` requires `async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String>` and `fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> serde_json::Value`.
   - `DD-1` and `DD-4` implement both methods without requiring any changes to `crates/splitflow-core`.
2. **Parallel Wave 1 Isolation (`PASS`)**:
   - Allowed paths touch only root `Cargo.toml` and `crates/splitflow-auth/**`. `crates/splitflowd` and `.env.example` remain untouched, preventing merge conflicts with Issues `#10`, `#11`, and `#12`.

## 2. Security & Fail-Closed Audit

1. **Confused-Deputy & Open Redirect Elimination (`PASS`)**:
   - Unregistered `redirect_uri` values are rejected before state allocation, and every authorization request requires explicit CSRF-protected downstream consent (`approve_authorization`) prior to initiating the upstream GitHub flow (`TC-13`).
2. **No Raw GitHub Token Exposure (`PASS`)**:
   - `DD-3` uses the upstream GitHub access token strictly server-side to query `/user` login, discards it immediately, and mints a scoped SplitFlow HS256 JWT bound to `aud = "<base>/mcp"`.
3. **PKCE Downgrade & Replay Prevention (`PASS`)**:
   - `DD-2` rejects `plain` challenge method, enforces RFC 7636 character/length constraints, uses atomic `remove` across all three ephemeral stores, and caps map sizes (`256`) against memory exhaustion.
4. **Public Tunnel Dev-Mode Downgrade Block (`PASS`)**:
   - `DD-5` and `TC-10` guarantee `local_bearer_dev_only` refuses initialization under `tailscale`, `cloudflare`, and `vps_relay`.
5. **JWT Algorithm Confusion, Deterministic Clock & Revocation (`PASS`)**:
   - `DD-4` pins `Algorithm::HS256`, disables ambient `SystemTime::now()` expiry in `jsonwebtoken` in favor of `Clock::now_unix_secs()`, and re-verifies `claims.sub` against the live allowlist (`TC-07`, `TC-08`, `TC-09`).

## 3. Traceability & Independent Oracle Check

- Every requirement `REQ-1`..`REQ-5` maps cleanly to `DD-1`..`DD-6` and `TC-01`..`TC-13` with zero orphan nodes.
- `TC-03` uses the official **RFC 7636 Appendix B** test vector; `TC-01` asserts exact JSON literals; `TC-08` tests a raw `alg: none` payload; `TC-13` covers confused-deputy attack vectors. Ready for merge and `dtask` handoff.
