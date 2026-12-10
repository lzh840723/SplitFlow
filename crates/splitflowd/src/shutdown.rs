use std::future::{Future, IntoFuture};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use splitflow_core::{SplitFlowError, SplitFlowResult};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::DaemonConfig;
use crate::mcp_router::build_router;
use crate::state::{GatewayAdapters, GatewayState};

/// Bounded HTTP drain timeout before forcing active-job reclamation (`DD-5`).
pub const HTTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Optional lifecycle hook invoked after HTTP drain and active-job reclamation (`DD-5`).
#[async_trait]
pub trait ShutdownHook: Send + Sync {
    async fn on_shutdown(&self) -> SplitFlowResult<()>;
}

/// Await `SIGINT` (`Ctrl+C`) or `SIGTERM` (Unix) to trigger graceful shutdown.
pub async fn os_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                warn!(error = %err, "failed to install SIGTERM handler; falling back to SIGINT only");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("received SIGINT; initiating graceful splitflowd shutdown");
        }
        _ = terminate => {
            info!("received SIGTERM; initiating graceful splitflowd shutdown");
        }
    }
}

/// Snapshot and clear `state.active_jobs`, stop each active job with `"daemon_shutdown"`,
/// and invoke the optional `ShutdownHook`.
pub async fn reclaim_active_jobs(state: &GatewayState) {
    let job_ids = state.drain_active_jobs();
    for job_id in job_ids {
        match state
            .adapters
            .job_supervisor
            .stop(&job_id, "daemon_shutdown")
            .await
        {
            Ok(snapshot) => {
                info!(job_id = %job_id, status = ?snapshot.status, "reclaimed active job on shutdown");
            }
            Err(SplitFlowError::JobNotFound(_)) => {
                info!(job_id = %job_id, "active job already exited before shutdown reclamation");
            }
            Err(err) => {
                warn!(job_id = %job_id, error = %err, "failed to stop active job during shutdown");
            }
        }
    }

    if let Some(hook) = &state.adapters.shutdown_hook {
        if let Err(err) = hook.on_shutdown().await {
            warn!(error = %err, "shutdown hook returned an error");
        }
    }
}

/// Run the Axum + RMCP Streamable HTTP gateway on `listener` until `shutdown` resolves,
/// then drain HTTP connections (bounded by 5s), reclaim active jobs, and execute `shutdown_hook`.
pub async fn serve_gateway_with_shutdown<F>(
    listener: TcpListener,
    config: DaemonConfig,
    adapters: GatewayAdapters,
    shutdown: F,
) -> SplitFlowResult<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let cancellation_token = CancellationToken::new();
    let state = Arc::new(GatewayState::new(config, adapters));
    let router = build_router(Arc::clone(&state), cancellation_token.clone());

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
            // Shutdown signal triggered; bound remaining HTTP drain by HTTP_DRAIN_TIMEOUT.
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
