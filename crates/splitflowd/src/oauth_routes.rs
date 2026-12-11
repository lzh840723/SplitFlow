use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, LOCATION, PRAGMA,
    REFERRER_POLICY, SET_COOKIE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde::Deserialize;
use serde_json::json;
use splitflow_auth::{AuthorizeRequest, SplitFlowAuthGuard, TokenRequest};
use splitflow_core::SplitFlowError;
use tracing::{info, warn};

use crate::config::AuthProviderKind;
use crate::state::GatewayState;

const OAUTH_BODY_LIMIT_BYTES: usize = 16 * 1024;
const HTTPS_SESSION_COOKIE_NAME: &str = "__Host-splitflow_oauth_sid";
const HTTP_SESSION_COOKIE_NAME: &str = "splitflow_oauth_sid";
const CONSENT_CSP: &str =
    "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'";

/// Shared state for unauthenticated health, discovery, and OAuth 2.1 routes (`DD-3`).
#[derive(Clone)]
pub struct OAuthRouteState {
    pub gateway: Arc<GatewayState>,
    pub oauth_guard: Option<Arc<SplitFlowAuthGuard>>,
}

#[derive(Debug, Deserialize)]
struct ConsentForm {
    consent_token: String,
    csrf_nonce: String,
    decision: String,
}

#[derive(Debug, Deserialize)]
struct GitHubCallbackQuery {
    code: String,
    state: String,
}

/// Build the unauthenticated health, RFC 8414 discovery, and OAuth 2.1 route bundle (`DD-3`).
pub fn build_oauth_and_health_routes(
    gateway: Arc<GatewayState>,
    oauth_guard: Option<Arc<SplitFlowAuthGuard>>,
) -> Router {
    let route_state = OAuthRouteState {
        gateway,
        oauth_guard,
    };

    Router::new()
        .route("/healthz", get(healthz_handler))
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server_metadata_handler),
        )
        .route(
            "/oauth/authorize",
            get(oauth_authorize_get_handler).post(oauth_authorize_post_handler),
        )
        .route("/oauth/callback", get(oauth_callback_handler))
        .route("/oauth/token", post(oauth_token_handler))
        .layer(DefaultBodyLimit::max(OAUTH_BODY_LIMIT_BYTES))
        .with_state(route_state)
}

/// Escape HTML special characters to prevent XSS on the consent screen (`DD-3`).
pub fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

async fn healthz_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "splitflowd"
        })),
    )
}

async fn oauth_authorization_server_metadata_handler(
    State(state): State<OAuthRouteState>,
) -> Response {
    if state.gateway.config.auth_provider != AuthProviderKind::GitHubOAuth {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "oauth_disabled_in_current_auth_mode" })),
        )
            .into_response();
    }
    let Some(guard) = &state.oauth_guard else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "oauth_guard_unavailable" })),
        )
            .into_response();
    };
    let meta = guard.oauth_authorization_server_metadata(&state.gateway.config.public_base_url);
    (StatusCode::OK, Json(meta)).into_response()
}

async fn oauth_authorize_get_handler(
    State(state): State<OAuthRouteState>,
    Query(req): Query<AuthorizeRequest>,
) -> Response {
    let Some(guard) = active_oauth_guard(&state) else {
        return error_html_response(
            StatusCode::NOT_FOUND,
            "OAuth 2.1 authorization is not enabled in this mode.",
        );
    };

    let prompt = match guard.begin_authorization(req) {
        Ok(prompt) => prompt,
        Err(_) => {
            return error_html_response(
                StatusCode::BAD_REQUEST,
                "Authorization request rejected (invalid client_id, redirect_uri, or PKCE parameters).",
            );
        }
    };

    let cookie_header = build_session_cookie(
        &state.gateway.config.public_base_url,
        &prompt.browser_session_id,
        300,
    );

    let escaped_client = html_escape(&prompt.client_id);
    let escaped_redirect = html_escape(&prompt.redirect_uri);
    let escaped_consent = html_escape(&prompt.consent_token);
    let escaped_csrf = html_escape(&prompt.csrf_nonce);

    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>SplitFlow MCP Authorization</title>
<style>
body {{ font-family: -apple-system, BlinkMacSystemFont, sans-serif; max-width: 520px; margin: 48px auto; padding: 0 16px; color: #111; }}
.card {{ border: 1px solid #ddd; border-radius: 10px; padding: 20px; }}
code {{ background: #f4f4f5; padding: 2px 6px; border-radius: 4px; word-break: break-all; }}
.actions {{ display: flex; gap: 12px; margin-top: 20px; }}
button {{ padding: 10px 16px; border-radius: 6px; border: 1px solid #333; cursor: pointer; }}
.approve {{ background: #111; color: #fff; }}
</style>
</head>
<body>
<div class="card">
  <h1>Authorize SplitFlow MCP Access</h1>
  <p>Client: <code>{escaped_client}</code></p>
  <p>Redirect URI: <code>{escaped_redirect}</code></p>
  <p>Approve to continue to GitHub allowlist verification.</p>
  <form method="post" action="/oauth/authorize">
    <input type="hidden" name="consent_token" value="{escaped_consent}">
    <input type="hidden" name="csrf_nonce" value="{escaped_csrf}">
    <div class="actions">
      <button type="submit" name="decision" value="approve" class="approve">Approve &amp; Sign In with GitHub</button>
      <button type="submit" name="decision" value="deny">Deny</button>
    </div>
  </form>
</div>
</body>
</html>"#
    );

    let mut resp = (StatusCode::OK, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CONSENT_CSP));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(val) = HeaderValue::from_str(&cookie_header) {
        headers.insert(SET_COOKIE, val);
    }
    resp
}

async fn oauth_authorize_post_handler(
    State(state): State<OAuthRouteState>,
    headers: HeaderMap,
    Form(form): Form<ConsentForm>,
) -> Response {
    let Some(guard) = active_oauth_guard(&state) else {
        return error_html_response(StatusCode::NOT_FOUND, "OAuth 2.1 authorization is disabled.");
    };

    let Some(session_id) = extract_session_cookie(&headers, &state.gateway.config.public_base_url)
    else {
        return error_html_response(
            StatusCode::UNAUTHORIZED,
            "Missing OAuth browser session cookie.",
        );
    };

    if form.decision != "approve" {
        return error_html_response(
            StatusCode::FORBIDDEN,
            "Authorization denied by user.",
        );
    }

    match guard.approve_authorization(&form.consent_token, &form.csrf_nonce, &session_id) {
        Ok(github_authorize_url) => {
            let Ok(location) = HeaderValue::from_str(&github_authorize_url) else {
                return error_html_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Invalid upstream redirect URL.",
                );
            };
            let mut resp = StatusCode::SEE_OTHER.into_response();
            let h = resp.headers_mut();
            h.insert(LOCATION, location);
            h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        Err(_) => error_html_response(
            StatusCode::UNAUTHORIZED,
            "Invalid or expired consent token, CSRF nonce, or browser session.",
        ),
    }
}

async fn oauth_callback_handler(
    State(state): State<OAuthRouteState>,
    headers: HeaderMap,
    Query(query): Query<GitHubCallbackQuery>,
) -> Response {
    let Some(guard) = active_oauth_guard(&state) else {
        return error_html_response(StatusCode::NOT_FOUND, "OAuth 2.1 callback is disabled.");
    };

    let Some(session_id) = extract_session_cookie(&headers, &state.gateway.config.public_base_url)
    else {
        return error_html_response(
            StatusCode::UNAUTHORIZED,
            "Missing OAuth browser session cookie.",
        );
    };

    match guard
        .complete_github_callback(&query.code, &query.state, &session_id)
        .await
    {
        Ok(cb) => {
            info!("oauth_callback_handler: GitHub allowlist verified, redirecting to MCP client");
            let Ok(location) = HeaderValue::from_str(&cb.redirect_url) else {
                return error_html_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Invalid downstream redirect URL.",
                );
            };
            let clear_cookie =
                build_session_cookie(&state.gateway.config.public_base_url, "", 0);
            let mut resp = StatusCode::FOUND.into_response();
            let h = resp.headers_mut();
            h.insert(LOCATION, location);
            h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            if let Ok(val) = HeaderValue::from_str(&clear_cookie) {
                h.insert(SET_COOKIE, val);
            }
            resp
        }
        Err(SplitFlowError::Unauthorized(reason)) => {
            warn!(error = %reason, "oauth_callback_handler: unauthorized");
            error_html_response(
                StatusCode::UNAUTHORIZED,
                "GitHub OAuth callback verification failed.",
            )
        }
        Err(err) => {
            warn!(error = %err, "oauth_callback_handler: upstream error");
            error_html_response(
                StatusCode::BAD_GATEWAY,
                "Upstream GitHub OAuth verification failed.",
            )
        }
    }
}

async fn oauth_token_handler(
    State(state): State<OAuthRouteState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(guard) = active_oauth_guard(&state) else {
        return token_error_response(StatusCode::NOT_FOUND, "unsupported_grant_type", "OAuth disabled");
    };

    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let token_req: TokenRequest = if content_type.starts_with("application/json") {
        match serde_json::from_slice(&body) {
            Ok(req) => req,
            Err(err) => {
                warn!(error = %err, "oauth_token_handler: malformed JSON token request");
                return token_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "malformed JSON token request",
                );
            }
        }
    } else {
        let basic_client_id = extract_basic_auth_client_id(&headers);
        let form_keys: Vec<String> = url::form_urlencoded::parse(&body)
            .map(|(k, _)| k.into_owned())
            .collect();
        match parse_form_token_request(&body, basic_client_id) {
            Ok(req) => req,
            Err(()) => {
                warn!(
                    content_type = %content_type,
                    has_auth_header = headers.contains_key(AUTHORIZATION),
                    form_keys = ?form_keys,
                    "oauth_token_handler: malformed form token request"
                );
                return token_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "malformed form token request",
                );
            }
        }
    };

    match guard.exchange_token(token_req) {
        Ok(resp_body) => {
            info!("oauth_token_handler: issued MCP Bearer JWT");
            let mut resp = (StatusCode::OK, Json(resp_body)).into_response();
            let h = resp.headers_mut();
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            h.insert(PRAGMA, HeaderValue::from_static("no-cache"));
            resp
        }
        Err(err) => {
            warn!(error = %err, "oauth_token_handler: exchange_token rejected");
            token_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "token exchange rejected",
            )
        }
    }
}

fn extract_basic_auth_client_id(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let encoded = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))?
        .trim();
    let decoded = BASE64_STANDARD.decode(encoded).ok()?;
    let decoded_str = String::from_utf8(decoded).ok()?;
    let (client_id, _) = decoded_str.split_once(':')?;
    let trimmed = client_id.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_form_token_request(
    body: &[u8],
    basic_client_id: Option<String>,
) -> Result<TokenRequest, ()> {
    let mut grant_type = None;
    let mut code = None;
    let mut client_id = None;
    let mut redirect_uri = None;
    let mut code_verifier = None;

    for (k, v) in url::form_urlencoded::parse(body) {
        match k.as_ref() {
            "grant_type" => grant_type = Some(v.into_owned()),
            "code" => code = Some(v.into_owned()),
            "client_id" => client_id = Some(v.into_owned()),
            "redirect_uri" => redirect_uri = Some(v.into_owned()),
            "code_verifier" => code_verifier = Some(v.into_owned()),
            _ => {}
        }
    }

    Ok(TokenRequest {
        grant_type: grant_type.ok_or(())?,
        code: code.ok_or(())?,
        client_id: client_id.or(basic_client_id).ok_or(())?,
        redirect_uri: redirect_uri.ok_or(())?,
        code_verifier: code_verifier.ok_or(())?,
    })
}

fn active_oauth_guard(state: &OAuthRouteState) -> Option<&Arc<SplitFlowAuthGuard>> {
    if state.gateway.config.auth_provider != AuthProviderKind::GitHubOAuth {
        return None;
    }
    state.oauth_guard.as_ref()
}

fn is_https_base_url(public_base_url: &str) -> bool {
    public_base_url
        .trim()
        .to_ascii_lowercase()
        .starts_with("https://")
}

fn build_session_cookie(public_base_url: &str, value: &str, max_age: u64) -> String {
    if is_https_base_url(public_base_url) {
        format!(
            "{HTTPS_SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={max_age}"
        )
    } else {
        format!(
            "{HTTP_SESSION_COOKIE_NAME}={value}; Path=/oauth; HttpOnly; SameSite=Lax; Max-Age={max_age}"
        )
    }
}

fn extract_session_cookie(headers: &HeaderMap, public_base_url: &str) -> Option<String> {
    let expected_name = if is_https_base_url(public_base_url) {
        HTTPS_SESSION_COOKIE_NAME
    } else {
        HTTP_SESSION_COOKIE_NAME
    };
    for header_val in headers.get_all(COOKIE) {
        let Ok(raw) = header_val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == expected_name && !v.trim().is_empty() {
                    return Some(v.trim().to_owned());
                }
            }
        }
    }
    None
}

fn error_html_response(status: StatusCode, message: &str) -> Response {
    let escaped = html_escape(message);
    let body = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>SplitFlow OAuth Error</title></head><body><p>{escaped}</p></body></html>"
    );
    let mut resp = (status, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CONSENT_CSP));
    h.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn token_error_response(status: StatusCode, error: &str, description: &str) -> Response {
    let mut resp = (
        status,
        Json(json!({
            "error": error,
            "error_description": description
        })),
    )
        .into_response();
    let h = resp.headers_mut();
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}
