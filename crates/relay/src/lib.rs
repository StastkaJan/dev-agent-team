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
//! With an allow-list (`Limits::allow`) only the listed rooms may register (else 4403; an owner
//! data socket for an unlisted room gets 4403 too), and dialers for other rooms get 4404. Reloading the list (`AllowList::set`) closes every socket of
//! a room it no longer lists at once: the owner's sockets with 4403, its dialers with 4404.
//!
//! Every client is untrusted: memory per connection is bounded by the message cap, every wait
//! has a timeout, nothing here parses a binary frame, and payloads are never logged.
use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use futures_util::future::try_join_all;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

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

#[derive(Clone, Debug)]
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
    /// The rooms hosts may register; None: any host may (an open relay).
    pub allow: Option<AllowList>,
}

/// The rooms a relay serves. Shared, so it can be replaced while running (SIGHUP).
#[derive(Clone, Debug)]
pub struct AllowList {
    rooms: Arc<RwLock<HashSet<String>>>,
    /// Bumped on every `set`, so live sockets can check whether their room is still listed.
    gen: Arc<watch::Sender<u64>>,
}

impl Default for AllowList {
    fn default() -> Self {
        AllowList::new([])
    }
}

impl AllowList {
    pub fn new(rooms: impl IntoIterator<Item = String>) -> AllowList {
        AllowList {
            rooms: Arc::new(RwLock::new(rooms.into_iter().collect())),
            gen: Arc::new(watch::channel(0).0),
        }
    }

    /// Replace the list; every socket of a room no longer listed is closed at once.
    pub fn set(&self, rooms: impl IntoIterator<Item = String>) {
        *self.rooms.write().unwrap_or_else(|e| e.into_inner()) = rooms.into_iter().collect();
        self.gen.send_modify(|g| *g += 1);
    }

    /// Changes on every `set`.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.gen.subscribe()
    }

    pub fn allows(&self, room: &str) -> bool {
        self.rooms
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(room)
    }

    pub fn len(&self) -> usize {
        self.rooms.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An allow-list file: one room per line; `#` starts a comment; blank lines are skipped.
pub fn parse_rooms(text: &str) -> Result<Vec<String>> {
    let mut rooms = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let room = line.split('#').next().unwrap_or_default().trim();
        if room.is_empty() {
            continue;
        }
        if !valid_id(room) {
            anyhow::bail!(
                "line {}: not a room id (22 base64url chars; `dat remote relay show` prints it)",
                i + 1
            );
        }
        rooms.push(room.to_string());
    }
    Ok(rooms)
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
            allow: None,
        }
    }
}

type Ws = WebSocketStream<TcpStream>;

/// What a data socket hands to the phone task waiting for it. Holding the guard keeps the
/// host's IP slot for as long as the pair lives.
struct Handoff {
    ws: Ws,
    _guard: IpGuard,
}

struct Room {
    gen: u64,
    /// Dropping this sender tells the control task it was replaced.
    control: mpsc::Sender<String>,
    pending: HashMap<String, oneshot::Sender<Handoff>>,
}

struct State {
    limits: Limits,
    rooms: Mutex<HashMap<String, Room>>,
    ips: Mutex<HashMap<IpAddr, usize>>,
    /// Upgrades in progress per TCP peer.
    upgrading: Mutex<HashMap<IpAddr, usize>>,
    gen: AtomicU64,
    upgrades: Arc<Semaphore>,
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

impl State {
    /// Whether hosts may register `room` (always, without an allow-list).
    fn allowed(&self, room: &str) -> bool {
        self.limits.allow.as_ref().is_none_or(|a| a.allows(room))
    }

    /// Resolves once an allow-list reload drops `room`; never without an allow-list.
    /// It checks before it waits, and that order matters: a socket that starts after the
    /// reload (a handoff that landed just before it) is stopped on its first poll.
    /// Each socket decides on its own poll, so a quick drop-and-restore may drop some of the
    /// room's sockets and not others.
    async fn disallowed(&self, room: &str) {
        let Some(list) = &self.limits.allow else {
            return std::future::pending().await;
        };
        // Subscribed before the check: a reload right after the check still wakes the wait.
        let mut rx = list.subscribe();
        loop {
            if !list.allows(room) {
                return;
            }
            if rx.changed().await.is_err() {
                return std::future::pending().await;
            }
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
    if limits.allow.is_none() {
        eprintln!("open relay: any host may register a room (use --allow-room)");
    }
    let state = Arc::new(State {
        limits,
        rooms: Mutex::new(HashMap::new()),
        ips: Mutex::new(HashMap::new()),
        upgrading: Mutex::new(HashMap::new()),
        gen: AtomicU64::new(0),
        upgrades: Arc::new(Semaphore::new(MAX_UPGRADES)),
    });
    // The accept loops are futures, not tasks, so dropping `run` drops every connection too.
    try_join_all(listeners.into_iter().map(|l| accept_loop(l, state.clone()))).await?;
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

/// The route and forwarded client IP the upgrade callback saw.
type Found = Arc<Mutex<Option<(Route, Option<IpAddr>)>>>;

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
                *locked(&slot) = Some((r, fwd));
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
    let Some((route, fwd)) = locked(&found).take() else {
        return;
    };
    let guard = match pre_slot {
        Some(g) => g,
        None => match state.ip_slot(fwd.unwrap_or(peer.ip())) {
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
        Route::Control(room) => control(state, ws, room, guard).await,
        // As if offline: a phone learns nothing about which rooms are allowed.
        Route::Phone(room) if !state.allowed(&room) => {
            close(ws, CLOSE_OFFLINE, "host offline").await
        }
        Route::Phone(room) => phone(state, ws, room, guard).await,
        Route::Data(room, _) if !state.allowed(&room) => {
            close(ws, CLOSE_FORBIDDEN, "room not allowed").await
        }
        Route::Data(room, id) => {
            let tx = locked(&state.rooms)
                .get_mut(&room)
                .and_then(|r| r.pending.remove(&id));
            // A reload since the check above may have removed the entry or the waiting dialer:
            // check again before choosing the code.
            match tx {
                None if !state.allowed(&room) => {
                    close(ws, CLOSE_FORBIDDEN, "room not allowed").await
                }
                None => close(ws, CLOSE_OFFLINE, "unknown connection").await,
                Some(tx) => {
                    if let Err(h) = tx.send(Handoff { ws, _guard: guard }) {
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

async fn control(state: Arc<State>, mut ws: Ws, room: String, _guard: IpGuard) {
    let (tx, mut rx) = mpsc::channel::<String>(CONTROL_QUEUE);
    let gen = state.gen.fetch_add(1, Ordering::Relaxed);
    let admitted = {
        let mut rooms = locked(&state.rooms);
        if !rooms.contains_key(&room) && rooms.len() >= state.limits.max_rooms {
            false
        } else {
            let pending = rooms
                .remove(&room)
                .map(|old| old.pending)
                .unwrap_or_default();
            // Dropping the old room's sender is what closes the old control socket (4409).
            rooms.insert(
                room.clone(),
                Room {
                    gen,
                    control: tx,
                    pending,
                },
            );
            true
        }
    };
    if !admitted {
        log(&room, "refused: too many rooms");
        return close(ws, CLOSE_BUSY, "busy").await;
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
    let mut dropped = false;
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
                        _ = state.disallowed(&room) => { dropped = true; false }
                    };
                    if !sent { break }
                }
                None => { replaced = true; break }
            },
            _ = tick.tick() => {
                if heard.elapsed() >= idle { quiet = true; break }
                let sent = tokio::select! {
                    ok = send(&mut ws, Message::Ping(Vec::new().into())) => ok,
                    _ = state.disallowed(&room) => { dropped = true; false }
                };
                if !sent { break }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                // The host says nothing on the control socket.
                Some(Ok(_)) => { violation = true; break }
            },
            _ = state.disallowed(&room) => { dropped = true; break }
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
    if dropped {
        log(&room, "room dropped by reload");
        return close(ws, CLOSE_FORBIDDEN, "room not allowed").await;
    }
    log(&room, "host gone");
    if violation {
        close(ws, CLOSE_POLICY, "control socket is for the relay only").await;
    } else if quiet {
        close(ws, CLOSE_TIMEOUT, "idle").await;
    }
}

async fn send(ws: &mut Ws, m: Message) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, ws.send(m)).await,
        Ok(Ok(()))
    )
}

enum Admit {
    Wait(oneshot::Receiver<Handoff>, String),
    Refuse(u16, &'static str),
}

async fn phone(state: Arc<State>, ws: Ws, room: String, guard: IpGuard) {
    let mut id = [0u8; 16];
    if getrandom::fill(&mut id).is_err() {
        return close(ws, CLOSE_OFFLINE, "unavailable").await;
    }
    let id = B64.encode(id);
    let admit = {
        let mut rooms = locked(&state.rooms);
        match rooms.get_mut(&room) {
            None => Admit::Refuse(CLOSE_OFFLINE, "host offline"),
            Some(r) if r.pending.len() >= state.limits.max_pending => {
                Admit::Refuse(CLOSE_BUSY, "busy")
            }
            Some(r) => match r.control.try_send(id.clone()) {
                Err(mpsc::error::TrySendError::Full(_)) => Admit::Refuse(CLOSE_BUSY, "busy"),
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    Admit::Refuse(CLOSE_OFFLINE, "host offline")
                }
                Ok(()) => {
                    let (tx, rx) = oneshot::channel();
                    r.pending.insert(id.clone(), tx);
                    Admit::Wait(rx, id)
                }
            },
        }
    };
    let (rx, id) = match admit {
        Admit::Refuse(code, why) => return close(ws, code, why).await,
        Admit::Wait(rx, id) => (rx, id),
    };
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
            _ = state.disallowed(&room) => break Waited::Dropped,
        }
    };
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
    let dropped = matches!(waited, Waited::Dropped);
    let owner = async move {
        if let Some(h) = buffered {
            if dropped {
                close(h.ws, CLOSE_FORBIDDEN, "room not allowed").await
            } else {
                close(h.ws, CLOSE_OFFLINE, "phone gone").await
            }
        }
    };
    match waited {
        Waited::Host(host) => {
            log(&room, "spliced");
            let stop = state.disallowed(&room);
            let how = splice(ws, host.ws, state.limits.idle, early, stop).await;
            drop(guard);
            log(&room, &format!("pair closed: {how}"));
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
        Waited::Dropped => {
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
    /// An allow-list reload dropped the room.
    Dropped,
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
}

type Sink = tokio::sync::Mutex<SplitSink<Ws, Message>>;

/// Forward every binary message from `rx` to `tx` as is. Ping and Pong are per hop: they count
/// as this leg's activity (`act`) and go no further, so neither end can take the relay's
/// answers for the other end's.
async fn pump(rx: &mut SplitStream<Ws>, tx: &Sink, act: &Activity) -> End {
    loop {
        let m = match rx.next().await {
            Some(Ok(m)) => m,
            None => return End::Closed(None),
            Some(Err(WsError::Capacity(_))) => return End::Failed(1009),
            Some(Err(_)) => return End::Failed(1011),
        };
        act.touch();
        let out = match m {
            Message::Binary(_) => m,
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

/// What to tell (the side that was read, the side that was written) and why it ended.
type Verdict = (Option<CloseFrame>, Option<CloseFrame>, &'static str);

fn verdict(e: End) -> Verdict {
    match e {
        End::Closed(f) => (None, f.or_else(|| frame(1000, "closed")), "closed"),
        End::Violation => (
            frame(CLOSE_UNSUPPORTED, "binary only"),
            frame(CLOSE_UNSUPPORTED, "binary only"),
            "text frame",
        ),
        // The side that was read is the healthy one.
        End::Stalled => (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"),
        End::Failed(c) => (None, frame(c, "relay read error"), "read error"),
    }
}

/// Carry the pair until either side ends or either leg is silent for `idle`: the relay pings
/// each leg every `idle / 3`, and a leg that answers nothing is dead. Returns why it ended.
/// `early` is what the phone sent while waiting; it goes to the host first, unchanged.
/// `stop` resolving (a reload dropped the room) ends the pair with 4404 to `a` and 4403 to `b`.
/// It is raced in here, never by cancelling the splice from outside: the splice owns both
/// sockets, and dropping it would drop them without a close frame.
async fn splice(
    a: Ws,
    b: Ws,
    idle: Duration,
    early: Vec<Message>,
    stop: impl Future<Output = ()>,
) -> &'static str {
    tokio::pin!(stop);
    let dropped = || -> Verdict {
        (
            frame(CLOSE_OFFLINE, "host offline"),
            frame(CLOSE_FORBIDDEN, "room not allowed"),
            "room dropped by reload",
        )
    };
    let (a_tx, mut a_rx) = a.split();
    let (b_tx, mut b_rx) = b.split();
    let (a_tx, b_tx): (Sink, Sink) = (a_tx.into(), b_tx.into());
    let base = Instant::now();
    let (a_act, b_act) = (Activity::new(base), Activity::new(base));
    // None: all flushed; else how the pair ends.
    let mut early_end: Option<Verdict> = None;
    for m in early {
        tokio::select! {
            ok = send_on(&b_tx, m) => if !ok {
                early_end = Some((frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled"));
                break;
            },
            _ = &mut stop => { early_end = Some(dropped()); break }
        }
    }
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
            e = pump(&mut a_rx, &b_tx, &a_act) => verdict(e),
            e = pump(&mut b_rx, &a_tx, &b_act) => {
                let (src, dst, why) = verdict(e);
                (dst, src, why)
            },
            _ = watch => (frame(CLOSE_TIMEOUT, "idle"), frame(CLOSE_TIMEOUT, "idle"), "idle"),
            a_stalled = keepalive => if a_stalled {
                (None, frame(CLOSE_TIMEOUT, "peer stalled"), "peer stalled")
            } else {
                (frame(CLOSE_TIMEOUT, "peer stalled"), None, "peer stalled")
            },
            _ = &mut stop => dropped(),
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
        let e = parse_rooms(&format!("{a}\nshort\n")).unwrap_err().to_string();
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
