use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, ORIGIN};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{json, Value};
use splitflow_auth::SplitFlowAuthGuard;
use splitflow_core::{SplitFlowError, SplitFlowResult};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use url::Url;

use crate::auth_middleware::mcp_security_middleware;
use crate::config::DaemonConfig;
use crate::oauth_routes::build_oauth_and_health_routes;
use crate::shutdown::{reclaim_active_jobs, HTTP_DRAIN_TIMEOUT};
use crate::state::{GatewayAdapters, GatewayState};
use crate::tools::SplitFlowMcpHandler;

/// RFC 9728 Protected Resource Metadata handler with canonical `resource` override (`DD-4`).
///
/// Ensures `"resource"` always equals `<public_base_url><mcp_path>` even when
/// `SPLITFLOW_MCP_PATH` is customized, failing closed with `500` if the adapter
/// returns a non-object JSON value.
async fn protected_resource_metadata_handler(State(state): State<Arc<GatewayState>>) -> Response {
    let mut meta = state
        .adapters
        .auth_guard
        .oauth_protected_resource_metadata(&state.config.public_base_url);

    let Some(map) = meta.as_object_mut() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "invalid_protected_resource_metadata" })),
        )
            .into_response();
    };

    map.insert(
        "resource".to_owned(),
        Value::String(state.config.canonical_resource_url()),
    );

    (StatusCode::OK, Json(meta)).into_response()
}

fn build_allowed_hosts(config: &DaemonConfig) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ];
    if let Ok(parsed) = Url::parse(&config.public_base_url) {
        if let Some(host_str) = parsed.host_str() {
            let host_owned = host_str.to_owned();
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(&host_owned)) {
                hosts.push(host_owned);
            }
            if let Some(port) = parsed.port() {
                let with_port = format!("{host_str}:{port}");
                if !hosts.iter().any(|h| h.eq_ignore_ascii_case(&with_port)) {
                    hosts.push(with_port);
                }
            }
        }
    }
    hosts
}

async fn http_access_log_middleware(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let origin = request
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let has_session_in = request.headers().contains_key("mcp-session-id");
    let response = next.run(request).await;
    let has_session_out = response.headers().contains_key("mcp-session-id");
    let resp_ct = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    info!(
        method = %method,
        path = %path,
        status = response.status().as_u16(),
        origin = ?origin,
        has_session_in,
        has_session_out,
        resp_ct = ?resp_ct,
        "http request"
    );
    response
}

/// Assemble the Axum router mounting:
/// - `GET /healthz` (unauthenticated)
/// - `GET /.well-known/oauth-protected-resource` (unauthenticated)
/// - `GET /.well-known/oauth-protected-resource{mcp_path}` (unauthenticated)
/// - `GET /.well-known/oauth-authorization-server` & `/oauth/{authorize,callback,token}` (when `oauth_guard` is `Some`)
/// - `{mcp_path}` backed by RMCP `StreamableHttpService` + `LocalSessionManager`,
///   protected by `mcp_security_middleware` (`Origin` -> Bearer `401` -> `Mcp-Session-Id`).
pub fn build_router_with_oauth(
    state: Arc<GatewayState>,
    oauth_guard: Option<Arc<SplitFlowAuthGuard>>,
    cancellation_token: CancellationToken,
) -> Router {
    let mcp_path = state.config.mcp_path.clone();
    let suffixed_metadata_path = format!("/.well-known/oauth-protected-resource{mcp_path}");

    let mut http_config = StreamableHttpServerConfig::default();
    http_config.cancellation_token = cancellation_token;
    http_config.legacy_session_mode = state.config.mcp_stateful_sessions;
    http_config.json_response = !state.config.mcp_stateful_sessions;
    http_config.sse_keep_alive = Some(Duration::from_secs(15));
    http_config.allowed_hosts = build_allowed_hosts(&state.config);
    http_config.allowed_origins.clear();

    let state_for_factory = Arc::clone(&state);
    let mcp_service = StreamableHttpService::new(
        move || Ok(SplitFlowMcpHandler::new(Arc::clone(&state_for_factory))),
        Arc::new(LocalSessionManager::default()),
        http_config,
    );

    let protected_mcp_router = Router::new()
        .route_service(&mcp_path, mcp_service)
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            mcp_security_middleware,
        ));

    let oauth_and_health = build_oauth_and_health_routes(Arc::clone(&state), oauth_guard);

    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata_handler),
        )
        .route(
            &suffixed_metadata_path,
            get(protected_resource_metadata_handler),
        )
        .with_state(state)
        .merge(oauth_and_health)
        .merge(protected_mcp_router)
        .layer(middleware::from_fn(http_access_log_middleware))
}

/// Backward-compatible Axum router constructor without OAuth HTTP endpoints (`DD-3`).
pub fn build_router(state: Arc<GatewayState>, cancellation_token: CancellationToken) -> Router {
    build_router_with_oauth(state, None, cancellation_token)
}

/// Run the Axum + RMCP Streamable HTTP + OAuth 2.1 gateway on `listener` until `shutdown` resolves,
/// then drain HTTP connections (bounded by 5s), reclaim active jobs, and execute `shutdown_hook` (`DD-3`).
pub async fn serve_gateway_with_oauth_and_shutdown<F>(
    listener: TcpListener,
    config: DaemonConfig,
    adapters: GatewayAdapters,
    oauth_guard: Option<Arc<SplitFlowAuthGuard>>,
    shutdown: F,
) -> SplitFlowResult<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let cancellation_token = CancellationToken::new();
    let state = Arc::new(GatewayState::new(config, adapters));
    let router = build_router_with_oauth(Arc::clone(&state), oauth_guard, cancellation_token.clone());

    let (shutdown_done_tx, shutdown_done_rx) = tokio::sync::oneshot::channel::<()>();
    let token_for_signal = cancellation_token.clone();
    let graceful_signal = async move {
        shutdown.await;
        token_for_signal.cancel();
        let _ = shutdown_done_tx.send(());
    };

    let server_future = axum::serve(listener, router)
        .with_graceful_shutdown(graceful_signal)
        .into_future();
    tokio::pin!(server_future);

    let serve_result = tokio::select! {
        res = &mut server_future => Some(res),
        _ = shutdown_done_rx => {
            match tokio::time::timeout(HTTP_DRAIN_TIMEOUT, &mut server_future).await {
                Ok(res) => Some(res),
                Err(_) => {
                    warn!(
                        timeout_secs = HTTP_DRAIN_TIMEOUT.as_secs(),
                        "HTTP drain timed out; proceeding with active-job reclamation"
                    );
                    None
                }
            }
        }
    };

    cancellation_token.cancel();
    reclaim_active_jobs(&state).await;

    if let Some(Err(io_err)) = serve_result {
        return Err(SplitFlowError::Io(io_err));
    }

    Ok(())
}
