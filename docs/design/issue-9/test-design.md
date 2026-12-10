# Issue #9 Test Design & Independent Oracles — `splitflow-auth`

- **Issue**: `#9`
- **Target Command**: `cargo test -p splitflow-auth`
- **Oracle Rule**: Tests MUST assert against pre-computed, standard-derived constants and externally constructed tokens. Calling internal helper functions (such as `compute_pkce_s256` or internal metadata formatters) to dynamically build expected test values is strictly prohibited.

---

## 1. Independent Oracles

### 1.1 RFC 7636 Official PKCE S256 Test Vector (Appendix B)
- **Input `code_verifier`**:
  `"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"`
- **Independent Expected `code_challenge` (`S256`)**:
  `"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"`
- Any verifier differing by even 1 character (e.g., `"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXl"`) MUST fail verification against this exact challenge.

### 1.2 RFC 9728 Metadata Exact JSON Literal Oracle
- Given input `public_base_url = "https://mac-mini.tail99.ts.net/"` (with trailing slash):
- **Independent Expected JSON Value**:
  ```json
  {
    "resource": "https://mac-mini.tail99.ts.net/mcp",
    "authorization_servers": ["https://mac-mini.tail99.ts.net"],
    "bearer_methods_supported": ["header"],
    "scopes_supported": ["mcp:tools"]
  }
  ```

### 1.3 Forged & `alg: none` JWT Attack Payloads
- **Unsigned `alg: none` Token Literal**:
  `"eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL21hYy1taW5pLnRhaWw5OS50cy5uZXQiLCJzdWIiOiJsemg4NDA3MjMiLCJhdWQiOiJodHRwczovL21hYy1taW5pLnRhaWw5OS50cy5uZXQvbWNwIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjQxMDI0NDQ4MDB9."`
- **Expected Outcome**: `Err(SplitFlowError::Unauthorized(_))`.

---

## 2. Test Case Matrix (`TC`)

| TC ID | Covers (`REQ` / `DD`) | Category | Scenario & Input | Independent Expected Result (Oracle) |
| :--- | :--- | :--- | :--- | :--- |
| `TC-01` | `REQ-1`, `DD-1` | Normal / Boundary | Call `oauth_protected_resource_metadata` and `oauth_authorization_server_metadata` with `"https://mac-mini.tail99.ts.net/"` (trailing slash). | Output matches the exact hardcoded JSON literals (`resource == "https://mac-mini.tail99.ts.net/mcp"`, `code_challenge_methods_supported == ["S256"]`, no double slashes). |
| `TC-02` | `REQ-1`, `DD-1` | Error | Build `GitHubOAuth` config with `IngressMode::Tailscale` and `http://mac-mini.tail99.ts.net` (non-HTTPS) or empty URL. | Returns `Err(SplitFlowError::ContractViolation(_))`. |
| `TC-03` | `REQ-2`, `DD-2`, `DD-3` | Normal | Full OAuth 2.1 handshake using RFC 7636 challenge `"E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"`, allowlisted config `" LZH840723 , alice "`, mock GitHub returning `"lzh840723"`, and exchanging with RFC 7636 verifier `"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"`. | Token exchange succeeds (`token_type == "Bearer"`), and `verify_bearer_token(&access_token)` returns `Ok("lzh840723".to_string())`. |
| `TC-04` | `REQ-2`, `DD-3` | Security / Error | GitHub callback returns authenticated GitHub user `"intruder99"` not present in `SPLITFLOW_ALLOWED_GITHUB_USERS`. | `complete_github_callback` immediately returns `Err(SplitFlowError::Unauthorized(_))`; zero MCP authorization codes are issued. |
| `TC-05` | `REQ-2`, `DD-2` | Security / Error | Attempt authorization with `code_challenge_method = "plain"`, or exchange valid `mcp_code` with wrong `code_verifier`, wrong `redirect_uri`, or replay the same `mcp_code` a second time. | Every attempt returns `Err(SplitFlowError::Unauthorized(_))`; replayed `mcp_code` is rejected even with the valid verifier. |
| `TC-06` | `REQ-2`, `DD-3` | Integration (Local Loopback Mock) | Point `ReqwestGitHubOAuthClient` at an ephemeral `127.0.0.1:0` `tokio::net::TcpListener` stub simulating GitHub `/login/oauth/access_token` and `/user` JSON responses (and a 401 failure response). | Valid response yields exact login `"lzh840723"`; 401 upstream response maps cleanly to `Err(SplitFlowError::Unauthorized(_))`. |
| `TC-07` | `REQ-3`, `DD-4` | Boundary / Time | Issue JWT at `FixedClock(1_700_000_000)` with `ttl = 3600`. Advance `FixedClock` to `1_700_003_599` (valid) and then `1_700_003_601` (expired). | At `t + 3599` returns `Ok("lzh840723")`; at `t + 3601` returns `Err(SplitFlowError::Unauthorized(_))`. |
| `TC-08` | `REQ-3`, `DD-4` | Security / Error | Pass (a) `alg: none` token literal from Section 1.3, (b) HS256 token signed with a different 32-byte key, (c) HS256 token with wrong `aud` (`"https://other.example/mcp"`), and (d) empty/whitespace token. | All four inputs return `Err(SplitFlowError::Unauthorized(_))`. |
| `TC-09` | `REQ-3`, `DD-4` | Security / Revocation | Mint a valid HS256 token with `sub = "former_user"` using the **same** signing secret, `iss`, and `aud`, then verify against a guard whose current `allowed_users` only contains `["lzh840723"]`. | Returns `Err(SplitFlowError::Unauthorized(_))` (live allowlist secondary check catches revoked user). |
| `TC-10` | `REQ-4`, `DD-5` | Security / Fail-Closed | Attempt to construct `SplitFlowAuthGuard` with `AuthProviderMode::LocalBearerDevOnly` across `IngressMode::Tailscale`, `IngressMode::Cloudflare`, and `IngressMode::VpsRelay`. | All three public ingress modes reject initialization with `Err(SplitFlowError::ContractViolation(_))`. |
| `TC-11` | `REQ-4`, `DD-5` | Normal / Boundary | Construct `SplitFlowAuthGuard` with `AuthProviderMode::LocalBearerDevOnly` + `IngressMode::Local`: (a) short token `< 16` chars fails init; (b) 24-char token passes init, returns `Ok("local-dev")` on exact match, and `Err(SplitFlowError::Unauthorized(_))` on wrong token. | Matches expected pass/fail outcomes deterministically. |
| `TC-12` | `REQ-5`, `DD-5`, `DD-6` | Error / Config | Construct `GitHubOAuth` config with empty allowlist `",,"` or short `< 32`-byte `SPLITFLOW_JWT_SIGNING_SECRET`, and verify `SplitFlowAuthGuard` satisfies `Arc<dyn AuthGuardAdapter>`. | Invalid configs return `Err(SplitFlowError::ContractViolation(_))`; trait object upcast compiles and executes cleanly. |
