use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use splitflow_core::{JobSnapshot, NotificationHookAdapter, SplitFlowError, SplitFlowResult};
use url::{Host, Url};

pub const DEFAULT_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_WEBHOOK_TIMEOUT: Duration = Duration::from_millis(50);

/// Default no-op notification hook (`SPLITFLOW_NOTIFY_PROVIDER=none`, `DD-5`).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotificationHook;

#[async_trait]
impl NotificationHookAdapter for NoopNotificationHook {
    async fn notify_job_completed(&self, _snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        Ok(())
    }
}

/// Supported outbound webhook payload formats (`DD-5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookPayloadFormat {
    /// Generic JSON summary webhook (`webhook`).
    GenericJson,
    /// LINE Messaging API push message (`line_messaging_api`).
    LineMessagingApi { to: String },
    /// Telegram Bot API `sendMessage` payload (`telegram`).
    TelegramBot { chat_id: String },
}

/// Configuration for [`WebhookNotificationHook`] (`DD-5`).
#[derive(Clone)]
pub struct WebhookNotificationConfig {
    pub endpoint_url: Url,
    pub format: WebhookPayloadFormat,
    pub bearer_token: Option<String>,
    pub request_timeout: Duration,
}

impl WebhookNotificationConfig {
    /// Construct a generic JSON webhook config with default `5s` request timeout.
    pub fn generic(endpoint_url: Url) -> Self {
        Self {
            endpoint_url,
            format: WebhookPayloadFormat::GenericJson,
            bearer_token: None,
            request_timeout: DEFAULT_WEBHOOK_TIMEOUT,
        }
    }

    /// Validate URL scheme/host rules, payload parameters, and timeout (`DD-5`).
    pub fn validate(&self) -> SplitFlowResult<()> {
        validate_webhook_url(&self.endpoint_url)?;

        if self.request_timeout < MIN_WEBHOOK_TIMEOUT {
            return Err(SplitFlowError::ContractViolation(format!(
                "webhook request_timeout ({:?}) must be >= {:?}",
                self.request_timeout, MIN_WEBHOOK_TIMEOUT
            )));
        }

        match &self.format {
            WebhookPayloadFormat::GenericJson => {}
            WebhookPayloadFormat::LineMessagingApi { to } => {
                if to.trim().is_empty() {
                    return Err(SplitFlowError::ContractViolation(
                        "LINE Messaging API 'to' recipient must not be empty".into(),
                    ));
                }
            }
            WebhookPayloadFormat::TelegramBot { chat_id } => {
                if chat_id.trim().is_empty() {
                    return Err(SplitFlowError::ContractViolation(
                        "Telegram 'chat_id' must not be empty".into(),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Return a log-safe URL string with userinfo, path, and query redacted.
    pub fn redacted_endpoint(&self) -> String {
        redact_url(&self.endpoint_url)
    }
}

impl fmt::Debug for WebhookNotificationConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookNotificationConfig")
            .field("endpoint_url", &self.redacted_endpoint())
            .field("format", &self.format)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

/// Async HTTP completion notification hook supporting Generic JSON, LINE, and Telegram (`DD-5`).
pub struct WebhookNotificationHook {
    config: WebhookNotificationConfig,
    client: reqwest::Client,
}

impl fmt::Debug for WebhookNotificationHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebhookNotificationHook")
            .field("config", &self.config)
            .finish()
    }
}

impl WebhookNotificationHook {
    /// Validate configuration and construct an HTTP client with redirects disabled (`DD-5`).
    pub fn new(config: WebhookNotificationConfig) -> SplitFlowResult<Self> {
        config.validate()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.request_timeout)
            .build()
            .map_err(|err| {
                SplitFlowError::ProcessSupervision(format!(
                    "failed to build webhook HTTP client: {err}"
                ))
            })?;
        Ok(Self { config, client })
    }

    pub fn redacted_endpoint(&self) -> String {
        self.config.redacted_endpoint()
    }

    fn build_payload(&self, snapshot: &JobSnapshot) -> serde_json::Value {
        match &self.config.format {
            WebhookPayloadFormat::GenericJson => json!({
                "job_id": snapshot.job_id,
                "channel": snapshot.channel,
                "engine": snapshot.engine,
                "status": snapshot.status,
                "exit_code": snapshot.exit_code,
                "started_at": snapshot.started_at,
                "finished_at": snapshot.finished_at,
                "modified_files_count": snapshot.modified_files.len(),
                "uncaught_exceptions_count": snapshot.uncaught_exceptions.len(),
                "console_errors_count": snapshot.console_errors.len(),
            }),
            WebhookPayloadFormat::LineMessagingApi { to } => json!({
                "to": to,
                "messages": [{
                    "type": "text",
                    "text": concise_summary(snapshot),
                }],
            }),
            WebhookPayloadFormat::TelegramBot { chat_id } => json!({
                "chat_id": chat_id,
                "text": concise_summary(snapshot),
            }),
        }
    }
}

#[async_trait]
impl NotificationHookAdapter for WebhookNotificationHook {
    async fn notify_job_completed(&self, snapshot: &JobSnapshot) -> SplitFlowResult<()> {
        let payload = self.build_payload(snapshot);
        let mut request = self
            .client
            .post(self.config.endpoint_url.clone())
            .json(&payload);

        if let Some(token) = &self.config.bearer_token {
            request = request.bearer_auth(token);
        }

        let response = request.send().await.map_err(|err| {
            let sanitized = err.without_url();
            SplitFlowError::ProcessSupervision(format!(
                "webhook delivery to '{}' failed: {sanitized}",
                self.config.redacted_endpoint()
            ))
        })?;

        if !response.status().is_success() {
            return Err(SplitFlowError::ProcessSupervision(format!(
                "webhook endpoint '{}' returned HTTP {}",
                self.config.redacted_endpoint(),
                response.status().as_u16()
            )));
        }

        Ok(())
    }
}

fn validate_webhook_url(url: &Url) -> SplitFlowResult<()> {
    let host = url.host().ok_or_else(|| {
        SplitFlowError::ContractViolation("webhook endpoint_url must contain a valid host".into())
    })?;

    match url.scheme() {
        "https" => Ok(()),
        "http" => {
            if is_loopback_host(&host) {
                Ok(())
            } else {
                Err(SplitFlowError::ContractViolation(format!(
                    "non-loopback http:// webhook endpoint '{}' is forbidden; use https://",
                    redact_url(url)
                )))
            }
        }
        other => Err(SplitFlowError::ContractViolation(format!(
            "unsupported webhook URL scheme '{other}'; only https:// (or loopback http://) is allowed"
        ))),
    }
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            if domain.eq_ignore_ascii_case("localhost") {
                return true;
            }
            domain
                .parse::<IpAddr>()
                .map(|ip| ip.is_loopback())
                .unwrap_or(false)
        }
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

fn redact_url(url: &Url) -> String {
    let host = url.host_str().unwrap_or("<unknown>");
    match url.port() {
        Some(port) => format!("{}://{}:{}/[REDACTED]", url.scheme(), host, port),
        None => format!("{}://{}/[REDACTED]", url.scheme(), host),
    }
}

fn concise_summary(snapshot: &JobSnapshot) -> String {
    let status_str = serde_json::to_value(snapshot.status)
        .ok()
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| format!("{:?}", snapshot.status));

    format!(
        "[SplitFlow] job={} channel={} engine={} status={} exit_code={:?} modified={} exceptions={} console_errors={}",
        snapshot.job_id,
        snapshot.channel,
        snapshot.engine,
        status_str,
        snapshot.exit_code,
        snapshot.modified_files.len(),
        snapshot.uncaught_exceptions.len(),
        snapshot.console_errors.len(),
    )
}
