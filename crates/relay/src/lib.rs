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

type Ws = WebSocketStream<TcpStream>;

/// What a data socket hands to the phone task waiting for it. Holding the guard keeps the
/// host's slot (its IP's, or its token's) for as long as the pair lives.
struct Handoff {
    ws: Ws,
    _guard: Guard,
    /// `Tokens` mode: the token the data socket presented, the room's owner token when it came.
    /// The pair belongs to it (its revocation ends the pair, its usage counts the pair), not to
    /// the token the dialer was announced under: after a same-org takeover (a rotation) the new
    /// token's data socket carries the pair. Pairs spliced before a takeover stay with the old
    /// token, whose data socket carries them.
    pass: Option<Pass>,
}

/// An open socket's slot: per client IP, or, for an admitted owner in `Tokens` mode, per token
/// (decision 8). Only held, never read: dropping it gives the slot back.
enum Guard {
    Ip { _slot: IpGuard },
    Token { _slot: TokenGuard },
}

struct Room {
    gen: u64,
    /// Dropping this sender tells the control task it was replaced.
    control: mpsc::Sender<String>,
    pending: HashMap<String, oneshot::Sender<Handoff>>,
    /// The owner's token in `Tokens` mode.
    pass: Option<Pass>,
    /// What outlives this registration: the room's reservations (`State::per_room`).
    shared: Arc<PerRoom>,
}

/// Index of the live `PerRoom`s by room id.
type PerRooms = Arc<Mutex<HashMap<String, Weak<PerRoom>>>>;

/// A room's state that outlives one owner registration: it lives while the room is registered
/// or any of its dialers' tasks runs, so a takeover or a reconnect of the owner finds the pairs
/// that are still open (decision 6). Keyed by room id in `State::per_room`.
struct PerRoom {
    room: String,
    /// Dialers admitted and not yet ended, waiting, handed off or spliced (decision 6).
    reserved: AtomicUsize,
    /// The token bucket every pair of the room shares (decision 9), made by the registration
    /// that created this `PerRoom` and kept by a takeover or a reconnect.
    bucket: Option<Arc<Bucket>>,
    /// Woken when a pair of the room goes over the daily cap: the others close too.
    capped: Arc<Notify>,
    /// `Tokens` mode: (token id, org) of the room's latest owner. The room counts against both
    /// quotas while this lives, registered or not: a room whose control socket ended still
    /// holds its pairs, and so its bucket.
    owner: Mutex<Option<(String, String)>>,
    index: PerRooms,
}

impl Drop for PerRoom {
    fn drop(&mut self) {
        let mut index = locked(&self.index);
        // A newer entry for the room (one registered after this one died) stays.
        if index.get(&self.room).is_some_and(|w| w.strong_count() == 0) {
            index.remove(&self.room);
        }
    }
}

/// One dialer's place in its room's `reserved` count, from admission to the end of its task.
struct SpliceSlot(Arc<PerRoom>);

impl SpliceSlot {
    fn new(shared: &Arc<PerRoom>) -> SpliceSlot {
        shared.reserved.fetch_add(1, Ordering::Relaxed);
        SpliceSlot(shared.clone())
    }
}

impl Drop for SpliceSlot {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::Relaxed);
    }
}

struct State {
    limits: Limits,
    rooms: Mutex<HashMap<String, Room>>,
    ips: Mutex<HashMap<IpAddr, usize>>,
    /// Upgrades in progress per TCP peer.
    upgrading: Mutex<HashMap<IpAddr, usize>>,
    gen: AtomicU64,
    upgrades: Arc<Semaphore>,
    /// Open sockets per owner token id (decision 8).
    tokens_open: Mutex<HashMap<String, usize>>,
    /// Dials per room and source IP (decision 7).
    dials: Arc<Mutex<DialRates>>,
    /// Each room's `PerRoom` while anything holds it.
    per_room: PerRooms,
    /// Self-hosted: each room's bytes today (decision 10); outlives the rooms.
    day_bytes: DayBytes,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A slot in one of the per-IP counts; dropping it gives the slot back.
struct IpGuard {
    state: Arc<State>,
    ip: IpAddr,
    upgrade: bool,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut ips = locked(self.state.count(self.upgrade));
        if let Some(n) = ips.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                ips.remove(&self.ip);
            }
        }
    }
}

/// A slot in a token's open-socket count; dropping it gives the slot back.
struct TokenGuard {
    state: Arc<State>,
    id: String,
}

impl Drop for TokenGuard {
    fn drop(&mut self) {
        let mut open = locked(&self.state.tokens_open);
        if let Some(n) = open.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.id);
            }
        }
    }
}

/// The most sockets a token's owner may hold open (decision 8): every room it may own, each with
/// its control socket, its waiting dialers' and its spliced pairs' data sockets.
fn token_cap(pass: &Pass, max_pending: usize) -> usize {
    let q = &pass.quotas;
    (q.rooms_per_token as usize).saturating_mul(
        1usize
            .saturating_add(max_pending)
            .saturating_add(q.splices_per_room as usize),
    )
}

/// The reason sent with an owner-side close code.
fn reason_of(code: u16) -> &'static str {
    match code {
        CLOSE_TOKEN => admission::TOKEN_REASON,
        _ => "room not allowed",
    }
}

/// The log line for a room that `State::dropped` ended.
fn dropped_why(code: u16) -> &'static str {
    match code {
        CLOSE_TOKEN => "token no longer valid",
        _ => "room dropped by reload",
    }
}

impl State {
    fn new(limits: Limits) -> State {
        State {
            limits,
            rooms: Mutex::new(HashMap::new()),
            ips: Mutex::new(HashMap::new()),
            upgrading: Mutex::new(HashMap::new()),
            gen: AtomicU64::new(0),
            upgrades: Arc::new(Semaphore::new(MAX_UPGRADES)),
            tokens_open: Mutex::new(HashMap::new()),
            dials: Arc::default(),
            per_room: Arc::default(),
            day_bytes: Arc::default(),
        }
    }

    /// `room`'s live `PerRoom` (with its own bucket), or a fresh one with `bucket`.
    fn per_room(&self, room: &str, bucket: Option<Bucket>) -> Arc<PerRoom> {
        let mut index = locked(&self.per_room);
        if let Some(p) = index.get(room).and_then(Weak::upgrade) {
            return p;
        }
        let p = Arc::new(PerRoom {
            room: room.to_string(),
            reserved: AtomicUsize::new(0),
            bucket: bucket.map(Arc::new),
            capped: Arc::default(),
            owner: Mutex::new(None),
            index: self.per_room.clone(),
        });
        index.insert(room.to_string(), Arc::downgrade(&p));
        p
    }

    /// Every live `PerRoom` but `room`'s (its own entry, a takeover or a reconnect, never counts
    /// against its quotas). Returned, not inspected under the index lock: dropping the last
    /// holder of one locks the index.
    fn live_rooms(&self, room: &str) -> Vec<Arc<PerRoom>> {
        locked(&self.per_room)
            .iter()
            .filter(|(id, _)| id.as_str() != room)
            .filter_map(|(_, w)| w.upgrade())
            .collect()
    }

    /// Self-hosted: `room`'s daily byte cap, if one is set (never in `Tokens` mode).
    fn daily(&self, room: &str) -> Option<Daily> {
        if matches!(self.limits.admission, Admission::Tokens(_)) {
            return None;
        }
        let cap = self.limits.room_bytes_per_day?;
        Some(Daily::new(
            self.day_bytes.clone(),
            room,
            cap,
            self.limits.clock.clone(),
        ))
    }

    /// Whether the allow-list lets hosts register `room` (always outside `Rooms` mode).
    fn allowed(&self, room: &str) -> bool {
        match &self.limits.admission {
            Admission::Rooms(list) => list.allows(room),
            _ => true,
        }
    }

    /// Resolves with the owner-side close code once `room` (with `pass`) may no longer be
    /// served: 4403 when an allow-list reload dropped it, 4411 when `pass` is no longer valid;
    /// never in `Open` mode.
    /// It checks before it waits, and that order matters: a socket that starts after the
    /// reload (a handoff that landed just before it) is stopped on its first poll.
    /// Each socket decides on its own poll, so a quick drop-and-restore may drop some of the
    /// room's sockets and not others.
    async fn dropped(&self, room: &str, pass: Option<&Pass>) -> u16 {
        // Each arm subscribes before its check: a change right after the check still wakes it.
        match (&self.limits.admission, pass) {
            (Admission::Rooms(list), _) => {
                let mut rx = list.subscribe();
                loop {
                    if !list.allows(room) {
                        return CLOSE_FORBIDDEN;
                    }
                    if rx.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
            (Admission::Tokens(t), Some(p)) => {
                let mut rx = t.subscribe();
                loop {
                    if !t.valid(p) {
                        return CLOSE_TOKEN;
                    }
                    if rx.changed().await.is_err() {
                        return std::future::pending().await;
                    }
                }
            }
            _ => std::future::pending().await,
        }
    }

    fn count(&self, upgrade: bool) -> &Mutex<HashMap<IpAddr, usize>> {
        if upgrade {
            &self.upgrading
        } else {
            &self.ips
        }
    }

    /// An open-socket slot for `ip`.
    fn ip_slot(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        self.slot(ip, false, self.limits.max_per_ip)
    }

    /// An upgrade-in-progress slot for the TCP peer `ip`.
    fn upgrade_slot(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        self.slot(ip, true, MAX_UPGRADES_PER_IP)
    }

    /// A socket slot for token `id`, under decision 8's cap.
    fn token_slot(self: &Arc<Self>, id: &str, cap: usize) -> Option<TokenGuard> {
        let mut open = locked(&self.tokens_open);
        let n = open.entry(id.to_string()).or_insert(0);
        if *n >= cap {
            if *n == 0 {
                open.remove(id);
            }
            return None;
        }
        *n += 1;
        Some(TokenGuard {
            state: self.clone(),
            id: id.to_string(),
        })
    }

    fn slot(self: &Arc<Self>, ip: IpAddr, upgrade: bool, cap: usize) -> Option<IpGuard> {
        let ip = ip_key(ip);
        let mut ips = locked(self.count(upgrade));
        let n = ips.entry(ip).or_insert(0);
        if *n >= cap {
            return None;
        }
        *n += 1;
        Some(IpGuard {
            state: self.clone(),
            ip,
            upgrade,
        })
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

enum Route {
    Control(String),
    Phone(String),
    Data(String, String),
    /// A well-formed path whose secret, room or connection id isn't the right base64url.
    BadId,
}

fn is_b64url(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

fn valid_id(s: &str) -> bool {
    s.len() == 22 && s.bytes().all(is_b64url)
}

/// The room a host secret (32 random bytes, base64url, 43 chars) owns: the first 16 bytes of
/// its SHA-256, base64url. None when it isn't a well-formed secret.
pub fn room_of_secret(secret: &str) -> Option<String> {
    if secret.len() != 43 || !secret.bytes().all(is_b64url) {
        return None;
    }
    let bytes = B64.decode(secret).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Some(B64.encode(&Sha256::digest(&bytes)[..16]))
}

/// Header carrying the host secret (never the path: proxies log request lines).
pub const SECRET_HEADER: &str = "x-dat-relay-secret";

/// None for a path that isn't one of ours at all. `secret` is the secret header's value.
fn route(path: &str, secret: Option<&str>) -> Option<Route> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let room = secret.and_then(room_of_secret);
    Some(match parts.as_slice() {
        // Each role-neutral path aliases the phone-era one.
        ["v1", "host"] | ["v1", "room"] => match room {
            Some(room) => Route::Control(room),
            None => Route::BadId,
        },
        ["v1", "phone", r] | ["v1", "dial", r] if valid_id(r) => Route::Phone(r.to_string()),
        // Anything that isn't a live connection id (a secret-like segment included) simply
        // finds nothing: 4404.
        ["v1", "host", id] | ["v1", "room", id] => match room {
            Some(room) => Route::Data(room, id.to_string()),
            None => Route::BadId,
        },
        ["v1", "phone" | "dial", _] => Route::BadId,
        _ => return None,
    })
}

/// The client IP in the last `X-Forwarded-For` entry (the one our proxy appended).
fn forwarded_ip(h: &str) -> Option<IpAddr> {
    h.rsplit(',').next()?.trim().parse().ok()
}

/// What a per-IP slot is counted on: IPv4-mapped IPv6 is the IPv4 address, and an IPv6 client
/// is its /64 (one subscriber can use any address in it).
fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let mut o = v6.octets();
                o[8..].fill(0);
                IpAddr::V6(o.into())
            }
        },
    }
}

fn config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_NOISE + 1))
        .max_frame_size(Some(MAX_NOISE + 1))
}

fn log(room: &str, event: &str) {
    // A room id is a capability: only a prefix is ever logged.
    eprintln!("room {} {event}", &room[..room.len().min(6)]);
}

/// What the upgrade callback saw: the route, the forwarded client IP and the
/// `Authorization` value (an owner's bearer token; kept only until it is checked).
type Found = Arc<Mutex<Option<(Route, Option<IpAddr>, Option<String>)>>>;

#[allow(clippy::result_large_err)]
async fn connection(state: Arc<State>, stream: TcpStream, peer: SocketAddr) {
    // Before the upgrade the per-IP slots are keyed by the TCP peer, unless a proxy fronts us
    // (then every peer is the proxy: no upgrade cap, and the open-socket slot is taken after
    // the upgrade). Refusals here just drop the TCP connection: there is no WS to close yet.
    let (pre_slot, upgrading) = if state.limits.trust_forwarded {
        (None, None)
    } else {
        let Some(open) = state.ip_slot(peer.ip()) else {
            return;
        };
        let Some(up) = state.upgrade_slot(peer.ip()) else {
            return;
        };
        (Some(open), Some(up))
    };
    let Ok(permit) = state.upgrades.clone().try_acquire_owned() else {
        return;
    };
    let found: Found = Arc::new(Mutex::new(None));
    let slot = found.clone();
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let secret = req
            .headers()
            .get(SECRET_HEADER)
            .and_then(|v| v.to_str().ok());
        match route(req.uri().path(), secret) {
            Some(r) => {
                let fwd = req
                    .headers()
                    .get_all("x-forwarded-for")
                    .iter()
                    .next_back()
                    .and_then(|v| v.to_str().ok())
                    .and_then(forwarded_ip);
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                *locked(&slot) = Some((r, fwd, auth));
                Ok(resp)
            }
            None => {
                let mut r = ErrorResponse::new(Some("not found".into()));
                *r.status_mut() = StatusCode::NOT_FOUND;
                Err(r)
            }
        }
    };
    let up = tokio::time::timeout(
        UPGRADE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config())),
    )
    .await;
    drop((permit, upgrading));
    let Ok(Ok(ws)) = up else { return };
    let Some((route, fwd, auth)) = locked(&found).take() else {
        return;
    };
    let client = if state.limits.trust_forwarded {
        fwd.unwrap_or(peer.ip())
    } else {
        peer.ip()
    };
    if let (Admission::Tokens(t), Route::Control(_) | Route::Data(..)) =
        (&state.limits.admission, &route)
    {
        let t = t.clone();
        return hosted_owner(state, ws, route, t, auth, pre_slot, client).await;
    }
    let guard = match pre_slot {
        Some(g) => g,
        None => match state.ip_slot(client) {
            Some(g) => g,
            None => return close(ws, CLOSE_BUSY, "busy").await,
        },
    };
    match route {
        Route::BadId => close(ws, CLOSE_BAD_ROOM, "bad room").await,
        Route::Control(room) if !state.allowed(&room) => {
            log(&room, "refused: room not allowed");
            close(ws, CLOSE_FORBIDDEN, "room not allowed").await
        }
        Route::Control(room) => control(state, ws, room, Guard::Ip { _slot: guard }, None).await,
        // As if offline: a phone learns nothing about which rooms are allowed.
        Route::Phone(room) if !state.allowed(&room) => {
            close(ws, CLOSE_OFFLINE, "host offline").await
        }
        Route::Phone(room) => phone(state, ws, room, guard, ip_key(client)).await,
        Route::Data(room, _) if !state.allowed(&room) => {
            close(ws, CLOSE_FORBIDDEN, "room not allowed").await
        }
        Route::Data(room, id) => {
            let tx = locked(&state.rooms)
                .get_mut(&room)
                .and_then(|r| r.pending.remove(&id));
            // A reload since the lookup above may have removed the entry or the waiting dialer:
            // check again before choosing the code.
            match tx {
                None if !state.allowed(&room) => {
                    close(ws, CLOSE_FORBIDDEN, "room not allowed").await
                }
                None => close(ws, CLOSE_OFFLINE, "unknown connection").await,
                Some(tx) => {
                    let handoff = Handoff {
                        ws,
                        _guard: Guard::Ip { _slot: guard },
                        pass: None,
                    };
                    if let Err(h) = tx.send(handoff) {
                        if state.allowed(&room) {
                            close(h.ws, CLOSE_OFFLINE, "phone gone").await;
                        } else {
                            close(h.ws, CLOSE_FORBIDDEN, "room not allowed").await;
                        }
                    }
                }
            }
        }
    }
}

/// An owner socket (control or data) of a `Tokens`-mode relay. Admitted, it counts against its
/// token, not its IP (decision 8): it takes a token slot and gives back the slot taken before
/// the upgrade (behind a proxy no IP slot is taken). Refused, it holds an IP slot while it is
/// closed, as any unauthenticated socket.
async fn hosted_owner(
    state: Arc<State>,
    ws: Ws,
    route: Route,
    t: Tokens,
    auth: Option<String>,
    pre_slot: Option<IpGuard>,
    client: IpAddr,
) {
    let max_pending = state.limits.max_pending;
    match route {
        Route::Control(room) => {
            let pass = match t.admit_fresh(auth.as_deref()).await {
                Ok(p) => p,
                Err(r) => return refuse_unslotted(&state, ws, pre_slot, client, &room, r).await,
            };
            let Some(slot) = state.token_slot(&pass.id, token_cap(&pass, max_pending)) else {
                return refuse_unslotted(&state, ws, pre_slot, client, &room, TOKEN_BUSY).await;
            };
            drop(pre_slot);
            control(state, ws, room, Guard::Token { _slot: slot }, Some(pass)).await
        }
        Route::Data(room, id) => {
            // Ok(None): no such room; Ok(Some((slot, None, _))): an admitted owner socket for no
            // waiting dialer; Err: the owner's token doesn't hold the room, or its sockets are
            // at the cap (the entry is kept for a data socket that gets a slot).
            let found = {
                let mut rooms = locked(&state.rooms);
                match rooms.get_mut(&room) {
                    None => Ok(None),
                    Some(r) => match &r.pass {
                        None => Err(Refused {
                            code: CLOSE_TOKEN,
                            reason: admission::TOKEN_REASON,
                        }),
                        Some(p) => t
                            .check_data(auth.as_deref(), p)
                            .and_then(|()| {
                                state
                                    .token_slot(&p.id, token_cap(p, max_pending))
                                    .ok_or(TOKEN_BUSY)
                            })
                            .map(|slot| Some((slot, r.pending.remove(&id), p.clone()))),
                    },
                }
            };
            match found {
                Err(r) => refuse_unslotted(&state, ws, pre_slot, client, &room, r).await,
                Ok(None) => {
                    let Some(_ip) = pre_slot.or_else(|| state.ip_slot(client)) else {
                        return close(ws, CLOSE_BUSY, "busy").await;
                    };
                    close(ws, CLOSE_OFFLINE, "unknown connection").await
                }
                Ok(Some((slot, tx, pass))) => {
                    drop(pre_slot);
                    let Some(tx) = tx else {
                        return close(ws, CLOSE_OFFLINE, "unknown connection").await;
                    };
                    let handoff = Handoff {
                        ws,
                        _guard: Guard::Token { _slot: slot },
                        pass: Some(pass),
                    };
                    if let Err(h) = tx.send(handoff) {
                        if h.pass.as_ref().is_some_and(|p| t.valid(p)) {
                            close(h.ws, CLOSE_OFFLINE, "phone gone").await;
                        } else {
                            close(h.ws, CLOSE_TOKEN, reason_of(CLOSE_TOKEN)).await;
                        }
                    }
                }
            }
        }
        // `connection` routes only owner sockets here.
        Route::Phone(_) | Route::BadId => close(ws, CLOSE_BAD_ROOM, "bad room").await,
    }
}

/// A token's owner already holds all the sockets its rooms may need (decision 8).
const TOKEN_BUSY: Refused = Refused {
    code: CLOSE_BUSY,
    reason: "busy",
};

/// Close a refused owner socket, holding an IP slot meanwhile (none free: 4429, unlogged).
async fn refuse_unslotted(
    state: &Arc<State>,
    ws: Ws,
    pre_slot: Option<IpGuard>,
    client: IpAddr,
    room: &str,
    r: Refused,
) {
    let Some(_ip) = pre_slot.or_else(|| state.ip_slot(client)) else {
        return close(ws, CLOSE_BUSY, "busy").await;
    };
    if r == TOKEN_BUSY {
        log(room, "refused: its token's sockets are at the cap");
        return close(ws, r.code, r.reason).await;
    }
    refuse(ws, room, r).await
}

/// Close an owner socket that admission refused, with one log line naming the reason.
async fn refuse(ws: Ws, room: &str, r: Refused) {
    log(room, &format!("refused: {}", r.reason));
    close(ws, r.code, r.reason).await
}

/// Send a close frame, then wait briefly for the peer's answer so the frame isn't lost to a reset.
async fn close(mut ws: Ws, code: u16, reason: &str) {
    let frame = CloseFrame {
        code: code.into(),
        reason: reason.into(),
    };
    if tokio::time::timeout(CLOSE_TIMEOUT_EACH, ws.send(Message::Close(Some(frame))))
        .await
        .is_err()
    {
        return;
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
}

async fn control(state: Arc<State>, mut ws: Ws, room: String, _guard: Guard, pass: Option<Pass>) {
    // The owner token's rate in `Tokens` mode, else `--room-rate` (decision 9).
    let rate = match &pass {
        Some(p) => Some(Rate {
            per_sec: p.quotas.room_rate,
            burst: p.quotas.room_burst,
        }),
        None => state.limits.room_rate,
    };
    let bucket = rate.and_then(Bucket::new);
    if pass.is_some() && bucket.is_none() {
        // Decision 20: a hosted room is never served without a bucket. Snapshot entries with a
        // zero quota never get here; this is the backstop.
        let r = Refused {
            code: CLOSE_TOKEN,
            reason: admission::TOKEN_REASON,
        };
        return refuse(ws, &room, r).await;
    }
    let (tx, mut rx) = mpsc::channel::<String>(CONTROL_QUEUE);
    let gen = state.gen.fetch_add(1, Ordering::Relaxed);
    let refused = {
        let mut rooms = locked(&state.rooms);
        let held = rooms.get(&room).and_then(|r| r.pass.as_ref());
        if held
            .zip(pass.as_ref())
            .is_some_and(|(old, new)| old.org != new.org)
        {
            // Decision 3: only a token of the owner's org may take the room over; the current
            // owner keeps it.
            Some((
                CLOSE_REPLACED,
                "room held by another org",
                "room held by another org",
            ))
        } else if let Some(why) = pass
            .as_ref()
            .and_then(|p| room_quota(&state.live_rooms(&room), p))
        {
            Some((CLOSE_QUOTA, why, why))
        } else if !rooms.contains_key(&room) && rooms.len() >= state.limits.max_rooms {
            Some((CLOSE_BUSY, "busy", "too many rooms"))
        } else {
            // A takeover keeps the waiting dialers; a takeover or a reconnect finds the room's
            // reservations of pairs still open.
            let pending = rooms
                .remove(&room)
                .map(|old| old.pending)
                .unwrap_or_default();
            let shared = state.per_room(&room, bucket);
            // A room whose state outlived its last registration (a pair still open) takes this
            // registration's rate: the quotas of the token's current snapshot entry.
            if let (Some(b), Some(r)) = (&shared.bucket, rate) {
                b.set_rate(r, tokio::time::Instant::now());
            }
            *locked(&shared.owner) = pass.as_ref().map(|p| (p.id.clone(), p.org.clone()));
            // Dropping the old room's sender is what closes the old control socket (4409).
            rooms.insert(
                room.clone(),
                Room {
                    gen,
                    control: tx,
                    pending,
                    pass: pass.clone(),
                    shared,
                },
            );
            None
        }
    };
    if let Some((code, why, logged)) = refused {
        log(&room, &format!("refused: {logged}"));
        return close(ws, code, why).await;
    }
    log(&room, "host connected");

    let idle = state.limits.idle;
    // The first tick is immediate: a Ping right after registering tells the host (and the
    // tests) that the room is live.
    let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    let mut replaced = false;
    let mut violation = false;
    let mut quiet = false;
    let mut dropped: Option<u16> = None;
    let pass = pass.as_ref();
    loop {
        // The two sends below race a reload too: an owner that stopped reading would otherwise
        // hold a dropped room open for up to WRITE_TIMEOUT. Known gap: no test covers a send
        // blocked that way (it needs a controllable sink in place of the real socket).
        tokio::select! {
            id = rx.recv() => match id {
                Some(id) => {
                    let text = format!("{{\"incoming\":\"{id}\"}}");
                    let sent = tokio::select! {
                        ok = send(&mut ws, Message::Text(text.into())) => ok,
                        c = state.dropped(&room, pass) => { dropped = Some(c); false }
                    };
                    if !sent { break }
                }
                None => { replaced = true; break }
            },
            _ = tick.tick() => {
                if heard.elapsed() >= idle { quiet = true; break }
                let sent = tokio::select! {
                    ok = send(&mut ws, Message::Ping(Vec::new().into())) => ok,
                    c = state.dropped(&room, pass) => { dropped = Some(c); false }
                };
                if !sent { break }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                // The host says nothing on the control socket.
                Some(Ok(_)) => { violation = true; break }
            },
            c = state.dropped(&room, pass) => { dropped = Some(c); break }
        }
    }
    if replaced {
        log(&room, "host replaced");
        return close(ws, CLOSE_REPLACED, "replaced").await;
    }
    {
        let mut rooms = locked(&state.rooms);
        // Only our own entry: a newer owner is never evicted.
        if rooms.get(&room).is_some_and(|r| r.gen == gen) {
            // Dropping the pending senders fails the waiting phones right away.
            rooms.remove(&room);
        }
    }
    if let Some(code) = dropped {
        log(&room, dropped_why(code));
        return close(ws, code, reason_of(code)).await;
    }
    log(&room, "host gone");
    if violation {
        close(ws, CLOSE_POLICY, "control socket is for the relay only").await;
    } else if quiet {
        close(ws, CLOSE_TIMEOUT, "idle").await;
    }
}

/// Decision 3: the quota a new room of `pass` would exceed, if any, given the other rooms'
/// live `PerRoom`s (`State::live_rooms`). A room counts while its `PerRoom` lives: registered,
/// or with pairs still open after its control socket ended (else a token could cycle rooms and
/// get a fresh bucket for each).
fn room_quota(others: &[Arc<PerRoom>], pass: &Pass) -> Option<&'static str> {
    let owners: Vec<(String, String)> = others
        .iter()
        .filter_map(|p| locked(&p.owner).clone())
        .collect();
    let q = &pass.quotas;
    if owners.iter().filter(|(id, _)| *id == pass.id).count() >= q.rooms_per_token as usize {
        Some("quota: rooms per token")
    } else if owners.iter().filter(|(_, org)| *org == pass.org).count() >= q.rooms_per_org as usize
    {
        Some("quota: rooms per org")
    } else {
        None
    }
}

async fn send(ws: &mut Ws, m: Message) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, ws.send(m)).await,
        Ok(Ok(()))
    )
}

/// An admitted dialer: its handoff channel, connection id, the room's pass, its reservation
/// (decision 6) and, hosted, its place among its IP's waiting dialers (decision 7).
struct Admitted {
    rx: oneshot::Receiver<Handoff>,
    id: String,
    pass: Option<Pass>,
    slot: SpliceSlot,
    dial: Option<DialGuard>,
}

enum Admit {
    Wait(Box<Admitted>),
    Refuse(u16, &'static str),
}

/// `ip` is the dialer's `ip_key`.
async fn phone(state: Arc<State>, ws: Ws, room: String, guard: IpGuard, ip: IpAddr) {
    let mut id = [0u8; 16];
    if getrandom::fill(&mut id).is_err() {
        return close(ws, CLOSE_OFFLINE, "unavailable").await;
    }
    let id = B64.encode(id);
    let daily = state.daily(&room);
    // Self-hosted: a room over its bytes for today takes no dialer until UTC midnight.
    let capped = daily.as_ref().is_some_and(Daily::at_cap);
    let admit = {
        let mut rooms = locked(&state.rooms);
        match rooms.get_mut(&room) {
            None => Admit::Refuse(CLOSE_OFFLINE, "host offline"),
            Some(_) if capped => Admit::Refuse(CLOSE_BUSY, "busy"),
            Some(r) if r.pending.len() >= state.limits.max_pending => {
                Admit::Refuse(CLOSE_BUSY, "busy")
            }
            // Hosted: the room's pairs, waiting or spliced, are capped (decision 6).
            Some(Room {
                pass: Some(p),
                shared,
                ..
            }) if shared.reserved.load(Ordering::Relaxed) >= p.quotas.splices_per_room as usize => {
                Admit::Refuse(CLOSE_BUSY, "busy")
            }
            Some(r) => {
                let dial = match &r.pass {
                    None => Ok(None),
                    Some(p) => DialRates::admit(
                        &state.dials,
                        &room,
                        ip,
                        &p.quotas,
                        tokio::time::Instant::now(),
                    )
                    .map(Some),
                };
                match dial {
                    Err(()) => Admit::Refuse(CLOSE_BUSY, "busy"),
                    Ok(dial) => match r.control.try_send(id.clone()) {
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            Admit::Refuse(CLOSE_BUSY, "busy")
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            Admit::Refuse(CLOSE_OFFLINE, "host offline")
                        }
                        Ok(()) => {
                            let (tx, rx) = oneshot::channel();
                            r.pending.insert(id.clone(), tx);
                            Admit::Wait(Box::new(Admitted {
                                rx,
                                id,
                                pass: r.pass.clone(),
                                slot: SpliceSlot::new(&r.shared),
                                dial,
                            }))
                        }
                    },
                }
            }
        }
    };
    let Admitted {
        rx,
        id,
        pass,
        slot,
        dial,
    } = match admit {
        Admit::Refuse(code, why) => return close(ws, code, why).await,
        Admit::Wait(a) => *a,
    };
    let pass = pass.as_ref();
    log(&room, "phone waiting");

    // While waiting, keep reading the phone: its Noise first message usually arrives before
    // the host's data socket does (a little is kept and passed on), and a phone that goes away
    // frees its slots at once.
    let mut ws = ws;
    let mut rx = rx;
    let mut early: Vec<Message> = Vec::new();
    let mut early_bytes = 0;
    let deadline = tokio::time::sleep(state.limits.splice_timeout);
    tokio::pin!(deadline);
    let waited = loop {
        tokio::select! {
            h = &mut rx => break match h {
                Ok(h) => Waited::Host(Box::new(h)),
                Err(_) => Waited::HostGone,
            },
            _ = &mut deadline => break Waited::Timeout,
            m = ws.next() => match m {
                Some(Ok(Message::Binary(b))) => {
                    early_bytes += b.len();
                    if early.len() >= MAX_EARLY_MSGS || early_bytes > MAX_EARLY_BYTES {
                        break Waited::Refuse(CLOSE_POLICY, "wait for the host");
                    }
                    early.push(Message::Binary(b));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Text(_) | Message::Frame(_))) => {
                    break Waited::Refuse(CLOSE_UNSUPPORTED, "binary only")
                }
                Some(Ok(Message::Close(_))) => break Waited::PhoneClosed,
                _ => break Waited::PhoneGone,
            },
            c = state.dropped(&room, pass) => break Waited::Dropped(c),
        }
    };
    // No longer waiting: the IP's pending count goes back (its dial stays in the window).
    drop(dial);
    if !matches!(waited, Waited::Host(_) | Waited::HostGone) {
        if let Some(r) = locked(&state.rooms).get_mut(&room) {
            r.pending.remove(&id);
        }
    }
    // Any way out but a handoff: our pending entry is gone (above), so no new handoff can
    // come; one the data handler sent before that is still in the channel and gets its own
    // close code, so its owner is not left hanging. Each owner close runs together with the
    // dialer's: each waits for its peer, and the owner mustn't delay the dialer.
    let buffered = if matches!(waited, Waited::Host(_) | Waited::HostGone) {
        None
    } else {
        rx.close();
        take_buffered(&mut rx)
    };
    let dropped = match waited {
        Waited::Dropped(c) => Some(c),
        _ => None,
    };
    let owner = async move {
        if let Some(h) = buffered {
            if let Some(code) = dropped {
                close(h.ws, code, reason_of(code)).await
            } else {
                close(h.ws, CLOSE_OFFLINE, "phone gone").await
            }
        }
    };
    match waited {
        Waited::Host(host) => {
            log(&room, "spliced");
            let Handoff {
                ws: owner_ws,
                _guard: owner_slot,
                pass: owner_pass,
            } = *host;
            let pass = owner_pass.as_ref().or(pass);
            let stop = state.dropped(&room, pass);
            let shared = &slot.0;
            // Hosted: the pair counts to its owner token's usage, one splice now (decision 11).
            let usage = match (&state.limits.admission, pass) {
                (Admission::Tokens(t), Some(p)) => Some(t.usage_key(p, &room)),
                _ => None,
            };
            if let Some(u) = &usage {
                u.add(0, 0, 1);
            }
            let charge = Charge::new(shared.bucket.clone(), daily, usage, shared.capped.clone());
            let how = splice(ws, owner_ws, state.limits.idle, early, stop, &charge).await;
            drop((guard, owner_slot));
            let to_owner = charge.to_owner.load(Ordering::Relaxed);
            let from_owner = charge.from_owner.load(Ordering::Relaxed);
            log(&room, &closed_line(how, to_owner, from_owner));
        }
        Waited::HostGone => close(ws, CLOSE_OFFLINE, "host offline").await,
        Waited::PhoneGone => {
            log(&room, "phone left while waiting");
            owner.await;
        }
        Waited::PhoneClosed => {
            log(&room, "phone left while waiting");
            // Reading on sends the close reply tungstenite queued, then ends.
            tokio::join!(
                async {
                    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
                        while let Some(Ok(_)) = ws.next().await {}
                    })
                    .await;
                },
                owner
            );
        }
        Waited::Timeout => {
            log(&room, "splice timeout");
            tokio::join!(close(ws, CLOSE_TIMEOUT, "splice timeout"), owner);
        }
        Waited::Refuse(code, why) => {
            tokio::join!(close(ws, code, why), owner);
        }
        Waited::Dropped(_) => {
            tokio::join!(close(ws, CLOSE_OFFLINE, "host offline"), owner);
        }
    }
}

/// After `rx.close()`: a handoff sent before the close, but not yet received.
fn take_buffered<T>(rx: &mut oneshot::Receiver<T>) -> Option<T> {
    rx.try_recv().ok()
}

enum Waited {
    Host(Box<Handoff>),
    HostGone,
    PhoneGone,
    /// The phone sent a close frame: it gets the reply.
    PhoneClosed,
    Timeout,
    Refuse(u16, &'static str),
    /// The room may no longer be served (an allow-list reload, a token no longer valid): the
    /// owner-side close code.
    Dropped(u16),
}

/// Milliseconds since `base` of the last frame received from one leg.
struct Activity {
    base: Instant,
    last: AtomicU64,
}

impl Activity {
    fn new(base: Instant) -> Activity {
        Activity {
            base,
            last: AtomicU64::new(0),
        }
    }
    fn touch(&self) {
        self.last
            .store(self.base.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    fn since(&self) -> Duration {
        Duration::from_millis(
            (self.base.elapsed().as_millis() as u64)
                .saturating_sub(self.last.load(Ordering::Relaxed)),
        )
    }
}

enum End {
    /// The peer closed (or dropped); carries its close frame if any.
    Closed(Option<CloseFrame>),
    /// The peer sent something the relay doesn't carry.
    Violation,
    /// The other side stopped reading.
    Stalled,
    /// Reading from the peer failed (1009 for an oversize message, else 1011).
    Failed(u16),
    /// The room went over its bytes for today.
    Quota,
}

type Sink = tokio::sync::Mutex<SplitSink<Ws, Message>>;

/// Forward every binary message from `rx` to `tx` as is, each once `charge` lets it pass (the
/// room's bucket: a fast leg is read more slowly; its daily cap). `to_owner`: `rx` is the
/// dialer's. Ping and Pong are per hop: they count as this leg's activity (`act`) and go no
/// further, so neither end can take the relay's answers for the other end's. A leg waiting on
/// the bucket is not read, so the wait counts as its activity: it is never idle (`idle`).
async fn pump(
    rx: &mut SplitStream<Ws>,
    tx: &Sink,
    act: &Activity,
    charge: &Charge,
    to_owner: bool,
    idle: Duration,
) -> End {
    loop {
        let m = match rx.next().await {
            Some(Ok(m)) => m,
            None => return End::Closed(None),
            Some(Err(WsError::Capacity(_))) => return End::Failed(1009),
            Some(Err(_)) => return End::Failed(1011),
        };
        act.touch();
        let out = match m {
            Message::Binary(b) => {
                let take = charge.take(b.len(), to_owner);
                tokio::pin!(take);
                let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
                let taken = loop {
                    tokio::select! {
                        r = &mut take => break r,
                        _ = tick.tick() => act.touch(),
                    }
                };
                act.touch();
                if taken.is_err() {
                    return End::Quota;
                }
                Message::Binary(b)
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Close(f) => return End::Closed(f),
            // Text frames have no place on a data socket.
            Message::Text(_) | Message::Frame(_) => return End::Violation,
        };
        if !send_on(tx, out).await {
            return End::Stalled;
        }
    }
}

/// One send on a shared half, the wait for the lock included, within the write timeout.
async fn send_on(tx: &Sink, m: Message) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, async { tx.lock().await.send(m).await }).await,
        Ok(Ok(()))
    )
}

/// What to tell (`a`, the dialer; `b`, the owner) and why the pair ended.
type Verdict = (Option<CloseFrame>, Option<CloseFrame>, &'static str);

/// The verdict for the pump that read `a` (`from_a`) or `b` ending with `e`.
fn verdict(e: End, from_a: bool) -> Verdict {
    // (the side that was read, the side that was written, why)
    let (src, dst, why) = match e {
        // Pair-oriented, whichever leg went over the cap.
        End::Quota => return over_quota(),
        End::Closed(f) => (None, f.or_else(|| frame(1000, "closed")), "closed"),
        End::Violation => (
            frame(CLOSE_UNSUPPORTED, "binary only"),
            frame(CLOSE_UNSUPPORTED, "binary only"),
            "text frame",
        ),
        // The side that was read is the healthy one.
        End::Stalled => (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"),
        End::Failed(c) => (None, frame(c, "relay read error"), "read error"),
    };
    if from_a {
        (src, dst, why)
    } else {
        (dst, src, why)
    }
}

/// The room went over its bytes for today: the dialer is busy, the owner hears the quota.
fn over_quota() -> Verdict {
    (
        frame(CLOSE_BUSY, "busy"),
        frame(CLOSE_QUOTA, "quota: room bytes per day"),
        "room bytes per day",
    )
}

/// The log line of a pair that ended (decision 15).
pub fn closed_line(why: &str, to_owner: u64, from_owner: u64) -> String {
    format!("pair closed: {why}, {to_owner} B to owner, {from_owner} B from owner")
}

/// Carry the pair until either side ends or either leg is silent for `idle`: the relay pings
/// each leg every `idle / 3`, and a leg that answers nothing is dead. Returns why it ended.
/// `early` is what the phone sent while waiting; it goes to the host first, unchanged, charged
/// as any other message. `charge` meters the pair (bucket, daily cap, counts).
/// `stop` resolving with an owner-side code (a reload dropped the room: 4403; the owner's token
/// is no longer valid: 4411) ends the pair with 4404 to `a` and that code to `b`.
/// It is raced in here, never by cancelling the splice from outside: the splice owns both
/// sockets, and dropping it would drop them without a close frame.
async fn splice(
    a: Ws,
    b: Ws,
    idle: Duration,
    early: Vec<Message>,
    stop: impl Future<Output = u16>,
    charge: &Charge,
) -> &'static str {
    tokio::pin!(stop);
    let capped = charge.capped();
    tokio::pin!(capped);
    let dropped = |code: u16| -> Verdict {
        (
            frame(CLOSE_OFFLINE, "host offline"),
            frame(code, reason_of(code)),
            dropped_why(code),
        )
    };
    let (a_tx, mut a_rx) = a.split();
    let (b_tx, mut b_rx) = b.split();
    let (a_tx, b_tx): (Sink, Sink) = (a_tx.into(), b_tx.into());
    // None: all flushed; else how the pair ends.
    let mut early_end: Option<Verdict> = None;
    for m in early {
        let forward = async {
            if charge.take(m.len(), true).await.is_err() {
                return Err(());
            }
            Ok(send_on(&b_tx, m).await)
        };
        tokio::select! {
            r = forward => match r {
                Ok(true) => {}
                Ok(false) => {
                    early_end = Some((frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"));
                    break;
                }
                Err(()) => { early_end = Some(over_quota()); break }
            },
            c = &mut stop => { early_end = Some(dropped(c)); break }
            () = &mut capped => { early_end = Some(over_quota()); break }
        }
    }
    // Both legs are heard from here: a flush that waited on the bucket is never idleness.
    let base = Instant::now();
    let (a_act, b_act) = (Activity::new(base), Activity::new(base));
    // (close for a, close for b, reason)
    let (to_a, to_b, why) = if let Some(end) = early_end {
        end
    } else {
        let watch = async {
            loop {
                let quiet = a_act.since().max(b_act.since());
                if quiet >= idle {
                    return;
                }
                tokio::time::sleep(idle - quiet).await;
            }
        };
        // true: the ping to `a` didn't go out (a stopped reading); false: the one to `b`.
        let keepalive = async {
            let mut tick = tokio::time::interval((idle / 3).max(Duration::from_millis(10)));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick is immediate: both legs were just heard.
            tick.tick().await;
            loop {
                tick.tick().await;
                if !send_on(&a_tx, Message::Ping(Vec::new().into())).await {
                    return true;
                }
                if !send_on(&b_tx, Message::Ping(Vec::new().into())).await {
                    return false;
                }
            }
        };
        tokio::select! {
            e = pump(&mut a_rx, &b_tx, &a_act, charge, true, idle) => verdict(e, true),
            e = pump(&mut b_rx, &a_tx, &b_act, charge, false, idle) => verdict(e, false),
            () = &mut capped => over_quota(),
            _ = watch => (frame(CLOSE_TIMEOUT, "idle"), frame(CLOSE_TIMEOUT, "idle"), "idle"),
            a_stalled = keepalive => if a_stalled {
                (None, frame(CLOSE_TIMEOUT, "peer stalled"), "peer stalled")
            } else {
                (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled")
            },
            c = &mut stop => dropped(c),
        }
    };
    let (mut a_tx, mut b_tx) = (a_tx.into_inner(), b_tx.into_inner());
    tokio::join!(
        finish(&mut a_tx, &mut a_rx, to_a),
        finish(&mut b_tx, &mut b_rx, to_b)
    );
    why
}

fn frame(code: u16, reason: &str) -> Option<CloseFrame> {
    Some(CloseFrame {
        code: code.into(),
        reason: reason.into(),
    })
}

/// Close one half with `f` (reserved codes such as 1005/1006 can't go on the wire: use 1000),
/// then wait briefly for the peer to answer.
async fn finish(tx: &mut SplitSink<Ws, Message>, rx: &mut SplitStream<Ws>, f: Option<CloseFrame>) {
    let f = f.map(|mut f| {
        if !f.code.is_allowed() {
            f.code = 1000.into();
        }
        f
    });
    let sent = tokio::time::timeout(CLOSE_TIMEOUT_EACH, tx.send(Message::Close(f))).await;
    if !matches!(sent, Ok(Ok(()))) {
        return;
    }
    let _ = tokio::time::timeout(CLOSE_TIMEOUT_EACH, async {
        while let Some(Ok(_)) = rx.next().await {}
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rooms_file_has_one_room_per_line_and_comments() {
        let (a, b) = ("A".repeat(22), "b-_".repeat(7) + "c");
        let text = format!("# my hosts\n{a}\n\n  {b}  # laptop\n#{a}x\n");
        assert_eq!(parse_rooms(&text).unwrap(), vec![a.clone(), b]);
        assert_eq!(parse_rooms("").unwrap(), Vec::<String>::new());
        let e = parse_rooms(&format!("{a}\nshort\n"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("line 2"), "{e}");
        // A secret (43 chars) is not a room: refuse it rather than take it.
        assert!(parse_rooms(&B64.encode([1u8; 32])).is_err());
    }

    #[test]
    fn forwarded_ip_takes_the_last_entry() {
        assert_eq!(
            forwarded_ip("203.0.113.9"),
            Some("203.0.113.9".parse().unwrap())
        );
        assert_eq!(
            forwarded_ip("1.2.3.4, 5.6.7.8 ,  203.0.113.9 "),
            Some("203.0.113.9".parse().unwrap())
        );
        assert_eq!(
            forwarded_ip("2001:db8::1"),
            Some("2001:db8::1".parse().unwrap())
        );
        assert_eq!(forwarded_ip(""), None);
        assert_eq!(forwarded_ip("1.2.3.4, junk"), None);
        assert_eq!(forwarded_ip("junk"), None);
        assert_eq!(forwarded_ip("1.2.3.4,"), None);
    }

    #[test]
    fn ip_key_groups_ipv6_by_64_and_unmaps_ipv4() {
        let k = |s: &str| ip_key(s.parse().unwrap());
        assert_eq!(k("192.0.2.1"), k("::ffff:192.0.2.1"));
        assert_ne!(k("192.0.2.1"), k("192.0.2.2"));
        assert_eq!(k("2001:db8:1:2::1"), k("2001:db8:1:2:ffff:ffff:ffff:ffff"));
        assert_ne!(k("2001:db8:1:2::1"), k("2001:db8:1:3::1"));
        assert_eq!(
            k("2001:db8:1:2::1"),
            "2001:db8:1:2::".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn routes_derive_the_room_from_the_secret_header() {
        let secret = B64.encode([7u8; 32]);
        let room = room_of_secret(&secret).unwrap();
        assert_eq!(room.len(), 22);
        let s = Some(secret.as_str());
        assert!(matches!(route("/v1/host", s), Some(Route::Control(r)) if r == room));
        assert!(matches!(
            route("/v1/phone/".to_owned().as_str(), None),
            Some(Route::BadId)
        ));
        assert!(
            matches!(route(&format!("/v1/phone/{room}"), None), Some(Route::Phone(r)) if r == room)
        );
        assert!(
            matches!(route(&format!("/v1/host/{room}"), s), Some(Route::Data(r, _)) if r == room_of_secret(&secret).unwrap())
        );
        // No header, a room instead of a secret, or junk: bad.
        assert!(matches!(route("/v1/host", None), Some(Route::BadId)));
        assert!(matches!(
            route("/v1/host", Some(room.as_str())),
            Some(Route::BadId)
        ));
        assert!(matches!(route("/v1/host/abc", None), Some(Route::BadId)));
        assert!(route("/v2/host", s).is_none());
        assert!(room_of_secret(&"A".repeat(44)).is_none());

        // The role-neutral aliases reach the same routes.
        let id = "AAAAAAAAAAAAAAAAAAAAAA";
        assert!(matches!(route("/v1/room", s), Some(Route::Control(r)) if r == room));
        assert!(
            matches!(route(&format!("/v1/room/{id}"), s), Some(Route::Data(r, i)) if r == room && i == id)
        );
        assert!(
            matches!(route(&format!("/v1/dial/{room}"), None), Some(Route::Phone(r)) if r == room)
        );
        assert!(matches!(route("/v1/room", None), Some(Route::BadId)));
        assert!(matches!(route("/v1/dial/x", None), Some(Route::BadId)));
    }

    #[test]
    fn a_token_slot_is_capped_and_freed_on_drop() {
        let state = Arc::new(State::new(Limits::default()));
        let a = state.token_slot("t1", 2).unwrap();
        let _b = state.token_slot("t1", 2).unwrap();
        assert!(state.token_slot("t1", 2).is_none(), "at the cap");
        let _other = state.token_slot("t2", 2).unwrap();
        drop(a);
        let _c = state.token_slot("t1", 2).unwrap();
        assert!(state.token_slot("t1", 2).is_none());
        assert!(state.token_slot("t3", 0).is_none());
        assert!(!locked(&state.tokens_open).contains_key("t3"));
    }

    #[test]
    fn token_cap_counts_every_socket_a_tokens_rooms_may_need() {
        let pass = |rooms: u32, splices: u32| Pass {
            hash: String::new(),
            id: "taaaaaaaaaaab".into(),
            org: "oaaaaaaaaaaab".into(),
            quotas: dat_org::wire::RelayQuotas {
                rooms_per_token: rooms,
                splices_per_room: splices,
                ..Default::default()
            },
            expires_at: None,
        };
        // Per room: its control socket, `max_pending` waiting, its spliced pairs.
        assert_eq!(token_cap(&pass(1, 1), 1), 3);
        assert_eq!(token_cap(&pass(2, 16), 8), 50);
        assert_eq!(token_cap(&pass(u32::MAX, u32::MAX), usize::MAX), usize::MAX);
        // At the cap, the next socket of that token finds no slot; another token still does.
        let state = Arc::new(State::new(Limits::default()));
        let p = pass(1, 1);
        let cap = token_cap(&p, 1);
        let held: Vec<_> = (0..cap)
            .map(|_| state.token_slot(&p.id, cap).unwrap())
            .collect();
        assert!(state.token_slot(&p.id, cap).is_none());
        assert!(state.token_slot("taaaaaaaaaaac", cap).is_some());
        drop(held);
        assert!(state.token_slot(&p.id, cap).is_some());
    }

    #[test]
    fn per_room_lives_while_held_and_is_shared() {
        let state = State::new(Limits::default());
        let a = state.per_room("r", None);
        let slot = SpliceSlot::new(&a);
        drop(a);
        // A dialer still holds it: the room's next registration finds its reservation.
        let b = state.per_room("r", None);
        assert_eq!(b.reserved.load(Ordering::Relaxed), 1);
        drop(slot);
        assert_eq!(b.reserved.load(Ordering::Relaxed), 0);
        drop(b);
        assert!(
            locked(&state.per_room).is_empty(),
            "dropped with its last holder"
        );
        assert_eq!(
            state.per_room("r", None).reserved.load(Ordering::Relaxed),
            0
        );
    }

    #[test]
    fn buffered_handoff_is_taken_after_close() {
        let (tx, mut rx) = oneshot::channel::<u8>();
        tx.send(7).unwrap();
        rx.close();
        assert_eq!(take_buffered(&mut rx), Some(7));
        let (_tx, mut rx) = oneshot::channel::<u8>();
        rx.close();
        assert_eq!(take_buffered(&mut rx), None);
    }
}
