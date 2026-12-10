use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use splitflow_core::{SplitFlowError, SplitFlowResult};
use url::Url;

use crate::metadata::{is_loopback_host, normalize_public_base_url};

/// Minimum length in bytes for `SPLITFLOW_JWT_SIGNING_SECRET`.
pub const MIN_JWT_SECRET_LEN: usize = 32;

/// Minimum length in characters for `SPLITFLOW_DEV_BEARER_TOKEN`.
pub const MIN_DEV_BEARER_TOKEN_LEN: usize = 16;

/// Default Bearer JWT lifetime in seconds (1 hour).
pub const DEFAULT_JWT_TTL_SECS: u64 = 3600;

/// Injectable clock trait for deterministic expiration checks across stores and JWTs.
pub trait Clock: Send + Sync {
    /// Current UNIX timestamp in seconds.
    fn now_unix_secs(&self) -> u64;
}

/// Production wall-clock implementation backed by `SystemTime::now()`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// Deterministic clock for unit tests; supports atomic timestamp updates.
#[derive(Debug)]
pub struct FixedClock {
    now: AtomicU64,
}

impl FixedClock {
    pub fn new(unix_secs: u64) -> Self {
        Self {
            now: AtomicU64::new(unix_secs),
        }
    }

    pub fn set(&self, unix_secs: u64) {
        self.now.store(unix_secs, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_secs: u64) {
        self.now.fetch_add(delta_secs, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_unix_secs(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
}

/// Ingress mode parsed from `SPLITFLOW_INGRESS_MODE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressMode {
    Tailscale,
    Cloudflare,
    VpsRelay,
    Local,
}

impl FromStr for IngressMode {
    type Err = SplitFlowError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tailscale" => Ok(Self::Tailscale),
            "cloudflare" => Ok(Self::Cloudflare),
            "vps_relay" => Ok(Self::VpsRelay),
            "local" => Ok(Self::Local),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_INGRESS_MODE '{other}'"
            ))),
        }
    }
}

/// Authentication provider mode parsed from `SPLITFLOW_AUTH_PROVIDER`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProviderMode {
    GitHubOAuth,
    LocalBearerDevOnly,
}

impl FromStr for AuthProviderMode {
    type Err = SplitFlowError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "github_oauth" => Ok(Self::GitHubOAuth),
            "local_bearer_dev_only" => Ok(Self::LocalBearerDevOnly),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_AUTH_PROVIDER '{other}'"
            ))),
        }
    }
}

/// Raw authentication guard configuration prior to fail-closed validation.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub ingress_mode: IngressMode,
    pub provider_mode: AuthProviderMode,
    pub public_base_url: String,
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub allowed_github_users: String,
    pub allowed_redirect_uris: String,
    pub allowed_client_ids: Option<String>,
    pub jwt_signing_secret: Option<String>,
    pub jwt_ttl_secs: u64,
    pub dev_bearer_token: Option<String>,
}

/// Validated `GitHubOAuth` configuration.
#[derive(Debug, Clone)]
pub struct ValidatedGitHubOAuthConfig {
    pub public_base_url: String,
    pub github_client_id: String,
    pub github_client_secret: String,
    pub allowed_users: BTreeSet<String>,
    pub allowed_redirect_uris: BTreeSet<String>,
    pub allowed_client_ids: Option<BTreeSet<String>>,
    pub jwt_signing_secret: Vec<u8>,
    pub jwt_ttl_secs: u64,
}

/// Validated `LocalBearerDevOnly` configuration.
#[derive(Debug, Clone)]
pub struct ValidatedLocalDevConfig {
    pub public_base_url: String,
    pub dev_bearer_token: String,
}

/// Fail-closed validated configuration state.
#[derive(Debug, Clone)]
pub enum ValidatedAuthConfig {
    GitHubOAuth(ValidatedGitHubOAuthConfig),
    LocalBearerDevOnly(ValidatedLocalDevConfig),
}

impl ValidatedAuthConfig {
    pub fn public_base_url(&self) -> &str {
        match self {
            Self::GitHubOAuth(cfg) => &cfg.public_base_url,
            Self::LocalBearerDevOnly(cfg) => &cfg.public_base_url,
        }
    }
}

impl AuthConfig {
    /// Validate configuration fail-closed according to `DD-1` and `DD-5`.
    pub fn validate_and_build(&self) -> SplitFlowResult<ValidatedAuthConfig> {
        match self.provider_mode {
            AuthProviderMode::LocalBearerDevOnly => {
                if self.ingress_mode != IngressMode::Local {
                    return Err(SplitFlowError::ContractViolation(
                        "local_bearer_dev_only is strictly forbidden when SPLITFLOW_INGRESS_MODE is not 'local'"
                            .into(),
                    ));
                }

                let public_base_url =
                    normalize_public_base_url(&self.public_base_url, self.ingress_mode)?;

                let token = self
                    .dev_bearer_token
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| t.len() >= MIN_DEV_BEARER_TOKEN_LEN)
                    .ok_or_else(|| {
                        SplitFlowError::ContractViolation(format!(
                            "SPLITFLOW_DEV_BEARER_TOKEN must be at least {MIN_DEV_BEARER_TOKEN_LEN} non-whitespace characters"
                        ))
                    })?;

                if token.chars().any(char::is_whitespace) {
                    return Err(SplitFlowError::ContractViolation(
                        "SPLITFLOW_DEV_BEARER_TOKEN must not contain whitespace".into(),
                    ));
                }

                Ok(ValidatedAuthConfig::LocalBearerDevOnly(
                    ValidatedLocalDevConfig {
                        public_base_url,
                        dev_bearer_token: token.to_string(),
                    },
                ))
            }
            AuthProviderMode::GitHubOAuth => {
                let public_base_url =
                    normalize_public_base_url(&self.public_base_url, self.ingress_mode)?;

                let allowed_users = parse_allowed_users(&self.allowed_github_users)?;
                let allowed_redirect_uris =
                    parse_allowed_redirect_uris(&self.allowed_redirect_uris)?;
                let allowed_client_ids = parse_optional_client_ids(self.allowed_client_ids.as_deref());

                let jwt_secret = self
                    .jwt_signing_secret
                    .as_deref()
                    .filter(|s| s.len() >= MIN_JWT_SECRET_LEN)
                    .ok_or_else(|| {
                        SplitFlowError::ContractViolation(format!(
                            "SPLITFLOW_JWT_SIGNING_SECRET must be at least {MIN_JWT_SECRET_LEN} bytes"
                        ))
                    })?;

                if self.jwt_ttl_secs == 0 {
                    return Err(SplitFlowError::ContractViolation(
                        "jwt_ttl_secs must be greater than zero".into(),
                    ));
                }

                let github_client_id = self
                    .github_client_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "GITHUB_OAUTH_CLIENT_ID must not be empty".into(),
                        )
                    })?
                    .to_string();

                let github_client_secret = self
                    .github_client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        SplitFlowError::ContractViolation(
                            "GITHUB_OAUTH_CLIENT_SECRET must not be empty".into(),
                        )
                    })?
                    .to_string();

                Ok(ValidatedAuthConfig::GitHubOAuth(
                    ValidatedGitHubOAuthConfig {
                        public_base_url,
                        github_client_id,
                        github_client_secret,
                        allowed_users,
                        allowed_redirect_uris,
                        allowed_client_ids,
                        jwt_signing_secret: jwt_secret.as_bytes().to_vec(),
                        jwt_ttl_secs: self.jwt_ttl_secs,
                    },
                ))
            }
        }
    }
}

fn parse_allowed_users(raw: &str) -> SplitFlowResult<BTreeSet<String>> {
    let users: BTreeSet<String> = raw
        .split(',')
        .map(|item| item.trim().to_ascii_lowercase())
        .filter(|item| !item.is_empty())
        .collect();

    if users.is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "SPLITFLOW_ALLOWED_GITHUB_USERS must contain at least one GitHub username".into(),
        ));
    }

    Ok(users)
}

fn parse_allowed_redirect_uris(raw: &str) -> SplitFlowResult<BTreeSet<String>> {
    let mut uris = BTreeSet::new();
    for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = Url::parse(item).map_err(|err| {
            SplitFlowError::ContractViolation(format!(
                "invalid allowed_redirect_uri '{item}': {err}"
            ))
        })?;

        if parsed.cannot_be_a_base() || parsed.host().is_none() {
            return Err(SplitFlowError::ContractViolation(format!(
                "allowed_redirect_uri '{item}' must include a valid host"
            )));
        }

        if parsed.fragment().is_some() {
            return Err(SplitFlowError::ContractViolation(format!(
                "allowed_redirect_uri '{item}' must not contain a fragment"
            )));
        }

        match parsed.scheme() {
            "https" => {}
            "http" if is_loopback_host(&parsed) => {}
            _ => {
                return Err(SplitFlowError::ContractViolation(format!(
                    "allowed_redirect_uri '{item}' must use https:// (or http:// on loopback)"
                )));
            }
        }

        uris.insert(item.to_string());
    }

    if uris.is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "SPLITFLOW_ALLOWED_REDIRECT_URIS must contain at least one redirect URI".into(),
        ));
    }

    Ok(uris)
}

fn parse_optional_client_ids(raw: Option<&str>) -> Option<BTreeSet<String>> {
    let ids: BTreeSet<String> = raw?
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
        .collect();

    if ids.is_empty() {
        None
    } else {
        Some(ids)
    }
}
