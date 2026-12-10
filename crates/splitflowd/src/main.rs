use std::env;
use std::net::IpAddr;

use splitflow_core::{SplitFlowError, SplitFlowResult};
use tracing::info;

/// Enforce SplitFlow's loopback-only security rule:
/// Even when exposed via Tailscale Funnel or Cloudflare Tunnel, the local daemon
/// must bind exclusively to `127.0.0.1` or `::1` to prevent LAN lateral scanning.
fn validate_loopback_host(host: &str) -> SplitFlowResult<IpAddr> {
    let ip: IpAddr = host
        .parse()
        .map_err(|_| SplitFlowError::NonLoopbackBindForbidden(host.to_string()))?;

    if !ip.is_loopback() {
        return Err(SplitFlowError::NonLoopbackBindForbidden(host.to_string()));
    }
    Ok(ip)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "splitflowd=info,splitflow_core=info".into()),
        )
        .init();

    let host = env::var("SPLITFLOW_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = env::var("SPLITFLOW_PORT")
        .unwrap_or_else(|_| "8765".into())
        .parse()
        .unwrap_or(8765);
    let mcp_path = env::var("SPLITFLOW_MCP_PATH").unwrap_or_else(|_| "/mcp".into());
    let ingress_mode = env::var("SPLITFLOW_INGRESS_MODE").unwrap_or_else(|_| "tailscale".into());

    let loopback_ip = validate_loopback_host(&host)?;

    info!(
        bind_addr = %format!("{loopback_ip}:{port}"),
        mcp_path = %mcp_path,
        ingress_mode = %ingress_mode,
        "splitflowd bootstrap initialized (Phase 0 contract skeleton ready; awaiting Phase 1 axum/rmcp transport)"
    );

    tokio::signal::ctrl_c().await?;
    info!("received shutdown signal, exiting splitflowd cleanly");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_ipv4_and_ipv6_loopback() {
        assert!(validate_loopback_host("127.0.0.1").is_ok());
        assert!(validate_loopback_host("::1").is_ok());
    }

    #[test]
    fn rejects_wildcard_and_lan_bindings() {
        assert!(validate_loopback_host("0.0.0.0").is_err());
        assert!(validate_loopback_host("::").is_err());
        assert!(validate_loopback_host("192.168.1.10").is_err());
    }
}
