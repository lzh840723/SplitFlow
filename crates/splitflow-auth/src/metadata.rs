use std::net::{Ipv4Addr, Ipv6Addr};

use serde_json::{json, Value};
use splitflow_core::{SplitFlowError, SplitFlowResult};
use url::{Host, Url};

use crate::config::IngressMode;

/// Check whether a parsed URL host is a loopback address (`127.0.0.1`, `::1`, or `localhost`).
pub(crate) fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    }
}

/// Normalize and validate `SPLITFLOW_PUBLIC_BASE_URL` according to `DD-1`.
///
/// - Trims surrounding whitespace and strips trailing `/`.
/// - Rejects empty strings, malformed URLs, or URLs containing query or fragment components.
/// - Requires `https://` for non-local ingress modes (`tailscale`, `cloudflare`, `vps_relay`).
/// - Permits `https://` or loopback `http://` (`127.0.0.1`, `[::1]`, `localhost`) for `local`.
pub fn normalize_public_base_url(raw: &str, ingress_mode: IngressMode) -> SplitFlowResult<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(SplitFlowError::ContractViolation(
            "SPLITFLOW_PUBLIC_BASE_URL must not be empty".into(),
        ));
    }

    let parsed = Url::parse(trimmed).map_err(|err| {
        SplitFlowError::ContractViolation(format!(
            "invalid SPLITFLOW_PUBLIC_BASE_URL '{trimmed}': {err}"
        ))
    })?;

    if parsed.cannot_be_a_base() || parsed.host().is_none() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{trimmed}' must have a valid host"
        )));
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{trimmed}' must not contain query or fragment"
        )));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{trimmed}' must not contain credentials"
        )));
    }

    match parsed.scheme() {
        "https" => Ok(trimmed.to_string()),
        "http" if ingress_mode == IngressMode::Local && is_loopback_host(&parsed) => {
            Ok(trimmed.to_string())
        }
        "http" if ingress_mode == IngressMode::Local => Err(SplitFlowError::ContractViolation(
            format!(
                "SPLITFLOW_PUBLIC_BASE_URL '{trimmed}' may only use http:// with loopback hosts in local mode"
            ),
        )),
        _ => Err(SplitFlowError::ContractViolation(format!(
            "SPLITFLOW_PUBLIC_BASE_URL '{trimmed}' must use https:// when ingress_mode is not local"
        ))),
    }
}

/// Build RFC 9728 OAuth 2.1 Protected Resource Metadata anchored to `public_base_url`.
pub fn build_protected_resource_metadata(public_base_url: &str) -> Value {
    let base = public_base_url.trim().trim_end_matches('/');
    json!({
        "resource": format!("{base}/mcp"),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp:tools"],
    })
}

/// Build RFC 8414 / OAuth 2.1 Authorization Server Metadata anchored to `public_base_url`.
pub fn build_authorization_server_metadata(public_base_url: &str) -> Value {
    let base = public_base_url.trim().trim_end_matches('/');
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post"],
    })
}
