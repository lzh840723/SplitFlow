use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use splitflow_core::{SplitFlowError, SplitFlowResult};

const DEFAULT_GITHUB_TOKEN_ENDPOINT: &str = "https://github.com/login/oauth/access_token";
const DEFAULT_GITHUB_USER_ENDPOINT: &str = "https://api.github.com/user";
const GITHUB_USER_AGENT: &str = "splitflow-auth/0.1";

/// Upstream GitHub OAuth code-exchange abstraction (`DD-3`).
#[async_trait]
pub trait GitHubOAuthClient: Send + Sync {
    /// Exchange an upstream GitHub OAuth authorization `code` for the authenticated GitHub `login`.
    async fn exchange_code_for_login(
        &self,
        github_code: &str,
        redirect_uri: &str,
    ) -> SplitFlowResult<String>;
}

/// Production `reqwest`-backed GitHub OAuth client.
#[derive(Debug, Clone)]
pub struct ReqwestGitHubOAuthClient {
    http: reqwest::Client,
    client_id: String,
    client_secret: String,
    token_endpoint: String,
    user_endpoint: String,
}

#[derive(Serialize)]
struct GitHubTokenRequest<'a> {
    client_id: &'a str,
    client_secret: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
}

#[derive(Deserialize)]
struct GitHubTokenResponse {
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct GitHubUserResponse {
    login: Option<String>,
}

impl ReqwestGitHubOAuthClient {
    /// Construct a client targeting the default GitHub OAuth and REST API endpoints.
    pub fn new(client_id: String, client_secret: String) -> SplitFlowResult<Self> {
        Self::with_endpoints(
            client_id,
            client_secret,
            DEFAULT_GITHUB_TOKEN_ENDPOINT.to_string(),
            DEFAULT_GITHUB_USER_ENDPOINT.to_string(),
        )
    }

    /// Construct a client with explicit token and user endpoints (e.g., for local loopback mocks).
    pub fn with_endpoints(
        client_id: String,
        client_secret: String,
        token_endpoint: String,
        user_endpoint: String,
    ) -> SplitFlowResult<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                SplitFlowError::ContractViolation(format!("failed to build HTTP client: {err}"))
            })?;

        Ok(Self {
            http,
            client_id,
            client_secret,
            token_endpoint,
            user_endpoint,
        })
    }
}

#[async_trait]
impl GitHubOAuthClient for ReqwestGitHubOAuthClient {
    async fn exchange_code_for_login(
        &self,
        github_code: &str,
        redirect_uri: &str,
    ) -> SplitFlowResult<String> {
        let token_resp = self
            .http
            .post(&self.token_endpoint)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
            .json(&GitHubTokenRequest {
                client_id: &self.client_id,
                client_secret: &self.client_secret,
                code: github_code,
                redirect_uri,
            })
            .send()
            .await
            .map_err(|_| {
                SplitFlowError::Unauthorized("upstream GitHub token exchange failed".into())
            })?;

        if !token_resp.status().is_success() {
            return Err(SplitFlowError::Unauthorized(
                "upstream GitHub token exchange rejected".into(),
            ));
        }

        let token_body: GitHubTokenResponse = token_resp.json().await.map_err(|_| {
            SplitFlowError::Unauthorized("invalid upstream GitHub token response".into())
        })?;

        let access_token = token_body
            .access_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SplitFlowError::Unauthorized("missing upstream GitHub access token".into())
            })?;

        let user_resp = self
            .http
            .get(&self.user_endpoint)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {access_token}"))
            .header(reqwest::header::USER_AGENT, GITHUB_USER_AGENT)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| {
                SplitFlowError::Unauthorized("upstream GitHub user lookup failed".into())
            })?;

        if !user_resp.status().is_success() {
            return Err(SplitFlowError::Unauthorized(
                "upstream GitHub user lookup rejected".into(),
            ));
        }

        let user_body: GitHubUserResponse = user_resp.json().await.map_err(|_| {
            SplitFlowError::Unauthorized("invalid upstream GitHub user response".into())
        })?;

        let login = user_body
            .login
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                SplitFlowError::Unauthorized("missing GitHub login in upstream response".into())
            })?;

        Ok(login.to_string())
    }
}
