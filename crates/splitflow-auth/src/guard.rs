use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use splitflow_core::{AuthGuardAdapter, SplitFlowError, SplitFlowResult};
use subtle::ConstantTimeEq;
use url::Url;

use crate::config::{AuthConfig, Clock, SystemClock, ValidatedAuthConfig, ValidatedGitHubOAuthConfig};
use crate::github::{GitHubOAuthClient, ReqwestGitHubOAuthClient};
use crate::jwt::{issue_mcp_jwt, verify_mcp_jwt};
use crate::metadata::{build_authorization_server_metadata, build_protected_resource_metadata};
use crate::pkce::{
    generate_random_hex_32, validate_code_challenge, validate_code_challenge_method,
    verify_pkce_s256, EphemeralStore, IssuedMcpAuthCode, PendingConsentChallenge,
    PendingUpstreamAuth, CONSENT_TTL_SECS, MAX_EPHEMERAL_ENTRIES, MCP_CODE_TTL_SECS,
    UPSTREAM_AUTH_TTL_SECS,
};

const GITHUB_AUTHORIZE_BASE_URL: &str = "https://github.com/login/oauth/authorize";

/// Downstream `/oauth/authorize` request parameters (`DD-3`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizeRequest {
    pub response_type: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_challenge: String,
    pub code_challenge_method: String,
    pub state: Option<String>,
}

/// One-time consent prompt returned by `begin_authorization` before redirecting to GitHub (`DD-3`).
///
/// The HTTP layer must bind `browser_session_id` to an `HttpOnly; Secure; SameSite=Lax` cookie
/// on the user's browser and pass that cookie value into both `approve_authorization` and
/// `complete_github_callback` so a malicious client cannot pre-approve and replay the GitHub URL
/// in a victim's browser session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConsentPrompt {
    pub consent_token: String,
    pub csrf_nonce: String,
    pub browser_session_id: String,
    pub client_id: String,
    pub redirect_uri: String,
}

/// Client redirect result produced by `complete_github_callback` (`DD-3`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CallbackRedirect {
    pub redirect_url: String,
    pub mcp_code: String,
    pub state: Option<String>,
}

/// Downstream `/oauth/token` request parameters (`DD-3`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRequest {
    pub grant_type: String,
    pub code: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub code_verifier: String,
}

/// Scoped Bearer JWT response returned by `exchange_token` (`DD-3`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub expires_in: u64,
}

/// SplitFlow OAuth 2.1 (PKCE S256) single-user GitHub allowlist guard implementing `AuthGuardAdapter`.
pub struct SplitFlowAuthGuard {
    config: ValidatedAuthConfig,
    clock: Arc<dyn Clock>,
    github_client: Option<Arc<dyn GitHubOAuthClient>>,
    pending_consents: EphemeralStore<PendingConsentChallenge>,
    pending_upstream: EphemeralStore<PendingUpstreamAuth>,
    issued_codes: EphemeralStore<IssuedMcpAuthCode>,
}

impl SplitFlowAuthGuard {
    /// Construct a production guard using `SystemClock` and `ReqwestGitHubOAuthClient`.
    pub fn new(config: AuthConfig) -> SplitFlowResult<Self> {
        let validated = config.validate_and_build()?;
        let github_client: Option<Arc<dyn GitHubOAuthClient>> = match &validated {
            ValidatedAuthConfig::GitHubOAuth(gh) => Some(Arc::new(ReqwestGitHubOAuthClient::new(
                gh.github_client_id.clone(),
                gh.github_client_secret.clone(),
            )?)),
            ValidatedAuthConfig::LocalBearerDevOnly(_) => None,
        };

        Ok(Self::from_validated(
            validated,
            Arc::new(SystemClock),
            github_client,
        ))
    }

    /// Construct a guard with an injected `Clock` and optional custom `GitHubOAuthClient`.
    pub fn with_clock_and_github(
        config: AuthConfig,
        clock: Arc<dyn Clock>,
        github_client: Option<Arc<dyn GitHubOAuthClient>>,
    ) -> SplitFlowResult<Self> {
        let validated = config.validate_and_build()?;
        let resolved_client = match (&validated, github_client) {
            (ValidatedAuthConfig::GitHubOAuth(_), Some(client)) => Some(client),
            (ValidatedAuthConfig::GitHubOAuth(gh), None) => {
                Some(Arc::new(ReqwestGitHubOAuthClient::new(
                    gh.github_client_id.clone(),
                    gh.github_client_secret.clone(),
                )?) as Arc<dyn GitHubOAuthClient>)
            }
            (ValidatedAuthConfig::LocalBearerDevOnly(_), _) => None,
        };

        Ok(Self::from_validated(validated, clock, resolved_client))
    }

    fn from_validated(
        config: ValidatedAuthConfig,
        clock: Arc<dyn Clock>,
        github_client: Option<Arc<dyn GitHubOAuthClient>>,
    ) -> Self {
        Self {
            config,
            clock,
            github_client,
            pending_consents: EphemeralStore::new(MAX_EPHEMERAL_ENTRIES),
            pending_upstream: EphemeralStore::new(MAX_EPHEMERAL_ENTRIES),
            issued_codes: EphemeralStore::new(MAX_EPHEMERAL_ENTRIES),
        }
    }

    /// Normalized `SPLITFLOW_PUBLIC_BASE_URL`.
    pub fn public_base_url(&self) -> &str {
        self.config.public_base_url()
    }

    /// Return RFC 8414 / OAuth 2.1 Authorization Server Metadata anchored to `public_base_url` (`DD-1`).
    pub fn oauth_authorization_server_metadata(&self, public_base_url: &str) -> Value {
        build_authorization_server_metadata(public_base_url)
    }

    /// Step 1 (`DD-3`): Validate downstream client, redirect URI, and PKCE S256 challenge;
    /// allocate a one-time `PendingConsentChallenge` without auto-redirecting to GitHub.
    pub fn begin_authorization(&self, req: AuthorizeRequest) -> SplitFlowResult<ConsentPrompt> {
        let gh = self.require_github_oauth()?;

        if req.response_type != "code" {
            return Err(SplitFlowError::Unauthorized(
                "unsupported response_type: only 'code' is permitted".into(),
            ));
        }

        validate_code_challenge_method(&req.code_challenge_method)?;
        validate_code_challenge(&req.code_challenge)?;

        if req.client_id.trim().is_empty() {
            return Err(SplitFlowError::Unauthorized(
                "client_id must not be empty".into(),
            ));
        }

        if let Some(allowed_clients) = &gh.allowed_client_ids {
            if !allowed_clients.contains(&req.client_id) {
                return Err(SplitFlowError::Unauthorized(
                    "unregistered OAuth client_id".into(),
                ));
            }
        }

        if !gh.allowed_redirect_uris.contains(&req.redirect_uri) {
            return Err(SplitFlowError::Unauthorized(
                "unregistered OAuth redirect_uri".into(),
            ));
        }

        let now = self.clock.now_unix_secs();
        let consent_token = generate_random_hex_32();
        let csrf_nonce = generate_random_hex_32();
        let browser_session_id = generate_random_hex_32();

        let record = PendingConsentChallenge {
            csrf_nonce: csrf_nonce.clone(),
            browser_session_id: browser_session_id.clone(),
            client_id: req.client_id.clone(),
            client_redirect_uri: req.redirect_uri.clone(),
            client_state: req.state,
            code_challenge: req.code_challenge,
            expires_at: now.saturating_add(CONSENT_TTL_SECS),
        };

        self.pending_consents
            .insert(consent_token.clone(), record, now)?;

        Ok(ConsentPrompt {
            consent_token,
            csrf_nonce,
            browser_session_id,
            client_id: req.client_id,
            redirect_uri: req.redirect_uri,
        })
    }

    /// Step 2 (`DD-3`): Atomically consume `PendingConsentChallenge`, verify `csrf_nonce` and
    /// `browser_session_id` in constant time, mint `PendingUpstreamAuth` bound to the same
    /// browser session, and return the GitHub authorize redirect URL.
    pub fn approve_authorization(
        &self,
        consent_token: &str,
        csrf_nonce: &str,
        browser_session_id: &str,
    ) -> SplitFlowResult<String> {
        let gh = self.require_github_oauth()?;
        let now = self.clock.now_unix_secs();

        let challenge = self.pending_consents.take(consent_token, now)?;

        let csrf_matches: bool = csrf_nonce
            .as_bytes()
            .ct_eq(challenge.csrf_nonce.as_bytes())
            .into();
        if !csrf_matches {
            return Err(SplitFlowError::Unauthorized(
                "invalid consent CSRF nonce".into(),
            ));
        }

        let session_matches: bool = !browser_session_id.is_empty()
            && bool::from(
                browser_session_id
                    .as_bytes()
                    .ct_eq(challenge.browser_session_id.as_bytes()),
            );
        if !session_matches {
            return Err(SplitFlowError::Unauthorized(
                "browser session binding mismatch on consent approval".into(),
            ));
        }

        let upstream_state = generate_random_hex_32();
        let upstream = PendingUpstreamAuth {
            browser_session_id: challenge.browser_session_id,
            client_id: challenge.client_id,
            client_redirect_uri: challenge.client_redirect_uri,
            client_state: challenge.client_state,
            code_challenge: challenge.code_challenge,
            expires_at: now.saturating_add(UPSTREAM_AUTH_TTL_SECS),
        };

        self.pending_upstream
            .insert(upstream_state.clone(), upstream, now)?;

        let callback_uri = format!("{}/oauth/callback", gh.public_base_url);
        let mut github_url = Url::parse(GITHUB_AUTHORIZE_BASE_URL).map_err(|_| {
            SplitFlowError::ContractViolation("invalid upstream GitHub authorize URL".into())
        })?;
        github_url
            .query_pairs_mut()
            .append_pair("client_id", &gh.github_client_id)
            .append_pair("redirect_uri", &callback_uri)
            .append_pair("state", &upstream_state)
            .append_pair("scope", "read:user");

        Ok(github_url.to_string())
    }

    /// Step 3 (`DD-3`): Atomically consume `PendingUpstreamAuth`, verify `browser_session_id`
    /// in constant time (preventing cross-session confused-deputy replay), exchange `github_code`
    /// via `GitHubOAuthClient`, enforce `SPLITFLOW_ALLOWED_GITHUB_USERS`, and mint one-time `mcp_code`.
    pub async fn complete_github_callback(
        &self,
        github_code: &str,
        upstream_state: &str,
        browser_session_id: &str,
    ) -> SplitFlowResult<CallbackRedirect> {
        let gh = self.require_github_oauth()?;

        if github_code.trim().is_empty() || upstream_state.trim().is_empty() {
            return Err(SplitFlowError::Unauthorized(
                "missing GitHub callback code or state".into(),
            ));
        }

        let now = self.clock.now_unix_secs();
        let pending = self.pending_upstream.take(upstream_state, now)?;

        let session_matches: bool = !browser_session_id.is_empty()
            && bool::from(
                browser_session_id
                    .as_bytes()
                    .ct_eq(pending.browser_session_id.as_bytes()),
            );
        if !session_matches {
            return Err(SplitFlowError::Unauthorized(
                "browser session binding mismatch on GitHub callback".into(),
            ));
        }

        let client = self.github_client.as_ref().ok_or_else(|| {
            SplitFlowError::Unauthorized("GitHub OAuth client unavailable".into())
        })?;

        let callback_uri = format!("{}/oauth/callback", gh.public_base_url);
        let raw_login = client
            .exchange_code_for_login(github_code, &callback_uri)
            .await?;

        let normalized = raw_login.trim().to_ascii_lowercase();
        if normalized.is_empty() || !gh.allowed_users.contains(&normalized) {
            return Err(SplitFlowError::Unauthorized(format!(
                "github user '{normalized}' is not allowlisted"
            )));
        }

        let mcp_code = generate_random_hex_32();
        let now_after_exchange = self.clock.now_unix_secs();
        let issued = IssuedMcpAuthCode {
            github_login: normalized,
            client_id: pending.client_id,
            client_redirect_uri: pending.client_redirect_uri.clone(),
            code_challenge: pending.code_challenge,
            expires_at: now_after_exchange.saturating_add(MCP_CODE_TTL_SECS),
        };

        self.issued_codes
            .insert(mcp_code.clone(), issued, now_after_exchange)?;

        let mut redirect = Url::parse(&pending.client_redirect_uri).map_err(|_| {
            SplitFlowError::Unauthorized("invalid client redirect URI".into())
        })?;
        {
            let mut pairs = redirect.query_pairs_mut();
            pairs.append_pair("code", &mcp_code);
            if let Some(ref state) = pending.client_state {
                pairs.append_pair("state", state);
            }
        }

        Ok(CallbackRedirect {
            redirect_url: redirect.to_string(),
            mcp_code,
            state: pending.client_state,
        })
    }

    /// Step 4 (`DD-3`): Atomically consume `IssuedMcpAuthCode`, verify `client_id`, `redirect_uri`,
    /// PKCE `S256` `code_verifier`, and live allowlist, then issue a scoped HS256 Bearer JWT.
    pub fn exchange_token(&self, req: TokenRequest) -> SplitFlowResult<TokenResponse> {
        let gh = self.require_github_oauth()?;

        if req.grant_type != "authorization_code" {
            return Err(SplitFlowError::Unauthorized(
                "unsupported grant_type: only 'authorization_code' is permitted".into(),
            ));
        }

        let now = self.clock.now_unix_secs();
        let record = self.issued_codes.take(&req.code, now)?;

        if req.client_id != record.client_id {
            return Err(SplitFlowError::Unauthorized(
                "token exchange client_id mismatch".into(),
            ));
        }

        if req.redirect_uri != record.client_redirect_uri {
            return Err(SplitFlowError::Unauthorized(
                "token exchange redirect_uri mismatch".into(),
            ));
        }

        verify_pkce_s256(&req.code_verifier, &record.code_challenge)?;

        if !gh.allowed_users.contains(&record.github_login) {
            return Err(SplitFlowError::Unauthorized(format!(
                "github user '{}' is not allowlisted",
                record.github_login
            )));
        }

        let aud = format!("{}/mcp", gh.public_base_url);
        let access_token = issue_mcp_jwt(
            &gh.jwt_signing_secret,
            &gh.public_base_url,
            &record.github_login,
            &aud,
            now,
            gh.jwt_ttl_secs,
        )?;

        Ok(TokenResponse {
            access_token,
            token_type: "Bearer".to_string(),
            expires_in: gh.jwt_ttl_secs,
        })
    }

    fn require_github_oauth(&self) -> SplitFlowResult<&ValidatedGitHubOAuthConfig> {
        match &self.config {
            ValidatedAuthConfig::GitHubOAuth(gh) => Ok(gh),
            ValidatedAuthConfig::LocalBearerDevOnly(_) => Err(SplitFlowError::Unauthorized(
                "OAuth 2.1 authorization flow is disabled in local_bearer_dev_only mode".into(),
            )),
        }
    }

    #[cfg(test)]
    pub(crate) fn issued_codes_len(&self) -> usize {
        self.issued_codes.len()
    }
}

#[async_trait]
impl AuthGuardAdapter for SplitFlowAuthGuard {
    async fn verify_bearer_token(&self, token: &str) -> SplitFlowResult<String> {
        match &self.config {
            ValidatedAuthConfig::LocalBearerDevOnly(dev) => {
                if token.is_empty() || token.chars().any(char::is_whitespace) {
                    return Err(SplitFlowError::Unauthorized(
                        "bearer token must be non-empty and contain no whitespace".into(),
                    ));
                }
                let matched: bool = token
                    .as_bytes()
                    .ct_eq(dev.dev_bearer_token.as_bytes())
                    .into();
                if matched {
                    Ok("local-dev".to_string())
                } else {
                    Err(SplitFlowError::Unauthorized(
                        "invalid local development bearer token".into(),
                    ))
                }
            }
            ValidatedAuthConfig::GitHubOAuth(gh) => {
                let aud = format!("{}/mcp", gh.public_base_url);
                verify_mcp_jwt(
                    token,
                    &gh.jwt_signing_secret,
                    &gh.public_base_url,
                    &aud,
                    self.clock.now_unix_secs(),
                    &gh.allowed_users,
                )
            }
        }
    }

    fn oauth_protected_resource_metadata(&self, public_base_url: &str) -> Value {
        build_protected_resource_metadata(public_base_url)
    }
}
