//! The host side: listeners, the per-connection loop and the inbox/devices poll.
pub mod dispatch;
pub mod pty;
pub mod store;
pub mod term;

use crate::frames::{FrameIo, Plain};
use crate::local::UnixLink;
use crate::msg::{Msg, PairedReply};
use crate::noise::{self, fingerprint, Accepted, Keypair, Purpose, Secure, Stamp};
use crate::wire::Frame;
use crate::ws::{self, WsLink};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_api::Host;
use futures_util::FutureExt;
use pty::{Attachment, TermOut};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use term::{TermConfig, Terms};
use tokio::net::{TcpListener, TcpSocket, TcpStream, UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{header, HeaderValue, StatusCode};

/// WebSocket upgrade plus Noise handshake (and the pairing request) must finish within this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Unauthenticated handshakes in progress at once; past this new connections are dropped.
const MAX_HANDSHAKES: usize = 64;
/// Unauthenticated handshakes in progress from one IP address.
const MAX_HANDSHAKES_PER_IP: usize = 8;
/// Unauthenticated handshakes in progress through the relay (every relayed phone shares the
/// host's one room, so this stands in for the per-IP cap).
const MAX_HANDSHAKES_PER_ROOM: usize = 8;
/// Dialing the relay (control or data socket) must finish within this.
const RELAY_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Reconnect pauses for the relay control socket.
const RELAY_BACKOFF_FIRST: Duration = Duration::from_secs(1);
const RELAY_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// The relay's close code for a control socket another host (same secret) took over.
const RELAY_REPLACED: u16 = 4409;
/// The relay's close code for a missing or malformed host secret.
const RELAY_BAD_ROOM: u16 = 4400;
/// The relay's close code for a room not on its allow-list.
const RELAY_FORBIDDEN: u16 = 4403;
/// Calls one device may have running; past this further calls are answered "busy".
const MAX_INFLIGHT: usize = 32;
/// "refused" log lines per window; the rest are counted.
const REFUSALS_PER_WINDOW: u32 = 20;
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);
/// Terminal output chunks handled per wake of the loop, so a chatty pty can't starve events.
const TERM_BURST: usize = 16;
/// Coalesced terminal output per frame, at most. Coalescing stops while one more pty read
/// (`pty::CHUNK`) could still overshoot it.
const MAX_TERM_FRAME: usize = 64 * 1024;
/// Events sent per fairness pass.
const EVENT_BURST: usize = 16;
/// A `tmux attach` that hasn't started by then fails the call.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// root/data/remote
pub fn remote_dir(root: &Path) -> PathBuf {
    root.join("data/remote")
}

/// /proc/sys/kernel/hostname, trimmed, else "dat host".
pub fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dat host".into())
}

#[derive(Clone, Copy)]
struct Tuning {
    poll_every: Duration,
    write_timeout: Duration,
    ping_every: Duration,
    idle_after: Duration,
}

pub struct Server {
    host: Arc<Host>,
    dir: PathBuf,
    key: Keypair,
    listeners: Vec<TcpListener>,
    /// The desktop's local socket; made a tokio listener in `run`.
    local: Option<std::os::unix::net::UnixListener>,
    terms: Option<Terms>,
    tuning: Tuning,
    relay: Option<Relay>,
}

/// Where the host takes phones through a relay, and the secret that owns its room.
struct Relay {
    /// `ws://host:port[/prefix]`, without a trailing slash.
    url: String,
    secret: String,
}

impl Relay {
    async fn dial(
        &self,
        path: &str,
    ) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>>
    {
        let url = format!("{}{path}", self.url);
        tokio::time::timeout(
            RELAY_DIAL_TIMEOUT,
            ws::dial_url(&url, &[(crate::RELAY_SECRET_HEADER, &self.secret)]),
        )
        .await
        .map_err(|_| anyhow!("timed out"))?
    }
}

impl Server {
    /// Binds every address in `listen` (an empty list binds nothing). Loads or creates data/remote/host.key.
    pub async fn bind(host: Arc<Host>, listen: &[String]) -> Result<Server> {
        let dir = remote_dir(&host.root);
        store::ensure_dir(&dir)?;
        let key = Keypair::load_or_create(&dir.join("host.key"))?;
        let mut listeners = vec![];
        for a in listen {
            let addr: SocketAddr = a
                .parse()
                .with_context(|| format!("bad listen address {a}"))?;
            let sock = if addr.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            sock.set_reuseaddr(true)?;
            sock.bind(addr).with_context(|| format!("bind {addr}"))?;
            listeners.push(sock.listen(128)?);
        }
        let tuning = Tuning {
            poll_every: Duration::from_secs(3),
            write_timeout: Duration::from_secs(15),
            ping_every: Duration::from_secs(30),
            idle_after: Duration::from_secs(90),
        };
        Ok(Server {
            host,
            dir,
            key,
            listeners,
            local: None,
            terms: None,
            tuning,
            relay: None,
        })
    }

    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners
            .iter()
            .filter_map(|l| l.local_addr().ok())
            .collect()
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.key.public.clone()
    }

    /// Also serve plaintext frames on a unix socket at `path`, for the desktop on this machine.
    /// A stale socket there is replaced; one that answers belongs to another server and is left
    /// alone (an error). The socket is 0600 and its directory 0700: those modes are the access
    /// check, as local connections carry no device key.
    pub fn local_socket(mut self, path: &Path) -> Result<Server> {
        self.bind_local(path)?;
        Ok(self)
    }

    /// `local_socket` in place, so a failure leaves the server usable without the socket.
    pub fn bind_local(&mut self, path: &Path) -> Result<()> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let dir = path
            .parent()
            .ok_or_else(|| anyhow!("bad local socket path {}", path.display()))?;
        store::ensure_dir(dir)?;
        match std::fs::symlink_metadata(path) {
            Ok(m) if m.file_type().is_socket() => {
                if std::os::unix::net::UnixStream::connect(path).is_ok() {
                    bail!("another dat remote serve is running on {}", path.display());
                }
                std::fs::remove_file(path)
                    .with_context(|| format!("remove stale {}", path.display()))?
            }
            Ok(_) => bail!("{} exists and is not a socket", path.display()),
            Err(_) => {}
        }
        let l = std::os::unix::net::UnixListener::bind(path)
            .with_context(|| format!("bind {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        l.set_nonblocking(true)?;
        self.local = Some(l);
        Ok(())
    }

    /// Serve the terminal calls (tmux on `cfg.socket`, conf in data/remote/tmux.conf).
    /// Without this every `term_*` call fails with "terminals are not enabled on this host".
    pub fn terminals(mut self, cfg: TermConfig) -> Server {
        self.terms = Some(Terms::new(cfg, &self.dir));
        self
    }

    /// Also take phones through the relay at `url` (`ws://host:port`), owning the room of
    /// `secret` (sent in a header, never logged). The control socket is kept up with backoff;
    /// each phone the relay announces is dialed in and served like a direct connection.
    pub fn relay(mut self, url: String, secret: String) -> Server {
        self.relay = Some(Relay {
            url: url.trim_end_matches('/').to_string(),
            secret,
        });
        self
    }

    /// Inbox poll + device-list refresh period (default 3 s; tests use less).
    pub fn poll_every(mut self, d: Duration) -> Server {
        self.tuning.poll_every = d;
        self
    }

    /// A send to a phone that takes longer closes it (default 15 s).
    pub fn write_timeout(mut self, d: Duration) -> Server {
        self.tuning.write_timeout = d;
        self
    }

    /// Ping devices every `ping` and close one silent for `idle` (default 30 s / 90 s).
    pub fn keepalive(mut self, ping: Duration, idle: Duration) -> Server {
        self.tuning.ping_every = ping;
        self.tuning.idle_after = idle;
        self
    }

    /// Serve until dropped; dropping (or aborting) it drops every connection.
    pub async fn run(self) -> Result<()> {
        let (allowed_tx, allowed) = watch::channel(load_allowed(&self.dir).unwrap_or_else(|e| {
            log(&self.dir, &format!("devices.json: {e:#}"));
            HashSet::new()
        }));
        let stamps = store::devices(&self.dir)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|d| {
                Some((
                    B64.decode(d.pubkey).ok()?,
                    store::stamp_from_hex(d.last_hs.as_deref()?)?,
                ))
            })
            .collect();
        let ctx = Arc::new(Ctx {
            host: self.host,
            dir: self.dir,
            key: self.key,
            tuning: self.tuning,
            terms: self.terms.map(Arc::new),
            allowed_tx,
            allowed,
            events: broadcast::channel(64).0,
            handshakes: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
            per_ip: Arc::default(),
            stamps: std::sync::Mutex::new(stamps),
            generations: std::sync::Mutex::default(),
            refusals: std::sync::Mutex::new(Refusals::new(Instant::now())),
            refreshing: std::sync::Mutex::new(()),
            sessions: Arc::default(),
        });
        let mut tasks = JoinSet::new();
        // conn_tx stays alive here, so an empty listen list still runs the poll loops.
        let (conn_tx, mut conn_rx) = mpsc::channel::<Arrival>(64);
        for l in self.listeners {
            tasks.spawn(accept_loop(ctx.clone(), l, conn_tx.clone()));
        }
        let relay = self.relay.map(Arc::new);
        if let Some(r) = &relay {
            tasks.spawn(relay_loop(ctx.clone(), r.clone(), conn_tx.clone()));
        }
        let (local_tx, mut local_rx) = mpsc::channel::<UnixStream>(64);
        if let Some(l) = self.local {
            tasks.spawn(local_accept_loop(
                ctx.clone(),
                UnixListener::from_std(l)?,
                local_tx.clone(),
            ));
        }
        tasks.spawn(inbox_loop(ctx.clone()));
        tasks.spawn(devices_loop(ctx.clone()));
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                Some(a) = conn_rx.recv() => match a {
                    Arrival::Tcp(stream, peer, gate) => { conns.spawn(connection(ctx.clone(), stream, peer, gate)); }
                    Arrival::Relay(id, gate, deadline) => {
                        if let Some(r) = &relay {
                            conns.spawn(relayed(ctx.clone(), r.clone(), id, gate, deadline));
                        }
                    }
                },
                Some(stream) = local_rx.recv() => { conns.spawn(local(ctx.clone(), stream)); }
                Some(_) = conns.join_next() => {}
                Some(r) = tasks.join_next() => { r.map_err(|e| anyhow!("server task failed: {e}"))?; }
            }
        }
    }
}

struct Ctx {
    host: Arc<Host>,
    dir: PathBuf,
    key: Keypair,
    tuning: Tuning,
    terms: Option<Arc<Terms>>,
    allowed_tx: watch::Sender<HashSet<Vec<u8>>>,
    allowed: watch::Receiver<HashSet<Vec<u8>>>,
    events: broadcast::Sender<(String, Value)>,
    handshakes: Arc<Semaphore>,
    /// Handshakes in progress per peer IP (and through the relay).
    per_ip: Arc<std::sync::Mutex<HashMap<Origin, usize>>>,
    /// Newest accepted handshake stamp per device key (persisted as `last_hs`).
    stamps: std::sync::Mutex<HashMap<Vec<u8>, Stamp>>,
    /// The newest admitted stamp per device key; a connection admitted with an older one leaves.
    generations: std::sync::Mutex<HashMap<Vec<u8>, watch::Sender<Stamp>>>,
    refusals: std::sync::Mutex<Refusals>,
    /// Serializes `refresh`, so a slow, stale reload can't overwrite a fresher one.
    refreshing: std::sync::Mutex<()>,
    /// The last attachment session number handed out, on any connection: a number never
    /// repeats within a server run, so a stale one from an older connection means nothing.
    sessions: Arc<AtomicU32>,
}

/// What a pre-auth slot is counted against.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Origin {
    Ip(IpAddr),
    /// The host's relay room.
    Relay,
}

impl Origin {
    fn cap(self) -> usize {
        match self {
            Origin::Ip(_) => MAX_HANDSHAKES_PER_IP,
            Origin::Relay => MAX_HANDSHAKES_PER_ROOM,
        }
    }
}

/// A new connection and its handshake slot.
enum Arrival {
    Tcp(TcpStream, SocketAddr, Gate),
    /// A phone the relay announced; its data socket is still to be dialed.
    Relay(String, Gate, tokio::time::Instant),
}

/// A slot for one unauthenticated handshake; freed when dropped.
struct Gate {
    _permit: OwnedSemaphorePermit,
    origin: Origin,
    per_ip: Arc<std::sync::Mutex<HashMap<Origin, usize>>>,
}

impl Drop for Gate {
    fn drop(&mut self) {
        let mut m = self.per_ip.lock().expect("per-ip lock");
        if let Some(n) = m.get_mut(&self.origin) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.origin);
            }
        }
    }
}

impl Ctx {
    /// Admit a known device whose stamp is newer than the last accepted one, and record it.
    /// A phone whose clock went backwards is refused until its clock passes the stored stamp;
    /// that's the price of refusing replayed handshakes without a round trip.
    /// Newest wins: the admitted stamp becomes the device's generation here, under the same
    /// lock, so generations follow stamp order even when handshakes finish out of order.
    fn check(&self, key: &[u8], stamp: &Stamp) -> Result<(), &'static str> {
        if !self.allowed.borrow().contains(key) {
            return Err("unknown device");
        }
        let mut m = self.stamps.lock().expect("stamps lock");
        if m.get(key).is_some_and(|last| stamp <= last) {
            return Err("replayed handshake");
        }
        m.insert(key.to_vec(), *stamp);
        self.generations
            .lock()
            .expect("generations lock")
            .entry(key.to_vec())
            .or_insert_with(|| watch::channel(*stamp).0)
            .send_replace(*stamp);
        Ok(())
    }

    /// The device's generation (its newest admitted stamp), seen as of now.
    fn generation(&self, key: &[u8]) -> Option<watch::Receiver<Stamp>> {
        let m = self.generations.lock().expect("generations lock");
        let mut rx = m.get(key)?.subscribe();
        rx.borrow_and_update();
        Some(rx)
    }

    /// A handshake slot for `origin`, or None when the global or its own cap (per IP, or per
    /// relay room) is reached.
    fn admit(&self, origin: Origin) -> Option<Gate> {
        let mut m = self.per_ip.lock().expect("per-ip lock");
        if m.get(&origin).is_some_and(|n| *n >= origin.cap()) {
            return None;
        }
        let permit = self.handshakes.clone().try_acquire_owned().ok()?;
        *m.entry(origin).or_insert(0) += 1;
        Some(Gate {
            _permit: permit,
            origin,
            per_ip: self.per_ip.clone(),
        })
    }

    /// Reload devices.json into the allowed set.
    fn refresh(&self) {
        let _one = self.refreshing.lock().expect("refresh lock");
        match load_allowed(&self.dir) {
            Ok(set) => {
                self.allowed_tx.send_if_modified(|cur| {
                    let changed = *cur != set;
                    if changed {
                        *cur = set;
                    }
                    changed
                });
            }
            Err(e) => log(&self.dir, &format!("devices.json: {e:#}")),
        }
    }

    /// A rate-limited "refused" line; `None` only rolls the window over.
    fn refused(&self, line: Option<String>) {
        let lines = self
            .refusals
            .lock()
            .expect("refusals lock")
            .note(Instant::now(), line);
        for l in lines {
            log(&self.dir, &l);
        }
    }
}

/// At most REFUSALS_PER_WINDOW lines per window, then one count when it rolls over.
struct Refusals {
    start: Instant,
    logged: u32,
    dropped: u32,
}

impl Refusals {
    fn new(now: Instant) -> Refusals {
        Refusals {
            start: now,
            logged: 0,
            dropped: 0,
        }
    }

    /// The lines to write now.
    fn note(&mut self, now: Instant, line: Option<String>) -> Vec<String> {
        let mut out = vec![];
        if now.duration_since(self.start) >= REFUSAL_WINDOW {
            if self.dropped > 0 {
                out.push(format!("… {} refusals not logged", self.dropped));
            }
            *self = Refusals::new(now);
        }
        if let Some(l) = line {
            if self.logged < REFUSALS_PER_WINDOW {
                self.logged += 1;
                out.push(l);
            } else {
                self.dropped += 1;
            }
        }
        out
    }
}

fn load_allowed(dir: &Path) -> Result<HashSet<Vec<u8>>> {
    Ok(store::devices(dir)?
        .into_iter()
        .filter_map(|d| B64.decode(d.pubkey).ok())
        .collect())
}

/// One timestamped line in remote.log; logging never fails the caller.
fn log(dir: &Path, line: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("remote.log"));
    if let Ok(mut f) = f {
        let _ = writeln!(f, "{} {line}", dat_api::now());
    }
}

/// Drops a connection at once when no handshake slot is free, so idle peers can't queue up
/// file descriptors. Accept errors (EMFILE…) back off 100 ms, doubling to 1 s while they repeat.
async fn accept_loop(ctx: Arc<Ctx>, l: TcpListener, tx: mpsc::Sender<Arrival>) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, peer)) => {
                pause = Duration::ZERO;
                let Some(gate) = ctx.admit(Origin::Ip(peer.ip())) else {
                    drop(stream);
                    ctx.refused(Some(format!("refused {peer}: too many handshakes")));
                    continue;
                };
                if tx.send(Arrival::Tcp(stream, peer, gate)).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                ctx.refused(Some(format!("accept: {e}")));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

/// Local peers skip the handshake gate: the socket's file mode already admitted them.
async fn local_accept_loop(ctx: Arc<Ctx>, l: UnixListener, tx: mpsc::Sender<UnixStream>) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, _)) => {
                pause = Duration::ZERO;
                if tx.send(stream).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                ctx.refused(Some(format!("accept local: {e}")));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

fn ticker(every: Duration) -> tokio::time::Interval {
    let mut t = tokio::time::interval(every);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    t
}

async fn inbox_loop(ctx: Arc<Ctx>) {
    let mut watch = dat_api::InboxWatch::default();
    let mut tick = ticker(ctx.tuning.poll_every);
    loop {
        tick.tick().await;
        match watch.poll(&ctx.host).await {
            Ok(p) if p.changed => {
                let _ = ctx
                    .events
                    .send(("inbox-changed".into(), json!(p.open.len())));
            }
            Ok(_) => {}
            Err(e) => log(&ctx.dir, &format!("inbox poll: {e}")),
        }
    }
}

/// Separate from the inbox poll so a slow `dat` can't delay a revocation.
async fn devices_loop(ctx: Arc<Ctx>) {
    let mut tick = ticker(ctx.tuning.poll_every);
    loop {
        tick.tick().await;
        let c = ctx.clone();
        let _ = tokio::task::spawn_blocking(move || c.refresh()).await;
        ctx.refused(None);
    }
}

/// The relay control socket's last logged state; a line is written only when it changes, so a
/// relay that stays down costs one line, not one per retry.
#[derive(Default)]
struct RelayState(String);

impl RelayState {
    fn say(&mut self, dir: &Path, line: String) {
        if self.0 != line {
            log(dir, &line);
            self.0 = line;
        }
    }
}

/// How a control session ended.
enum ControlEnd {
    /// Another host with this secret took the room over (4409).
    Replaced,
    /// The relay refused the secret (4400): a configuration error.
    BadSecret,
    /// The relay doesn't allow this room (4403): a configuration error on the relay.
    Forbidden,
    /// `registered`: the relay pinged, so it took the room. `stable`: and the session lasted
    /// at least one keepalive period.
    Ended {
        registered: bool,
        stable: bool,
        why: String,
    },
}

/// Keep the relay control socket up, reconnecting with backoff (1 s → 30 s), and hand every
/// phone the relay announces to `run`. The backoff resets only after a stable session (the
/// relay registered the room and it lasted a keepalive period); a relay that refuses the
/// socket, or drops it at once, is retried ever more slowly, and a refused secret, a room
/// the relay doesn't allow or a takeover by another host at the slowest pace. Never logs the secret: it travels only in
/// the request header.
async fn relay_loop(ctx: Arc<Ctx>, relay: Arc<Relay>, tx: mpsc::Sender<Arrival>) {
    let mut state = RelayState::default();
    let mut pause = RELAY_BACKOFF_FIRST;
    loop {
        match relay.dial("/v1/host").await {
            Ok(ws) => match relay_control(&ctx, ws, &tx, &mut state).await {
                ControlEnd::Replaced => {
                    state.say(&ctx.dir, "relay: another host took this room over".into());
                    pause = RELAY_BACKOFF_MAX;
                }
                ControlEnd::BadSecret => {
                    state.say(
                        &ctx.dir,
                        "relay refused the host secret: run dat remote relay init again?".into(),
                    );
                    pause = RELAY_BACKOFF_MAX;
                }
                ControlEnd::Forbidden => {
                    state.say(
                        &ctx.dir,
                        "the relay doesn't allow this room: add --allow-room <room> on the relay \
                         (dat remote relay show prints the room)"
                            .into(),
                    );
                    pause = RELAY_BACKOFF_MAX;
                }
                ControlEnd::Ended {
                    registered,
                    stable,
                    why,
                } => {
                    if stable {
                        pause = RELAY_BACKOFF_FIRST;
                    }
                    if registered {
                        state.say(&ctx.dir, format!("relay lost: {why}"));
                    } else {
                        state.say(&ctx.dir, format!("relay refused: {why}"));
                    }
                }
            },
            Err(e) => state.say(&ctx.dir, format!("relay unreachable: {e:#}")),
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RELAY_BACKOFF_MAX);
    }
}

/// The relay's connection id: 16 bytes, base64url (it goes into the data socket's path).
fn relay_id(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    let id = v.get("incoming")?.as_str()?;
    (id.len() == 22
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| id.to_string())
}

/// One control session. It reads all the time, so the relay's pings are answered at once;
/// it pings the relay too and leaves a relay silent for the idle time.
async fn relay_control<S>(
    ctx: &Ctx,
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    tx: &mpsc::Sender<Arrival>,
    state: &mut RelayState,
) -> ControlEnd
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let started = Instant::now();
    let mut registered = false;
    let mut heard = Instant::now();
    let mut tick = ticker(ctx.tuning.ping_every);
    tick.tick().await;
    let ended = |registered: bool, why: String| ControlEnd::Ended {
        registered,
        stable: registered && started.elapsed() >= ctx.tuning.ping_every,
        why,
    };
    loop {
        tokio::select! {
            m = ws.next() => {
                let m = match m {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return ended(registered, format!("{:#}", anyhow::Error::from(e))),
                    None => return ended(registered, "connection closed".into()),
                };
                heard = Instant::now();
                match m {
                    Message::Ping(_) => {
                        if !registered {
                            // The relay pings right after registering the room.
                            registered = true;
                            state.say(&ctx.dir, "relay connected".into());
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Text(t) => match relay_id(t.as_str()) {
                        Some(id) => offer(ctx, tx, id),
                        None => return ended(registered, "unexpected control message".into()),
                    },
                    Message::Close(f) => {
                        return match f {
                            Some(f) if u16::from(f.code) == RELAY_REPLACED => ControlEnd::Replaced,
                            Some(f) if u16::from(f.code) == RELAY_BAD_ROOM => ControlEnd::BadSecret,
                            Some(f) if u16::from(f.code) == RELAY_FORBIDDEN => ControlEnd::Forbidden,
                            Some(f) => ended(registered, format!("{} {}", u16::from(f.code), f.reason)),
                            None => ended(registered, "closed".into()),
                        }
                    }
                    Message::Binary(_) | Message::Frame(_) => {
                        return ended(registered, "unexpected control message".into())
                    }
                }
            }
            _ = tick.tick() => {
                if heard.elapsed() >= ctx.tuning.idle_after {
                    return ended(registered, "relay silent".into());
                }
                let ping = tokio::time::timeout(ctx.tuning.write_timeout, ws.send(Message::Ping(Default::default())));
                if !matches!(ping.await, Ok(Ok(()))) {
                    return ended(registered, "relay stopped reading".into());
                }
            }
        }
    }
}

/// Take an announced phone if the room's pre-auth cap allows (else the relay times it out).
fn offer(ctx: &Ctx, tx: &mpsc::Sender<Arrival>, id: String) {
    let Some(gate) = ctx.admit(Origin::Relay) else {
        return ctx.refused(Some("refused relay phone: too many handshakes".into()));
    };
    // Every queued arrival holds a gate, and there are no more gates than queue slots, so
    // this only fails while the server is going away.
    // As for a direct connection, one HANDSHAKE_TIMEOUT covers the dial and the handshake.
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    if tx.try_send(Arrival::Relay(id, gate, deadline)).is_err() {
        ctx.refused(Some("refused relay phone: server busy".into()));
    }
}

/// Refuse every path but the protocol's with 426 "update the app".
/// The large Err type is the signature tungstenite requires.
#[allow(clippy::result_large_err)]
fn check_path(req: &Request, resp: Response) -> Result<Response, ErrorResponse> {
    if req.uri().path() == crate::PROTOCOL_PATH {
        return Ok(resp);
    }
    let mut r = ErrorResponse::new(Some("update the app".into()));
    *r.status_mut() = StatusCode::UPGRADE_REQUIRED;
    r.headers_mut()
        .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    Err(r)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

/// Send within the write timeout; a peer that stops reading is closed.
async fn send<F: FrameIo>(s: &mut F, f: &Frame, within: Duration) -> Result<()> {
    tokio::time::timeout(within, s.send(f))
        .await
        .map_err(|_| anyhow!("peer stopped reading"))?
}

fn json(m: &Msg) -> Frame {
    // Serializing a Msg cannot fail.
    Frame::Json(serde_json::to_value(m).unwrap_or_default())
}

fn answer(id: u64, r: Result<Value, String>) -> Msg {
    match r {
        Ok(ok) => Msg::Ok { id, ok },
        Err(err) => Msg::Err { id, err },
    }
}

/// The keepalive tick: close a peer nothing decrypted from for the idle time, else ping it
/// (within the write timeout): a WS ping for the hop and an encrypted `Ping` the phone itself
/// answers, so a relay that answers WS pings can't keep a dead phone looking alive.
fn keepalive<'a, F: FrameIo>(
    s: &'a mut F,
    ctx: &Ctx,
    n: u64,
) -> Result<impl std::future::Future<Output = Result<()>> + 'a> {
    if s.last_heard()
        .is_some_and(|h| h.elapsed() >= ctx.tuning.idle_after)
    {
        bail!("idle");
    }
    let wt = ctx.tuning.write_timeout;
    Ok(async move {
        tokio::time::timeout(wt, async {
            s.ping().await?;
            s.send(&json(&Msg::Ping { ping: n })).await
        })
        .await
        .map_err(|_| anyhow!("peer stopped reading"))?
    })
}

/// Run `f` on a blocking thread when there is a runtime (Attachment's Drop waits for its child).
fn off_runtime(f: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => drop(h.spawn_blocking(f)),
        Err(_) => f(),
    }
}

/// One connection's PTY attachments, keyed by session. They live and die with the connection.
#[derive(Default)]
struct Attachments(HashMap<u32, Attachment>);

impl Attachments {
    fn remove(&mut self, session: u32) -> bool {
        match self.0.remove(&session) {
            Some(a) => {
                off_runtime(move || drop(a));
                true
            }
            None => false,
        }
    }
}

impl Drop for Attachments {
    fn drop(&mut self) {
        let all = std::mem::take(&mut self.0);
        if !all.is_empty() {
            off_runtime(move || drop(all));
        }
    }
}

fn detached(session: u32, reason: &str) -> Frame {
    json(&Msg::Event {
        event: "term-detached".into(),
        payload: json!({ "session": session, "reason": reason }),
    })
}

/// A direct connection: the WebSocket upgrade, then `serve_ws`. `gate` is held through the
/// upgrade and the handshake only, and both share one HANDSHAKE_TIMEOUT.
async fn connection(ctx: Arc<Ctx>, stream: TcpStream, peer: SocketAddr, gate: Gate) {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let ws = tokio::time::timeout_at(
        deadline,
        tokio_tungstenite::accept_hdr_async_with_config(stream, check_path, Some(ws::config())),
    )
    .await;
    let e = match ws {
        Ok(Ok(ws)) => {
            return serve_ws(ctx, WsLink::new(ws), peer.to_string(), gate, deadline).await
        }
        Ok(Err(e)) => anyhow::Error::from(e),
        Err(_) => anyhow!("handshake timed out"),
    };
    drop(gate);
    ctx.refused(Some(format!("refused {peer}: {e:#}")));
}

/// A phone the relay announced: dial its data socket, then `serve_ws`. `deadline` (set when
/// the phone was offered) covers both, as HANDSHAKE_TIMEOUT covers upgrade and handshake.
async fn relayed(
    ctx: Arc<Ctx>,
    relay: Arc<Relay>,
    id: String,
    gate: Gate,
    deadline: tokio::time::Instant,
) {
    let dialed = tokio::time::timeout_at(deadline, relay.dial(&format!("/v1/host/{id}")))
        .await
        .unwrap_or_else(|_| Err(anyhow!("timed out")));
    match dialed {
        Ok(ws) => serve_ws(ctx, WsLink::new(ws), "relay phone".into(), gate, deadline).await,
        Err(e) => {
            drop(gate);
            ctx.refused(Some(format!("refused relay phone: dial: {e:#}")));
        }
    }
}

/// Everything after the WebSocket is up, the same for direct and relayed phones: the Noise
/// handshake (by `deadline`, holding `gate`), then the pairing or the device loop. `label`
/// names the peer in refusal lines.
async fn serve_ws<S>(
    ctx: Arc<Ctx>,
    link: WsLink<S>,
    label: String,
    gate: Gate,
    deadline: tokio::time::Instant,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let used_secret = std::sync::Mutex::new(None);
    let accepted = tokio::time::timeout_at(deadline, async {
        let dir = ctx.dir.clone();
        noise::accept(
            link,
            &ctx.key,
            Purpose::Phone,
            |k, stamp| ctx.check(k, stamp),
            // Only reads the pending secret: the pairing is consumed after it succeeds.
            || {
                let s = store::pending_secret(&dir, dat_api::now());
                *used_secret.lock().expect("secret lock") = s;
                s
            },
        )
        .await
    })
    .await
    .unwrap_or_else(|_| Err(anyhow!("handshake timed out")));
    drop(gate);
    let s = match accepted {
        Ok(a) => a,
        Err(e) => return ctx.refused(Some(format!("refused {label}: {e:#}"))),
    };
    let (res, fp) = match s {
        Accepted::Pairing(s) => {
            let fp = fingerprint(s.remote_key());
            let secret = used_secret.lock().expect("secret lock").take();
            (pairing(&ctx, s, secret).await, fp)
        }
        Accepted::Device(s, stamp) => {
            let fp = fingerprint(s.remote_key());
            let key = s.remote_key().to_vec();
            (device(&ctx, s, Some((key, stamp))).await, fp)
        }
    };
    if let Err(e) = res {
        log(&ctx.dir, &format!("closed {fp}: {e:#}"));
    }
}

/// A desktop on the local socket: no key, so no stamp, take-over, touch or revocation.
async fn local(ctx: Arc<Ctx>, stream: UnixStream) {
    if let Err(e) = device(&ctx, Plain::new(UnixLink::new(stream)), None).await {
        log(&ctx.dir, &format!("closed local: {e:#}"));
    }
}

async fn pairing<L: noise::Link>(
    ctx: &Ctx,
    mut s: Secure<L>,
    secret: Option<[u8; 32]>,
) -> Result<()> {
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, s.recv())
        .await
        .map_err(|_| anyhow!("no pairing request"))??;
    let Some(Frame::Json(v)) = first else {
        bail!("no pairing request")
    };
    let Ok(Msg::Pair { pair }) = serde_json::from_value::<Msg>(v) else {
        bail!("first message is not a pairing request")
    };
    let secret = secret.ok_or_else(|| anyhow!("no pairing open"))?;
    let (dir, name, key) = (
        ctx.dir.clone(),
        pair.device_name.clone(),
        s.remote_key().to_vec(),
    );
    let d =
        blocking(move || store::consume_pairing(&dir, secret, &name, &key, dat_api::now())).await?;
    log(
        &ctx.dir,
        &format!("paired {} {}", d.name, fingerprint(s.remote_key())),
    );
    // Before the reply, so the phone can connect as soon as it hears back.
    ctx.refresh();
    let reply = Msg::Paired {
        paired: PairedReply {
            host_name: host_name(),
            device_name: d.name,
        },
    };
    send(&mut s, &json(&reply), ctx.tuning.write_timeout).await
}

/// `changed()` of a watch that may be absent; an absent one never changes.
async fn changed<T>(rx: &mut Option<watch::Receiver<T>>) -> Result<(), watch::error::RecvError> {
    match rx {
        Some(r) => r.changed().await,
        None => std::future::pending().await,
    }
}

/// A connection's terminal state: its attachments and the one channel their output comes on.
struct Terminals {
    terms: Option<Arc<Terms>>,
    attached: Attachments,
    /// The server-wide session counter (`Ctx::sessions`).
    next: Arc<AtomicU32>,
    tx: mpsc::UnboundedSender<TermOut>,
    out: mpsc::UnboundedReceiver<TermOut>,
    /// An item a full burst took but didn't send; it goes first.
    held: Option<TermOut>,
}

impl Terminals {
    fn new(terms: Option<Arc<Terms>>, next: Arc<AtomicU32>) -> Terminals {
        let (tx, out) = mpsc::unbounded_channel();
        Terminals {
            terms,
            attached: Attachments::default(),
            next,
            tx,
            out,
            held: None,
        }
    }

    /// A `term_*` call: the answer to send now, or None when it was queued on `calls`.
    async fn call(
        &mut self,
        id: u64,
        call: &str,
        args: Value,
        calls: &mut JoinSet<Msg>,
    ) -> Option<Msg> {
        let Some(t) = self.terms.clone() else {
            return Some(Msg::Err {
                id,
                err: term::NOT_ENABLED.into(),
            });
        };
        let r = match call {
            "term_attach" => self.attach(t, &args).await,
            "term_resize" => term::arg::<u32>(&args, "session").and_then(|session| {
                let (cols, rows) = term::dims(&args)?;
                match self.attached.0.get(&session) {
                    Some(a) => a.resize(cols, rows).map_err(|e| format!("{e:#}")),
                    None => Ok(()),
                }
                .map(|_| Value::Null)
            }),
            "term_detach" => term::arg::<u32>(&args, "session").map(|session| {
                self.attached.remove(session);
                Value::Null
            }),
            _ => {
                let call = call.to_string();
                calls.spawn(async move {
                    let r = tokio::task::spawn_blocking(move || t.call(&call, &args))
                        .await
                        .unwrap_or_else(|_| Err("internal error".into()));
                    answer(id, r)
                });
                return None;
            }
        };
        Some(answer(id, r))
    }

    /// Spawns the attach client off the async threads. It is in the map before the loop reads
    /// its first output, and the `{session}` answer goes out before that output.
    async fn attach(&mut self, t: Arc<Terms>, args: &Value) -> Result<Value, String> {
        let id: String = term::arg(args, "id")?;
        let (cols, rows) = term::dims(args)?;
        if self.attached.0.len() >= t.max_attached() {
            return Err("too many attached terminals".into());
        }
        let session = loop {
            match self.next.fetch_add(1, Ordering::Relaxed).wrapping_add(1) {
                0 => continue,
                n => break n,
            }
        };
        let tx = self.tx.clone();
        // On a timeout the task runs on; its late Attachment drops on that blocking thread.
        let a = tokio::time::timeout(
            ATTACH_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                let argv = t.attach_argv(&id)?;
                Attachment::spawn(&argv, cols, rows, session, tx).map_err(|e| format!("{e:#}"))
            }),
        )
        .await
        .map_err(|_| "terminal attach timed out".to_string())?
        .unwrap_or_else(|_| Err("internal error".into()))?;
        // Session numbers wrap after u32::MAX attaches; a live one still holding the reused
        // number is replaced (dropped off the runtime) rather than shadowed.
        if let Some(old) = self.attached.0.insert(session, a) {
            off_runtime(move || drop(old));
        }
        Ok(json!({ "session": session }))
    }

    /// The next output item: one held back by the last burst first, else the channel's.
    /// Cancel-safe: a held item is returned on the first poll.
    async fn next_out(&mut self) -> Option<TermOut> {
        match self.held.take() {
            Some(o) => Some(o),
            None => self.out.recv().await,
        }
    }

    fn try_next_out(&mut self) -> Option<TermOut> {
        self.held.take().or_else(|| self.out.try_recv().ok())
    }

    /// Up to TERM_BURST frames of output, starting with `first`. Adjacent chunks of one session
    /// go out as one frame of at most MAX_TERM_FRAME bytes: a pty often reads a line at a time,
    /// and one send per line would stall the reader (backpressure) long before the link is full.
    /// Output of a session already dropped (detach, input lagging, ended) is ignored.
    async fn output<F: FrameIo>(&mut self, s: &mut F, first: TermOut, wt: Duration) -> Result<()> {
        let mut next = Some(first);
        let mut frames = 0;
        while let Some(o) = next.take() {
            frames += 1;
            match o {
                TermOut::Data(session, mut data) => {
                    let mut chunks = 1;
                    while data.len() + pty::CHUNK <= MAX_TERM_FRAME {
                        match self.out.try_recv() {
                            Ok(TermOut::Data(s2, more)) if s2 == session => {
                                data.extend_from_slice(&more);
                                chunks += 1;
                            }
                            Ok(other) => {
                                next = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if self.attached.0.contains_key(&session) {
                        send(s, &Frame::Term { session, data }, wt).await?;
                        if let Some(a) = self.attached.0.get(&session) {
                            for _ in 0..chunks {
                                a.sent_one();
                            }
                        }
                    }
                }
                TermOut::Ended(session, why) => {
                    if self.attached.remove(session) {
                        send(s, &detached(session, why), wt).await?;
                    }
                }
            }
            if frames >= TERM_BURST {
                // An item already taken goes first next time.
                self.held = next.take();
                break;
            }
            if next.is_none() {
                next = self.out.try_recv().ok();
            }
        }
        Ok(())
    }

    /// Input for a session; unknown sessions are ignored. Some(reason): it was dropped.
    fn input(&mut self, session: u32, data: Vec<u8>) -> Option<&'static str> {
        let why = self.attached.0.get(&session)?.write(data).err()?;
        self.attached.remove(session);
        Some(why)
    }
}

/// The call loop. `who` is a phone's key and handshake stamp; None is the local socket,
/// which has no device record, no newest-wins and no revocation.
async fn device<F: FrameIo>(ctx: &Ctx, mut s: F, who: Option<(Vec<u8>, Stamp)>) -> Result<()> {
    let fp = who
        .as_ref()
        .map_or_else(|| "local".to_string(), |(k, _)| fingerprint(k));
    let wt = ctx.tuning.write_timeout;
    let (mut generation, mut allowed, mut mine, mut key) = (None, None, None, None);
    if let Some((k, stamp)) = who {
        // Newest wins: a phone that reconnects replaces its old (maybe half-dead) connection.
        (generation, mine) = (ctx.generation(&k), Some(stamp));
        {
            let (dir, k) = (ctx.dir.clone(), k.clone());
            blocking(move || store::touch_device(&dir, &k, dat_api::now(), stamp)).await?;
        }
        allowed = Some(ctx.allowed.clone());
        key = Some(k);
    }
    let replaced = |g: &mut Option<watch::Receiver<Stamp>>| match (g, &mine) {
        (Some(g), Some(m)) => *g.borrow_and_update() != *m,
        _ => false,
    };
    if replaced(&mut generation) {
        bail!("replaced by a newer connection");
    }
    let mut events = ctx.events.subscribe();
    let mut calls: JoinSet<Msg> = JoinSet::new();
    let mut terms = Terminals::new(ctx.terms.clone(), ctx.sessions.clone());
    let mut ping = ticker(ctx.tuning.ping_every);
    ping.tick().await;
    // The number of the last encrypted `Ping` sent.
    let mut pings: u64 = 0;
    let revoked = |a: &mut Option<watch::Receiver<HashSet<Vec<u8>>>>| match (a, &key) {
        (Some(a), Some(k)) => !a.borrow_and_update().contains(k),
        _ => false,
    };
    if revoked(&mut allowed) {
        log(&ctx.dir, &format!("revoked {fp}: closed"));
        return Ok(());
    }
    loop {
        // Calls run concurrently and may answer out of order. Sends happen in the arm bodies,
        // never inside a select branch, since a send is not cancel-safe.
        tokio::select! {
            biased;
            r = changed(&mut allowed) => {
                if r.is_err() {
                    return Ok(()); // the server is shutting down
                }
                if revoked(&mut allowed) {
                    log(&ctx.dir, &format!("revoked {fp}: closed"));
                    return Ok(());
                }
            }
            _ = changed(&mut generation) => {
                if replaced(&mut generation) {
                    bail!("replaced by a newer connection");
                }
            }
            // Always read: past the in-flight cap a call is answered "busy" at once, so pongs
            // and terminal input keep flowing and the idle check stays truthful.
            f = s.recv() => match f? {
                Some(Frame::Json(v)) => {
                    let msg_id = v.get("id").and_then(Value::as_u64);
                    match serde_json::from_value::<Msg>(v) {
                        Ok(Msg::Call { id, call, args }) => {
                            // resize and detach are inline and cheap: never "busy".
                            let cheap = matches!(call.as_str(), "term_resize" | "term_detach");
                            if calls.len() >= MAX_INFLIGHT && !cheap {
                                let busy = Msg::Err { id, err: "busy".into() };
                                send(&mut s, &json(&busy), wt).await?;
                            } else if crate::TERM_COMMANDS.contains(&call.as_str()) {
                                if let Some(m) = terms.call(id, &call, args, &mut calls).await {
                                    send(&mut s, &json(&m), wt).await?;
                                }
                            } else {
                                let host = ctx.host.clone();
                                calls.spawn(async move {
                                    let r = std::panic::AssertUnwindSafe(dispatch::dispatch(host, &call, args)).catch_unwind().await;
                                    answer(id, r.unwrap_or_else(|_| Err("internal error".into())))
                                });
                            }
                        }
                        Ok(Msg::Ping { ping }) => {
                            send(&mut s, &json(&Msg::Pong { pong: ping }), wt).await?;
                        }
                        Ok(_) => {}
                        // Valid JSON that isn't a Msg: answered when it carries an id (so the
                        // caller isn't left waiting), else skipped as something from a newer app.
                        Err(e) => match msg_id {
                            Some(id) => {
                                let bad = Msg::Err { id, err: "bad message".into() };
                                send(&mut s, &json(&bad), wt).await?;
                            }
                            None => ctx.refused(Some(format!("skipped a message from {fp}: {e}"))),
                        },
                    }
                }
                Some(Frame::Term { session, data }) => {
                    if let Some(why) = terms.input(session, data) {
                        send(&mut s, &detached(session, why), wt).await?;
                    }
                }
                Some(Frame::Stream(_)) => bail!("unexpected stream frame"),
                None => return Ok(()),
            },
            Some(first) = terms.next_out() => terms.output(&mut s, first, wt).await?,
            Some(done) = calls.join_next() => {
                if let Ok(m) = done {
                    send(&mut s, &json(&m), wt).await?;
                }
            }
            e = events.recv() => match e {
                Ok((event, payload)) => send(&mut s, &json(&Msg::Event { event, payload }), wt).await?,
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
            _ = ping.tick() => {
                pings += 1;
                keepalive(&mut s, ctx, pings)?.await?
            }
        }
        // Fairness: whichever arm woke, every lower one gets a bounded, non-blocking turn now,
        // so a flood of input or output can delay the others by one pass but never starve them.
        if let Some(first) = terms.try_next_out() {
            terms.output(&mut s, first, wt).await?;
        }
        for _ in 0..MAX_INFLIGHT {
            let Some(Some(done)) = calls.join_next().now_or_never() else {
                break;
            };
            if let Ok(m) = done {
                send(&mut s, &json(&m), wt).await?;
            }
        }
        for _ in 0..EVENT_BURST {
            match events.try_recv() {
                Ok((event, payload)) => {
                    send(&mut s, &json(&Msg::Event { event, payload }), wt).await?
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(broadcast::error::TryRecvError::Closed) => return Ok(()),
                Err(broadcast::error::TryRecvError::Empty) => break,
            }
        }
        if ping.tick().now_or_never().is_some() {
            pings += 1;
            keepalive(&mut s, ctx, pings)?.await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(dir: &Path, allowed: &[u8]) -> Ctx {
        let set: HashSet<Vec<u8>> = [allowed.to_vec()].into();
        let (allowed_tx, allowed) = watch::channel(set);
        Ctx {
            host: Arc::new(Host::new(dir.to_path_buf())),
            dir: dir.to_path_buf(),
            key: Keypair::generate(),
            tuning: Tuning {
                poll_every: Duration::from_secs(3),
                write_timeout: Duration::from_secs(15),
                ping_every: Duration::from_secs(30),
                idle_after: Duration::from_secs(90),
            },
            terms: None,
            allowed_tx,
            allowed,
            events: broadcast::channel(4).0,
            handshakes: Arc::new(Semaphore::new(1)),
            per_ip: Arc::default(),
            stamps: std::sync::Mutex::default(),
            generations: std::sync::Mutex::default(),
            refusals: std::sync::Mutex::new(Refusals::new(Instant::now())),
            refreshing: std::sync::Mutex::new(()),
            sessions: Arc::default(),
        }
    }

    /// A peer whose input never stops: every recv is ready at once. On its 100th frame it has
    /// the host publish an event; after `total` frames it hangs up. Sends are logged with the
    /// number of frames received by then.
    struct Flood {
        n: usize,
        total: usize,
        events: broadcast::Sender<(String, Value)>,
        sent: Arc<std::sync::Mutex<Vec<(usize, Frame)>>>,
    }

    impl FrameIo for Flood {
        async fn send(&mut self, f: &Frame) -> Result<()> {
            self.sent.lock().unwrap().push((self.n, f.clone()));
            Ok(())
        }
        async fn recv(&mut self) -> Result<Option<Frame>> {
            self.n += 1;
            if self.n == 100 {
                let _ = self.events.send(("inbox-changed".into(), json!(1)));
            }
            Ok((self.n <= self.total).then(|| Frame::Term {
                session: 9,
                data: b"x".to_vec(),
            }))
        }
    }

    #[tokio::test]
    async fn endless_input_does_not_starve_events() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path(), b"k");
        let sent = Arc::new(std::sync::Mutex::new(vec![]));
        let f = Flood {
            n: 0,
            total: 10_000,
            events: c.events.clone(),
            sent: sent.clone(),
        };
        device(&c, f, None).await.unwrap();
        let ev = Frame::Json(json!({"event": "inbox-changed", "payload": 1}));
        let sent = sent.lock().unwrap();
        let at = sent.iter().find(|(_, s)| *s == ev).map(|(n, _)| *n);
        assert_eq!(
            at,
            Some(100),
            "the event goes out in the pass after it was published"
        );
    }

    #[test]
    fn the_newest_stamp_wins_even_if_its_connection_starts_first() {
        let dir = tempfile::tempdir().unwrap();
        let key = b"phone".to_vec();
        let c = ctx(dir.path(), &key);
        let (older, newer) = ([1u8; 12], [2u8; 12]);
        c.check(&key, &older).unwrap();
        c.check(&key, &newer).unwrap();
        // The newer connection reaches its loop first; the older one arrives late and must leave.
        let g = c.generation(&key).unwrap();
        assert_eq!(*g.borrow(), newer);
        assert_eq!(c.check(&key, &older), Err("replayed handshake"));
        assert_eq!(c.check(b"other", &[3u8; 12]), Err("unknown device"));
        assert_eq!(*c.generation(&key).unwrap().borrow(), newer);
    }

    #[test]
    fn refusal_lines_are_rate_limited_per_window() {
        let t0 = Instant::now();
        let mut r = Refusals::new(t0);
        let n: usize = (0..25)
            .map(|i| r.note(t0, Some(format!("refused {i}"))).len())
            .sum();
        assert_eq!(n, REFUSALS_PER_WINDOW as usize);
        assert!(r.note(t0 + Duration::from_secs(30), None).is_empty());
        let later = r.note(t0 + REFUSAL_WINDOW, Some("refused again".into()));
        assert_eq!(later, ["… 5 refusals not logged", "refused again"]);
        assert!(
            r.note(t0 + 3 * REFUSAL_WINDOW, None).is_empty(),
            "nothing dropped, nothing to say"
        );
    }
}
