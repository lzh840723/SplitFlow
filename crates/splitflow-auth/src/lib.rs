//! # splitflow-auth
//!
//! OAuth 2.1 (PKCE S256) single-user GitHub allowlist guard, RFC 9728 / RFC 8414 metadata
//! builders, and HS256 Bearer JWT verifier implementing [`splitflow_core::AuthGuardAdapter`].

pub mod config;
pub mod github;
pub mod guard;
pub mod jwt;
pub mod metadata;
pub mod pkce;

pub use config::{
    AuthConfig, AuthProviderMode, Clock, FixedClock, IngressMode, SystemClock, ValidatedAuthConfig,
    ValidatedGitHubOAuthConfig, ValidatedLocalDevConfig, DEFAULT_JWT_TTL_SECS,
    MIN_DEV_BEARER_TOKEN_LEN, MIN_JWT_SECRET_LEN,
};
pub use github::{GitHubOAuthClient, ReqwestGitHubOAuthClient};
pub use guard::{
    AuthorizeRequest, CallbackRedirect, ConsentPrompt, SplitFlowAuthGuard, TokenRequest,
    TokenResponse,
};
pub use jwt::{issue_mcp_jwt, verify_mcp_jwt, McpJwtClaims};
pub use metadata::{
    build_authorization_server_metadata, build_protected_resource_metadata,
    normalize_public_base_url,
};
pub use pkce::{
    validate_code_challenge, validate_code_challenge_method, validate_code_verifier,
    verify_pkce_s256, IssuedMcpAuthCode, PendingConsentChallenge, PendingUpstreamAuth,
    CONSENT_TTL_SECS, MAX_EPHEMERAL_ENTRIES, MCP_CODE_TTL_SECS, UPSTREAM_AUTH_TTL_SECS,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use jsonwebtoken::{Algorithm, EncodingKey, Header};
    use serde_json::json;
    use splitflow_core::{AuthGuardAdapter, SplitFlowError, SplitFlowResult};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use url::Url;

    use super::*;

    /// RFC 7636 Appendix B official PKCE S256 test vector (independent oracle).
    const RFC7636_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const RFC7636_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const RFC7636_WRONG_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXl";

    /// Independent unsigned `alg: none` JWT attack payload literal (test-design.md Section 1.3).
    const ALG_NONE_TOKEN: &str = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL21hYy1taW5pLnRhaWw5OS50cy5uZXQiLCJzdWIiOiJsemg4NDA3MjMiLCJhdWQiOiJodHRwczovL21hYy1taW5pLnRhaWw5OS50cy5uZXQvbWNwIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjQxMDI0NDQ4MDB9.";

    const TEST_BASE_URL: &str = "https://mac-mini.tail99.ts.net";
    const TEST_CLIENT_ID: &str = "gemini-mobile-mcp";
    const TEST_REDIRECT_URI: &str = "https://client.example.com/oauth/callback";
    const TEST_JWT_SECRET: &str = "0123456789abcdef0123456789abcdef";

    struct StubGitHubClient {
        login: String,
    }

    #[async_trait]
    impl GitHubOAuthClient for StubGitHubClient {
        async fn exchange_code_for_login(
            &self,
            _github_code: &str,
            _redirect_uri: &str,
        ) -> SplitFlowResult<String> {
            Ok(self.login.clone())
        }
    }

    fn base_github_config() -> AuthConfig {
        AuthConfig {
            ingress_mode: IngressMode::Tailscale,
            provider_mode: AuthProviderMode::GitHubOAuth,
            public_base_url: format!("{TEST_BASE_URL}/"),
            github_client_id: Some("gh-client-id".into()),
            github_client_secret: Some("gh-client-secret".into()),
            allowed_github_users: " LZH840723 , alice ".into(),
            allowed_redirect_uris: TEST_REDIRECT_URI.into(),
            allowed_client_ids: Some(TEST_CLIENT_ID.into()),
            jwt_signing_secret: Some(TEST_JWT_SECRET.into()),
            jwt_ttl_secs: 3600,
            dev_bearer_token: None,
        }
    }

    fn extract_query_param(url_str: &str, key: &str) -> Option<String> {
        let parsed = Url::parse(url_str).ok()?;
        parsed
            .query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
    }

    /// TC-01: RFC 9728 Protected Resource & OAuth 2.1 Authorization Server Metadata exact literals.
    #[test]
    fn tc01_rfc9728_and_oauth_server_metadata_exact_literals() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config must build");

        let input = "https://mac-mini.tail99.ts.net/";
        let prm = guard.oauth_protected_resource_metadata(input);
        let expected_prm = json!({
            "resource": "https://mac-mini.tail99.ts.net/mcp",
            "authorization_servers": ["https://mac-mini.tail99.ts.net"],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["mcp:tools"]
        });
        assert_eq!(prm, expected_prm);

        let asm = guard.oauth_authorization_server_metadata(input);
        let expected_asm = json!({
            "issuer": "https://mac-mini.tail99.ts.net",
            "authorization_endpoint": "https://mac-mini.tail99.ts.net/oauth/authorize",
            "token_endpoint": "https://mac-mini.tail99.ts.net/oauth/token",
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post"]
        });
        assert_eq!(asm, expected_asm);
    }

    /// TC-02: Non-HTTPS or empty public base URL rejected under non-local ingress mode.
    #[test]
    fn tc02_rejects_non_https_or_empty_base_url_in_tailscale_mode() {
        let mut non_https = base_github_config();
        non_https.public_base_url = "http://mac-mini.tail99.ts.net".into();
        let err = SplitFlowAuthGuard::new(non_https).err().expect("must fail");
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));

        let mut empty = base_github_config();
        empty.public_base_url = "   ".into();
        let err = SplitFlowAuthGuard::new(empty).err().expect("must fail");
        assert!(matches!(err, SplitFlowError::ContractViolation(_)));
    }

    /// TC-03: Full 4-step OAuth 2.1 + PKCE S256 handshake with RFC 7636 Appendix B vector.
    #[tokio::test]
    async fn tc03_full_oauth_pkce_handshake_with_rfc7636_vector() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config must build");

        let prompt = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: Some("client-state-42".into()),
            })
            .expect("begin_authorization should succeed");

        let github_redirect = guard
            .approve_authorization(
                &prompt.consent_token,
                &prompt.csrf_nonce,
                &prompt.browser_session_id,
            )
            .expect("approve_authorization should succeed");
        let upstream_state =
            extract_query_param(&github_redirect, "state").expect("upstream state present");

        let cb = guard
            .complete_github_callback("gh-temp-code", &upstream_state, &prompt.browser_session_id)
            .await
            .expect("allowlisted user must pass callback");
        assert_eq!(cb.state.as_deref(), Some("client-state-42"));
        assert_eq!(
            extract_query_param(&cb.redirect_url, "code").as_deref(),
            Some(cb.mcp_code.as_str())
        );

        let token_resp = guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: cb.mcp_code,
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_verifier: RFC7636_VERIFIER.into(),
            })
            .expect("exchange_token must succeed with RFC 7636 verifier");
        assert_eq!(token_resp.token_type, "Bearer");
        assert_eq!(token_resp.expires_in, 3600);

        let principal = guard
            .verify_bearer_token(&token_resp.access_token)
            .await
            .expect("issued JWT must verify");
        assert_eq!(principal, "lzh840723");
    }

    /// TC-04: Non-allowlisted GitHub user is rejected immediately with zero MCP codes issued.
    #[tokio::test]
    async fn tc04_rejects_non_allowlisted_github_user_without_issuing_code() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "intruder99".into(),
            })),
        )
        .expect("valid config must build");

        let prompt = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization should succeed");

        let github_redirect = guard
            .approve_authorization(
                &prompt.consent_token,
                &prompt.csrf_nonce,
                &prompt.browser_session_id,
            )
            .expect("approve_authorization should succeed");
        let upstream_state =
            extract_query_param(&github_redirect, "state").expect("upstream state present");

        let err = guard
            .complete_github_callback("gh-code", &upstream_state, &prompt.browser_session_id)
            .await
            .expect_err("non-allowlisted user must be rejected");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));
        assert_eq!(guard.issued_codes_len(), 0);
    }

    /// TC-05: Rejects `plain` PKCE, wrong verifier, wrong redirect_uri, wrong client_id, and code replay.
    #[tokio::test]
    async fn tc05_rejects_plain_pkce_mismatches_and_code_replay() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config must build");

        // (a) Reject `plain` PKCE method.
        let plain_err = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "plain".into(),
                state: None,
            })
            .expect_err("plain PKCE must be rejected");
        assert!(matches!(plain_err, SplitFlowError::Unauthorized(_)));

        // Helper to mint a fresh mcp_code.
        async fn mint_code(guard: &SplitFlowAuthGuard) -> String {
            let prompt = guard
                .begin_authorization(AuthorizeRequest {
                    response_type: "code".into(),
                    client_id: TEST_CLIENT_ID.into(),
                    redirect_uri: TEST_REDIRECT_URI.into(),
                    code_challenge: RFC7636_CHALLENGE.into(),
                    code_challenge_method: "S256".into(),
                    state: None,
                })
                .expect("begin_authorization");
            let gh_url = guard
                .approve_authorization(
                    &prompt.consent_token,
                    &prompt.csrf_nonce,
                    &prompt.browser_session_id,
                )
                .expect("approve");
            let state = extract_query_param(&gh_url, "state").expect("state");
            guard
                .complete_github_callback("gh-code", &state, &prompt.browser_session_id)
                .await
                .expect("callback")
                .mcp_code
        }

        // (b) Wrong code_verifier (1-char diff from RFC 7636 vector).
        let code_wrong_verifier = mint_code(&guard).await;
        let err = guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: code_wrong_verifier,
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_verifier: RFC7636_WRONG_VERIFIER.into(),
            })
            .expect_err("wrong verifier must fail");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));

        // (c) Wrong redirect_uri.
        let code_wrong_redirect = mint_code(&guard).await;
        let err = guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: code_wrong_redirect,
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: "https://other.example.com/callback".into(),
                code_verifier: RFC7636_VERIFIER.into(),
            })
            .expect_err("wrong redirect_uri must fail");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));

        // (d) Wrong client_id.
        let code_wrong_client = mint_code(&guard).await;
        let err = guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: code_wrong_client,
                client_id: "other-client".into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_verifier: RFC7636_VERIFIER.into(),
            })
            .expect_err("wrong client_id must fail");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));

        // (e) Replay of an already-exchanged mcp_code with valid verifier.
        let code_replay = mint_code(&guard).await;
        guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: code_replay.clone(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_verifier: RFC7636_VERIFIER.into(),
            })
            .expect("first exchange must succeed");

        let replay_err = guard
            .exchange_token(TokenRequest {
                grant_type: "authorization_code".into(),
                code: code_replay,
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_verifier: RFC7636_VERIFIER.into(),
            })
            .expect_err("replayed mcp_code must be rejected");
        assert!(matches!(replay_err, SplitFlowError::Unauthorized(_)));
    }

    /// TC-06: `ReqwestGitHubOAuthClient` integration test against local `127.0.0.1:0` loopback stub.
    #[tokio::test]
    async fn tc06_reqwest_github_client_loopback_stub_success_and_401() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            // Serve 3 HTTP requests:
            // 1. POST /login/oauth/access_token (200 OK)
            // 2. GET /user (200 OK)
            // 3. POST /login/oauth/access_token (401 Unauthorized)
            for req_idx in 0..3 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.expect("read");
                let request_str = String::from_utf8_lossy(&buf[..n]);

                let (status, body) = match req_idx {
                    0 => {
                        assert!(request_str.starts_with("POST /login/oauth/access_token "));
                        ("200 OK", r#"{"access_token":"gho_loopback_test_token"}"#)
                    }
                    1 => {
                        assert!(request_str.starts_with("GET /user "));
                        assert!(request_str
                            .to_ascii_lowercase()
                            .contains("authorization: bearer gho_loopback_test_token"));
                        ("200 OK", r#"{"login":"lzh840723"}"#)
                    }
                    _ => ("401 Unauthorized", r#"{"error":"bad_verification_code"}"#),
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
            }
        });

        let client = ReqwestGitHubOAuthClient::with_endpoints(
            "test-client-id".into(),
            "test-client-secret".into(),
            format!("http://{addr}/login/oauth/access_token"),
            format!("http://{addr}/user"),
        )
        .expect("build reqwest client");

        let login = client
            .exchange_code_for_login("valid-gh-code", "https://mac-mini.tail99.ts.net/oauth/callback")
            .await
            .expect("200 stub must yield login");
        assert_eq!(login, "lzh840723");

        let err = client
            .exchange_code_for_login("bad-gh-code", "https://mac-mini.tail99.ts.net/oauth/callback")
            .await
            .expect_err("401 stub must map to Unauthorized");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));

        server.await.expect("stub server task completed");
    }

    /// TC-07: Injected-clock JWT expiration regression (past wall-clock Nov 2023 timestamps).
    #[tokio::test]
    async fn tc07_jwt_expiration_uses_injected_clock_exclusively() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock.clone(),
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config must build");

        let token = issue_mcp_jwt(
            TEST_JWT_SECRET.as_bytes(),
            TEST_BASE_URL,
            "lzh840723",
            "https://mac-mini.tail99.ts.net/mcp",
            1_700_000_000,
            3600,
        )
        .expect("issue jwt");

        // 1 second before expiration (in 2023, well before system wall-clock >= 2026).
        clock.set(1_700_003_599);
        let sub = guard
            .verify_bearer_token(&token)
            .await
            .expect("must succeed when injected clock < exp even if system clock is in future");
        assert_eq!(sub, "lzh840723");

        // Exact expiration boundary: exp == now -> expired (zero leeway).
        clock.set(1_700_003_600);
        let err_boundary = guard
            .verify_bearer_token(&token)
            .await
            .expect_err("must reject at exact exp boundary");
        assert!(matches!(err_boundary, SplitFlowError::Unauthorized(_)));

        // 1 second past expiration.
        clock.set(1_700_003_601);
        let err_after = guard
            .verify_bearer_token(&token)
            .await
            .expect_err("must reject after exp");
        assert!(matches!(err_after, SplitFlowError::Unauthorized(_)));
    }

    /// TC-08: Rejects `alg: none` literal, wrong key, wrong `aud`, and empty/whitespace tokens.
    #[tokio::test]
    async fn tc08_rejects_alg_none_wrong_key_wrong_aud_and_blank_tokens() {
        let clock = Arc::new(FixedClock::new(1_700_000_100));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config must build");

        // (a) Independent `alg: none` literal.
        let err_none = guard
            .verify_bearer_token(ALG_NONE_TOKEN)
            .await
            .expect_err("alg: none must be rejected");
        assert!(matches!(err_none, SplitFlowError::Unauthorized(_)));

        // (b) HS256 signed with a different 32-byte key.
        let wrong_key_token = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &McpJwtClaims {
                iss: TEST_BASE_URL.into(),
                sub: "lzh840723".into(),
                aud: "https://mac-mini.tail99.ts.net/mcp".into(),
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            },
            &EncodingKey::from_secret(b"ffffffffffffffffffffffffffffffff"),
        )
        .expect("encode wrong-key token");
        let err_key = guard
            .verify_bearer_token(&wrong_key_token)
            .await
            .expect_err("wrong signing key must be rejected");
        assert!(matches!(err_key, SplitFlowError::Unauthorized(_)));

        // (c) Wrong `aud`.
        let wrong_aud_token = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &McpJwtClaims {
                iss: TEST_BASE_URL.into(),
                sub: "lzh840723".into(),
                aud: "https://other.example/mcp".into(),
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            },
            &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()),
        )
        .expect("encode wrong-aud token");
        let err_aud = guard
            .verify_bearer_token(&wrong_aud_token)
            .await
            .expect_err("wrong aud must be rejected");
        assert!(matches!(err_aud, SplitFlowError::Unauthorized(_)));

        // (d) Empty and whitespace tokens.
        for blank in ["", "   ", "abc def"] {
            let err_blank = guard
                .verify_bearer_token(blank)
                .await
                .expect_err("empty or whitespace token must be rejected");
            assert!(matches!(err_blank, SplitFlowError::Unauthorized(_)));
        }
    }

    /// TC-09: Live allowlist secondary check catches revoked user with valid signature/claims.
    #[tokio::test]
    async fn tc09_rejects_revoked_subject_even_with_valid_signature() {
        let clock = Arc::new(FixedClock::new(1_700_000_100));
        let mut cfg = base_github_config();
        cfg.allowed_github_users = "lzh840723".into();

        let guard = SplitFlowAuthGuard::with_clock_and_github(
            cfg,
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config");

        let revoked_token = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &McpJwtClaims {
                iss: TEST_BASE_URL.into(),
                sub: "former_user".into(),
                aud: "https://mac-mini.tail99.ts.net/mcp".into(),
                iat: 1_700_000_000,
                exp: 1_700_003_600,
            },
            &EncodingKey::from_secret(TEST_JWT_SECRET.as_bytes()),
        )
        .expect("encode revoked token");

        let err = guard
            .verify_bearer_token(&revoked_token)
            .await
            .expect_err("revoked subject must fail live allowlist check");
        assert!(matches!(err, SplitFlowError::Unauthorized(_)));
    }

    /// TC-10: `local_bearer_dev_only` fails closed across all public ingress modes.
    #[test]
    fn tc10_local_bearer_dev_only_forbidden_on_public_ingress_modes() {
        for mode in [
            IngressMode::Tailscale,
            IngressMode::Cloudflare,
            IngressMode::VpsRelay,
        ] {
            let cfg = AuthConfig {
                ingress_mode: mode,
                provider_mode: AuthProviderMode::LocalBearerDevOnly,
                public_base_url: TEST_BASE_URL.into(),
                github_client_id: None,
                github_client_secret: None,
                allowed_github_users: String::new(),
                allowed_redirect_uris: String::new(),
                allowed_client_ids: None,
                jwt_signing_secret: None,
                jwt_ttl_secs: 3600,
                dev_bearer_token: Some("dev-token-1234567890abcd".into()),
            };
            let err = SplitFlowAuthGuard::new(cfg)
                .err()
                .expect("public ingress must reject local_bearer_dev_only");
            assert!(matches!(err, SplitFlowError::ContractViolation(_)));
        }
    }

    /// TC-11: `local_bearer_dev_only` under `IngressMode::Local` enforces min length & constant-time match.
    #[tokio::test]
    async fn tc11_local_bearer_dev_only_local_mode_validation_and_verify() {
        let short_cfg = AuthConfig {
            ingress_mode: IngressMode::Local,
            provider_mode: AuthProviderMode::LocalBearerDevOnly,
            public_base_url: "http://127.0.0.1:8765".into(),
            github_client_id: None,
            github_client_secret: None,
            allowed_github_users: String::new(),
            allowed_redirect_uris: String::new(),
            allowed_client_ids: None,
            jwt_signing_secret: None,
            jwt_ttl_secs: 3600,
            dev_bearer_token: Some("too-short-15chr".into()),
        };
        let short_err = SplitFlowAuthGuard::new(short_cfg)
            .err()
            .expect("short dev token must fail init");
        assert!(matches!(short_err, SplitFlowError::ContractViolation(_)));

        let valid_cfg = AuthConfig {
            ingress_mode: IngressMode::Local,
            provider_mode: AuthProviderMode::LocalBearerDevOnly,
            public_base_url: "http://127.0.0.1:8765".into(),
            github_client_id: None,
            github_client_secret: None,
            allowed_github_users: String::new(),
            allowed_redirect_uris: String::new(),
            allowed_client_ids: None,
            jwt_signing_secret: None,
            jwt_ttl_secs: 3600,
            dev_bearer_token: Some("dev-token-1234567890abcd".into()),
        };
        let guard = SplitFlowAuthGuard::new(valid_cfg).expect("24-char dev token must pass init");

        let ok = guard
            .verify_bearer_token("dev-token-1234567890abcd")
            .await
            .expect("exact token must pass");
        assert_eq!(ok, "local-dev");

        let bad = guard
            .verify_bearer_token("dev-token-wrong-value-00")
            .await
            .expect_err("wrong dev token must fail");
        assert!(matches!(bad, SplitFlowError::Unauthorized(_)));
    }

    /// TC-12: Invalid `GitHubOAuth` configs fail closed and `SplitFlowAuthGuard` satisfies `Arc<dyn AuthGuardAdapter>`.
    #[tokio::test]
    async fn tc12_invalid_github_configs_fail_closed_and_trait_object_works() {
        // Empty allowlist `",,"`
        let mut empty_users = base_github_config();
        empty_users.allowed_github_users = ",,".into();
        assert!(matches!(
            SplitFlowAuthGuard::new(empty_users).err(),
            Some(SplitFlowError::ContractViolation(_))
        ));

        // Empty allowed_redirect_uris
        let mut empty_redirects = base_github_config();
        empty_redirects.allowed_redirect_uris = " , ".into();
        assert!(matches!(
            SplitFlowAuthGuard::new(empty_redirects).err(),
            Some(SplitFlowError::ContractViolation(_))
        ));

        // Non-HTTPS non-loopback allowed_redirect_uris
        let mut http_redirect = base_github_config();
        http_redirect.allowed_redirect_uris = "http://remote.example.com/callback".into();
        assert!(matches!(
            SplitFlowAuthGuard::new(http_redirect).err(),
            Some(SplitFlowError::ContractViolation(_))
        ));

        // Short < 32-byte JWT secret
        let mut short_secret = base_github_config();
        short_secret.jwt_signing_secret = Some("short-secret-under-32-bytes".into());
        assert!(matches!(
            SplitFlowAuthGuard::new(short_secret).err(),
            Some(SplitFlowError::ContractViolation(_))
        ));

        // Unsupported provider mode (e.g. `oidc`) fails closed
        assert!(matches!(
            "oidc".parse::<AuthProviderMode>(),
            Err(SplitFlowError::ContractViolation(_))
        ));

        // Trait object upcast `Arc<dyn AuthGuardAdapter>` compiles and executes cleanly.
        let guard: Arc<dyn AuthGuardAdapter> = Arc::new(
            SplitFlowAuthGuard::with_clock_and_github(
                base_github_config(),
                Arc::new(FixedClock::new(1_700_000_000)),
                Some(Arc::new(StubGitHubClient {
                    login: "lzh840723".into(),
                })),
            )
            .expect("valid config"),
        );
        let prm = guard.oauth_protected_resource_metadata(TEST_BASE_URL);
        assert_eq!(prm["resource"], "https://mac-mini.tail99.ts.net/mcp");
    }

    /// TC-13: Confused-deputy attack vectors fail closed at every stage.
    #[tokio::test]
    async fn tc13_confused_deputy_protection_vectors() {
        let clock = Arc::new(FixedClock::new(1_700_000_000));
        let guard = SplitFlowAuthGuard::with_clock_and_github(
            base_github_config(),
            clock,
            Some(Arc::new(StubGitHubClient {
                login: "lzh840723".into(),
            })),
        )
        .expect("valid config");

        // (a1) Unregistered redirect_uri
        let err_redir = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: "https://attacker.example/steal".into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect_err("unregistered redirect_uri must fail closed");
        assert!(matches!(err_redir, SplitFlowError::Unauthorized(_)));

        // (a2) Unapproved client_id
        let err_client = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: "unapproved-attacker-client".into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect_err("unapproved client_id must fail closed");
        assert!(matches!(err_client, SplitFlowError::Unauthorized(_)));

        // (b1) Forged csrf_nonce on approve_authorization (and atomic consumption prevents retry).
        let prompt1 = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization");
        let err_csrf = guard
            .approve_authorization(
                &prompt1.consent_token,
                "forged-csrf-nonce",
                &prompt1.browser_session_id,
            )
            .expect_err("forged csrf_nonce must fail closed");
        assert!(matches!(err_csrf, SplitFlowError::Unauthorized(_)));

        // (b2) Replay of an already-approved consent_token
        let prompt2 = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization");
        guard
            .approve_authorization(
                &prompt2.consent_token,
                &prompt2.csrf_nonce,
                &prompt2.browser_session_id,
            )
            .expect("first approval succeeds");
        let err_replay = guard
            .approve_authorization(
                &prompt2.consent_token,
                &prompt2.csrf_nonce,
                &prompt2.browser_session_id,
            )
            .expect_err("replayed consent_token must fail closed");
        assert!(matches!(err_replay, SplitFlowError::Unauthorized(_)));

        // (b3) Jumping directly to complete_github_callback using consent_token as upstream_state
        let prompt3 = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization");
        let err_skip = guard
            .complete_github_callback("gh-code", &prompt3.consent_token, &prompt3.browser_session_id)
            .await
            .expect_err("consent_token must not be accepted as upstream_state");
        assert!(matches!(err_skip, SplitFlowError::Unauthorized(_)));

        // (b4) Cross-session confused-deputy: malicious client self-approves consent and sends
        // resulting GitHub URL to victim's browser (which lacks the initiator's browser_session_id).
        let prompt4 = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization");
        let attacker_gh_url = guard
            .approve_authorization(
                &prompt4.consent_token,
                &prompt4.csrf_nonce,
                &prompt4.browser_session_id,
            )
            .expect("attacker self-approval in attacker session");
        let attacker_state =
            extract_query_param(&attacker_gh_url, "state").expect("upstream state");
        let err_victim_session = guard
            .complete_github_callback("gh-code", &attacker_state, "different-victim-browser-session")
            .await
            .expect_err("victim browser without initiator session cookie must fail closed");
        assert!(matches!(err_victim_session, SplitFlowError::Unauthorized(_)));

        // (b5) Mismatched browser_session_id on approve_authorization fails closed.
        let prompt5 = guard
            .begin_authorization(AuthorizeRequest {
                response_type: "code".into(),
                client_id: TEST_CLIENT_ID.into(),
                redirect_uri: TEST_REDIRECT_URI.into(),
                code_challenge: RFC7636_CHALLENGE.into(),
                code_challenge_method: "S256".into(),
                state: None,
            })
            .expect("begin_authorization");
        let err_approve_session = guard
            .approve_authorization(&prompt5.consent_token, &prompt5.csrf_nonce, "")
            .expect_err("empty/mismatched browser_session_id on approve must fail closed");
        assert!(matches!(err_approve_session, SplitFlowError::Unauthorized(_)));
        assert_eq!(guard.issued_codes_len(), 0);
    }
}
