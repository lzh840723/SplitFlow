use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;

use splitflow_core::{CoderEngineKind, SplitFlowError, SplitFlowResult};
use url::{Host, Url};

/// Default server-side inline wait ceiling (25s) keeping MCP RPCs safely under
/// Cloud Gemini's ~45s Custom MCP proxy deadline (`DD-62-4`).
pub const DEFAULT_MCP_MAX_INLINE_WAIT_SECONDS: u64 = 25;

/// Secret wrapper whose `Debug` output is always redacted to `"[REDACTED]"`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

/// Optional ingress mode from `.env.example` Section 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngressMode {
    Tailscale,
    Cloudflare,
    VpsRelay,
    Local,
}

impl IngressMode {
    fn parse(raw: &str) -> SplitFlowResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tailscale" => Ok(Self::Tailscale),
            "cloudflare" => Ok(Self::Cloudflare),
            "vps_relay" => Ok(Self::VpsRelay),
            "local" => Ok(Self::Local),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_INGRESS_MODE '{other}'; expected one of: tailscale, cloudflare, vps_relay, local"
            ))),
        }
    }
}

/// Authentication provider kind from `.env.example` Section 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProviderKind {
    GitHubOAuth,
    Oidc,
    LocalBearerDevOnly,
}

impl AuthProviderKind {
    fn parse(raw: &str) -> SplitFlowResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "github_oauth" => Ok(Self::GitHubOAuth),
            "oidc" => Ok(Self::Oidc),
            "local_bearer_dev_only" => Ok(Self::LocalBearerDevOnly),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_AUTH_PROVIDER '{other}'; expected one of: github_oauth, oidc, local_bearer_dev_only"
            ))),
        }
    }
}

/// Default verification track from `.env.example` Section 5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultVerifierKind {
    CdpProbe,
    MacosGeminiGui,
}

impl DefaultVerifierKind {
    fn parse(raw: &str) -> SplitFlowResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cdp_probe" => Ok(Self::CdpProbe),
            "macos_gemini_gui" => Ok(Self::MacosGeminiGui),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_DEFAULT_VERIFIER '{other}'; expected one of: cdp_probe, macos_gemini_gui"
            ))),
        }
    }
}

/// Async job completion notification provider from `.env.example` Section 7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyProviderKind {
    None,
    Webhook,
    LineMessagingApi,
    Telegram,
}

impl NotifyProviderKind {
    fn parse(raw: &str) -> SplitFlowResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "webhook" => Ok(Self::Webhook),
            "line_messaging_api" => Ok(Self::LineMessagingApi),
            "telegram" => Ok(Self::Telegram),
            other => Err(SplitFlowError::ContractViolation(format!(
                "unsupported SPLITFLOW_NOTIFY_PROVIDER '{other}'; expected one of: none, webhook, line_messaging_api, telegram"
            ))),
        }
    }
}

/// Typed, fail-closed daemon configuration covering all sections in `.env.example`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    // Section 1: MCP Server Binding
    pub bind_ip: IpAddr,
    pub port: u16,
    pub mcp_path: String,
    pub mcp_stateful_sessions: bool,
    pub mcp_max_inline_wait_seconds: u64,
    pub state_dir: PathBuf,

    // Section 2: Ingress Mode
    pub ingress_mode: IngressMode,
    pub public_base_url: String,

    // Section 3: Authentication Guard
    pub auth_provider: AuthProviderKind,
    pub github_oauth_client_id: Option<String>,
    pub github_oauth_client_secret: Option<RedactedSecret>,
    pub allowed_github_users: Vec<String>,
    pub jwt_signing_secret: Option<RedactedSecret>,
    pub allowed_redirect_uris: Option<String>,
    pub allowed_client_ids: Option<String>,
    pub jwt_ttl_seconds: u64,
    pub dev_bearer_token: Option<RedactedSecret>,

    // Section 4: Workspace & Git Worktree Isolation
    pub repo_roots: Vec<PathBuf>,
    pub worktree_prefix: String,
    pub workflow_checker_bin: Option<PathBuf>,

    // Section 5: Local Integration Verification, Antigravity Live QA & Gemini GUI Bridge
    pub default_verifier: DefaultVerifierKind,
    pub probe_timeout_seconds: u64,
    pub qa_require_unlocked_desktop: bool,
    pub enable_macos_gemini_bridge: bool,
    pub macos_gemini_app_name: String,

    // Section 6: Focused Coding Engine
    pub default_coder_engine: CoderEngineKind,
    pub agy_bin: PathBuf,
    pub agy_model_chain: Vec<String>,
    pub agy_usage_preflight: bool,
    pub model_cooldown_base_secs: u64,
    pub claude_bin: PathBuf,
    pub codex_bin: PathBuf,
    pub enable_codex_engine: bool,
    pub custom_coder_bin: Option<PathBuf>,
    pub coder_max_runtime_seconds: u64,
    pub coder_idle_timeout_seconds: u64,
    pub coder_first_byte_timeout_seconds: u64,
    pub require_frozen_spec: bool,

    // Section 7: Async Job Completion Notification Hook
    pub notify_provider: NotifyProviderKind,
    pub notify_webhook_url: Option<String>,
    pub notify_bearer_token: Option<RedactedSecret>,
    pub notify_line_to: Option<String>,
    pub notify_telegram_chat_id: Option<String>,

    // Section 8: Built-in Slim GitHub Control Plane (Channel 0)
    pub enable_builtin_github_tools: bool,
    pub gh_bin: PathBuf,
    pub github_default_owner: Option<String>,
    pub allowed_github_owners: Vec<String>,
    pub auto_cleanup_on_merge: bool,

    // Section 9: Local Ops Tools (Railway Deploy & LiveKit CLI)
    pub enable_railway_tools: bool,
    pub railway_bin: PathBuf,
    pub railway_timeout_seconds: u64,
    pub enable_livekit_tools: bool,
    pub livekit_bin: PathBuf,
    pub livekit_timeout_seconds: u64,
}

impl DaemonConfig {
    /// Load configuration from process environment variables.
    pub fn from_env() -> SplitFlowResult<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Pure, thread-safe configuration parser that never mutates global process state.
    pub fn from_lookup<F>(get: F) -> SplitFlowResult<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        // Section 1: Gateway Binding
        let host_raw = get_nonempty(&get, "SPLITFLOW_HOST").unwrap_or_else(|| "127.0.0.1".into());
        let bind_ip = parse_loopback_ip(&host_raw)?;

        let port = match get_nonempty(&get, "SPLITFLOW_PORT") {
            Some(raw) => {
                let parsed: u16 = raw.parse().map_err(|_| {
                    SplitFlowError::ContractViolation(format!(
                        "SPLITFLOW_PORT '{raw}' must be a valid integer in 1..=65535"
                    ))
                })?;
                if parsed == 0 {
                    return Err(SplitFlowError::ContractViolation(
                        "SPLITFLOW_PORT cannot be 0 in daemon configuration".into(),
                    ));
                }
                parsed
            }
            None => 8765,
        };

        let mcp_path = get_nonempty(&get, "SPLITFLOW_MCP_PATH").unwrap_or_else(|| "/mcp".into());
        validate_mcp_path(&mcp_path)?;

        let mcp_stateful_sessions = parse_bool(
            get_nonempty(&get, "SPLITFLOW_MCP_STATEFUL_SESSIONS").as_deref(),
            "SPLITFLOW_MCP_STATEFUL_SESSIONS",
            false,
        )?;

        let mcp_max_inline_wait_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS").as_deref(),
            "SPLITFLOW_MCP_MAX_INLINE_WAIT_SECONDS",
            DEFAULT_MCP_MAX_INLINE_WAIT_SECONDS,
            1,
            180,
        )?;

        let state_dir_raw =
            get_nonempty(&get, "SPLITFLOW_STATE_DIR").unwrap_or_else(|| "~/.splitflow/jobs".into());
        let state_dir = expand_tilde_path(&state_dir_raw, "SPLITFLOW_STATE_DIR", &get)?;

        // Section 2: Ingress Mode & Public Base URL
        let ingress_mode = match get_nonempty(&get, "SPLITFLOW_INGRESS_MODE") {
            Some(raw) => IngressMode::parse(&raw)?,
            None => IngressMode::Tailscale,
        };

        let public_base_url = parse_public_base_url(
            get_nonempty(&get, "SPLITFLOW_PUBLIC_BASE_URL").as_deref(),
            ingress_mode,
            bind_ip,
            port,
        )?;

        // Section 3: Auth Provider & Secrets
        let auth_provider = match get_nonempty(&get, "SPLITFLOW_AUTH_PROVIDER") {
            Some(raw) => AuthProviderKind::parse(&raw)?,
            None => AuthProviderKind::GitHubOAuth,
        };

        if auth_provider == AuthProviderKind::LocalBearerDevOnly
            && ingress_mode != IngressMode::Local
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_AUTH_PROVIDER=local_bearer_dev_only is forbidden when SPLITFLOW_INGRESS_MODE={ingress_mode:?}"
            )));
        }

        let github_oauth_client_id = get_nonempty(&get, "GITHUB_OAUTH_CLIENT_ID");
        let github_oauth_client_secret =
            get_nonempty(&get, "GITHUB_OAUTH_CLIENT_SECRET").map(RedactedSecret::new);
        let allowed_github_users: Vec<String> = get_nonempty(&get, "SPLITFLOW_ALLOWED_GITHUB_USERS")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let jwt_signing_secret =
            get_nonempty(&get, "SPLITFLOW_JWT_SIGNING_SECRET").map(RedactedSecret::new);
        let allowed_redirect_uris = get_nonempty(&get, "SPLITFLOW_ALLOWED_REDIRECT_URIS");
        let allowed_client_ids = get_nonempty(&get, "SPLITFLOW_ALLOWED_CLIENT_IDS");
        let jwt_ttl_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_JWT_TTL_SECONDS").as_deref(),
            "SPLITFLOW_JWT_TTL_SECONDS",
            3600,
            60,
            86400,
        )?;
        let dev_bearer_token =
            get_nonempty(&get, "SPLITFLOW_DEV_BEARER_TOKEN").map(RedactedSecret::new);

        // Section 4: Workspace & Git Worktree Isolation
        let repo_roots_raw = get_nonempty(&get, "SPLITFLOW_REPO_ROOTS")
            .unwrap_or_else(|| "~/Projects,~/Workspace".into());
        let mut repo_roots = Vec::new();
        for entry in repo_roots_raw.split(',') {
            let trimmed = entry.trim();
            if !trimmed.is_empty() {
                repo_roots.push(expand_tilde_path(trimmed, "SPLITFLOW_REPO_ROOTS", &get)?);
            }
        }
        if repo_roots.is_empty() {
            return Err(SplitFlowError::ContractViolation(
                "SPLITFLOW_REPO_ROOTS must resolve to at least one non-empty path".into(),
            ));
        }

        let worktree_prefix = get_nonempty(&get, "SPLITFLOW_WORKTREE_PREFIX")
            .unwrap_or_else(|| "../{repo}-wt-{issue}".into());
        if !worktree_prefix.contains("{repo}") || !worktree_prefix.contains("{issue}") {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_WORKTREE_PREFIX '{worktree_prefix}' must contain both '{{repo}}' and '{{issue}}'"
            )));
        }

        let workflow_checker_bin = match get_nonempty(&get, "SPLITFLOW_WORKFLOW_CHECKER_BIN") {
            Some(raw) => Some(expand_tilde_path(
                &raw,
                "SPLITFLOW_WORKFLOW_CHECKER_BIN",
                &get,
            )?),
            None => None,
        };

        // Section 5: Local Integration Verification, Antigravity Live QA & Gemini GUI Bridge
        let default_verifier = match get_nonempty(&get, "SPLITFLOW_DEFAULT_VERIFIER") {
            Some(raw) => DefaultVerifierKind::parse(&raw)?,
            None => DefaultVerifierKind::CdpProbe,
        };

        let probe_timeout_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_PROBE_TIMEOUT_SECONDS").as_deref(),
            "SPLITFLOW_PROBE_TIMEOUT_SECONDS",
            180,
            1,
            3600,
        )?;

        let qa_require_unlocked_desktop = parse_bool(
            get_nonempty(&get, "SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP").as_deref(),
            "SPLITFLOW_QA_REQUIRE_UNLOCKED_DESKTOP",
            true,
        )?;

        let enable_macos_gemini_bridge = parse_bool(
            get_nonempty(&get, "SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE").as_deref(),
            "SPLITFLOW_ENABLE_MACOS_GEMINI_BRIDGE",
            false,
        )?;

        let macos_gemini_app_name =
            get_nonempty(&get, "SPLITFLOW_MACOS_GEMINI_APP_NAME").unwrap_or_else(|| "Gemini".into());

        // Section 6: Focused Coding Engine
        let enable_codex_engine = parse_bool(
            get_nonempty(&get, "SPLITFLOW_ENABLE_CODEX_ENGINE").as_deref(),
            "SPLITFLOW_ENABLE_CODEX_ENGINE",
            false,
        )?;

        let default_coder_engine = match get_nonempty(&get, "SPLITFLOW_CODER_ENGINE") {
            Some(raw) => parse_coder_engine(&raw)?,
            None => CoderEngineKind::Agy,
        };
        if default_coder_engine == CoderEngineKind::Codex && !enable_codex_engine {
            return Err(SplitFlowError::ContractViolation(
                "SPLITFLOW_CODER_ENGINE=codex is disabled by default (no remaining quota; set SPLITFLOW_ENABLE_CODEX_ENGINE=true to re-enable); use 'agy'".into(),
            ));
        }

        let agy_bin_raw =
            get_nonempty(&get, "SPLITFLOW_AGY_BIN").unwrap_or_else(|| "/usr/local/bin/agy".into());
        let agy_bin = expand_tilde_path(&agy_bin_raw, "SPLITFLOW_AGY_BIN", &get)?;

        let agy_model_chain = match get("SPLITFLOW_AGY_MODEL_CHAIN") {
            Some(raw) => splitflow_coder::parse_model_chain(&raw)?,
            None => splitflow_coder::DEFAULT_AGY_MODEL_CHAIN
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
        };

        let agy_usage_preflight = parse_bool(
            get_nonempty(&get, "SPLITFLOW_AGY_USAGE_PREFLIGHT").as_deref(),
            "SPLITFLOW_AGY_USAGE_PREFLIGHT",
            true,
        )?;

        let model_cooldown_base_secs = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_MODEL_COOLDOWN_BASE_SECS").as_deref(),
            "SPLITFLOW_MODEL_COOLDOWN_BASE_SECS",
            splitflow_coder::DEFAULT_MODEL_COOLDOWN_BASE_SECS,
            1,
            3600,
        )?;

        let claude_bin_raw =
            get_nonempty(&get, "SPLITFLOW_CLAUDE_BIN").unwrap_or_else(|| "claude".into());
        let claude_bin = expand_tilde_path(&claude_bin_raw, "SPLITFLOW_CLAUDE_BIN", &get)?;

        let codex_bin_raw =
            get_nonempty(&get, "SPLITFLOW_CODEX_BIN").unwrap_or_else(|| "codex".into());
        let codex_bin = expand_tilde_path(&codex_bin_raw, "SPLITFLOW_CODEX_BIN", &get)?;

        let custom_coder_bin = match get_nonempty(&get, "SPLITFLOW_CUSTOM_CODER_BIN") {
            Some(raw) => Some(expand_tilde_path(&raw, "SPLITFLOW_CUSTOM_CODER_BIN", &get)?),
            None => None,
        };

        let coder_max_runtime_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_CODER_MAX_RUNTIME_SECONDS").as_deref(),
            "SPLITFLOW_CODER_MAX_RUNTIME_SECONDS",
            900,
            1,
            7200,
        )?;

        let coder_idle_timeout_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_CODER_IDLE_TIMEOUT_SECS").as_deref(),
            "SPLITFLOW_CODER_IDLE_TIMEOUT_SECS",
            splitflow_coder::DEFAULT_CODER_IDLE_TIMEOUT_SECS,
            0,
            7200,
        )?;

        let coder_first_byte_timeout_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS").as_deref(),
            "SPLITFLOW_CODER_FIRST_BYTE_TIMEOUT_SECONDS",
            splitflow_coder::DEFAULT_FIRST_BYTE_TIMEOUT_SECS,
            0,
            7200,
        )?;

        let require_frozen_spec = parse_bool(
            get_nonempty(&get, "SPLITFLOW_REQUIRE_FROZEN_SPEC").as_deref(),
            "SPLITFLOW_REQUIRE_FROZEN_SPEC",
            true,
        )?;
        if ingress_mode != IngressMode::Local && !require_frozen_spec {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_REQUIRE_FROZEN_SPEC must be true when SPLITFLOW_INGRESS_MODE={ingress_mode:?}"
            )));
        }

        // Section 7: Notifications
        let notify_provider = match get_nonempty(&get, "SPLITFLOW_NOTIFY_PROVIDER") {
            Some(raw) => NotifyProviderKind::parse(&raw)?,
            None => NotifyProviderKind::None,
        };

        let notify_webhook_url = get_nonempty(&get, "SPLITFLOW_NOTIFY_WEBHOOK_URL");
        let notify_bearer_token =
            get_nonempty(&get, "SPLITFLOW_NOTIFY_BEARER_TOKEN").map(RedactedSecret::new);
        let notify_line_to = get_nonempty(&get, "SPLITFLOW_NOTIFY_LINE_TO");
        let notify_telegram_chat_id = get_nonempty(&get, "SPLITFLOW_NOTIFY_TELEGRAM_CHAT_ID");
        if notify_provider == NotifyProviderKind::Webhook {
            let url_str = notify_webhook_url.as_deref().ok_or_else(|| {
                SplitFlowError::ContractViolation(
                    "SPLITFLOW_NOTIFY_WEBHOOK_URL is required when SPLITFLOW_NOTIFY_PROVIDER=webhook"
                        .into(),
                )
            })?;
            let parsed = Url::parse(url_str).map_err(|err| {
                SplitFlowError::ContractViolation(format!(
                    "invalid SPLITFLOW_NOTIFY_WEBHOOK_URL '{url_str}': {err}"
                ))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_NOTIFY_WEBHOOK_URL '{url_str}' must be a valid http(s):// URL"
                )));
            }
        }

        // Section 8: Built-in Slim GitHub Control Plane (Channel 0)
        let enable_builtin_github_tools = parse_bool(
            get_nonempty(&get, "SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS").as_deref(),
            "SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS",
            false,
        )?;

        let gh_bin_raw = get_nonempty(&get, "SPLITFLOW_GH_BIN").unwrap_or_else(|| "gh".into());
        let gh_bin = expand_tilde_path(&gh_bin_raw, "SPLITFLOW_GH_BIN", &get)?;

        let allowed_github_owners: Vec<String> =
            get_nonempty(&get, "SPLITFLOW_ALLOWED_GITHUB_OWNERS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();

        for owner in &allowed_github_owners {
            validate_github_identifier(owner, "SPLITFLOW_ALLOWED_GITHUB_OWNERS")?;
        }

        let effective_owners: &[String] = if !allowed_github_owners.is_empty() {
            &allowed_github_owners
        } else {
            &allowed_github_users
        };

        if enable_builtin_github_tools
            && ingress_mode != IngressMode::Local
            && effective_owners.is_empty()
        {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_ENABLE_BUILTIN_GITHUB_TOOLS=true requires a non-empty SPLITFLOW_ALLOWED_GITHUB_OWNERS or SPLITFLOW_ALLOWED_GITHUB_USERS when SPLITFLOW_INGRESS_MODE={ingress_mode:?}"
            )));
        }

        let github_default_owner = get_nonempty(&get, "SPLITFLOW_GITHUB_DEFAULT_OWNER");
        if let Some(ref default_owner) = github_default_owner {
            validate_github_identifier(default_owner, "SPLITFLOW_GITHUB_DEFAULT_OWNER")?;
            if !effective_owners.is_empty()
                && !effective_owners
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(default_owner))
            {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_GITHUB_DEFAULT_OWNER '{default_owner}' is not present in effective allowed GitHub owners"
                )));
            }
        }

        let auto_cleanup_on_merge = parse_bool(
            get_nonempty(&get, "SPLITFLOW_AUTO_CLEANUP_ON_MERGE").as_deref(),
            "SPLITFLOW_AUTO_CLEANUP_ON_MERGE",
            true,
        )?;

        // Section 9: Local Ops Tools (Railway Deploy & LiveKit CLI)
        let enable_railway_tools = parse_bool(
            get_nonempty(&get, "SPLITFLOW_ENABLE_RAILWAY_TOOLS").as_deref(),
            "SPLITFLOW_ENABLE_RAILWAY_TOOLS",
            false,
        )?;

        let railway_bin_raw =
            get_nonempty(&get, "SPLITFLOW_RAILWAY_BIN").unwrap_or_else(|| "railway".into());
        let railway_bin = expand_tilde_path(&railway_bin_raw, "SPLITFLOW_RAILWAY_BIN", &get)?;

        let railway_timeout_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_RAILWAY_TIMEOUT_SECONDS").as_deref(),
            "SPLITFLOW_RAILWAY_TIMEOUT_SECONDS",
            120,
            5,
            600,
        )?;

        let enable_livekit_tools = parse_bool(
            get_nonempty(&get, "SPLITFLOW_ENABLE_LIVEKIT_TOOLS").as_deref(),
            "SPLITFLOW_ENABLE_LIVEKIT_TOOLS",
            false,
        )?;

        let livekit_bin_raw =
            get_nonempty(&get, "SPLITFLOW_LIVEKIT_BIN").unwrap_or_else(|| "lk".into());
        let livekit_bin = expand_tilde_path(&livekit_bin_raw, "SPLITFLOW_LIVEKIT_BIN", &get)?;

        let livekit_timeout_seconds = parse_u64_range(
            get_nonempty(&get, "SPLITFLOW_LIVEKIT_TIMEOUT_SECONDS").as_deref(),
            "SPLITFLOW_LIVEKIT_TIMEOUT_SECONDS",
            30,
            5,
            120,
        )?;

        Ok(Self {
            bind_ip,
            port,
            mcp_path,
            mcp_stateful_sessions,
            mcp_max_inline_wait_seconds,
            state_dir,
            ingress_mode,
            public_base_url,
            auth_provider,
            github_oauth_client_id,
            github_oauth_client_secret,
            allowed_github_users,
            jwt_signing_secret,
            allowed_redirect_uris,
            allowed_client_ids,
            jwt_ttl_seconds,
            dev_bearer_token,
            repo_roots,
            worktree_prefix,
            workflow_checker_bin,
            default_verifier,
            probe_timeout_seconds,
            qa_require_unlocked_desktop,
            enable_macos_gemini_bridge,
            macos_gemini_app_name,
            default_coder_engine,
            agy_bin,
            agy_model_chain,
            agy_usage_preflight,
            model_cooldown_base_secs,
            claude_bin,
            codex_bin,
            enable_codex_engine,
            custom_coder_bin,
            coder_max_runtime_seconds,
            coder_idle_timeout_seconds,
            coder_first_byte_timeout_seconds,
            require_frozen_spec,
            notify_provider,
            notify_webhook_url,
            notify_bearer_token,
            notify_line_to,
            notify_telegram_chat_id,
            enable_builtin_github_tools,
            gh_bin,
            github_default_owner,
            allowed_github_owners,
            auto_cleanup_on_merge,
            enable_railway_tools,
            railway_bin,
            railway_timeout_seconds,
            enable_livekit_tools,
            livekit_bin,
            livekit_timeout_seconds,
        })
    }

    pub fn effective_allowed_github_owners(&self) -> Vec<String> {
        if !self.allowed_github_owners.is_empty() {
            self.allowed_github_owners.clone()
        } else {
            self.allowed_github_users.clone()
        }
    }

    pub fn resolve_github_owner(&self, explicit_owner: Option<&str>) -> SplitFlowResult<String> {
        let effective = self.effective_allowed_github_owners();
        let candidate = match explicit_owner.map(str::trim).filter(|s| !s.is_empty()) {
            Some(owner) => owner.to_owned(),
            None => match self
                .github_default_owner
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(owner) => owner.to_owned(),
                None if effective.len() == 1 => effective[0].clone(),
                None => {
                    return Err(SplitFlowError::ContractViolation(
                        "parameter 'owner' is required when multiple or zero GitHub owners are configured"
                            .into(),
                    ));
                }
            },
        };

        validate_resolved_github_owner(&candidate)?;

        if !effective.is_empty()
            && !effective
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&candidate))
        {
            return Err(SplitFlowError::Unauthorized(format!(
                "GitHub owner '{candidate}' is not in SPLITFLOW_ALLOWED_GITHUB_OWNERS"
            )));
        }

        Ok(candidate)
    }

    pub fn canonical_resource_url(&self) -> String {
        format!("{}{}", self.public_base_url, self.mcp_path)
    }

    pub fn resource_metadata_url(&self) -> String {
        format!(
            "{}/.well-known/oauth-protected-resource{}",
            self.public_base_url, self.mcp_path
        )
    }
}

fn get_nonempty<F>(get: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    get(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_loopback_ip(raw: &str) -> SplitFlowResult<IpAddr> {
    let ip: IpAddr = raw
        .parse()
        .map_err(|_| SplitFlowError::NonLoopbackBindForbidden(raw.to_owned()))?;
    if !ip.is_loopback() {
        return Err(SplitFlowError::NonLoopbackBindForbidden(raw.to_owned()));
    }
    Ok(ip)
}

fn validate_mcp_path(path: &str) -> SplitFlowResult<()> {
    if !path.starts_with('/') || path.len() <= 1 {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_MCP_PATH '{path}' must start with '/' and be longer than 1 character"
        )));
    }
    if path.ends_with('/') {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_MCP_PATH '{path}' must not end with '/'"
        )));
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c == '?' || c == '#')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_MCP_PATH '{path}' must not contain whitespace, '?', or '#'"
        )));
    }
    if path.starts_with("/.well-known") {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_MCP_PATH '{path}' must not start with '/.well-known'"
        )));
    }
    Ok(())
}

fn expand_tilde_path<F>(raw: &str, field_name: &str, get: &F) -> SplitFlowResult<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = get_nonempty(get, "HOME").ok_or_else(|| {
            SplitFlowError::ContractViolation(format!(
                "{field_name} uses '~/' expansion ('{raw}') but HOME is unset or empty"
            ))
        })?;
        Ok(PathBuf::from(home).join(rest))
    } else if raw == "~" {
        let home = get_nonempty(get, "HOME").ok_or_else(|| {
            SplitFlowError::ContractViolation(format!(
                "{field_name} uses '~' expansion but HOME is unset or empty"
            ))
        })?;
        Ok(PathBuf::from(home))
    } else {
        Ok(PathBuf::from(raw))
    }
}

fn format_bind_ip_for_url(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    }
}

fn parse_public_base_url(
    raw: Option<&str>,
    ingress_mode: IngressMode,
    bind_ip: IpAddr,
    port: u16,
) -> SplitFlowResult<String> {
    let value = match raw {
        Some(v) => v.trim().trim_end_matches('/').to_owned(),
        None if ingress_mode == IngressMode::Local => {
            format!("http://{}:{port}", format_bind_ip_for_url(bind_ip))
        }
        None => {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_PUBLIC_BASE_URL is required when SPLITFLOW_INGRESS_MODE={ingress_mode:?}"
            )));
        }
    };

    let parsed = Url::parse(&value).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "invalid SPLITFLOW_PUBLIC_BASE_URL '{value}': {err}"
        ))
    })?;

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{value}' must not contain query or fragment"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{value}' must not contain user-info"
        )));
    }

    match parsed.scheme() {
        "https" => {}
        "http" if ingress_mode == IngressMode::Local => {
            let is_loopback_host = match parsed.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
                None => false,
            };
            if !is_loopback_host {
                return Err(SplitFlowError::ContractViolation(format!(
                    "SPLITFLOW_PUBLIC_BASE_URL '{value}' with http:// must target loopback in local mode"
                )));
            }
        }
        scheme => {
            return Err(SplitFlowError::ContractViolation(format!(
                "SPLITFLOW_PUBLIC_BASE_URL '{value}' has disallowed scheme '{scheme}' for ingress mode {ingress_mode:?}"
            )));
        }
    }

    if parsed.host().is_none() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{value}' must contain a host"
        )));
    }

    Ok(value)
}

fn parse_u64_range(
    raw: Option<&str>,
    field_name: &str,
    default_val: u64,
    min: u64,
    max: u64,
) -> SplitFlowResult<u64> {
    let Some(raw) = raw else {
        return Ok(default_val);
    };
    let parsed: u64 = raw.parse().map_err(|_| {
        SplitFlowError::ContractViolation(format!(
            "{field_name} '{raw}' must be an integer in {min}..={max}"
        ))
    })?;
    if !(min..=max).contains(&parsed) {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} {parsed} out of allowed range {min}..={max}"
        )));
    }
    Ok(parsed)
}

fn parse_bool(raw: Option<&str>, field_name: &str, default_val: bool) -> SplitFlowResult<bool> {
    let Some(raw) = raw else {
        return Ok(default_val);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(SplitFlowError::ContractViolation(format!(
            "{field_name} '{other}' must be 'true' or 'false'"
        ))),
    }
}

fn parse_coder_engine(raw: &str) -> SplitFlowResult<CoderEngineKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" => Ok(CoderEngineKind::Agy),
        "claude" => Ok(CoderEngineKind::Claude),
        "codex" => Ok(CoderEngineKind::Codex),
        "custom" => Ok(CoderEngineKind::Custom),
        other => Err(SplitFlowError::ContractViolation(format!(
            "unsupported SPLITFLOW_CODER_ENGINE '{other}'; expected one of: agy, claude, codex, custom"
        ))),
    }
}

pub(crate) fn validate_github_identifier(raw: &str, field_name: &str) -> SplitFlowResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 39 {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} entry '{raw}' must be 1..=39 characters"
        )));
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} entry '{raw}' must start with an ASCII alphanumeric character"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "{field_name} entry '{raw}' contains disallowed characters; expected [A-Za-z0-9-]"
        )));
    }
    Ok(())
}

pub(crate) fn validate_resolved_github_owner(raw: &str) -> SplitFlowResult<()> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 39 {
        return Err(SplitFlowError::ContractViolation(format!(
            "GitHub owner '{raw}' must be 1..=39 characters"
        )));
    }
    if raw.starts_with('-')
        || raw == "."
        || raw == ".."
        || raw.contains("..")
        || raw.contains('/')
        || raw.contains('\\')
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "GitHub owner '{raw}' contains disallowed path or flag characters"
        )));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(SplitFlowError::ContractViolation(format!(
            "GitHub owner '{raw}' contains disallowed characters; expected [A-Za-z0-9_.-]"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn minimal_local_env() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("HOME".into(), "/Users/tester".into()),
            ("SPLITFLOW_INGRESS_MODE".into(), "local".into()),
            ("SPLITFLOW_REPO_ROOTS".into(), "/tmp".into()),
        ])
    }

    #[test]
    fn tc_48_06_daemon_config_agy_model_chain_and_preflight_parsing() {
        let base = minimal_local_env();
        let default_cfg = DaemonConfig::from_lookup(|k| base.get(k).cloned()).unwrap();
        assert_eq!(
            default_cfg.agy_model_chain,
            vec![
                "claude-opus-5-5-high".to_string(),
                "gemini-4-neon-high".to_string()
            ]
        );
        assert!(default_cfg.agy_usage_preflight);
        assert_eq!(default_cfg.mcp_max_inline_wait_seconds, 25);
        assert_eq!(default_cfg.coder_idle_timeout_seconds, 300);
        assert_eq!(default_cfg.model_cooldown_base_secs, 300);
        assert!(!default_cfg.enable_codex_engine);

        let mut custom = minimal_local_env();
        custom.insert(
            "SPLITFLOW_AGY_MODEL_CHAIN".into(),
            "gemini-4-neon-high, claude-opus-5-5-high , gemini-4-neon-high".into(),
        );
        custom.insert("SPLITFLOW_AGY_USAGE_PREFLIGHT".into(), "false".into());
        let custom_cfg = DaemonConfig::from_lookup(|k| custom.get(k).cloned()).unwrap();
        assert_eq!(
            custom_cfg.agy_model_chain,
            vec![
                "gemini-4-neon-high".to_string(),
                "claude-opus-5-5-high".to_string()
            ]
        );
        assert!(!custom_cfg.agy_usage_preflight);

        let mut empty_chain = minimal_local_env();
        empty_chain.insert("SPLITFLOW_AGY_MODEL_CHAIN".into(), "".into());
        let empty_cfg = DaemonConfig::from_lookup(|k| empty_chain.get(k).cloned()).unwrap();
        assert!(empty_cfg.agy_model_chain.is_empty());

        let mut bad_chain = minimal_local_env();
        bad_chain.insert(
            "SPLITFLOW_AGY_MODEL_CHAIN".into(),
            "--dangerously-skip-permissions".into(),
        );
        assert!(matches!(
            DaemonConfig::from_lookup(|k| bad_chain.get(k).cloned()),
            Err(SplitFlowError::ContractViolation(_))
        ));

        // Codex engine rejected by default unless SPLITFLOW_ENABLE_CODEX_ENGINE=true
        let mut codex_default_blocked = minimal_local_env();
        codex_default_blocked.insert("SPLITFLOW_CODER_ENGINE".into(), "codex".into());
        assert!(matches!(
            DaemonConfig::from_lookup(|k| codex_default_blocked.get(k).cloned()),
            Err(SplitFlowError::ContractViolation(_))
        ));

        codex_default_blocked.insert("SPLITFLOW_ENABLE_CODEX_ENGINE".into(), "true".into());
        let codex_enabled_cfg =
            DaemonConfig::from_lookup(|k| codex_default_blocked.get(k).cloned()).unwrap();
        assert!(codex_enabled_cfg.enable_codex_engine);
        assert_eq!(codex_enabled_cfg.default_coder_engine, CoderEngineKind::Codex);
    }

    #[test]
    fn tc_73_05_auto_cleanup_on_merge_config_parsing() {
        let base = minimal_local_env();
        let default_cfg = DaemonConfig::from_lookup(|k| base.get(k).cloned()).unwrap();
        assert!(default_cfg.auto_cleanup_on_merge);

        let mut disabled = minimal_local_env();
        disabled.insert("SPLITFLOW_AUTO_CLEANUP_ON_MERGE".into(), "false".into());
        let disabled_cfg = DaemonConfig::from_lookup(|k| disabled.get(k).cloned()).unwrap();
        assert!(!disabled_cfg.auto_cleanup_on_merge);

        let mut invalid = minimal_local_env();
        invalid.insert("SPLITFLOW_AUTO_CLEANUP_ON_MERGE".into(), "invalid".into());
        assert!(matches!(
            DaemonConfig::from_lookup(|k| invalid.get(k).cloned()),
            Err(SplitFlowError::ContractViolation(_))
        ));
    }
}
