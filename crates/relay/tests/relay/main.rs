//! In-process tests of dat-relay with raw tokio-tungstenite clients.
//!
//! Nothing here sleeps to wait for the server: a control socket is registered once its first
//! Ping arrives, a pending phone once the host was offered its id.
#[path = "../common/mod.rs"]
mod common;

use common::*;
use dat_org::clock::TestClock;
use dat_relay::{Limits, Rate};
use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

mod allow_list;
mod caps;
mod quota;
mod splice;

/// An owner control socket on the new path, once registered.
async fn owner(addr: SocketAddr, n: u8) -> Client {
    let mut ws = dial_host(addr, "/v1/room", n).await;
    match next_msg(&mut ws).await {
        Message::Ping(_) => ws,
        m => panic!("expected the registration ping, got {m:?}"),
    }
}
