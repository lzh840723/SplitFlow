# Issue #9 Detailed Design — `splitflow-auth`

- **Issue**: `#9` — `feat(splitflow-auth): GitHub OAuth 2.1 (PKCE) 单用户白名单鉴权与 JWT 守卫 Crate`
- **Target Crate**: `crates/splitflow-auth`
- **Baseline Commit**: `9e8e696523ae6f041e4cfa98be182cf731c17812`
- **Status**: Frozen (`dplan`)

---

## 1. Scope & File Boundary

### 1.1 Allowed Paths (`allowed_paths`)
- `Cargo.toml` (register `crates/splitflow-auth` in `[workspace.members]` and add workspace dependencies)
- `crates/splitflow-auth/Cargo.toml`
- `crates/splitflow-auth/src/lib.rs`
- `crates/splitflow-auth/src/config.rs`
- `crates/splitflow-auth/src/metadata.rs`
- `crates/splitflow-auth/src/pkce.rs`
- `crates/splitflow-auth/src/github.rs`
- `crates/splitflow-auth/src/jwt.rs`
- `crates/splitflow-auth/src/guard.rs`

### 1.2 Frozen Read-Only Dependencies (Strictly Forbidden to Modify)
- `crates/splitflow-core/src/traits.rs` (`AuthGuardAdapter`)
- `crates/splitflow-core/src/error.rs` (`SplitFlowError`, `SplitFlowResult`)
- `crates/splitflowd/**` (runtime wiring belongs to Issue `#16`)
- `docs/design/issue-9/**`

---

## 2. Requirements Mapping (`REQ`)

| REQ ID | Source AC | Summary |
| :--- | :--- | :--- |
| `REQ-1` | AC-1 | Construct RFC 9728 Protected Resource Metadata and OAuth 2.1 Authorization Server Metadata anchored to `SPLITFLOW_PUBLIC_BASE_URL`. |
| `REQ-2` | AC-2 | Execute OAuth 2.1 Authorization Code + PKCE (`S256`) flow backed by GitHub OAuth and strictly enforce `SPLITFLOW_ALLOWED_GITHUB_USERS` allowlist (case-insensitive, trimmed). |
| `REQ-3` | AC-3 | Issue and verify HMAC-SHA256 Bearer JWTs (`verify_bearer_token`) checking signature, `exp`, `iss`, `aud`, and live allowlist membership. |
| `REQ-4` | AC-4 | Enforce `local_bearer_dev_only` fail-closed guardrail: reject startup whenever `SPLITFLOW_INGRESS_MODE != "local"`. |
| `REQ-5` | AC-5 | Provide deterministic offline unit tests covering allowlist pass/reject, PKCE mismatch, expired/forged JWTs, and public-ingress downgrade prevention within `crates/splitflow-auth`. |

---

## 3. Detailed Design Decisions (`DD`)

### `DD-1`: Base URL Normalization & OAuth 2.1 / RFC 9728 Metadata Builders (`metadata.rs`)
- **Normalization (`normalize_public_base_url`)**:
  - Trim whitespace and strip trailing `/`.
  - When `IngressMode != IngressMode::Local`, require `https://` scheme; reject `http://`, empty strings, paths with query/fragment, or malformed URLs with `SplitFlowError::ContractViolation`.
  - When `IngressMode == IngressMode::Local`, permit `https://` or loopback `http://127.0.0.1(:port)` / `http://[::1](:port)` / `http://localhost(:port)`.
- **RFC 9728 Protected Resource Metadata (`AuthGuardAdapter::oauth_protected_resource_metadata`)**:
  - Input: `public_base_url: &str` (strips trailing `/`).
  - Output JSON object:
    ```json
    {
      "resource": "<base>/mcp",
      "authorization_servers": ["<base>"],
      "bearer_methods_supported": ["header"],
      "scopes_supported": ["mcp:tools"]
    }
    ```
- **RFC 8414 / OAuth 2.1 Authorization Server Metadata (`oauth_authorization_server_metadata`)**:
  - Exposed as a public method on `SplitFlowAuthGuard` for `/.well-known/oauth-authorization-server`:
    ```json
    {
      "issuer": "<base>",
      "authorization_endpoint": "<base>/oauth/authorize",
      "token_endpoint": "<base>/oauth/token",
      "response_types_supported": ["code"],
      "grant_types_supported": ["authorization_code"],
      "code_challenge_methods_supported": ["S256"],
      "token_endpoint_auth_methods_supported": ["none", "client_secret_post"]
    }
    ```

### `DD-2`: PKCE (`S256` Only) Verifier & Bounded Ephemeral Session Store (`pkce.rs`)
- **Strict `S256` Validation**:
  - Reject `plain` or unknown `code_challenge_method` with `SplitFlowError::Unauthorized`.
  - `code_verifier` must satisfy RFC 7636 Section 4.1: ASCII length in `43..=128`, allowed characters `[A-Za-z0-9\-._~]`.
  - Compute `BASE64URL_NOPAD(SHA256(code_verifier.as_bytes()))` and compare in constant time (`subtle::ConstantTimeEq`) against the stored `code_challenge`.
- **Two-Stage One-Time Ephemeral Stores** (protected by `std::sync::Mutex` / `parking_lot` free standard library lock, clocked via injectable `Clock` trait):
  1. `PendingUpstreamAuth` keyed by random 32-byte hex `upstream_state` (TTL: `300s`, max capacity: `256` entries after lazy eviction of expired items):
     - Fields: `client_id: String`, `client_redirect_uri: String`, `client_state: Option<String>`, `code_challenge: String`, `expires_at: u64`.
  2. `IssuedMcpAuthCode` keyed by random 32-byte hex `mcp_code` (TTL: `60s`, max capacity: `256` entries):
     - Fields: `github_login: String` (normalized lowercase), `client_id: String`, `client_redirect_uri: String`, `code_challenge: String`, `expires_at: u64`.
  - Both stores enforce **atomic take-on-consume** (`HashMap::remove`): any replay or expired code immediately yields `SplitFlowError::Unauthorized`.

### `DD-3`: GitHub OAuth Exchange Trait & Allowlist Gate (`github.rs`, `guard.rs`)
- **Upstream Abstraction (`GitHubOAuthClient` trait)**:
  ```rust
  #[async_trait]
  pub trait GitHubOAuthClient: Send + Sync {
      async fn exchange_code_for_login(&self, github_code: &str, redirect_uri: &str) -> SplitFlowResult<String>;
  }
  ```
  - Production implementation `ReqwestGitHubOAuthClient`:
    1. `POST https://github.com/login/oauth/access_token` (`Accept: application/json`) with `client_id`, `client_secret`, `code`, `redirect_uri`.
    2. `GET https://api.github.com/user` with `Authorization: Bearer <github_access_token>` and `User-Agent: splitflow-auth/0.1`, extracting `login`.
    3. Map network errors, non-2xx responses, or missing `login` to `SplitFlowError::Unauthorized` without leaking upstream secrets.
- **Three-Step OAuth 2.1 Handshake on `SplitFlowAuthGuard`**:
  1. `begin_authorization(AuthorizeRequest) -> SplitFlowResult<String>` (returns GitHub authorize redirect URL with `upstream_state` and callback `<base>/oauth/callback`).
  2. `complete_github_callback(github_code, upstream_state) -> SplitFlowResult<CallbackRedirect>`:
     - Consumes `PendingUpstreamAuth` by `upstream_state`.
     - Calls `GitHubOAuthClient::exchange_code_for_login`.
     - Normalizes `normalized = login.trim().to_ascii_lowercase()`.
     - **Hard Allowlist Check**: if `!allowed_users.contains(&normalized)`, immediately return `Err(SplitFlowError::Unauthorized(format!("github user '{}' is not allowlisted", normalized)))` without issuing any MCP authorization code.
     - Otherwise stores `IssuedMcpAuthCode` and returns client redirect URL appending `code=<mcp_code>` (and `state=<client_state>` if present).
  3. `exchange_token(TokenRequest) -> SplitFlowResult<TokenResponse>`:
     - Requires `grant_type == "authorization_code"`.
     - Consumes `IssuedMcpAuthCode` once; verifies `expires_at`, `client_id`, exact `redirect_uri` match, and PKCE `S256` `code_verifier`.
     - Re-checks `allowed_users.contains(&record.github_login)` and signs a Bearer JWT (`TokenResponse { access_token, token_type: "Bearer", expires_in }`).

### `DD-4`: HS256 JWT Issuance & Fail-Closed `verify_bearer_token` (`jwt.rs`)
- **Claims Schema**:
  ```rust
  #[derive(Debug, Clone, Serialize, Deserialize)]
  pub struct McpJwtClaims {
      pub iss: String, // normalized SPLITFLOW_PUBLIC_BASE_URL
      pub sub: String, // normalized lowercase GitHub login
      pub aud: String, // "<normalized_base>/mcp"
      pub iat: u64,
      pub exp: u64,
  }
  ```
- **Verification Rules (`AuthGuardAdapter::verify_bearer_token`)**:
  - Trim check: reject empty tokens or tokens containing whitespace with `SplitFlowError::Unauthorized`.
  - Pin `jsonwebtoken::Validation::new(Algorithm::HS256)` explicitly (`algorithms = vec![Algorithm::HS256]`, `leeway = 0`, `validate_exp = true`, `validate_aud = true`).
  - Compare `claims.now` against injected `Clock::now_unix_secs()` explicitly so deterministic unit tests do not depend on wall-clock sleeps.
  - Verify `claims.iss == expected_iss` and `claims.aud == expected_aud`.
  - Normalize `sub = claims.sub.trim().to_ascii_lowercase()` and verify `allowed_users.contains(&sub)`.
  - Return `Ok(sub)` on full pass; map all errors to `SplitFlowError::Unauthorized`.

### `DD-5`: Fail-Closed Configuration & `local_bearer_dev_only` Guardrail (`config.rs`)
- **Enums**:
  - `IngressMode`: `Tailscale`, `Cloudflare`, `VpsRelay`, `Local` (parsed from `SPLITFLOW_INGRESS_MODE`).
  - `AuthProviderMode`: `GitHubOAuth`, `LocalBearerDevOnly` (parsed from `SPLITFLOW_AUTH_PROVIDER`).
- **Validation Matrix (`AuthConfig::validate_and_build`)**:
  - **Case 1 (`AuthProviderMode::LocalBearerDevOnly`)**:
    - If `ingress_mode != IngressMode::Local` -> return `Err(SplitFlowError::ContractViolation("local_bearer_dev_only is strictly forbidden when SPLITFLOW_INGRESS_MODE is not 'local'".into()))`.
    - Require `dev_bearer_token` (`SPLITFLOW_DEV_BEARER_TOKEN`) to be `Some(t)` with `t.trim().len() >= 16`; otherwise return `Err(SplitFlowError::ContractViolation(...))`.
    - In this mode, `verify_bearer_token(token)` compares `token.as_bytes()` against `dev_bearer_token.as_bytes()` in constant time and returns `Ok("local-dev".to_string())` on match or `Err(SplitFlowError::Unauthorized(...))` on mismatch.
  - **Case 2 (`AuthProviderMode::GitHubOAuth`)**:
    - Parse `SPLITFLOW_ALLOWED_GITHUB_USERS` by splitting on `,`, trimming whitespace, lowercasing, and dropping empty items into a `BTreeSet<String>`. If empty -> `Err(SplitFlowError::ContractViolation("SPLITFLOW_ALLOWED_GITHUB_USERS must contain at least one GitHub username".into()))`.
    - Require `jwt_signing_secret.len() >= 32` bytes -> else `Err(SplitFlowError::ContractViolation(...))`.
    - Require non-empty `github_client_id` and `github_client_secret` -> else `Err(SplitFlowError::ContractViolation(...))`.
    - Validate `public_base_url` via `DD-1`.

### `DD-6`: Crate Dependencies & Workspace Isolation
- Add to root `Cargo.toml` `[workspace.members]`: `"crates/splitflow-auth"`.
- Add minimal audited dependencies in `[workspace.dependencies]`:
  - `base64 = "0.22"`
  - `jsonwebtoken = "9"`
  - `rand = "0.8"`
  - `reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }`
  - `sha2 = "0.10"`
  - `subtle = "2.6"`
  - `url = "2.5"`
- Keep `crates/splitflow-core` and `crates/splitflowd` completely untouched to guarantee zero merge conflict with parallel Wave 1 issues (`#10`, `#11`, `#12`).
