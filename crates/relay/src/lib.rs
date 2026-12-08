//! dat-relay: a WebSocket forwarder that only ever sees Noise ciphertext.
//!
//! Endpoints (plain WS; TLS comes from a reverse proxy). Each has a role-neutral path and the
//! phone-era path it aliases; both reach the same code, and the old paths stay:
//! - `GET /v1/room` (old: `/v1/host`): the room owner's control socket. The header
//!   `X-Dat-Relay-Secret` carries the owner's secret (32 random bytes, base64url; never in the
//!   path, proxies log paths); the room is the first 16 bytes of its SHA-256, base64url. One per
//!   room; a newer one replaces the older, which is closed with 4409.
//! - `GET /v1/dial/<room>` (old: `/v1/phone/<room>`): a dialer. The relay tells the owner
//!   `{"incoming":"<id>"}` on the control socket and waits for the owner's data socket.
//! - `GET /v1/room/<id>` (old: `/v1/host/<id>`, same header): the owner's data socket for that
//!   dialer. Binary messages are forwarded both ways untouched.
//!
//! Who may own a room is `Limits::admission`:
//! - `Open`: anyone (a self-hosted relay without a list).
//! - `Rooms`: only the listed rooms may register (else 4403; an owner data socket for an unlisted
//!   room gets 4403 too), and dialers for other rooms get 4404. Reloading the list
//!   (`AllowList::set`) closes every socket of a room it no longer lists at once: the owner's
//!   sockets with 4403, its dialers with 4404.
//! - `Tokens` (the hosted relay): an owner's control socket needs `Authorization: Bearer <org
//!   token>` in the org service's snapshot (4411 when missing, unknown or expired; 4412 while the
//!   relay has no snapshot fetched within the last 10 minutes); its data sockets need that same
//!   token while it stays valid (4411), whatever the snapshot's age. A snapshot without the
//!   token, or its expiry, closes the room's owner sockets with 4411 and its dialers with 4404.
//!   A room is taken over only by a token of the same org (else 4409). Dialers need no token.
//!   Tokens are compared by SHA-256 and never stored or logged. The owner token's quotas (spec
//!   §7.3) cap its rooms and its org's (4402), a room's dialers, waiting or spliced, and its
//!   dials per source IP (4429); an admitted owner's sockets count against its token, not its IP.
//!
//! Every pair of a room shares the room's token bucket (the owner token's rate in `Tokens` mode,
//! else `Limits::room_rate`): the relay reads the faster leg more slowly. A self-hosted room over
//! `Limits::room_bytes_per_day` closes its pairs (4429 to the dialer, 4402 to the owner) and
//! takes no dialer (4429) until UTC midnight.
//!
//! Every client is untrusted: memory per connection is bounded by the message cap, every wait
//! has a timeout, nothing here parses a binary frame, and payloads are never logged.
use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use futures_util::future::try_join_all;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Notify, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

mod admission;
pub mod hosted;
mod quota;
pub mod usage;
pub use admission::{parse_rooms, Admission, AllowList, Pass, Refused, Tokens};
pub use dat_org::clock::{system_clock, Clock};
pub use hosted::{run_tokens, TokensConfig};
pub use quota::{parse_positive_size, parse_rate, parse_size, Rate};
use quota::{Bucket, Charge, Daily, DayBytes, DialGuard, DialRates};

mod control;
mod dial;
mod splice;
mod state;
mod upgrade;
use control::*;
use dial::*;
pub use splice::*;
use state::*;
pub use upgrade::*;

/// One Noise message (copy of dat-remote's `wire::MAX_NOISE`, kept here so the relay stays tiny).
pub const MAX_NOISE: usize = 65535;

pub const CLOSE_UNSUPPORTED: u16 = 1003;
pub const CLOSE_POLICY: u16 = 1008;
pub const CLOSE_BAD_ROOM: u16 = 4400;
pub const CLOSE_FORBIDDEN: u16 = 4403;
pub const CLOSE_OFFLINE: u16 = 4404;
pub const CLOSE_TIMEOUT: u16 = 4408;
pub const CLOSE_REPLACED: u16 = 4409;
pub const CLOSE_BUSY: u16 = 4429;
/// A token quota refused the owner (spec §7.3).
pub const CLOSE_QUOTA: u16 = 4402;
/// The owner's org token is missing, unknown, expired or revoked.
pub const CLOSE_TOKEN: u16 = 4411;
/// The hosted relay can't admit new rooms: no fresh snapshot from the org service.
pub const CLOSE_ADMISSION: u16 = 4412;

/// The WebSocket upgrade must finish within this.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upgrades in progress at once, across all clients.
const MAX_UPGRADES: usize = 256;
/// Upgrades in progress at once from one TCP peer (not applied behind a proxy, where every
/// peer is the proxy).
const MAX_UPGRADES_PER_IP: usize = 4;
/// A single send to a peer that stopped reading fails after this.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// A close frame gets this long to be sent, and the peer this long to answer it.
const CLOSE_TIMEOUT_EACH: Duration = Duration::from_secs(2);
/// What a phone may send before the host's data socket arrives, at most.
const MAX_EARLY_MSGS: usize = 4;
const MAX_EARLY_BYTES: usize = 16 * 1024;
/// Room events queued toward one host control socket.
const CONTROL_QUEUE: usize = 16;

#[derive(Clone)]
pub struct Limits {
    /// Rooms (hosts with a control socket) at once.
    pub max_rooms: usize,
    /// Phones waiting for the host to dial in, per room.
    pub max_pending: usize,
    /// Open sockets per client IP.
    pub max_per_ip: usize,
    /// How long a phone waits for the host's data socket.
    pub splice_timeout: Duration,
    /// A spliced pair with no traffic either way for this long is closed.
    pub idle: Duration,
    /// Take the client IP from the last `X-Forwarded-For` entry (only behind a reverse proxy).
    pub trust_forwarded: bool,
    /// Who may own a room (was `allow: Option<AllowList>`).
    pub admission: Admission,
    /// Self-hosted: each room's token bucket (`--room-rate`). `Tokens` mode uses the owner
    /// token's quotas instead.
    pub room_rate: Option<Rate>,
    /// Self-hosted: each room's bytes per UTC day (`--room-bytes-per-day`).
    pub room_bytes_per_day: Option<u64>,
    /// Unix seconds; it decides the UTC day of the daily cap.
    pub clock: Clock,
}

/// By hand: the clock can't print itself (decision 18).
impl std::fmt::Debug for Limits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limits")
            .field("max_rooms", &self.max_rooms)
            .field("max_pending", &self.max_pending)
            .field("max_per_ip", &self.max_per_ip)
            .field("splice_timeout", &self.splice_timeout)
            .field("idle", &self.idle)
            .field("trust_forwarded", &self.trust_forwarded)
            .field("admission", &self.admission)
            .field("room_rate", &self.room_rate)
            .field("room_bytes_per_day", &self.room_bytes_per_day)
            .field("clock", &format_args!("<clock>"))
            .finish()
    }
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_rooms: 1000,
            max_pending: 8,
            max_per_ip: 32,
            splice_timeout: Duration::from_secs(10),
            idle: Duration::from_secs(180),
            trust_forwarded: false,
            admission: Admission::Open,
            room_rate: None,
            room_bytes_per_day: None,
            clock: system_clock(),
        }
    }
}

/// Serve on the listeners until the future is dropped (accept errors are retried).
pub async fn run(listeners: Vec<TcpListener>, limits: Limits) -> Result<()> {
    match &limits.admission {
        Admission::Open => eprintln!("open relay: any host may register a room (use --allow-room)"),
        Admission::Rooms(_) => {}
        Admission::Tokens(_) => eprintln!("hosted relay: a room's owner needs an org token"),
    }
    let tokens = match &limits.admission {
        Admission::Tokens(t) => Some(t.clone()),
        _ => None,
    };
    let state = Arc::new(State::new(limits));
    // Expiry is enforced locally, without a new snapshot (spec §7.4).
    let sweeper = async move {
        let Some(t) = tokens else {
            return std::future::pending::<Result<()>>().await;
        };
        loop {
            tokio::time::sleep(t.sweep_every()).await;
            t.sweep();
        }
    };
    // The accept loops are futures, not tasks, so dropping `run` drops every connection too.
    tokio::try_join!(
        try_join_all(listeners.into_iter().map(|l| accept_loop(l, state.clone()))),
        sweeper
    )?;
    Ok(())
}

async fn accept_loop(listener: TcpListener, state: Arc<State>) -> Result<()> {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    conns.spawn(connection(state.clone(), stream, peer));
                }
                // Out of file descriptors and the like: back off instead of spinning.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

#[cfg(test)]
mod tests;
