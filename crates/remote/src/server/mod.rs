//! The host side: listeners, the per-connection loop and the inbox/devices poll.
pub mod dispatch;
pub mod pty;
pub mod store;
pub mod term;

use crate::frames::{FrameIo, Plain};
use crate::local::UnixLink;
use crate::msg::{Msg, PairedReply};
use crate::noise::{self, fingerprint, Accepted, Keypair, Purpose, Secure, Stamp};
use crate::room::{Event, Owner, HOST_PATHS};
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

mod attachments;
mod connection;
mod listen;
use attachments::*;
use connection::*;
use listen::*;

/// WebSocket upgrade plus Noise handshake (and the pairing request) must finish within this.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Unauthenticated handshakes in progress at once; past this new connections are dropped.
const MAX_HANDSHAKES: usize = 64;
/// Unauthenticated handshakes in progress from one IP address.
const MAX_HANDSHAKES_PER_IP: usize = 8;
/// Unauthenticated handshakes in progress through the relay (every relayed phone shares the
/// host's one room, so this stands in for the per-IP cap).
const MAX_HANDSHAKES_PER_ROOM: usize = 8;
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
    /// The room owner on the phone host's (old) relay paths, with the server's final tuning.
    fn owner(self, tuning: &Tuning) -> Owner {
        Owner {
            url: self.url,
            headers: vec![(crate::RELAY_SECRET_HEADER.into(), self.secret)],
            paths: HOST_PATHS,
            ping_every: tuning.ping_every,
            idle_after: tuning.idle_after,
            write_timeout: tuning.write_timeout,
            backoff_first: RELAY_BACKOFF_FIRST,
            backoff_max: RELAY_BACKOFF_MAX,
            slow_codes: vec![RELAY_BAD_ROOM, RELAY_FORBIDDEN, RELAY_REPLACED],
            code_pauses: vec![],
            early_pauses: vec![],
        }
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
        let tuning = self.tuning;
        let relay = self.relay.map(|r| Arc::new(r.owner(&tuning)));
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


#[cfg(test)]
mod tests;
