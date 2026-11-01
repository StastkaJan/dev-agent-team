//! dat-relay: a WebSocket forwarder that only ever sees Noise ciphertext.
//!
//! Endpoints (plain WS; TLS comes from a reverse proxy):
//! - `GET /v1/host/<room>`: the host's control socket. One per room; a newer one replaces the
//!   older, which is closed with 4409.
//! - `GET /v1/phone/<room>`: a phone. The relay tells the host `{"incoming":"<id>"}` on the
//!   control socket and waits for the host's data socket.
//! - `GET /v1/host/<room>/<id>`: the host's data socket for that phone. Binary messages are
//!   forwarded both ways untouched.
//!
//! Every client is untrusted: memory per connection is bounded by the message cap, every wait
//! has a timeout, nothing here parses a binary frame, and payloads are never logged.
use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use futures_util::future::try_join_all;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

/// One Noise message (copy of dat-remote's `wire::MAX_NOISE`, kept here so the relay stays tiny).
pub const MAX_NOISE: usize = 65535;

pub const CLOSE_UNSUPPORTED: u16 = 1003;
pub const CLOSE_POLICY: u16 = 1008;
pub const CLOSE_BAD_ROOM: u16 = 4400;
pub const CLOSE_OFFLINE: u16 = 4404;
pub const CLOSE_TIMEOUT: u16 = 4408;
pub const CLOSE_REPLACED: u16 = 4409;
pub const CLOSE_BUSY: u16 = 4429;

/// The WebSocket upgrade must finish within this.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upgrades in progress at once, across all clients.
const MAX_UPGRADES: usize = 256;
/// A single send to a peer that stopped reading fails after this.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// A close frame gets this long to be sent, and the peer this long to answer it.
const CLOSE_TIMEOUT_EACH: Duration = Duration::from_secs(2);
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
    gen: AtomicU64,
    upgrades: Arc<Semaphore>,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct IpGuard {
    state: Arc<State>,
    ip: IpAddr,
}

impl Drop for IpGuard {
    fn drop(&mut self) {
        let mut ips = locked(&self.state.ips);
        if let Some(n) = ips.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                ips.remove(&self.ip);
            }
        }
    }
}

impl State {
    fn ip_slot(self: &Arc<Self>, ip: IpAddr) -> Option<IpGuard> {
        let mut ips = locked(&self.ips);
        let n = ips.entry(ip).or_insert(0);
        if *n >= self.limits.max_per_ip {
            return None;
        }
        *n += 1;
        Some(IpGuard {
            state: self.clone(),
            ip,
        })
    }
}

/// Serve on the listeners until the future is dropped or an accept fails.
pub async fn run(listeners: Vec<TcpListener>, limits: Limits) -> Result<()> {
    let state = Arc::new(State {
        limits,
        rooms: Mutex::new(HashMap::new()),
        ips: Mutex::new(HashMap::new()),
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
    /// A well-formed path with a room or connection id that isn't 22 base64url characters.
    BadId,
}

fn valid_id(s: &str) -> bool {
    s.len() == 22
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// None for a path that isn't one of ours at all.
fn route(path: &str) -> Option<Route> {
    let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    let r = match parts.as_slice() {
        ["v1", "host", room] => (vec![*room], Route::Control(room.to_string())),
        ["v1", "phone", room] => (vec![*room], Route::Phone(room.to_string())),
        ["v1", "host", room, id] => (
            vec![*room, *id],
            Route::Data(room.to_string(), id.to_string()),
        ),
        _ => return None,
    };
    Some(if r.0.iter().all(|s| valid_id(s)) {
        r.1
    } else {
        Route::BadId
    })
}

fn forwarded_ip(h: &str) -> Option<IpAddr> {
    h.rsplit(',').next()?.trim().parse().ok()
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
    // Before the upgrade the per-IP slot is keyed by the TCP peer, unless a proxy fronts us
    // (then every peer is the proxy and the slot is taken after the upgrade).
    let pre_slot = if state.limits.trust_forwarded {
        None
    } else {
        match state.ip_slot(peer.ip()) {
            Some(g) => Some(g),
            None => return,
        }
    };
    let Ok(permit) = state.upgrades.clone().try_acquire_owned() else {
        return;
    };
    let found: Found = Arc::new(Mutex::new(None));
    let slot = found.clone();
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        match route(req.uri().path()) {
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
    drop(permit);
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
        Route::Control(room) => control(state, ws, room, guard).await,
        Route::Phone(room) => phone(state, ws, room, guard).await,
        Route::Data(room, id) => {
            let tx = locked(&state.rooms)
                .get_mut(&room)
                .and_then(|r| r.pending.remove(&id));
            match tx {
                None => close(ws, CLOSE_OFFLINE, "unknown connection").await,
                Some(tx) => {
                    if let Err(h) = tx.send(Handoff { ws, _guard: guard }) {
                        close(h.ws, CLOSE_OFFLINE, "phone gone").await;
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
    let mut tick = tokio::time::interval_at(
        tokio::time::Instant::now() + idle / 3,
        (idle / 3).max(Duration::from_millis(10)),
    );
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heard = Instant::now();
    let mut replaced = false;
    let mut violation = false;
    loop {
        tokio::select! {
            id = rx.recv() => match id {
                Some(id) => {
                    let text = format!("{{\"incoming\":\"{id}\"}}");
                    if !send(&mut ws, Message::Text(text.into())).await { break }
                }
                None => { replaced = true; break }
            },
            _ = tick.tick() => {
                if heard.elapsed() >= idle { break }
                if !send(&mut ws, Message::Ping(Vec::new().into())).await { break }
            }
            m = ws.next() => match m {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                // The host says nothing on the control socket.
                Some(Ok(_)) => { violation = true; break }
            },
        }
    }
    if replaced {
        log(&room, "host replaced");
        return close(ws, CLOSE_REPLACED, "replaced").await;
    }
    {
        let mut rooms = locked(&state.rooms);
        if rooms.get(&room).is_some_and(|r| r.gen == gen) {
            // Dropping the pending senders fails the waiting phones right away.
            rooms.remove(&room);
        }
    }
    log(&room, "host gone");
    if violation {
        close(ws, CLOSE_POLICY, "control socket is for the relay only").await;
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
    match tokio::time::timeout(state.limits.splice_timeout, rx).await {
        Ok(Ok(host)) => {
            log(&room, "spliced");
            let how = splice(ws, host.ws, state.limits.idle).await;
            drop(guard);
            log(&room, &format!("pair closed: {how}"));
        }
        Ok(Err(_)) => close(ws, CLOSE_OFFLINE, "host offline").await,
        Err(_) => {
            if let Some(r) = locked(&state.rooms).get_mut(&room) {
                r.pending.remove(&id);
            }
            log(&room, "splice timeout");
            close(ws, CLOSE_TIMEOUT, "splice timeout").await;
        }
    }
}

/// Milliseconds since `base` of the last traffic either way.
struct Activity {
    base: Instant,
    last: AtomicU64,
}

impl Activity {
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
}

/// Forward every binary message (and ping/pong) from `rx` to `tx` as is.
async fn pump(rx: &mut SplitStream<Ws>, tx: &mut SplitSink<Ws, Message>, act: &Activity) -> End {
    loop {
        let m = match rx.next().await {
            Some(Ok(m)) => m,
            _ => return End::Closed(None),
        };
        let out = match m {
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => m,
            Message::Close(f) => return End::Closed(f),
            // Text frames have no place on a data socket.
            Message::Text(_) | Message::Frame(_) => return End::Violation,
        };
        act.touch();
        if !matches!(
            tokio::time::timeout(WRITE_TIMEOUT, tx.send(out)).await,
            Ok(Ok(()))
        ) {
            return End::Stalled;
        }
    }
}

/// Carry the pair until either side ends or both are silent for `idle`. Returns why it ended.
async fn splice(a: Ws, b: Ws, idle: Duration) -> &'static str {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();
    let act = Activity {
        base: Instant::now(),
        last: AtomicU64::new(0),
    };
    let watch = async {
        loop {
            let quiet = act.since();
            if quiet >= idle {
                return;
            }
            tokio::time::sleep(idle - quiet).await;
        }
    };
    // (close for a, close for b, reason)
    let (to_a, to_b, why) = tokio::select! {
        e = pump(&mut a_rx, &mut b_tx, &act) => match e {
            End::Closed(f) => (None, f.or_else(|| plain(1000, "closed")), "phone closed"),
            End::Violation => (frame(CLOSE_UNSUPPORTED, "binary only"), frame(CLOSE_UNSUPPORTED, "binary only"), "text frame"),
            End::Stalled => (None, frame(CLOSE_TIMEOUT, "peer stalled"), "host stalled"),
        },
        e = pump(&mut b_rx, &mut a_tx, &act) => match e {
            End::Closed(f) => (f.or_else(|| plain(1000, "closed")), None, "host closed"),
            End::Violation => (frame(CLOSE_UNSUPPORTED, "binary only"), frame(CLOSE_UNSUPPORTED, "binary only"), "text frame"),
            End::Stalled => (frame(CLOSE_TIMEOUT, "peer stalled"), None, "phone stalled"),
        },
        _ = watch => (frame(CLOSE_TIMEOUT, "idle"), frame(CLOSE_TIMEOUT, "idle"), "idle"),
    };
    // A message over the cap surfaces as a read error: close the other side too.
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

fn plain(code: u16, reason: &str) -> Option<CloseFrame> {
    frame(code, reason)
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
