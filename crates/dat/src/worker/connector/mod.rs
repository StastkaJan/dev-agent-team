//! The worker's connector: keeps a worker reachable without SSH (spec §4).

pub mod cli;
#[allow(dead_code)] // the pairing files: used by Tasks 5-6
pub mod files;

use crate::worker::daemon::{connector_socket_path, HELLO_TIMEOUT};
use crate::worker::hostname;
use crate::worker::link::{self, Ctl, Ended, Hello, Refuse, Welcome, JSON_CAP};
use crate::worker::proto::{self, Msg};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use dat_remote::noise::{self, Accepted, Keypair, Purpose, Secure, Stamp};
use dat_remote::room::{Event, Owner, ROOM_PATHS};
use dat_remote::server::store;
use dat_remote::ws::WsLink;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// The connector's timings; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Tuning {
    /// The dial (or accept), the Noise handshake and the connector hello together (spec §6.2).
    pub handshake: Duration,
    /// How often to look for the daemon's connector.sock while it isn't there.
    pub daemon_poll: Duration,
    pub relay_ping: Duration,
    pub relay_idle: Duration,
    pub backoff_first: Duration,
    pub backoff_max: Duration,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning {
            handshake: Duration::from_secs(10),
            daemon_poll: Duration::from_secs(1),
            relay_ping: Duration::from_secs(30),
            relay_idle: Duration::from_secs(90),
            backoff_first: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
        }
    }
}

/// Where the direct listeners come from: `connector.listen`, or listeners bound already
/// (tests: no free-port race).
pub enum Listen {
    FromProfile,
    #[allow(dead_code)] // tests hand over listeners bound already
    Bound(Vec<TcpListener>),
}

/// Unauthenticated handshakes at once, in all and per origin (spec §4.2).
const MAX_HANDSHAKES: usize = 64;
const MAX_HANDSHAKES_PER_ORIGIN: usize = 8;
/// Refusal lines per window; the rest are counted (as the phone server does).
const REFUSALS_PER_WINDOW: u32 = 20;
const REFUSAL_WINDOW: Duration = Duration::from_secs(60);
/// A ping to the relay not sent within this ends the control session.
const RELAY_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a severed connection's daemon side gets to reach EOF: the daemon ends a
/// session within `HELLO_TIMEOUT` of its last line.
const DRAIN_LIMIT: Duration = Duration::from_secs(HELLO_TIMEOUT.as_secs() + 5);
/// The relay's close codes for a configuration error (the phone host's too).
const RELAY_BAD_ROOM: u16 = 4400;
const RELAY_FORBIDDEN: u16 = 4403;
const RELAY_REPLACED: u16 = 4409;
const STATE: &str = "connector-state.json";

/// One line on stderr (the journal).
fn log(line: &str) {
    eprintln!("dat worker connector: {line}");
}

type Job = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What a pre-auth slot is counted against.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Origin {
    Ip(IpAddr),
    /// The connector's relay room.
    Room,
}

/// The pre-auth gate (the phone server's): 64 handshakes in all, 8 per IP and for the room.
struct Gates {
    all: Arc<Semaphore>,
    per: Arc<Mutex<HashMap<Origin, usize>>>,
}

/// A slot for one unauthenticated handshake; freed when dropped.
struct Gate {
    _permit: OwnedSemaphorePermit,
    origin: Origin,
    per: Arc<Mutex<HashMap<Origin, usize>>>,
}

impl Drop for Gate {
    fn drop(&mut self) {
        let mut m = self.per.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&self.origin) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.origin);
            }
        }
    }
}

impl Gates {
    fn new() -> Gates {
        Gates { all: Arc::new(Semaphore::new(MAX_HANDSHAKES)), per: Arc::new(Mutex::new(HashMap::new())) }
    }

    /// A slot, or None when the global cap or the origin's is reached.
    fn admit(&self, origin: Origin) -> Option<Gate> {
        let mut m = self.per.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(&origin).is_some_and(|n| *n >= MAX_HANDSHAKES_PER_ORIGIN) {
            return None;
        }
        let permit = self.all.clone().try_acquire_owned().ok()?;
        *m.entry(origin).or_insert(0) += 1;
        Some(Gate { _permit: permit, origin, per: self.per.clone() })
    }
}

/// At most REFUSALS_PER_WINDOW lines per window, then one count when it rolls over.
struct Refusals {
    start: std::time::Instant,
    logged: u32,
    dropped: u32,
}

impl Refusals {
    fn new(now: std::time::Instant) -> Refusals {
        Refusals { start: now, logged: 0, dropped: 0 }
    }

    /// The lines to write now.
    fn note(&mut self, now: std::time::Instant, line: String) -> Vec<String> {
        let mut out = vec![];
        if now.duration_since(self.start) >= REFUSAL_WINDOW {
            if self.dropped > 0 {
                out.push(format!("… {} refusals not logged", self.dropped));
            }
            *self = Refusals::new(now);
        }
        if self.logged < REFUSALS_PER_WINDOW {
            self.logged += 1;
            out.push(line);
        } else {
            self.dropped += 1;
        }
        out
    }
}

/// The controllers' keys and names, from controllers.json.
type Allowed = HashMap<Vec<u8>, String>;

fn load_allowed(root: &Path) -> Result<Allowed> {
    Ok(files::controllers(&files::dir(root))
        .list()?
        .into_iter()
        .filter_map(|c| B64.decode(&c.pubkey).ok().map(|k| (k, c.name)))
        .collect())
}

/// What every connection shares.
pub(crate) struct Ctx {
    root: PathBuf,
    key: Keypair,
    allowed: watch::Sender<Allowed>,
    replay: Mutex<files::Replay>,
    gates: Gates,
    refusals: Mutex<Refusals>,
    tuning: Tuning,
    /// Per admitted key, its live connections' daemon sockets (a second handle on each), so a
    /// revocation can cut them off from the daemon (`sever`).
    live: Mutex<HashMap<Vec<u8>, HashMap<u64, std::os::unix::net::UnixStream>>>,
    next_conn: AtomicU64,
    /// Into `serve`'s task set: dropping `serve` stops every task it started.
    spawn: mpsc::UnboundedSender<Job>,
}

/// A live connection's entry in `Ctx::live`; removed when dropped.
struct LiveConn {
    ctx: Arc<Ctx>,
    key: Vec<u8>,
    id: u64,
}

impl Drop for LiveConn {
    fn drop(&mut self) {
        let mut live = self.ctx.live.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = live.get_mut(&self.key) {
            m.remove(&self.id);
            if m.is_empty() {
                live.remove(&self.key);
            }
        }
    }
}

impl Ctx {
    /// Reloads `allowed` from controllers.json; every pump whose key left closes with 4401.
    /// Blocking file I/O: call it off the runtime.
    pub(crate) fn refresh(&self) {
        match load_allowed(&self.root) {
            Ok(set) => {
                self.allowed.send_if_modified(|cur| {
                    let changed = *cur != set;
                    if changed {
                        *cur = set;
                    }
                    changed
                });
            }
            Err(e) => log(&format!("controllers.json: {e:#}")),
        }
    }

    /// Decides an IK handshake before the connector answers it: only a controller's key, and
    /// only then the replay window (so it holds no stranger's stamps).
    fn check(&self, key: &[u8], stamp: &Stamp) -> Result<(), &'static str> {
        if !self.allowed.borrow().contains_key(key) {
            return Err("unknown controller");
        }
        self.replay.lock().unwrap_or_else(|e| e.into_inner()).check(key, stamp, SystemTime::now())
    }

    /// The pending pairing's secret: none until Task 5.
    fn psk(&self) -> Option<[u8; 32]> {
        None
    }

    /// Resolves once `key` is no longer a controller.
    fn revoked(&self, key: Vec<u8>) -> impl Future<Output = ()> + Send + 'static {
        let mut rx = self.allowed.subscribe();
        async move {
            loop {
                if !rx.borrow_and_update().contains_key(&key) {
                    return;
                }
                if rx.changed().await.is_err() {
                    return std::future::pending().await;
                }
            }
        }
    }

    /// A rate-limited refusal line.
    fn refused(&self, line: String) {
        let lines = self.refusals.lock().unwrap_or_else(|e| e.into_inner()).note(std::time::Instant::now(), line);
        for l in lines {
            log(&l);
        }
    }

    fn spawn(&self, job: impl Future<Output = ()> + Send + 'static) {
        let _ = self.spawn.send(Box::pin(job));
    }

    /// Records `sock` as one of `key`'s live connections, by a second handle on it.
    fn register(self: &Arc<Self>, key: &[u8], sock: &UnixStream) -> Result<LiveConn> {
        use std::os::fd::AsFd;
        let dup = std::os::unix::net::UnixStream::from(sock.as_fd().try_clone_to_owned()?);
        let id = self.next_conn.fetch_add(1, Ordering::SeqCst);
        self.live.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_vec()).or_default().insert(id, dup);
        Ok(LiveConn { ctx: self.clone(), key: key.to_vec(), id })
    }

    /// The revocation of `key`, once it left controllers.json and `refresh` ran (its pumps
    /// then stop taking its laptop's bytes and close with 4401): shuts the write side of each
    /// of its daemon connections, so nothing more reaches the daemon whatever a pump still
    /// holds, and reads each to EOF (within `DRAIN_LIMIT`), so the daemon has ended those
    /// sessions. Only then may the caller send `cancel_principal`: the daemon's tombstone is
    /// the backstop for a `via` that races it. Returns how many connections it cut.
    #[allow(dead_code)] // used by Tasks 5-6 (pairing's replace, `controllers rm`, unpair)
    pub(crate) async fn sever(&self, key: &[u8]) -> usize {
        let socks: Vec<std::os::unix::net::UnixStream> = {
            let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            live.get(key).map(|m| m.values().filter_map(|s| s.try_clone().ok()).collect()).unwrap_or_default()
        };
        for s in &socks {
            let _ = s.shutdown(std::net::Shutdown::Write);
        }
        let n = socks.len();
        let drained = tokio::time::timeout(DRAIN_LIMIT, async {
            for s in socks {
                let Ok(mut s) = UnixStream::from_std(s) else { continue };
                let mut buf = vec![0u8; 64 << 10];
                while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
            }
        })
        .await;
        if drained.is_err() {
            log(&format!("{}: the daemon kept a revoked connection open for {} s", noise::fingerprint(key), DRAIN_LIMIT.as_secs()));
        }
        n
    }
}

/// R1's connector hello: the protocol only (decision 6). R2 replaces it.
fn judge(hello: &Hello) -> Result<Welcome, Refuse> {
    if hello.proto == proto::VERSION {
        return Ok(Welcome { worker: hostname(), release: link::release(), proto: hello.proto });
    }
    Err(Refuse {
        kind: "no_updater".into(),
        detail: format!(
            "{} speaks worker protocol {}, this laptop {}; it runs dat without self-update, so its owner must update it there",
            hostname(),
            proto::VERSION,
            hello.proto
        ),
        extra: Default::default(),
    })
}

/// An admitted connection, its daemon socket open and the `via` preamble written.
struct Admitted<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    s: Secure<WsLink<S>>,
    key: Vec<u8>,
    name: String,
    stamp: Stamp,
    sock: UnixStream,
    conn: LiveConn,
}

/// The Noise accept, the connector hello, the connector.sock connect and the preamble.
/// `Ok(None)`: refused at the hello (the laptop was told why).
async fn admission<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: &Arc<Ctx>, link: WsLink<S>) -> Result<Option<Admitted<S>>> {
    let accepted = noise::accept(link, &ctx.key, Purpose::Worker, |k, stamp| ctx.check(k, stamp), || ctx.psk()).await?;
    let (mut s, stamp) = match accepted {
        Accepted::Device(s, stamp) => (s, stamp),
        Accepted::Pairing(_) => bail!("no pairing open"),
    };
    s.cap_json(JSON_CAP);
    let key = s.remote_key().to_vec();
    let Some(Ctl::Hello(hello)) = link::recv_ctl(&mut s).await? else { bail!("{}: no connector hello", noise::fingerprint(&key)) };
    let welcome = match judge(&hello) {
        Ok(w) => w,
        Err(r) => {
            ctx.refused(format!("refused {}: {}", noise::fingerprint(&key), r.detail));
            link::send_ctl(&mut s, &Ctl::Refuse(r)).await?;
            return Ok(None);
        }
    };
    // Revoked while it shook hands.
    let Some(name) = ctx.allowed.borrow().get(&key).cloned() else { bail!("unknown controller") };
    // No daemon: close without a welcome, and the laptop retries (its daemon is restarting).
    let mut sock = UnixStream::connect(connector_socket_path(&ctx.root)).await.context("the daemon's connector.sock")?;
    let conn = ctx.register(&key, &sock)?;
    proto::write_msg(&mut sock, &Msg::Via { principal: proto::key_principal(&key), controller: name.clone() }).await?;
    link::send_ctl(&mut s, &Ctl::Welcome(welcome)).await?;
    Ok(Some(Admitted { s, key, name, stamp, sock, conn }))
}

/// Admits one connection within `deadline` (the dial or accept counted), then splices it to
/// the daemon with no deadline.
async fn admit_link<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: Arc<Ctx>, link: WsLink<S>, gate: Gate, deadline: Instant, label: &str) {
    let admitted = tokio::time::timeout_at(deadline, admission(&ctx, link)).await;
    drop(gate);
    let a = match admitted {
        Ok(Ok(Some(a))) => a,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => return ctx.refused(format!("refused {label}: {e:#}")),
        Err(_) => return ctx.refused(format!("refused {label}: no handshake within {} s", ctx.tuning.handshake.as_secs())),
    };
    let Admitted { s, key, name, stamp, sock, conn } = a;
    let (root, k) = (ctx.root.clone(), key.clone());
    let touched = tokio::task::spawn_blocking(move || files::controllers(&files::dir(&root)).touch(&k, crate::db::now(), stamp)).await;
    if let Ok(Err(e)) = touched {
        log(&format!("controllers.json: {e:#}"));
    }
    match link::worker_pump(s, sock, ctx.revoked(key.clone())).await {
        Ended::Revoked => log(&format!("closed {name:?} ({}): no longer a controller", noise::fingerprint(&key))),
        // Task 6 answers an unpair; until then it is a close.
        Ended::Unpair(_) | Ended::Closed => {}
    }
    drop(conn);
}

/// Drops a connection at once when no handshake slot is free. Accept errors (EMFILE…) back
/// off 100 ms, doubling to 1 s while they repeat.
async fn accept_loop(ctx: Arc<Ctx>, l: TcpListener) {
    let mut pause = Duration::ZERO;
    loop {
        match l.accept().await {
            Ok((stream, peer)) => {
                pause = Duration::ZERO;
                let Some(gate) = ctx.gates.admit(Origin::Ip(peer.ip())) else {
                    drop(stream);
                    ctx.refused(format!("refused {peer}: too many handshakes"));
                    continue;
                };
                let c = ctx.clone();
                ctx.spawn(async move {
                    let deadline = Instant::now() + c.tuning.handshake;
                    let label = peer.to_string();
                    match tokio::time::timeout_at(deadline, dat_remote::ws::accept_path(stream, "/v1/worker")).await {
                        Ok(Ok(link)) => admit_link(c, link, gate, deadline, &label).await,
                        Ok(Err(e)) => c.refused(format!("refused {label}: {e:#}")),
                        Err(_) => c.refused(format!("refused {label}: no upgrade within {} s", c.tuning.handshake.as_secs())),
                    }
                });
            }
            Err(e) => {
                ctx.refused(format!("accept: {e}"));
                pause = (pause * 2).clamp(Duration::from_millis(100), Duration::from_secs(1));
                tokio::time::sleep(pause).await;
            }
        }
    }
}

/// The relay control socket's last state; logged and written to connector-state.json only
/// when it changes, so a relay that stays down costs one line.
#[derive(Default)]
struct RelayState(String);

impl RelayState {
    fn on(&mut self, root: &Path, e: &Event) {
        let (line, event) = match e {
            Event::Connected => ("relay connected".to_string(), "connected".to_string()),
            Event::Closed { code, reason, registered } => {
                let line = match *code {
                    RELAY_REPLACED => "relay: another connector took this room over".into(),
                    RELAY_BAD_ROOM => "the relay refused the room secret: run `dat worker connector relay init <url> --force`?".into(),
                    RELAY_FORBIDDEN => "the relay doesn't allow this room: add --allow-room <room> on the relay \
                                        (`dat worker connector relay show` prints the room)"
                        .into(),
                    _ if *registered => format!("relay lost: {code} {reason}"),
                    _ => format!("relay refused: {code} {reason}"),
                };
                (line, format!("closed {code} {reason}").trim_end().to_string())
            }
            Event::Ended { registered: true, why } => (format!("relay lost: {why}"), format!("lost: {why}")),
            Event::Ended { registered: false, why } => (format!("relay refused: {why}"), format!("refused: {why}")),
            Event::Unreachable(why) => (format!("relay unreachable: {why}"), format!("unreachable: {why}")),
        };
        if self.0 == line {
            return;
        }
        log(&line);
        self.0 = line;
        let state = serde_json::json!({"relay": {"event": event, "at": crate::db::now()}});
        if let Err(e) = files::write(root, STATE, &state) {
            log(&format!("{STATE}: {e:#}"));
        }
    }
}

/// Keeps the room up and admits every connection the relay announces, if the room's
/// pre-auth cap allows (else the relay times the dialer out).
async fn relay_loop(ctx: Arc<Ctx>, owner: Arc<Owner>) {
    let mut state = RelayState::default();
    let incoming = |id: String| {
        let Some(gate) = ctx.gates.admit(Origin::Room) else {
            return ctx.refused("refused a relay connection: too many handshakes".into());
        };
        let (c, o) = (ctx.clone(), owner.clone());
        ctx.spawn(async move {
            let deadline = Instant::now() + c.tuning.handshake;
            match tokio::time::timeout_at(deadline, o.dial_data(&id)).await {
                Ok(Ok(ws)) => admit_link(c, WsLink::new(ws), gate, deadline, "a relay connection").await,
                Ok(Err(e)) => c.refused(format!("relay data socket: {e:#}")),
                Err(_) => c.refused(format!("relay data socket: not dialed within {} s", c.tuning.handshake.as_secs())),
            }
        });
    };
    owner.run(incoming, |e| state.on(&ctx.root, &e)).await
}

/// The connector of `root` until it fails or is dropped. Every task it starts (accept loops,
/// pumps, the room owner) lives in a `JoinSet` it owns, so dropping the future stops them all
/// and frees the ports and sockets.
pub async fn serve(root: &Path, listen: Listen, tuning: Tuning) -> Result<()> {
    serve_with(root, listen, tuning, None).await
}

/// `serve`, handing its `Ctx` to `ready` once the daemon answered (tests reload controllers through it).
pub(crate) async fn serve_with(root: &Path, listen: Listen, tuning: Tuning, ready: Option<oneshot::Sender<Arc<Ctx>>>) -> Result<()> {
    let dir = files::dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&files::key_path(root))?;
    let relay = files::relay(root)?;
    let (mut listeners, addrs) = match listen {
        Listen::Bound(l) => (l, vec![]),
        Listen::FromProfile => (vec![], files::listen(root)?),
    };
    if relay.is_none() && listeners.is_empty() && addrs.is_empty() {
        bail!("nothing to serve: run `dat worker connector relay init <url>`, or set connector.listen in config/local/worker/profile.yaml");
    }
    // The daemon is dat-worker.service's: wait for it, never start it.
    let sock = connector_socket_path(root);
    let mut said = false;
    while UnixStream::connect(&sock).await.is_err() {
        if !said {
            log("waiting for the daemon (dat-worker.service)");
            said = true;
        }
        tokio::time::sleep(tuning.daemon_poll).await;
    }
    for a in &addrs {
        listeners.push(TcpListener::bind(a).await.with_context(|| format!("connector.listen: {a}"))?);
    }
    let (spawn, mut jobs) = mpsc::unbounded_channel::<Job>();
    let ctx = Arc::new(Ctx {
        root: root.to_path_buf(),
        key,
        allowed: watch::channel(Allowed::new()).0,
        replay: Mutex::new(files::Replay::new()),
        gates: Gates::new(),
        refusals: Mutex::new(Refusals::new(std::time::Instant::now())),
        tuning,
        live: Mutex::new(HashMap::new()),
        next_conn: AtomicU64::new(0),
        spawn,
    });
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || c.refresh()).await?;
    let mut set = tokio::task::JoinSet::new();
    let mut main = HashSet::new();
    let mut on = vec![];
    for l in listeners {
        on.push(l.local_addr().map_or("?".into(), |a| a.to_string()));
        main.insert(set.spawn(accept_loop(ctx.clone(), l)).id());
    }
    let mut room = String::new();
    if let Some(cfg) = relay {
        room = format!("; relay room {} on {}", cfg.room()?, cfg.url);
        let mut headers = vec![(dat_remote::RELAY_SECRET_HEADER.to_string(), cfg.secret.clone())];
        if let Some(t) = &cfg.token {
            headers.push(("Authorization".into(), format!("Bearer {t}")));
        }
        let owner = Owner {
            url: cfg.url.clone(),
            headers,
            paths: ROOM_PATHS,
            ping_every: tuning.relay_ping,
            idle_after: tuning.relay_idle,
            write_timeout: RELAY_WRITE_TIMEOUT,
            backoff_first: tuning.backoff_first,
            backoff_max: tuning.backoff_max,
            slow_codes: vec![RELAY_BAD_ROOM, RELAY_FORBIDDEN, RELAY_REPLACED],
        };
        main.insert(set.spawn(relay_loop(ctx.clone(), Arc::new(owner))).id());
    }
    let on = if on.is_empty() { String::new() } else { format!(" on {}", on.join(", ")) };
    log(&format!("{}{on}{room}", hostname()));
    if let Some(r) = ready {
        let _ = r.send(ctx.clone());
    }
    loop {
        tokio::select! {
            Some(job) = jobs.recv() => {
                set.spawn(job);
            }
            Some(done) = set.join_next_with_id() => {
                let (id, outcome) = match done {
                    Ok((id, ())) => (id, String::from("ended")),
                    Err(e) => (e.id(), e.to_string()),
                };
                if main.contains(&id) {
                    return Err(anyhow!("a connector task stopped: {outcome}"));
                }
                if outcome != "ended" {
                    log(&format!("a connection's task failed: {outcome}"));
                }
            }
        }
    }
}

/// `dat worker connector serve`.
pub async fn run(root: &Path) -> Result<()> {
    serve(root, Listen::FromProfile, Tuning::default()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::link::{self, Hello, Opened};
    use crate::worker::proto::{self, Line, Msg, LINE_MAX};
    use crate::worker::testing::{fake_job, PairedWorker};
    use dat_remote::endpoint::{Endpoints, Via};
    use dat_remote::noise::Keypair;
    use dat_remote::server::store::Records;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncWrite, BufReader};

    /// The RPC as a laptop speaks it over an `Opened`, line by line (as `testing::Client`).
    struct LineClient {
        r: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
        w: Box<dyn AsyncWrite + Send + Unpin>,
    }

    impl LineClient {
        /// `hello` as `client`, and its `ok`.
        async fn hello(o: Opened, client: &str) -> LineClient {
            let mut c = LineClient { r: BufReader::new(o.r), w: o.w };
            c.send(&Msg::Hello { version: proto::VERSION, client: client.into() }).await;
            assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
            c
        }

        async fn send(&mut self, m: &Msg) {
            tokio::time::timeout(Duration::from_secs(20), proto::write_msg(&mut self.w, m)).await.expect("sent within 20 s").unwrap();
        }

        /// The next message, or `None` once the connection ended.
        async fn recv(&mut self) -> Option<Msg> {
            let line = tokio::time::timeout(Duration::from_secs(20), proto::read_line_capped(&mut self.r, LINE_MAX))
                .await
                .expect("no message within 20 s");
            match line {
                Ok(Line::Text(l)) => Some(proto::decode(&l).unwrap()),
                Ok(Line::Eof) | Err(_) => None,
                Ok(Line::TooLong) => panic!("a line over LINE_MAX"),
            }
        }

        /// Reads until the connection ends, within 5 s, ignoring messages.
        async fn recv_eventually_none(&mut self) -> bool {
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Ok(Line::Text(_)) = proto::read_line_capped(&mut self.r, LINE_MAX).await {}
            })
            .await
            .is_ok()
        }

        async fn follow_to_end(&mut self, id: &str) -> (Vec<(u64, Value)>, Result<Value, String>) {
            let mut events = vec![];
            loop {
                match self.recv().await {
                    Some(Msg::Event { id: e, seq, data }) if e == id => events.push((seq, data)),
                    Some(Msg::Result { id: r, ok, err }) if r == id => {
                        return (events, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or(Value::Null)) });
                    }
                    Some(_) => {}
                    None => panic!("connection closed before the result of {id}"),
                }
            }
        }

        async fn run(&mut self, id: &str, op: &str, args: Value) -> Result<Value, String> {
            self.send(&Msg::Start { id: id.into(), op: op.into(), args }).await;
            self.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
            self.follow_to_end(id).await.1
        }
    }

    fn worker_key(w: &PairedWorker) -> [u8; 32] {
        w.key.public.clone().try_into().unwrap()
    }

    #[tokio::test]
    async fn a_paired_laptop_runs_an_op_through_the_relay_and_the_daemon_knows_its_key() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let o = w.open(&laptop, &w.endpoints(false, true)).await.unwrap();
        assert_eq!(o.via, Via::Relay);
        assert_eq!(o.welcome.proto, proto::VERSION);
        let mut c = LineClient::hello(o, "laptop-a:/a").await;
        let out = c.run("op1", "agent_job", serde_json::to_value(fake_job(&["l0", "l1"], 0)).unwrap()).await.unwrap();
        assert_eq!(out["output"], json!({"status": "done"}));
        assert_eq!(w.daemon.daemon.ops.meta("op1").unwrap().owner, Some(proto::key_principal(&laptop.public)));
        let c = Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap();
        assert!(c[0].last_seen.is_some(), "the connection was recorded");
    }

    #[tokio::test]
    async fn the_direct_listener_takes_the_same_handshake_and_only_its_path() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let o = w.open(&laptop, &w.endpoints(true, false)).await.unwrap();
        assert_eq!(o.via, Via::Direct);
        LineClient::hello(o, "x").await;
        let e = dat_remote::ws::dial_path(&w.direct, "/v1").await.err().unwrap();
        assert!(dat_remote::endpoint::upgrade_required(&e));
    }

    #[tokio::test]
    async fn a_wrong_machine_at_the_direct_address_falls_back_to_the_relay() {
        let w = PairedWorker::start(true).await;
        let other = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let eps = Endpoints { direct: Some(other.direct.clone()), ..w.endpoints(false, true) };
        let o = w.open(&laptop, &eps).await.unwrap();
        assert_eq!(o.via, Via::Relay);
        assert!(o.direct_failed);
        assert_eq!(other.daemon.daemon.sessions_opened(), 0, "the other worker's daemon saw nothing");
    }

    #[tokio::test]
    async fn an_unpaired_laptop_is_refused_before_any_byte_reaches_the_daemon() {
        let w = PairedWorker::start(true).await;
        let stranger = Keypair::generate();
        let e = w.open(&stranger, &w.endpoints(false, true)).await.err().unwrap();
        assert!(e.chain().any(|c| c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
        assert_eq!(w.daemon.daemon.sessions_opened(), 0);
    }

    #[tokio::test]
    async fn a_relay_that_splices_to_another_connector_is_a_key_mismatch() {
        let (a, b) = (PairedWorker::start(true).await, PairedWorker::start(true).await);
        let laptop = Keypair::generate();
        a.admit(&laptop, "laptop");
        b.admit(&laptop, "laptop");
        // a's pin, b's room: what a relay that connects the laptop to another machine does.
        let e = link::open_client(&b.endpoints(false, true), &worker_key(&a), &laptop, &Hello { proto: proto::VERSION, ..Default::default() })
            .await
            .err()
            .unwrap();
        let mismatch = e.chain().any(|c| {
            c.downcast_ref::<dat_remote::noise::KeyMismatch>().is_some()
                || c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "key mismatch")
        });
        assert!(mismatch, "{e:#}");
        assert_eq!(b.daemon.daemon.sessions_opened(), 0, "no RPC byte was sent");
    }

    #[tokio::test]
    async fn another_protocol_is_refused_at_the_connector_hello() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let e = link::open_client(&w.endpoints(true, false), &worker_key(&w), &laptop, &Hello { proto: 2, ..Default::default() })
            .await
            .err()
            .unwrap();
        let r = e.downcast_ref::<link::Refusal>().expect("a typed refusal");
        assert_eq!(r.0.kind, "no_updater");
        assert_eq!(w.daemon.daemon.sessions_opened(), 0);
    }

    #[tokio::test]
    async fn a_connector_restart_drops_connections_but_not_ops() {
        let mut w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "long".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
        c.recv().await;
        w.stop_connector().await;
        assert!(c.recv_eventually_none().await, "the laptop's connection ended");
        w.start_connector().await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Follow { id: "long".into(), from_seq: 0 }).await;
        assert!(c.follow_to_end("long").await.1.is_ok(), "the op ran on and is followed again");
    }

    #[tokio::test]
    async fn large_lines_pass_both_ways() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        let mut job = fake_job(&["x"], 0);
        job.input["pad"] = json!("p".repeat(3_500_000)); // one start line of about 3.5 MiB, under LINE_MAX
        let out = c.run("big", "agent_job", serde_json::to_value(job).unwrap()).await.unwrap();
        assert_eq!(out["output"]["pad_len"], json!(3_500_000));
    }

    /// Only admission is bounded by `tuning.handshake` (2 s in the fixture): a connection lives on.
    #[tokio::test]
    async fn a_connection_outlives_the_handshake_limit() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        c.send(&Msg::Ping(9)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(9)));
    }

    #[tokio::test]
    async fn a_connector_with_neither_relay_nor_listener_says_so() {
        let d = tempfile::tempdir().unwrap();
        let e = tokio::time::timeout(Duration::from_secs(5), serve(d.path(), Listen::FromProfile, Tuning::default())).await.unwrap().unwrap_err();
        assert!(e.to_string().starts_with("nothing to serve"), "{e:#}");
    }

    /// A revocation's entry point (Tasks 5-6): the key's pumps close with 4401, and `sever`
    /// returns once the daemon ended the key's sessions, long before its drain limit.
    #[tokio::test]
    async fn a_revoked_key_is_cut_off_from_the_daemon() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
        c.recv().await;
        assert_eq!(w.ctx().sever(b"not a controller").await, 0);
        files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
        w.ctx().refresh();
        let t0 = std::time::Instant::now();
        assert_eq!(tokio::time::timeout(Duration::from_secs(10), w.ctx().sever(&laptop.public)).await.unwrap(), 1);
        assert!(t0.elapsed() < DRAIN_LIMIT - Duration::from_secs(2), "the daemon closed its side: {:?}", t0.elapsed());
        assert!(c.recv_eventually_none().await, "the laptop's connection ended");
        assert_eq!(w.ctx().sever(&laptop.public).await, 0, "nothing of the key is left");
    }

    /// Another worker at the direct address and no owner on the room: the relay leg decides, and
    /// nothing in the error says "key mismatch" or 4401 (spec §8: direct wrong machine → none).
    #[tokio::test]
    async fn a_wrong_direct_machine_never_decides_the_outcome() {
        let (w, other) = (PairedWorker::start(true).await, PairedWorker::start(false).await);
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop");
        let eps = Endpoints { direct: Some(other.direct.clone()), relay: Some((w.relay.clone().unwrap().0, "AAAAAAAAAAAAAAAAAAAAAA".into())) };
        let e = link::open_client(&eps, &worker_key(&w), &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.err().unwrap();
        assert!(!e.chain().any(|c| c.is::<dat_remote::ws::Refused>() || c.is::<dat_remote::noise::KeyMismatch>()), "{e:#}");
        // A context layer is found by downcasting the error itself, not its `chain()` items.
        assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "the direct failure is reported");
    }
}
