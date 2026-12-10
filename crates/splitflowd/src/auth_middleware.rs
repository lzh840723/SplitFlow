use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, ORIGIN, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use splitflow_core::SplitFlowError;
use url::{Host, Url};

use crate::config::{DaemonConfig, IngressMode};
use crate::state::GatewayState;

/// Streamable HTTP session header name per MCP specification.
pub const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

/// Parse an `Authorization` header for a `Bearer <token>` credential.
///
/// Scheme comparison is ASCII case-insensitive; tokens must be non-empty and
/// contain no internal ASCII whitespace.
pub fn parse_bearer_token(header: &str) -> Option<&str> {
    let trimmed = header.trim();
    let mut parts = trimmed.split_ascii_whitespace();
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some() || token.is_empty() {
        return None;
    }
    Some(token)
}

/// Validate an incoming browser `Origin` header against `config.public_base_url`
/// (and loopback `http://127.0.0.1:<port>` / `http://[::1]:<port>` / `http://localhost:<port>`
/// when `ingress_mode == IngressMode::Local`).
pub fn origin_is_allowed(origin_header: &str, config: &DaemonConfig) -> bool {
    let trimmed = origin_header.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return false;
    }

    let Ok(origin_url) = Url::parse(trimmed) else {
        return false;
    };
    if !matches!(origin_url.scheme(), "http" | "https") {
        return false;
    }
    if origin_url.path() != "/" && !origin_url.path().is_empty() {
        return false;
    }
    if origin_url.query().is_some()
        || origin_url.fragment().is_some()
        || !origin_url.username().is_empty()
        || origin_url.password().is_some()
    {
        return false;
    }

    if let Ok(public_url) = Url::parse(&config.public_base_url) {
        if origins_match(&origin_url, &public_url) {
            return true;
        }
    }

    if config.ingress_mode == IngressMode::Local && origin_url.scheme() == "http" {
        let is_loopback = match origin_url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if is_loopback {
            return true;
        }
    }

    false
}

fn origins_match(a: &Url, b: &Url) -> bool {
    a.scheme().eq_ignore_ascii_case(b.scheme())
        && a.host() == b.host()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn unauthorized_response(config: &DaemonConfig) -> Response {
    let challenge = format!(
        "Bearer resource_metadata=\"{}\"",
        config.resource_metadata_url()
    );
    let mut resp = (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })))
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&challenge) {
        resp.headers_mut().insert(WWW_AUTHENTICATE, val);
    }
    resp
}

/// Layered security middleware applied to `config.mcp_path` (`POST`, `GET`, `DELETE`):
/// 1. Anti-DNS-rebinding / cross-origin `Origin` check (`403 Forbidden`).
/// 2. `Authorization: Bearer <token>` verification (`401 Unauthorized` + `WWW-Authenticate` or `503`).
/// 3. `Mcp-Session-Id` principal binding (`403 Forbidden` on cross-principal reuse, unbind on `DELETE`).
pub async fn mcp_security_middleware(
    State(state): State<Arc<GatewayState>>,
    request: Request,
    next: Next,
) -> Response {
    // 1. Origin anti-rebinding check (requests without Origin pass through).
    if let Some(origin_val) = request.headers().get(ORIGIN) {
        let allowed = origin_val
            .to_str()
            .map(|raw| origin_is_allowed(raw, &state.config))
            .unwrap_or(false);
        if !allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "forbidden_origin" })),
            )
                .into_response();
        }
    }

    // 2. Bearer token extraction & verification.
    let token = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_bearer_token);

    let Some(token) = token else {
        return unauthorized_response(&state.config);
    };

    let principal_id = match state.adapters.auth_guard.verify_bearer_token(token).await {
        Ok(principal) => principal,
        Err(SplitFlowError::Unauthorized(_)) => {
            return unauthorized_response(&state.config);
        }
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "auth_service_unavailable" })),
            )
                .into_response();
        }
    };

    // 3. Mcp-Session-Id principal binding check.
    let method = request.method().clone();
    let incoming_session_id = request
        .headers()
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    if let Some(ref session_id) = incoming_session_id {
        if !state.verify_session_principal(session_id, &principal_id) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "session_principal_mismatch" })),
            )
                .into_response();
        }
    }

    let response = next.run(request).await;

    // Bind newly issued session IDs from response headers (e.g. initialize).
    if let Some(resp_session_id) = response
        .headers()
        .get(MCP_SESSION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        state.bind_session_principal(resp_session_id.to_owned(), principal_id.clone());
    }

    if method == Method::DELETE {
        if let Some(ref session_id) = incoming_session_id {
            state.unbind_session_principal(session_id);
        }
    }

    response
}
