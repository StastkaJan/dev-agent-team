//! dat-mcp: host-side MCP gateway (spec docs/superpowers/specs/2026-10-26-mcp-gateway-design.md).

pub mod agent_api;
pub mod audit;
pub mod cap;
pub mod forward;
pub mod grants;
pub mod host_api;
pub mod limits;
pub mod oauth;
pub mod state;
pub mod upstream;

use std::net::SocketAddr;
use std::sync::Arc;

/// Serve the agent listener on `agent_addr` and the host listener on `host_addr`, and probe
/// every upstream once a minute so `/healthz` and recovery after an outage stay current.
pub async fn serve(state: Arc<state::State>, agent_addr: SocketAddr, host_addr: SocketAddr) -> anyhow::Result<()> {
    let probe = state.clone();
    tokio::spawn(async move {
        loop {
            let ups: Vec<_> = probe.upstreams.read().unwrap().values().cloned().collect();
            for u in ups { u.probe().await; }
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        }
    });
    let agent = tokio::net::TcpListener::bind(agent_addr).await?;
    let host = tokio::net::TcpListener::bind(host_addr).await?;
    let a = axum::serve(agent, agent_api::router(state.clone()));
    let h = axum::serve(host, host_api::router(state));
    tokio::try_join!(async { a.await }, async { h.await })?;
    Ok(())
}
