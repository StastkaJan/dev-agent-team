//! dat-mcp: host-side MCP gateway (spec docs/superpowers/specs/2026-10-26-mcp-gateway-design.md).

pub mod agent_api;
pub mod audit;
pub mod cap;
pub mod grants;
pub mod limits;
pub mod oauth;
pub mod state;
pub mod upstream;

use std::net::SocketAddr;
use std::sync::Arc;

/// Serve the agent listener on `agent_addr`. The host listener on `host_addr` gets its
/// routes in Task 7; until then it answers 404.
pub async fn serve(state: Arc<state::State>, agent_addr: SocketAddr, host_addr: SocketAddr) -> anyhow::Result<()> {
    let agent = tokio::net::TcpListener::bind(agent_addr).await?;
    let host = tokio::net::TcpListener::bind(host_addr).await?;
    let a = axum::serve(agent, agent_api::router(state));
    let h = axum::serve(host, axum::Router::new());
    tokio::try_join!(async { a.await }, async { h.await })?;
    Ok(())
}
