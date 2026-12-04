//! The worker's connector: keeps a worker reachable without SSH (spec §4).

pub mod cli;
pub mod ctl;
pub mod files;

use crate::update::engine::Updater;
use crate::update::judge::Judge;
use crate::worker::daemon::{connector_socket_path, HELLO_TIMEOUT, REVOKED_FOR};
use crate::worker::hostname;
use crate::worker::link::{self, Ctl, Ended, Hello, Refuse, Welcome, JSON_CAP};
use crate::worker::proto::{self, Msg};
use anyhow::{bail, Context, Result};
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
    /// After a 4411 close (spec §8: every 5 min).
    pub token_retry: Duration,
    /// After a 4412 close (spec §8: every 60 s).
    pub admission_retry: Duration,
    /// After a 4411 close within `TOKEN_FRESH_FOR` of the token being set (relay.json's
    /// `token_set_at`): the relay may not have fetched the new token yet.
    pub token_fresh_retry: Duration,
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
            token_retry: Duration::from_secs(300),
            admission_retry: Duration::from_secs(60),
            token_fresh_retry: Duration::from_secs(15),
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
/// Pairing connections past their handshake (the `pair` request, the owner's answer, the
/// reply) at once, in all and per origin: a code holder's held connections stay bounded.
const MAX_PAIRINGS: usize = 16;
const MAX_PAIRINGS_PER_ORIGIN: usize = 4;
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

/// A bounded pool of slots: the pre-auth gate (the phone server's: 64 handshakes in all, 8
/// per IP and for the room), and the pairings' (16 and 4).
struct Gates {
    all: Arc<Semaphore>,
    per: Arc<Mutex<HashMap<Origin, usize>>>,
    per_max: usize,
}

/// A slot of a `Gates`; freed when dropped.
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
    fn new(all: usize, per_max: usize) -> Gates {
        Gates { all: Arc::new(Semaphore::new(all)), per: Arc::new(Mutex::new(HashMap::new())), per_max }
    }

    /// A slot, or None when the global cap or the origin's is reached.
    fn admit(&self, origin: Origin) -> Option<Gate> {
        let mut m = self.per.lock().unwrap_or_else(|e| e.into_inner());
        if m.get(&origin).is_some_and(|n| *n >= self.per_max) {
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
        .list()
        .context(files::CONTROLLERS)?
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
    /// Pairing connections past their handshake.
    pairings: Gates,
    refusals: Mutex<Refusals>,
    tuning: Tuning,
    /// Held across `refresh`'s load and swap: two refreshes racing could otherwise publish an
    /// older read last and re-admit a key a commit just removed.
    refreshing: Mutex<()>,
    /// The open `dat worker pair` session, if any.
    waiter: Mutex<Option<ctl::Waiter>>,
    /// The secrets of the pairings this connector committed, by their `secret_digest`, with
    /// their code's expiry: a used record keeps only the hash, and a retry after a lost reply
    /// needs the secret for its handshake (lost with a restart: a stated limit).
    secrets: Mutex<HashMap<String, ([u8; 32], i64)>>,
    /// Per admitted key, its live connections' daemon sockets (a second handle on each), so a
    /// revocation can cut them off from the daemon (`sever`).
    live: Mutex<HashMap<Vec<u8>, HashMap<u64, std::os::unix::net::UnixStream>>>,
    /// Keys a reload saw leave controllers.json, and when: within the daemon's tombstone window
    /// a key paired again is still refused by the daemon for a while, and the owner is told.
    left: Mutex<HashMap<Vec<u8>, Instant>>,
    next_conn: AtomicU64,
    /// Into `serve`'s task set: dropping `serve` stops every task it started.
    spawn: mpsc::UnboundedSender<Job>,
    /// The worker's updater: a layout install's connector has one; a checkout's (and every R1 test's) has none.
    pub(crate) update: Option<Arc<Updater>>,
    /// The admission barrier (decision 23): `false` until the daemon answered and the open attempt was resumed (a
    /// `draining` attempt's drain re-sent). Meanwhile no laptop is welcomed. Always `true` without an updater. The
    /// updater's `drain_lost` closes it too (spec §9.4 step 3).
    ready: watch::Sender<bool>,
    /// The hello's judge (R2d decision 13): `run` always has one; only R1's test fixtures, without one, keep
    /// `judge_r1`'s answer.
    pub(crate) judge: Option<Arc<Judge>>,
    /// The relay token's id and expiry, from relay.json at start (`relay token` restarts the connector).
    relay_token: (Option<String>, Option<i64>),
}

/// How long before its expiry a relay token is reported in the welcome (decision 7).
pub(crate) const RELAY_TOKEN_WARN: i64 = 14 * 86_400;

/// Decision 7's note for a token expiring at `expires_at`, at `now`: `{"id", "expires_at"}` within
/// `RELAY_TOKEN_WARN` of it, or past it; none without an expiry.
pub(crate) fn relay_token_note(id: Option<&str>, expires_at: Option<i64>, now: i64) -> Option<serde_json::Value> {
    let at = expires_at.filter(|at| at - now <= RELAY_TOKEN_WARN)?;
    Some(serde_json::json!({"id": id, "expires_at": at}))
}

/// The start's log line for a token about to expire (or expired), with decision 6's fix.
fn relay_token_log(id: Option<&str>, at: i64, now: i64) -> String {
    let verb = if at <= now { "expired after" } else { "valid through" };
    format!("relay token {} {verb} {}: an org admin mints a new one (`dat org token create --handle <name> --machine --out <f>`), \
             then `dat worker connector relay token --token-file <f>`", id.unwrap_or("(id unknown)"), dat_org::day::last_day(at))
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
    /// A file that can't be read or parsed fails closed: no key is admitted (and every pump
    /// closes) until it reads again, and the error is returned. Blocking file I/O: call it off
    /// the runtime.
    pub(crate) fn refresh(&self) -> Result<()> {
        let _one = self.refreshing.lock().unwrap_or_else(|e| e.into_inner());
        let (set, out) = match load_allowed(&self.root) {
            Ok(set) => (set, Ok(())),
            Err(e) => {
                log(&format!("{e:#}: no laptop is admitted until it reads again"));
                (Allowed::new(), Err(e))
            }
        };
        let read = out.is_ok();
        self.allowed.send_if_modified(|cur| {
            let changed = *cur != set;
            if changed && read {
                let now = Instant::now();
                let mut left = self.left.lock().unwrap_or_else(|e| e.into_inner());
                left.retain(|_, at| now.duration_since(*at) < REVOKED_FOR);
                for k in cur.keys().filter(|k| !set.contains_key(*k)) {
                    left.insert(k.clone(), now);
                }
            }
            if changed {
                *cur = set;
            }
            changed
        });
        out
    }

    /// `key` left controllers.json within the daemon's tombstone window (`REVOKED_FOR`).
    fn left_lately(&self, key: &[u8]) -> bool {
        self.left.lock().unwrap_or_else(|e| e.into_inner()).get(key).is_some_and(|at| at.elapsed() < REVOKED_FOR)
    }

    /// Decides an IK handshake before the connector answers it: only a controller's key, and
    /// only then the replay window (so it holds no stranger's stamps).
    fn check(&self, key: &[u8], stamp: &Stamp) -> Result<(), &'static str> {
        if !self.allowed.borrow().contains_key(key) {
            return Err("unknown controller");
        }
        self.replay.lock().unwrap_or_else(|e| e.into_inner()).check(key, stamp, SystemTime::now())
    }

    /// The pending pairing's secret, else the newest unexpired used one whose secret this
    /// connector still has (decision 4). Small files, read in place as `check` does.
    fn psk(&self) -> Option<[u8; 32]> {
        let now = crate::db::now();
        if let Some(p) = files::pending(&self.root, now) {
            return B64.decode(&p.secret).ok()?.try_into().ok();
        }
        let kept = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        files::used(&self.root, now).iter().rev().find_map(|u| kept.get(&u.secret_sha256).map(|(s, _)| *s))
    }

    /// Keeps a committed pairing's secret until its code expires.
    fn keep_secret(&self, digest: String, secret: [u8; 32], exp: i64) {
        let now = crate::db::now();
        let mut kept = self.secrets.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|_, (_, until)| now < *until);
        kept.insert(digest, (secret, exp));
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
    pub(crate) async fn sever(&self, key: &[u8]) -> usize {
        // Every stored handle is shut down under the lock, whether or not it can be cloned; a
        // clone is only for reading it to EOF afterwards.
        let (n, socks) = {
            let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            let Some(m) = live.get(key) else { return 0 };
            for s in m.values() {
                let _ = s.shutdown(std::net::Shutdown::Write);
            }
            (m.len(), m.values().filter_map(|s| s.try_clone().ok()).collect::<Vec<_>>())
        };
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

    /// `sever` for every key with live connections that is no longer a controller (after a
    /// `refresh`): whichever refresh saw a removal, nothing of a removed key stays connected.
    /// The hello's answer: `judge.on_hello`, or R1's answer when there is no judge (R1's test fixtures). `None`: the
    /// link closes without a welcome (the barrier is closed and nothing is to be told), and the laptop retries.
    async fn answer(self: &Arc<Self>, hello: &Hello, key: &[u8]) -> Option<Result<Welcome, Refuse>> {
        // Closed until recovery resumed, and again while a draining attempt's drain is lost to a daemon restart.
        let recovering = !*self.ready.borrow() || self.update.as_ref().is_some_and(|u| u.drain_lost());
        let answer = match &self.judge {
            Some(j) => {
                // Still a controller, as the refreshed set has it right before the hello's side effects.
                let (allowed, key) = (self.allowed.subscribe(), key.to_vec());
                j.on_hello(hello, recovering, Arc::new(move || allowed.borrow().contains_key(&key))).await
            }
            None if recovering => None,
            None => Some(judge_r1(hello)),
        };
        answer.map(|a| {
            a.map(|mut w| {
                w.relay_token = relay_token_note(self.relay_token.0.as_deref(), self.relay_token.1, crate::db::now());
                w
            })
        })
    }

    pub(crate) async fn sever_revoked(&self) {
        let gone: Vec<Vec<u8>> = {
            let allowed = self.allowed.borrow();
            let live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            live.keys().filter(|k| !allowed.contains_key(*k)).cloned().collect()
        };
        for k in gone {
            self.sever(&k).await;
        }
    }
}

/// R1's connector hello: the protocol only (decision 6). Only a connector without a judge answers it: R1's test
/// fixtures (R2d decision 13).
fn judge_r1(hello: &Hello) -> Result<Welcome, Refuse> {
    if hello.proto == proto::VERSION {
        return Ok(Welcome { worker: cli::code_name(&hostname()), release: link::release(), proto: hello.proto, update: None, relay_token: None });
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

/// What a handshake let in.
enum Admission<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    Device(Admitted<S>),
    /// A pairing handshake, and the secret it was under.
    Pairing(Secure<WsLink<S>>, [u8; 32]),
}

/// The Noise accept, the connector hello, the connector.sock connect and the preamble.
/// `Ok(None)`: refused at the hello (the laptop was told why).
async fn admission<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: &Arc<Ctx>, link: WsLink<S>) -> Result<Option<Admission<S>>> {
    let mut under = None;
    let psk = || {
        under = ctx.psk();
        under
    };
    let accepted = noise::accept(link, &ctx.key, Purpose::Worker, |k, stamp| ctx.check(k, stamp), psk).await?;
    let (mut s, stamp) = match accepted {
        Accepted::Device(s, stamp) => (s, stamp),
        Accepted::Pairing(s) => return Ok(Some(Admission::Pairing(s, under.context("a pairing handshake without a secret")?))),
    };
    s.cap_json(JSON_CAP);
    let key = s.remote_key().to_vec();
    let Some(Ctl::Hello(hello)) = link::recv_ctl(&mut s).await? else { bail!("{}: no connector hello", noise::fingerprint(&key)) };
    // Revoked while it shook hands: told as any unknown controller is, before its hello is judged (which may record
    // what it asked for and start an update).
    if !ctx.allowed.borrow().contains_key(&key) {
        dat_remote::noise::Link::refuse(s.link_mut(), "unknown controller").await;
        bail!("unknown controller");
    }
    let answer = ctx.answer(&hello, &key).await;
    // Revoked while its hello was judged: told as any unknown controller is, whatever the answer was.
    let known = ctx.allowed.borrow().get(&key).cloned();
    let Some(name) = known else {
        dat_remote::noise::Link::refuse(s.link_mut(), "unknown controller").await;
        bail!("unknown controller");
    };
    let welcome = match answer {
        Some(Ok(w)) => w,
        Some(Err(r)) => {
            ctx.refused(format!("refused {}: {}", noise::fingerprint(&key), r.detail));
            link::send_ctl(&mut s, &Ctl::Refuse(r)).await?;
            return Ok(None);
        }
        // The barrier is closed with nothing to tell: as R1's connector with its daemon down.
        None => bail!("{}: no welcome yet (the daemon doesn't answer, or the update is recovering)", noise::fingerprint(&key)),
    };
    // No daemon: close without a welcome, and the laptop retries (its daemon is restarting).
    let mut sock = UnixStream::connect(connector_socket_path(&ctx.root)).await.context("the daemon's connector.sock")?;
    let conn = ctx.register(&key, &sock)?;
    proto::write_msg(&mut sock, &Msg::Via { principal: proto::key_principal(&key), controller: name.clone() }).await?;
    link::send_ctl(&mut s, &Ctl::Welcome(welcome)).await?;
    Ok(Some(Admission::Device(Admitted { s, key, name, stamp, sock, conn })))
}

/// How long a pairing laptop has to send `pair` after its handshake.
const PAIR_REQUEST_LIMIT: Duration = Duration::from_secs(30);
/// How long the connector waits for a laptop to close after its answer, so the answer isn't
/// cut off by the close.
const ANSWER_LINGER: Duration = Duration::from_secs(5);

/// A stored controller name: `raw` transliterated (`sanitize_name`) into `code_name`'s
/// alphabet, which has no spaces; the key's fingerprint when nothing of it is left.
fn controller_name(raw: &str, fingerprint: &str) -> String {
    // `sanitize_name` turns an empty result into "phone": a name of its own is one that
    // survives with a character after it.
    if store::sanitize_name(&format!("{raw}x")) == "x" {
        return fingerprint.to_string();
    }
    // At most the store's 64 chars, so the store keeps it as it is.
    let name: String = cli::code_name(&store::sanitize_name(raw)).chars().take(64).collect();
    name.trim_end_matches('-').to_string()
}

/// Sends the laptop its answer, then lets it close first (within `ANSWER_LINGER`).
async fn answer<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(mut s: Secure<WsLink<S>>, m: Ctl) -> Result<()> {
    link::send_ctl(&mut s, &m).await?;
    let _ = tokio::time::timeout(ANSWER_LINGER, s.recv()).await;
    Ok(())
}

/// A commit's outcome: the controller as stored, the keys `--replace` removed and the reply.
struct Committed {
    name: String,
    removed: Vec<Vec<u8>>,
    reply: serde_json::Value,
}

/// The commit of a confirmed pairing (spec §5.2 step 5), under the store lock; then
/// `allowed` is reloaded, so removed keys' links close with 4401. `Ok(Err(why))`: refused.
/// Blocking: call it off the runtime.
fn commit(ctx: &Ctx, secret: &str, key: &[u8], controller: &str) -> Result<Result<Committed, String>> {
    let Ok(abs) = std::fs::canonicalize(&ctx.root) else { return Ok(Err("the worker's root can't be resolved".into())) };
    let reply = serde_json::json!({"worker": cli::code_name(&hostname()), "root": abs.display().to_string(), "release": link::release(), "proto": proto::VERSION});
    let dir = files::dir(&ctx.root);
    let done = {
        let _l = store::lock(&dir)?;
        let now = crate::db::now();
        let Some(p) = files::pending(&ctx.root, now).filter(|p| p.secret == secret) else {
            return Ok(Err("code used or expired".into()));
        };
        let recs = files::controllers(&dir);
        let me = B64.encode(key);
        let others: Vec<_> = recs.list()?.into_iter().filter(|d| d.pubkey != me).collect();
        if !others.is_empty() && !p.replace {
            return Ok(Err(format!("{} has a controller already", hostname())));
        }
        // The same key pairing again is no revocation (spec §5.4).
        let mut removed = vec![];
        for k in others.iter().filter_map(|d| B64.decode(&d.pubkey).ok()) {
            if recs.remove_key_locked(&k)? {
                removed.push(k);
            }
        }
        let gone: Vec<String> = removed.iter().map(|k| B64.encode(k)).collect();
        files::forget_used_locked(&ctx.root, Some(gone.as_slice()), now)?;
        let d = recs.add_locked(controller, key, now)?;
        let used = files::Used { secret_sha256: files::secret_digest(secret), key: me, exp: p.exp, reply: reply.clone() };
        files::record_used_locked(&ctx.root, used, now)?;
        files::remove_pending_locked(&ctx.root)?;
        Committed { name: d.name, removed, reply }
    };
    // The commit stands; a file that doesn't read back was logged and admits nobody.
    let _ = ctx.refresh();
    Ok(Ok(done))
}

/// A pairing attempt (spec §5.2, §4.3): `pair`, then a used code's stored answer, or the
/// owner's y/N and the commit. A refusal is worded to the laptop; `Err` is a broken link.
async fn pairing<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: Arc<Ctx>, mut s: Secure<WsLink<S>>, secret: [u8; 32]) -> Result<()> {
    s.cap_json(JSON_CAP);
    let key = s.remote_key().to_vec();
    let fp = noise::fingerprint(&key);
    let refuse = |s, why: String| {
        ctx.refused(format!("refused pairing {fp}: {why}"));
        answer(s, Ctl::Refused { why })
    };
    let controller = match tokio::time::timeout(PAIR_REQUEST_LIMIT, link::recv_ctl(&mut s)).await {
        Ok(Ok(Some(Ctl::Pair { controller }))) => controller_name(&controller, &fp),
        Ok(Err(e)) => return Err(e),
        _ => bail!("{fp}: no pair request"),
    };
    let secret_b64 = B64.encode(secret);
    let digest = files::secret_digest(&secret_b64);
    let now = crate::db::now();
    if let Some(u) = files::used(&ctx.root, now).into_iter().find(|u| u.secret_sha256 == digest) {
        if u.key != B64.encode(&key) {
            return refuse(s, "code used".into()).await;
        }
        // A retry after a lost reply: the same answer, no prompt.
        return answer(s, Ctl::Paired(u.reply)).await;
    }
    let Some(p) = files::pending(&ctx.root, now).filter(|p| p.secret == secret_b64) else {
        return refuse(s, "code used or expired".into()).await;
    };
    let asking = match ctl::ask(&ctx) {
        Ok(a) => a,
        Err(why) => return refuse(s, why).await,
    };
    let (tx, rx) = oneshot::channel();
    let pending = ctl::ToCli::Pending { controller: controller.clone(), fingerprint: fp.clone(), answer: tx };
    let yes = if asking.tx.send(pending).await.is_err() {
        Some(false)
    } else {
        let until = Instant::now() + Duration::from_secs((p.exp - now).max(0) as u64);
        // The link is read meanwhile: the relay's pings are answered only while it is polled,
        // and anything the laptop sends (or its close) ends the attempt.
        tokio::select! {
            a = rx => Some(a.unwrap_or(false)),
            _ = tokio::time::sleep_until(until) => None,
            _ = s.recv() => {
                ctx.refused(format!("pairing {fp}: the laptop left before the owner answered"));
                return Ok(());
            }
        }
    };
    match yes {
        None => return refuse(s, "the code expired".into()).await,
        Some(false) => return refuse(s, "the worker's owner declined".into()).await,
        Some(true) => {}
    }
    let (c, k, name, sb) = (ctx.clone(), key.clone(), controller.clone(), secret_b64.clone());
    let done = match tokio::task::spawn_blocking(move || commit(&c, &sb, &k, &name)).await? {
        Ok(Ok(d)) => d,
        Ok(Err(why)) => return refuse(s, why).await,
        Err(e) => {
            log(&format!("pairing {fp}: {e:#}"));
            return refuse(s, "the worker couldn't save the pairing".into()).await;
        }
    };
    ctx.keep_secret(digest, secret, p.exp);
    // Each removed key's links got their 4401 from the refresh; cut what they wrote toward the
    // daemon, and only then cancel their ops (the tombstone covers a `via` that races it).
    for k in &done.removed {
        ctx.sever(k).await;
        match cli::cancel_principal(&ctx.root, &proto::key_principal(k)).await {
            Ok(Some(n)) => log(&format!("revoked {}: {n} running ops cancelled", noise::fingerprint(k))),
            Ok(None) => log(&format!("revoked {}: no daemon to cancel its ops", noise::fingerprint(k))),
            Err(e) => log(&format!("revoked {}: cancel_principal: {e:#}", noise::fingerprint(k))),
        }
    }
    log(&format!("paired {:?} ({fp})", done.name));
    // `controllers rm`, `--replace` or `unpair` revoked this key a moment ago: the daemon's
    // tombstone may refuse its first connections for up to a minute (the laptop hears why).
    let note = ctx.left_lately(&key).then(|| {
        format!("{} was removed a moment ago: its connections may be refused (\"was just revoked\") for up to a minute, then it works", done.name)
    });
    let sent = answer(s, Ctl::Paired(done.reply)).await;
    let _ = asking.tx.send(ctl::ToCli::Paired { controller: done.name, note }).await;
    sent
}

/// Admits one connection within `deadline` (the dial or accept counted), then splices it to
/// the daemon with no deadline.
async fn admit_link<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: Arc<Ctx>, link: WsLink<S>, gate: Gate, deadline: Instant, label: &str) {
    let admitted = tokio::time::timeout_at(deadline, admission(&ctx, link)).await;
    let origin = gate.origin;
    drop(gate);
    let a = match admitted {
        Ok(Ok(Some(Admission::Device(a)))) => a,
        // The owner's confirmation takes its time: the pairing has bounds of its own, and a
        // slot of the pairings' pool from here to its end.
        Ok(Ok(Some(Admission::Pairing(mut s, secret)))) => {
            let Some(_slot) = ctx.pairings.admit(origin) else {
                ctx.refused(format!("refused pairing {label}: too many pairing attempts at once"));
                let why = "too many pairing attempts at once; try again in a minute".to_string();
                let _ = tokio::time::timeout(Duration::from_secs(2), link::send_ctl(&mut s, &Ctl::Refused { why })).await;
                return;
            };
            if let Err(e) = pairing(ctx.clone(), s, secret).await {
                ctx.refused(format!("refused pairing {label}: {e:#}"));
            }
            return;
        }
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
        Ended::Unpair(tx) => unpair(&ctx, &key, &name, tx).await,
        Ended::Closed => {}
    }
    drop(conn);
}

/// A laptop's `unpair` (spec §5.5): its key leaves controllers.json (with its pairing's
/// retry record) and `allowed` is reloaded; the laptop then hears `unpaired: true` ("the key
/// is removed"). Only after that are its connections cut off from the daemon (4401 came with
/// the reload) and its ops cancelled, which can take the drain limit. The answer is best effort
/// (`ACK_LIMIT`): a laptop that stops reading never holds up its own revocation.
async fn unpair<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(ctx: &Arc<Ctx>, key: &[u8], name: &str, mut tx: noise::SecureTx<S>) {
    let fp = noise::fingerprint(key);
    let (c, k) = (ctx.clone(), key.to_vec());
    let removed = tokio::task::spawn_blocking(move || -> Result<Result<()>> {
        let dir = files::dir(&c.root);
        {
            let _l = store::lock(&dir)?;
            files::controllers(&dir).remove_key_locked(&k)?;
            files::forget_used_locked(&c.root, Some(&[B64.encode(&k)][..]), crate::db::now())?;
        }
        Ok(c.refresh())
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r);
    let refreshed = match removed {
        Err(e) => {
            log(&format!("unpair {name:?} ({fp}): {e:#}"));
            let _ = tokio::time::timeout(ACK_LIMIT, tx.send(&dat_remote::wire::Frame::Json(serde_json::json!({"unpaired": false})))).await;
            return;
        }
        Ok(r) => r.is_ok(),
    };
    // A reload that failed admits nobody (logged): the key is out either way, but the laptop
    // only hears `true` once the reload confirmed it.
    // Not cancel-safe, so the sender is dropped whatever the send came to.
    let acked = tokio::time::timeout(ACK_LIMIT, tx.send(&dat_remote::wire::Frame::Json(serde_json::json!({"unpaired": refreshed})))).await;
    drop(tx);
    if acked.is_err() {
        log(&format!("unpair {name:?} ({fp}): its laptop didn't take the answer in {} s", ACK_LIMIT.as_secs()));
    }
    ctx.sever(key).await;
    match cli::cancel_principal(&ctx.root, &proto::key_principal(key)).await {
        Ok(Some(n)) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request: {n} running ops cancelled")),
        Ok(None) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request: no daemon to cancel its ops")),
        Err(e) => log(&format!("unpaired {name:?} ({fp}) at its laptop's request; cancel_principal: {e:#}")),
    }
}

/// How long `unpair` tries to send its answer before it goes on without it.
const ACK_LIMIT: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(5) };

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

/// The connector's log line for a relay event (decision 6); a close reason comes from the relay, so it is
/// cleaned first (decision 11).
fn relay_line(e: &Event) -> String {
    match e {
        Event::Connected => "relay connected".to_string(),
        Event::Closed { code, reason, registered } => {
            let reason = crate::worker::paired::peer_text(reason);
            match *code {
                RELAY_REPLACED => "relay: another connector took this room over".into(),
                RELAY_BAD_ROOM => "the relay refused the room secret: run `dat worker connector relay init <url> --force`?".into(),
                RELAY_FORBIDDEN => "the relay doesn't allow this room: add --allow-room <room> on the relay \
                                    (`dat worker connector relay show` prints the room)"
                    .into(),
                dat_relay::CLOSE_TOKEN => "the relay refused this worker's token (invalid, expired or revoked): an org admin mints a new one \
                                           (`dat org token create --handle <name> --machine --out <f>`), then \
                                           `dat worker connector relay token --token-file <f>`; retrying every 5 min \
                                           (every 15 s in the 2 min after a token is stored)"
                    .into(),
                dat_relay::CLOSE_ADMISSION => "the relay can't check tokens now (its org service is unreachable); retrying every 60 s".into(),
                dat_relay::CLOSE_QUOTA => format!("relay quota exceeded ({reason}): close another connector using this token or org, \
                                                   or ask an org admin; retrying every 30 s"),
                _ if *registered => format!("relay lost: {code} {reason}"),
                _ => format!("relay refused: {code} {reason}"),
            }
        }
        Event::Ended { registered: true, why } => format!("relay lost: {why}"),
        Event::Ended { registered: false, why } => format!("relay refused: {why}"),
        Event::Unreachable(why) => format!("relay unreachable: {why}"),
    }
}

impl RelayState {
    fn on(&mut self, root: &Path, e: &Event) {
        let line = relay_line(e);
        let event = match e {
            Event::Connected => "connected".to_string(),
            Event::Closed { code, reason, .. } => format!("closed {code} {}", crate::worker::paired::peer_text(reason)).trim_end().to_string(),
            Event::Ended { registered: true, why } => format!("lost: {why}"),
            Event::Ended { registered: false, why } => format!("refused: {why}"),
            Event::Unreachable(why) => format!("unreachable: {why}"),
        };
        if self.0 == line {
            return;
        }
        log(&line);
        self.0 = line;
        let mut relay = serde_json::json!({"event": event, "at": crate::db::now()});
        if let Event::Closed { code, .. } = e {
            relay["code"] = serde_json::json!(code);
        }
        let state = serde_json::json!({"relay": relay});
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

/// What the daemon of a root says on daemon.sock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DaemonSeen {
    /// Nothing answers there.
    Absent,
    /// It answered `hello` with this protocol version and release (`None`: a dev build, or a daemon older than R2c).
    Speaks(u32, Option<String>),
    /// Something answered, but with no version (an error, or nothing within 2 s).
    Unclear,
}

/// Asks daemon.sock's `hello` which protocol (and release) the running daemon speaks.
pub(crate) async fn probe_daemon(root: &Path) -> DaemonSeen {
    let Ok(sock) = UnixStream::connect(crate::worker::daemon::socket_path(root)).await else { return DaemonSeen::Absent };
    let asked = tokio::time::timeout(Duration::from_secs(2), async move {
        let (r, mut w) = sock.into_split();
        proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: "dat-worker-connector".into() }).await.ok()?;
        let mut r = tokio::io::BufReader::new(r);
        let proto::Line::Text(l) = proto::read_line_capped(&mut r, JSON_CAP).await.ok()? else { return None };
        match proto::decode(&l).ok()? {
            Msg::Ok(v) => {
                let version = v["version"].as_u64().and_then(|n| u32::try_from(n).ok())?;
                Some((version, v["release"].as_str().map(String::from)))
            }
            _ => None,
        }
    })
    .await;
    match asked {
        Ok(Some((v, release))) => DaemonSeen::Speaks(v, release),
        _ => DaemonSeen::Unclear,
    }
}

/// How to get a daemon this connector can serve beside: never done for the owner, because a
/// restart ends the daemon's running jobs.
const RESTART_DAEMON: &str = "restart it when no job runs: `systemctl --user restart dat-worker` (check `dat worker status` from the laptop first)";

/// Why the running daemon can't take this connector, if it can't.
pub(crate) fn incompatible(seen: &DaemonSeen) -> Option<String> {
    match seen {
        DaemonSeen::Speaks(v, _) if *v != proto::VERSION => {
            let age = if *v < proto::VERSION { "an older" } else { "a newer" };
            Some(format!("{age} dat worker daemon is running for this root (protocol {v}, this connector speaks {}); {RESTART_DAEMON}", proto::VERSION))
        }
        _ => None,
    }
}

/// While connector.sock isn't there, how often daemon.sock is asked, and how long a daemon of
/// this protocol may answer there without serving connector.sock (it binds both at start).
const PROBE_EVERY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };
const NO_CONNECTOR_SOCK: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(10) };

/// The connector of `root` until it fails or is dropped. Every task it starts (accept loops,
/// pumps, the room owner) lives in a `JoinSet` it owns, so dropping the future stops them all
/// and frees the ports and sockets. Without an updater: R1's connector (`run` passes the real one).
#[cfg(test)]
pub async fn serve(root: &Path, listen: Listen, tuning: Tuning) -> Result<()> {
    serve_with(root, listen, tuning, None, None, None).await
}

/// Runs `fut` while spawning every job the connection tasks hand in meanwhile and reaping the tasks that end (a main
/// task's end is the connector's, as in the serving loop).
async fn serving<T>(jobs: &mut mpsc::UnboundedReceiver<Job>, set: &mut tokio::task::JoinSet<()>, main: &HashSet<tokio::task::Id>,
                    fut: impl Future<Output = T>) -> Result<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            r = &mut fut => return Ok(r),
            Some(job) = jobs.recv() => {
                set.spawn(job);
            }
            Some(done) = set.join_next_with_id() => reaped(main, done)?,
        }
    }
}

/// A task of the connector's set ended: an error when it was a main task, else logged if it failed.
fn reaped(main: &HashSet<tokio::task::Id>, done: Result<(tokio::task::Id, ()), tokio::task::JoinError>) -> Result<()> {
    let (id, outcome) = match done {
        Ok((id, ())) => (id, String::from("ended")),
        Err(e) => (e.id(), e.to_string()),
    };
    if main.contains(&id) {
        bail!("a connector task stopped: {outcome}");
    }
    if outcome != "ended" {
        log(&format!("a connection's task failed: {outcome}"));
    }
    Ok(())
}

/// Decision 23's recovery, each half retried every `poll` until it succeeds; a failure is logged when its text
/// changes, never "logged and served on" (the barrier stays closed until `resume` succeeded).
struct Recovery {
    up: Arc<Updater>,
    early: bool,
    said: String,
}

impl Recovery {
    fn note(&mut self, what: &str, e: anyhow::Error) {
        let line = format!("{what}: {e:#}; trying again");
        if line != self.said {
            log(&line);
            self.said = line;
        }
    }

    /// `resume_early`, once.
    async fn early(&mut self) -> bool {
        if !self.early {
            match self.up.resume_early().await {
                Ok(()) => self.early = true,
                Err(e) => self.note("recovering the update", e),
            }
        }
        self.early
    }

    /// `resume_early` (if it hasn't succeeded yet), then `resume`.
    async fn resume(&mut self) -> bool {
        if !self.early().await {
            return false;
        }
        match self.up.resume().await {
            Ok(()) => true,
            Err(e) => {
                self.note("resuming the update", e);
                false
            }
        }
    }
}

/// For this long after the token was stored, a 4411 is retried at `Tuning::token_fresh_retry`.
pub(crate) const TOKEN_FRESH_FOR: Duration = Duration::from_secs(120);

/// Until when (`now` is the clock at `now_s`) a token stored at `set_at` is fresh; None: not (any more).
fn token_fresh_until(set_at: Option<i64>, now_s: i64, now: std::time::Instant) -> Option<std::time::Instant> {
    let age = u64::try_from(now_s.saturating_sub(set_at?)).unwrap_or(0);
    TOKEN_FRESH_FOR.checked_sub(Duration::from_secs(age)).filter(|left| !left.is_zero()).map(|left| now + left)
}

/// The direct listeners and the relay loop, as tasks of `set` whose end ends the connector.
async fn start_loops(ctx: &Arc<Ctx>, set: &mut tokio::task::JoinSet<()>, main: &mut HashSet<tokio::task::Id>, mut listeners: Vec<TcpListener>,
                     addrs: &[String], relay: Option<files::RelayCfg>, tuning: Tuning) -> Result<()> {
    for a in addrs {
        listeners.push(TcpListener::bind(a).await.with_context(|| format!("connector.listen: {a}"))?);
    }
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
            slow_codes: vec![RELAY_BAD_ROOM, RELAY_FORBIDDEN, RELAY_REPLACED, dat_relay::CLOSE_QUOTA],
            code_pauses: vec![(dat_relay::CLOSE_TOKEN, tuning.token_retry), (dat_relay::CLOSE_ADMISSION, tuning.admission_retry)],
            early_pauses: token_fresh_until(cfg.token.as_ref().and(cfg.token_set_at), crate::db::now(), std::time::Instant::now())
                .map(|until| vec![(dat_relay::CLOSE_TOKEN, tuning.token_fresh_retry, until)])
                .unwrap_or_default(),
        };
        main.insert(set.spawn(relay_loop(ctx.clone(), Arc::new(owner))).id());
    }
    let on = if on.is_empty() { String::new() } else { format!(" on {}", on.join(", ")) };
    log(&format!("{}{on}{room}", hostname()));
    Ok(())
}

/// `serve`, with the worker's updater (`None`: a checkout, and R1's tests) and the hello's judge (`None`: R1's
/// answer, R1's tests only), handing its `Ctx` to `ready` once the loops are up (tests reload controllers through it). Without an updater the loops start once the daemon answers.
/// With one (decision 23): `resume_early` first, then the listeners and the relay loop behind the closed admission
/// barrier, then the daemon wait; once the daemon answers, `resume` (retried every `poll`), then the barrier opens
/// and the health-marker task starts.
pub(crate) async fn serve_with(root: &Path, listen: Listen, tuning: Tuning, ready: Option<oneshot::Sender<Arc<Ctx>>>,
                               update: Option<Arc<Updater>>, judge: Option<Arc<Judge>>) -> Result<()> {
    let dir = files::dir(root);
    store::ensure_dir(&dir)?;
    let key = Keypair::load_or_create(&files::key_path(root))?;
    // Decision 9: a token (a hand-edited relay.json) goes only to wss:// or a loopback ws://; else no relay loop.
    let relay = files::relay(root)?.filter(|cfg| {
        let refused = cfg.token.is_some() && cli::token_url_ok(&cfg.url).is_err();
        if refused {
            log("relay.json has a token for a non-wss URL; run `dat worker connector relay init <wss url> --force`");
        }
        !refused
    });
    let (listeners, addrs) = match listen {
        Listen::Bound(l) => (l, vec![]),
        Listen::FromProfile => (vec![], files::listen(root)?),
    };
    let relay_token = relay.as_ref().filter(|c| c.token.is_some()).map_or((None, None), |c| (c.token_id.clone(), c.token_expires_at));
    if let (id, Some(at)) = (&relay_token.0, relay_token.1) {
        let now = crate::db::now();
        if relay_token_note(id.as_deref(), Some(at), now).is_some() {
            log(&relay_token_log(id.as_deref(), at, now));
        }
    }
    if relay.is_none() && listeners.is_empty() && addrs.is_empty() {
        bail!("nothing to serve: run `dat worker connector relay init <url>`, or set connector.listen in config/local/worker/profile.yaml");
    }
    // Held while the connector runs: no other connector unlinks its socket. Bound before the
    // first read of controllers.json, so a `controllers_changed` from now on is one more refresh
    // (a `controllers rm` meanwhile never hears "the connector isn't running").
    let (ctl_listener, _ctl_lock) = bind_ctl(root)?;
    let (spawn, mut jobs) = mpsc::unbounded_channel::<Job>();
    let ctx = Arc::new(Ctx {
        root: root.to_path_buf(),
        key,
        allowed: watch::channel(Allowed::new()).0,
        replay: Mutex::new(files::Replay::new()),
        gates: Gates::new(MAX_HANDSHAKES, MAX_HANDSHAKES_PER_ORIGIN),
        pairings: Gates::new(MAX_PAIRINGS, MAX_PAIRINGS_PER_ORIGIN),
        refusals: Mutex::new(Refusals::new(std::time::Instant::now())),
        tuning,
        refreshing: Mutex::new(()),
        waiter: Mutex::new(None),
        secrets: Mutex::new(HashMap::new()),
        live: Mutex::new(HashMap::new()),
        left: Mutex::new(HashMap::new()),
        next_conn: AtomicU64::new(0),
        spawn,
        update: update.clone(),
        ready: watch::channel(update.is_none()).0,
        judge,
        relay_token,
    });
    let c = ctx.clone();
    // An unreadable file was logged, and admits nobody until it reads again.
    let _ = tokio::task::spawn_blocking(move || c.refresh()).await?;
    let mut set = tokio::task::JoinSet::new();
    let mut main = HashSet::new();
    main.insert(set.spawn(ctl::accept_loop(ctx.clone(), ctl_listener)).id());
    let mut recovery = update.map(|up| Recovery { up, early: false, said: String::new() });
    // A bad `update:` in the worker profile is logged now, and again whenever it changes (decision 18).
    if let Some(r) = &recovery {
        r.up.settings();
    }
    let mut loops = Some((listeners, relay));
    let mut ready = ready;
    if let Some(r) = recovery.as_mut() {
        serving(&mut jobs, &mut set, &main, r.early()).await?;
        let (l, relay) = loops.take().expect("the loops start once");
        start_loops(&ctx, &mut set, &mut main, l, &addrs, relay, tuning).await?;
        if let Some(r) = ready.take() {
            let _ = r.send(ctx.clone());
        }
    }
    // The daemon is dat-worker.service's: wait for it, never start it (nor restart it: that
    // ends its jobs). The owner's commands are served meanwhile. A daemon that runs but can't
    // serve this connector is reported, not waited on.
    let sock = connector_socket_path(root);
    let mut said = false;
    let mut probed: Option<Instant> = None;
    let mut no_sock_since: Option<Instant> = None;
    while UnixStream::connect(&sock).await.is_err() {
        if !said {
            log("waiting for the daemon (dat-worker.service)");
            said = true;
        }
        if probed.is_none_or(|t| t.elapsed() >= PROBE_EVERY) {
            probed = Some(Instant::now());
            let seen = probe_daemon(root).await;
            if let Some(why) = incompatible(&seen) {
                bail!("{why}");
            }
            if matches!(seen, DaemonSeen::Speaks(v, _) if v == proto::VERSION) {
                if no_sock_since.get_or_insert_with(Instant::now).elapsed() >= NO_CONNECTOR_SOCK {
                    bail!("the dat worker daemon running for this root serves no connector.sock; {RESTART_DAEMON}");
                }
            } else {
                no_sock_since = None;
            }
        }
        // A `resume_early` that failed is retried while the daemon is awaited (the apply it relaunches needs none).
        if let Some(r) = recovery.as_mut() {
            serving(&mut jobs, &mut set, &main, r.early()).await?;
        }
        serving(&mut jobs, &mut set, &main, tokio::time::sleep(tuning.daemon_poll)).await?;
    }
    if let Some((l, relay)) = loops.take() {
        start_loops(&ctx, &mut set, &mut main, l, &addrs, relay, tuning).await?;
    }
    if let Some(mut r) = recovery {
        while !serving(&mut jobs, &mut set, &main, r.resume()).await? {
            serving(&mut jobs, &mut set, &main, tokio::time::sleep(r.up.tuning.poll)).await?;
        }
        if !r.said.is_empty() {
            log("the update resumed");
        }
        ctx.ready.send_replace(true);
        let up = r.up.clone();
        set.spawn(async move { up.healthy_marker().await });
    }
    if let Some(r) = ready {
        let _ = r.send(ctx.clone());
    }
    loop {
        tokio::select! {
            Some(job) = jobs.recv() => {
                set.spawn(job);
            }
            Some(done) = set.join_next_with_id() => reaped(&main, done)?,
        }
    }
}

/// connector-ctl.sock, 0600 (a stale one is removed first), and the lock that makes it this
/// connector's: two connectors starting at once never unlink each other's socket.
fn bind_ctl(root: &Path) -> Result<(tokio::net::UnixListener, std::fs::File)> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt};
    let p = files::ctl_path(root);
    let lp = files::ctl_lock_path(root);
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(&lp).with_context(|| lp.display().to_string())?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("another connector is serving this root ({} is held)", lp.display()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e).with_context(|| lp.display().to_string()),
    }
    // Only a dead socket is removed: a live one is another connector's.
    match std::os::unix::net::UnixStream::connect(&p) {
        Ok(_) => bail!("another connector is serving this root ({} answers)", p.display()),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound) => {}
        Err(e) => return Err(e).with_context(|| p.display().to_string()),
    }
    match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| p.display().to_string()),
        _ => {}
    }
    let l = tokio::net::UnixListener::bind(&p).with_context(|| p.display().to_string())?;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600))?;
    Ok((l, lock))
}

/// `dat worker connector serve`: always with a judge (R2d decision 13), with an updater on a layout install.
pub async fn run(root: &Path) -> Result<()> {
    // The self-update harness's failing release (R2d decision 12); nothing outside a DAT_E2E_HOOKS=1 build.
    crate::worker::e2e::connector_fault()?;
    let update = real_updater(root);
    let (r, up) = (root.to_path_buf(), update.clone());
    let judge = tokio::task::spawn_blocking(move || real_judge(r, up)).await?;
    serve_with(root, Listen::FromProfile, Tuning::default(), None, update, Some(Arc::new(judge))).await
}

/// The updater's judge, or a checkout's (no updater): its install, the process's layout (for `installing`) and the
/// real docker.
fn real_judge(root: PathBuf, update: Option<Arc<Updater>>) -> Judge {
    use crate::update::{layout::{Install, Layout}, sys::RealDocker};
    if let Some(up) = update {
        return Judge::of(&up);
    }
    let layout = Layout::for_process().unwrap_or_else(|_| Layout { home: "/nonexistent/dat-worker".into() });
    let install = match std::env::current_exe() {
        Ok(exe) => Install::of_exe(&exe, &layout),
        Err(_) => Install::Checkout { asset_root: "/nonexistent".into() },
    };
    Judge::new(root, install, layout, Arc::new(RealDocker { docker: "docker".into() }), None)
}

/// The updater of a layout install (this binary is `<home>/releases/<v>/…/dat`), over the real docker, systemd and
/// HTTPS. A checkout's connector has none (R2d still judges its hellos).
fn real_updater(root: &Path) -> Option<Arc<Updater>> {
    use crate::update::{engine::{Running, UpdateTuning}, fetch::Http, keys, layout::{Install, Layout}, sys::{RealDocker, RealSystemd}};
    let layout = match Layout::for_process() {
        Ok(l) => l,
        Err(e) => {
            log(&format!("no self-update: {e:#}"));
            return None;
        }
    };
    let exe = std::env::current_exe().ok()?;
    let install = Install::of_exe(&exe, &layout);
    if !matches!(install, Install::Layout { .. }) {
        return None;
    }
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        log("no self-update: HOME is not set, and the user units live under it");
        return None;
    };
    Some(Arc::new(Updater {
        root: root.to_path_buf(),
        layout,
        install,
        docker: Arc::new(RealDocker { docker: "docker".into() }),
        systemd: Arc::new(RealSystemd { home: home.into() }),
        fetch: Arc::new(Http),
        keys: keys::trusted(),
        // DAT_E2E_GIVE_UP_SECS shortens the 6 h bound in a DAT_E2E_HOOKS=1 build only (R2d decision 12).
        tuning: match crate::worker::e2e::give_up() {
            Some(give_up) => UpdateTuning { give_up, ..UpdateTuning::default() },
            None => UpdateTuning::default(),
        },
        now: Arc::new(crate::db::now),
        running: Running::default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::link::{self, Hello, Opened};
    use crate::worker::proto::{self, Line, Msg, LINE_MAX};
    use super::ctl::{self, CtlMsg};
    use crate::executor::JobSpec;
    use crate::worker::ops::Status;
    use crate::worker::paircode::WorkerCode;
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
        w.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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
        a.admit(&laptop, "laptop").await;
        b.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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
        w.admit(&laptop, "laptop").await;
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

    /// Decision 9: a hand-edited relay.json with a token on a non-wss URL starts no relay loop; with no
    /// direct listener either, the connector fails as one with nothing to serve.
    #[tokio::test]
    async fn a_refused_token_url_without_direct_listeners_fails() {
        let d = tempfile::tempdir().unwrap();
        let secret = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, dat_remote::noise::random32());
        let cfg = files::RelayCfg { url: "ws://relay.example".into(), secret, token: Some(dat_org::token::new_token("oaaaaaaaaaaaa")),
                                    token_id: None, token_expires_at: None, token_set_at: None };
        files::write_relay(d.path(), &cfg).unwrap();
        let e = tokio::time::timeout(Duration::from_secs(5), serve(d.path(), Listen::FromProfile, Tuning::default())).await.unwrap().unwrap_err();
        assert!(e.to_string().starts_with("nothing to serve"), "{e:#}");
        assert!(!format!("{e:#}").contains(cfg.token.as_deref().unwrap()));
    }

    fn state_of(root: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(files::dir(root).join(STATE)).unwrap()).unwrap()
    }

    #[test]
    fn relay_close_codes_are_named_with_their_fix() {
        let d = tempfile::tempdir().unwrap();
        let closed = |code: u16, reason: &str| Event::Closed { code, reason: reason.into(), registered: false };
        let e = closed(dat_relay::CLOSE_TOKEN, "token invalid, expired or revoked");
        RelayState::default().on(d.path(), &e);
        let r = &state_of(d.path())["relay"];
        assert_eq!((r["event"].as_str(), r["code"].as_u64()), (Some("closed 4411 token invalid, expired or revoked"), Some(4411)));
        assert!(r["at"].is_i64(), "{r}");
        let line = relay_line(&e);
        assert!(line.contains("relay token --token-file") && line.contains("5 min") && line.contains("15 s"), "{line}");
        let line = relay_line(&closed(dat_relay::CLOSE_ADMISSION, "admission unavailable"));
        assert!(line.contains("org service is unreachable") && line.contains("60 s"), "{line}");
        let line = relay_line(&closed(dat_relay::CLOSE_QUOTA, "quota: rooms per token"));
        assert!(line.contains("quota") && line.contains("rooms per token") && line.contains("30 s"), "{line}");
        // Events without a close carry no code.
        RelayState::default().on(d.path(), &Event::Connected);
        assert!(state_of(d.path())["relay"].get("code").is_none());
    }

    #[test]
    fn a_hostile_close_reason_is_cleaned() {
        let d = tempfile::tempdir().unwrap();
        let reason = format!("quota: \x1b[31mred\n{}", "x".repeat(200));
        let e = Event::Closed { code: dat_relay::CLOSE_QUOTA, reason, registered: true };
        let line = relay_line(&e);
        assert!(!line.chars().any(char::is_control), "{line:?}");
        RelayState::default().on(d.path(), &e);
        let event = state_of(d.path())["relay"]["event"].as_str().unwrap().to_string();
        assert!(!event.chars().any(char::is_control), "{event:?}");
        let cleaned = event.strip_prefix("closed 4402 ").unwrap();
        assert!(cleaned.chars().count() <= 81 && cleaned.starts_with("quota: "), "{cleaned:?}");
        // Any other code's reason too.
        let line = relay_line(&Event::Closed { code: 4000, reason: "\x1b]0;title\x07".into(), registered: false });
        assert!(!line.chars().any(char::is_control), "{line:?}");
    }

    /// A hosted relay with a fresh, empty snapshot: every token is unknown, so 4411 (never 4412).
    #[tokio::test]
    async fn a_connector_with_a_refused_token_records_4411() {
        const T0: i64 = 1_900_000_000;
        let clock = dat_org::clock::TestClock::new(T0);
        let t = dat_relay::Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
        t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![] }, T0);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let relay = tokio::spawn(dat_relay::run(vec![l], dat_relay::Limits { admission: dat_relay::Admission::Tokens(t), ..Default::default() }));
        let root = tempfile::tempdir().unwrap();
        let tf = dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                            org_id: None, handle: Some("machine-desk".into()), expires_at: None };
        cli::relay_init(root.path(), &format!("ws://{addr}"), false, Some(&tf)).unwrap();
        let daemon = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = root.path().to_path_buf();
        let connector = tokio::spawn(async move { serve_with(&r, Listen::Bound(vec![]), crate::worker::testing::FAST, None, None, None).await });
        let code = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let code = std::fs::read(files::dir(root.path()).join(STATE)).ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["relay"]["code"].as_u64());
                if let Some(c) = code {
                    return c;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("a relay close within 5 s");
        assert_eq!(code, u64::from(dat_relay::CLOSE_TOKEN));
        connector.abort();
        relay.abort();
        daemon.kill();
    }

    /// A token just stored (`relay token`, `relay init --token-file`) that the relay doesn't know yet: its 4411 is
    /// retried at `token_fresh_retry`, so the room is up soon after the relay learns the token; a token stored
    /// long ago keeps `token_retry`'s pace.
    #[tokio::test]
    async fn a_4411_soon_after_the_token_was_set_is_retried_soon() {
        for (age, fresh) in [(0, true), (TOKEN_FRESH_FOR.as_secs() as i64 + 5, false)] {
            const T0: i64 = 1_900_000_000;
            let clock = dat_org::clock::TestClock::new(T0);
            let t = dat_relay::Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
            t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![] }, T0);
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = l.local_addr().unwrap();
            let relay = tokio::spawn(dat_relay::run(vec![l], dat_relay::Limits { admission: dat_relay::Admission::Tokens(t.clone()), ..Default::default() }));
            let root = tempfile::tempdir().unwrap();
            let tf = dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                                org_id: None, handle: Some("machine-desk".into()), expires_at: None };
            cli::relay_init(root.path(), &format!("ws://{addr}"), false, Some(&tf)).unwrap();
            let mut cfg = files::relay(root.path()).unwrap().unwrap();
            cfg.token_set_at = cfg.token_set_at.map(|at| at - age);
            files::write_relay(root.path(), &cfg).unwrap();
            let daemon = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
            let r = root.path().to_path_buf();
            let tuning = Tuning { token_retry: Duration::from_secs(30), ..crate::worker::testing::FAST };
            let connector = tokio::spawn(async move { serve_with(&r, Listen::Bound(vec![]), tuning, None, None, None).await });
            let event = |root: &Path| std::fs::read(files::dir(root).join(STATE)).ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["relay"]["event"].as_str().map(String::from));
            tokio::time::timeout(Duration::from_secs(5), async {
                while !event(root.path()).is_some_and(|e| e.starts_with("closed 4411")) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("a 4411 within 5 s");
            // The relay learns the token.
            let entry = dat_org::wire::AdmissionToken { hash: dat_org::token::hash(&tf.token), id: "tabcdefghijkl".into(), org: "oaaaaaaaaaaaa".into(),
                                                        quotas: dat_org::wire::RelayQuotas::default(), expires_at: None };
            t.install(dat_org::wire::Snapshot { issued_at: T0, tokens: vec![entry] }, T0);
            let connected = tokio::time::timeout(Duration::from_secs(2), async {
                while event(root.path()).as_deref() != Some("connected") {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.is_ok();
            assert_eq!(connected, fresh, "token set {age} s ago");
            connector.abort();
            relay.abort();
            daemon.kill();
        }
    }

    #[test]
    fn the_token_fresh_window_ends_two_minutes_after_it_was_set() {
        let now = std::time::Instant::now();
        assert_eq!(token_fresh_until(None, 1000, now), None);
        assert_eq!(token_fresh_until(Some(1000), 1000, now), Some(now + TOKEN_FRESH_FOR));
        assert_eq!(token_fresh_until(Some(1000), 1030, now), Some(now + TOKEN_FRESH_FOR - Duration::from_secs(30)));
        assert_eq!(token_fresh_until(Some(1000), 1120, now), None);
        // A time in the future (a clock set back since) counts as just set, never longer.
        assert_eq!(token_fresh_until(Some(5000), 1000, now), Some(now + TOKEN_FRESH_FOR));
    }

    #[test]
    fn the_start_log_names_the_tokens_last_valid_day() {
        let at = dat_org::day::day_start("2026-11-21").unwrap();
        assert!(relay_token_log(Some("t1"), at, at - 5).contains("relay token t1 valid through 2026-11-20:"));
        assert!(relay_token_log(Some("t1"), at, at).contains("relay token t1 expired after 2026-11-20:"));
    }

    #[test]
    fn relay_token_note_warns_within_14_days() {
        let now = 1_900_000_000;
        assert_eq!(relay_token_note(Some("t1"), None, now), None);
        assert_eq!(relay_token_note(Some("t1"), Some(now + 15 * 86_400), now), None);
        assert_eq!(relay_token_note(Some("t1"), Some(now + 3 * 86_400), now), Some(json!({"id": "t1", "expires_at": now + 3 * 86_400})));
        assert_eq!(relay_token_note(None, Some(now - 1), now), Some(json!({"id": null, "expires_at": now - 1})));
        assert!(relay_token_note(Some("t1"), Some(now + RELAY_TOKEN_WARN), now).is_some(), "14 days exactly");
    }

    /// A revocation's entry point (Tasks 5-6): the key's pumps close with 4401, and `sever`
    /// returns once the daemon ended the key's sessions, long before its drain limit.
    #[tokio::test]
    async fn a_revoked_key_is_cut_off_from_the_daemon() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
        c.recv().await;
        assert_eq!(w.ctx().sever(b"not a controller").await, 0);
        files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
        w.ctx().refresh().unwrap();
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
        w.admit(&laptop, "laptop").await;
        let eps = Endpoints { direct: Some(other.direct.clone()), relay: Some((w.relay.clone().unwrap().0, "AAAAAAAAAAAAAAAAAAAAAA".into())) };
        let e = link::open_client(&eps, &worker_key(&w), &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.err().unwrap();
        assert!(!e.chain().any(|c| c.is::<dat_remote::ws::Refused>() || c.is::<dat_remote::noise::KeyMismatch>()), "{e:#}");
        // A context layer is found by downcasting the error itself, not its `chain()` items.
        assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "the direct failure is reported");
    }

    /// Polls `f` every 20 ms, up to 5 s.
    async fn eventually(f: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !f() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the condition held within 5 s");
    }

    fn opts(replace: bool) -> cli::PairOpts {
        cli::PairOpts { replace, endpoints_only: false, direct: None, json: true }
    }

    /// `link::pair_client` within 30 s.
    async fn pair(code: &WorkerCode, me: &Keypair, controller: &str) -> Result<Value> {
        tokio::time::timeout(Duration::from_secs(30), link::pair_client(code, me, controller)).await.expect("a pairing answer within 30 s")
    }

    async fn owner(root: &Path, replace: bool, answers: Vec<bool>) -> (WorkerCode, tokio::task::JoinHandle<Vec<CtlMsg>>) {
        crate::worker::testing::owner_confirms(root, replace, answers).await
    }

    /// The owner task's messages, within 30 s.
    async fn seen(h: tokio::task::JoinHandle<Vec<CtlMsg>>) -> Vec<CtlMsg> {
        tokio::time::timeout(Duration::from_secs(30), h).await.expect("the owner's session ends").unwrap()
    }

    #[tokio::test]
    async fn pairing_needs_the_owners_yes_and_then_ik_works() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        let (code, owner) = owner(w.root.path(), false, vec![true]).await;
        let reply = pair(&code, &laptop, "my-laptop").await.unwrap();
        assert_eq!(reply["proto"], json!(proto::VERSION));
        assert_eq!(reply["root"], json!(w.root.path().display().to_string()));
        let seen = seen(owner).await;
        assert_eq!(seen[0], CtlMsg::PairPending { attempt: 1, controller: "my-laptop".into(), fingerprint: dat_remote::noise::fingerprint(&laptop.public) });
        assert_eq!(reply["worker"], json!(cli::code_name(&hostname())));
        assert!(!files::dir(w.root.path()).join("pairing.json").exists(), "the code is consumed at the commit");
        w.open(&laptop, &w.endpoints(false, true)).await.expect("the laptop is a controller now");
    }

    #[tokio::test]
    async fn a_declined_attempt_leaves_the_code_for_the_right_laptop() {
        let w = PairedWorker::start(true).await;
        let (thief, laptop) = (Keypair::generate(), Keypair::generate());
        let (code, owner) = owner(w.root.path(), false, vec![false, true]).await;
        let e = pair(&code, &thief, "thief").await.unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
        pair(&code, &laptop, "laptop").await.unwrap();
        assert_eq!(seen(owner).await.iter().filter(|m| matches!(m, CtlMsg::PairPending { .. })).count(), 2);
        assert!(w.open(&thief, &w.endpoints(false, true)).await.is_err());
    }

    #[tokio::test]
    async fn a_lost_reply_is_answered_again_for_the_same_key_only() {
        let w = PairedWorker::start(true).await;
        let (laptop, other) = (Keypair::generate(), Keypair::generate());
        let (code, owner) = owner(w.root.path(), false, vec![true]).await;
        let first = pair(&code, &laptop, "laptop").await.unwrap();
        seen(owner).await;
        // The reply was lost (or the laptop crashed before saving): the same code again, no prompt.
        assert_eq!(pair(&code, &laptop, "laptop").await.unwrap(), first);
        let e = pair(&code, &other, "other").await.unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("code used")), "{e:#}");
    }

    #[tokio::test]
    async fn nobody_confirming_refuses_and_pair_deletes_its_file() {
        let w = PairedWorker::start(true).await;
        let code = cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap();
        let e = pair(&code, &Keypair::generate(), "laptop").await.unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("nobody is confirming")), "{e:#}");
        // `dat worker pair` ends (here: its code expires at once) and removes pairing.json.
        tokio::time::timeout(Duration::from_secs(10), cli::pair_until(w.root.path(), opts(false), crate::db::now())).await.unwrap().unwrap_err();
        assert!(!files::dir(w.root.path()).join("pairing.json").exists());
    }

    #[tokio::test]
    async fn a_second_controller_needs_replace_and_replace_revokes_the_old_one() {
        let w = PairedWorker::start(true).await;
        let (old, new) = (Keypair::generate(), Keypair::generate());
        w.admit(&old, "old").await;
        assert!(cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap_err().to_string().contains("--replace"));
        let mut c = LineClient::hello(w.open(&old, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "o1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        let (code, h) = owner(w.root.path(), true, vec![true]).await;
        pair(&code, &new, "new").await.unwrap();
        seen(h).await;
        assert!(c.recv_eventually_none().await, "the old controller's connection was closed");
        eventually(|| w.daemon.daemon.ops.status("o1").unwrap() == Some(Status::Cancelled)).await;
        assert!(w.open(&old, &w.endpoints(false, true)).await.is_err());
        w.open(&new, &w.endpoints(false, true)).await.unwrap();
        // The same laptop re-pairing with --replace revokes nothing.
        let mut c = LineClient::hello(w.open(&new, &w.endpoints(false, true)).await.unwrap(), "x").await;
        // job-1 belongs to the old key.
        let job = JobSpec { id: "job-new".into(), ..fake_job(&["x"; 50], 100) };
        c.send(&Msg::Start { id: "n1".into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
        c.recv().await;
        let (code, h) = owner(w.root.path(), true, vec![true]).await;
        pair(&code, &new, "new").await.unwrap();
        seen(h).await;
        assert_eq!(w.daemon.daemon.ops.status("n1").unwrap(), Some(Status::Running));
        c.send(&Msg::Ping(1)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(1)), "its connection lives on");
    }

    /// A laptop revoked a moment ago pairs again: the daemon's tombstone refuses its first
    /// session, and the laptop hears why instead of a dropped link.
    #[tokio::test]
    async fn a_laptop_paired_again_at_once_hears_it_was_just_revoked() {
        let w = PairedWorker::start(true).await;
        let (a, b) = (Keypair::generate(), Keypair::generate());
        w.admit(&a, "a").await;
        let (code, h) = owner(w.root.path(), true, vec![true]).await;
        pair(&code, &b, "b").await.unwrap();
        seen(h).await;
        let (code, h) = owner(w.root.path(), true, vec![true]).await;
        pair(&code, &a, "a").await.unwrap();
        let told = format!("{:?}", seen(h).await.last());
        assert!(told.contains("removed a moment ago"), "the owner hears it too: {told}");
        let o = w.open(&a, &w.endpoints(false, true)).await.unwrap();
        let mut c = LineClient { r: BufReader::new(o.r), w: o.w };
        c.send(&Msg::Hello { version: proto::VERSION, client: "x".into() }).await;
        match c.recv().await {
            Some(Msg::Error(e)) => assert!(e.contains("was just revoked") && e.contains("try again in a minute"), "{e}"),
            other => panic!("expected the tombstone's refusal, got {other:?}"),
        }
    }

    /// `unpaired` answers once the key is removed, before its connections are cut off from the
    /// daemon and its ops cancelled (which can take the drain limit).
    #[tokio::test]
    async fn unpaired_answers_once_the_key_is_removed() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        // No daemon session reads its first line meanwhile, so the daemon ends none of them.
        let hold = w.daemon.daemon.first_lines.write().await;
        let t0 = std::time::Instant::now();
        let unpaired = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&w.endpoints(false, true), &worker_key(&w), &laptop)).await.unwrap();
        assert!(unpaired.unwrap(), "answered within the laptop's 5 s");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty());
        drop(hold);
    }

    #[test]
    fn an_endpoints_code_has_no_secret_and_is_allowed_with_a_controller() {
        let d = tempfile::tempdir().unwrap();
        cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
        Records { dir: &files::dir(d.path()), file: files::CONTROLLERS }.add("old", &[1; 32], 1).unwrap();
        let o = cli::PairOpts { replace: false, endpoints_only: true, direct: Some("10.0.0.2:7790".into()), json: true };
        let c = cli::make_code(d.path(), &o, 0).unwrap();
        assert!(!c.is_pairing() && c.direct.as_deref() == Some("10.0.0.2:7790"));
        assert!(!files::dir(d.path()).join("pairing.json").exists(), "nothing on the worker changes");
    }

    #[test]
    fn a_code_takes_the_first_listen_address_a_laptop_can_dial() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\", \"[::]:7790\", \"192.168.1.20:7790\"]\n").unwrap();
        let o = cli::PairOpts { replace: false, endpoints_only: true, direct: None, json: true };
        assert_eq!(cli::make_code(d.path(), &o, 0).unwrap().direct.as_deref(), Some("192.168.1.20:7790"));
        std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\"]\n").unwrap();
        let e = cli::make_code(d.path(), &o, 0).unwrap_err().to_string();
        assert!(e.contains("relay init") && e.contains("--direct"), "{e}");
    }

    #[tokio::test]
    async fn a_second_pair_wait_is_refused_while_one_is_open() {
        let w = PairedWorker::start(false).await;
        let _first = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().unwrap();
        let e = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().err().unwrap();
        assert!(e.to_string().contains("another dat worker pair is waiting"), "{e:#}");
        let none = tempfile::tempdir().unwrap();
        let e = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(none.path(), false)).await.unwrap().err().unwrap();
        assert!(e.to_string().contains("systemctl --user start dat-worker-connector"), "{e:#}");
    }

    /// The owner's session, opened by hand, and a pairing code for it valid `secs` more.
    async fn session(w: &PairedWorker, secs: i64) -> (ctl::PairSession, WorkerCode) {
        let s = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().unwrap();
        let code = cli::make_code(w.root.path(), &opts(false), crate::db::now() - 300 + secs).unwrap();
        (s, code)
    }

    async fn next(s: &mut ctl::PairSession) -> CtlMsg {
        tokio::time::timeout(Duration::from_secs(10), s.next()).await.expect("a message within 10 s").unwrap().expect("the session is open")
    }

    /// A laptop attempting to pair in a task of its own (aborting it is the laptop leaving).
    fn attempt(code: &WorkerCode, name: &str) -> tokio::task::JoinHandle<Result<Value>> {
        let (code, name) = (code.clone(), name.to_string());
        tokio::spawn(async move { pair(&code, &Keypair::generate(), &name).await })
    }

    /// A `y` meant for a laptop that left never confirms the next one: each answer names its attempt.
    #[tokio::test]
    async fn a_stale_yes_never_approves_another_laptop() {
        let w = PairedWorker::start(true).await;
        let (mut s, code) = session(&w, 300).await;
        let a = attempt(&code, "a");
        let CtlMsg::PairPending { attempt: first, controller, .. } = next(&mut s).await else { panic!("a pending attempt") };
        assert_eq!(controller, "a");
        a.abort();
        let _ = a.await;
        assert_eq!(next(&mut s).await, CtlMsg::PairWithdrawn { attempt: first }, "the CLI hears the laptop left");
        let b = attempt(&code, "b");
        let CtlMsg::PairPending { attempt: second, controller, .. } = next(&mut s).await else { panic!("a pending attempt") };
        assert_eq!(controller, "b");
        assert_ne!(first, second);
        s.confirm(first, true).await.unwrap(); // the owner's late answer to a's prompt
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty(), "b was not committed");
        assert!(!b.is_finished(), "b still waits for its own answer");
        s.confirm(second, false).await.unwrap();
        let e = tokio::time::timeout(Duration::from_secs(10), b).await.unwrap().unwrap().unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
    }

    #[tokio::test]
    async fn one_laptop_is_confirmed_at_a_time() {
        let w = PairedWorker::start(true).await;
        let (mut s, code) = session(&w, 300).await;
        let a = attempt(&code, "a");
        let CtlMsg::PairPending { attempt: first, .. } = next(&mut s).await else { panic!("a pending attempt") };
        let e = pair(&code, &Keypair::generate(), "b").await.unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("another laptop is being confirmed")), "{e:#}");
        s.confirm(first, true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap();
        assert!(matches!(next(&mut s).await, CtlMsg::Paired { .. }));
    }

    #[tokio::test]
    async fn a_code_that_expires_while_asked_is_refused_and_withdrawn() {
        let w = PairedWorker::start(true).await;
        let (mut s, code) = session(&w, 2).await;
        let a = attempt(&code, "a");
        let CtlMsg::PairPending { attempt: first, .. } = next(&mut s).await else { panic!("a pending attempt") };
        let e = tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("the code expired")), "{e:#}");
        assert_eq!(next(&mut s).await, CtlMsg::PairWithdrawn { attempt: first });
    }

    #[tokio::test]
    async fn a_second_connector_leaves_the_first_ones_ctl_socket_alone() {
        let w = PairedWorker::start(false).await;
        let e = bind_ctl(w.root.path()).unwrap_err();
        assert!(e.to_string().contains("another connector is serving this root"), "{e:#}");
        tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().expect("the first connector still answers");
        // A dead socket file (a connector that crashed) is replaced.
        let d = tempfile::tempdir().unwrap();
        store::ensure_dir(&files::dir(d.path())).unwrap();
        drop(std::os::unix::net::UnixListener::bind(files::ctl_path(d.path())).unwrap());
        assert!(files::ctl_path(d.path()).exists());
        let _l = bind_ctl(d.path()).unwrap();
        // A connector starting at the same moment (it holds the lock, its socket isn't bound
        // yet) is never unlinked.
        let d = tempfile::tempdir().unwrap();
        store::ensure_dir(&files::dir(d.path())).unwrap();
        let held = bind_ctl(d.path()).unwrap();
        std::fs::remove_file(files::ctl_path(d.path())).unwrap();
        let e = bind_ctl(d.path()).unwrap_err();
        assert!(e.to_string().contains("another connector is serving this root"), "{e:#}");
        drop(held);
        // A process another test forks right now holds a copy of the lock's fd until it execs.
        let t0 = std::time::Instant::now();
        let _l = loop {
            match bind_ctl(d.path()) {
                Ok(l) => break l,
                Err(e) if t0.elapsed() < Duration::from_secs(2) && e.to_string().contains("is held") => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(e) => panic!("{e:#}"),
            }
        };
    }

    /// A laptop names itself; only the fingerprint is the worker's own. A name that holds a fake
    /// fingerprint can't put it where the owner looks for the real one.
    #[test]
    fn a_laptops_name_cannot_pose_as_its_fingerprint() {
        let (real, fake) = ("9f9f-9f9f-9f9f-9f9f", "1a2b-3c4d-5e6f-7a8b");
        let name = controller_name(&format!("alice laptop key {fake}"), real);
        assert!(!name.contains(' '), "{name:?}");
        assert!(crate::worker::ops::valid_id(&name), "{name:?}");
        let p = cli::confirm_prompt(&name, real);
        assert!(p.starts_with(&format!("laptop key {real} (calls itself \"")), "{p}");
        assert!(p.ends_with("\"): pair it? [y/N] "), "{p}");
        assert_eq!(controller_name("Jiří's laptop", real), "Jiri-s-laptop");
        assert_eq!(controller_name("  ", real), real);
    }

    #[test]
    fn a_dotted_hostname_makes_a_valid_code_name() {
        assert_eq!(cli::code_name("desk.lan"), "desk-lan");
        assert_eq!(cli::code_name("My Box.example.com"), "My-Box-example-com");
        assert_eq!(cli::code_name("desk-pc"), "desk-pc");
        assert_eq!(cli::code_name("..."), "worker");
        assert_eq!(cli::code_name(&"a".repeat(200)).len(), 128);
        for h in ["desk.lan", "x y", "...", "-a-"] {
            assert!(crate::worker::ops::valid_id(&cli::code_name(h)), "{h}");
        }
    }

    #[tokio::test]
    async fn controllers_rm_closes_the_connection_with_4401_and_cancels_the_op() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", false)).await.unwrap().unwrap();
        assert!(out.contains("cancelled 1"), "{out}");
        assert!(out.contains("the connector closed its connections"), "{out}");
        assert!(c.recv_eventually_none().await);
        assert_eq!(w.daemon.daemon.ops.status("r1").unwrap(), Some(Status::Cancelled));
        let e = w.open(&laptop, &w.endpoints(false, true)).await.err().unwrap();
        assert!(e.chain().any(|x| x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
        let e = cli::controllers_rm(w.root.path(), "laptop", false).await.unwrap_err();
        assert!(e.to_string().contains("no controller laptop"), "{e:#}");
    }

    #[tokio::test]
    async fn keep_ops_leaves_the_op_running() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "r2".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", true)).await.unwrap().unwrap();
        assert!(out.contains("its ops run on"), "{out}");
        assert!(c.recv_eventually_none().await);
        assert_eq!(w.daemon.daemon.ops.status("r2").unwrap(), Some(Status::Running));
    }

    #[tokio::test]
    async fn with_the_connector_stopped_rm_still_cancels_and_the_key_stays_out() {
        let mut w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "r3".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        w.stop_connector().await;
        let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", false)).await.unwrap().unwrap();
        assert!(out.contains("the connector isn't running"), "{out}");
        assert_eq!(w.daemon.daemon.ops.status("r3").unwrap(), Some(Status::Cancelled));
        w.start_connector().await;
        assert!(w.open(&laptop, &w.endpoints(false, true)).await.is_err());
    }

    #[tokio::test]
    async fn a_laptops_unpair_removes_it_and_cancels_its_ops() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "u1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        let key: [u8; 32] = w.key.public.clone().try_into().unwrap();
        let unpaired = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&w.endpoints(false, true), &key, &laptop)).await.unwrap();
        assert!(unpaired.unwrap());
        assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
        eventually(|| w.daemon.daemon.ops.status("u1").unwrap() == Some(Status::Cancelled)).await;
        assert!(c.recv_eventually_none().await, "its other connection was closed");
        assert!(w.open(&laptop, &w.endpoints(false, true)).await.is_err());
    }

    #[tokio::test]
    async fn rekey_makes_a_new_key_and_removes_every_controller() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = cli::rekey(w.root.path(), false, false).await.unwrap_err().to_string();
        assert!(e.contains("--yes") && e.contains("laptop"), "{e}");
        let before = std::fs::read(files::key_path(w.root.path())).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(20), cli::rekey(w.root.path(), false, true)).await.unwrap().unwrap();
        assert!(out.contains("restart"), "{out}");
        assert_ne!(std::fs::read(files::key_path(w.root.path())).unwrap(), before);
        assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
    }

    /// Rekey with a live connection and a running op: the old links close with 4401, the old
    /// ops are cancelled (kept with --keep-ops), and after a connector restart only the new pin
    /// connects.
    #[tokio::test]
    async fn rekey_closes_old_links_cancels_old_ops_and_only_the_new_pin_connects() {
        let hello = Hello { proto: proto::VERSION, ..Default::default() };
        for keep_ops in [false, true] {
            let mut w = PairedWorker::start(false).await;
            let laptop = Keypair::generate();
            w.admit(&laptop, "laptop").await;
            let old_pin = worker_key(&w);
            // A raw link too, to see its close code.
            let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
            let mut raw = dat_remote::noise::connect_ik(l, &laptop, &old_pin, Purpose::Worker).await.unwrap();
            link::client_hello(&mut raw, &hello).await.unwrap();
            let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(true, false)).await.unwrap(), "x").await;
            c.send(&Msg::Start { id: "k1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
            c.recv().await;
            // The raw link was just heard from: the worker's silence limit doesn't close it first.
            link::send_ctl(&mut raw, &Ctl::Ping(1)).await.unwrap();
            assert_eq!(tokio::time::timeout(Duration::from_secs(5), link::tests::pong(&mut raw)).await.unwrap(), 1);
            tokio::time::timeout(Duration::from_secs(20), cli::rekey(w.root.path(), keep_ops, true)).await.unwrap().unwrap();
            // A keepalive the worker sent before the close may come first.
            let e = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match raw.recv().await {
                        Ok(Some(_)) => continue,
                        Ok(None) => panic!("closed without a refusal"),
                        Err(e) => break e,
                    }
                }
            }).await.expect("the old link closes");
            assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
            assert!(c.recv_eventually_none().await, "the old RPC connection closed");
            if keep_ops {
                assert_eq!(w.daemon.daemon.ops.status("k1").unwrap(), Some(Status::Running), "--keep-ops");
            } else {
                eventually(|| w.daemon.daemon.ops.status("k1").unwrap() == Some(Status::Cancelled)).await;
            }
            w.stop_connector().await;
            w.start_connector().await;
            assert_ne!(worker_key(&w), old_pin, "the restarted connector serves the new key");
            w.admit(&laptop, "laptop").await; // paired again
            let e = link::open_client(&w.endpoints(true, false), &old_pin, &laptop, &hello).await.err().unwrap();
            let mismatch = e.chain().any(|x| x.is::<dat_remote::noise::KeyMismatch>() || x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "key mismatch"));
            assert!(mismatch, "{e:#}");
            w.open(&laptop, &w.endpoints(true, false)).await.expect("the new pin connects");
        }
    }

    /// A laptop that stops reading while its link is full can't hold up its own revocation:
    /// the `unpaired` send gives up, and its running op is still cancelled.
    #[tokio::test]
    async fn an_unpaired_ack_that_cannot_go_out_still_cancels_the_ops() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(true, false)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "u2".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        // The worker's end of a link whose laptop never reads, filled until a send stalls.
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let wk = w.key.clone();
        let srv = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
            match noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await.unwrap() {
                Accepted::Device(s, _) => s,
                _ => panic!("a device handshake"),
            }
        });
        let link = dat_remote::ws::dial_path(&addr, "/v1/worker").await.unwrap();
        let _laptop_end = noise::connect_ik(link, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
        let (mut tx, _rx) = srv.await.unwrap().split();
        let mut full = false;
        for _ in 0..256 {
            let chunk = dat_remote::wire::Frame::Stream(vec![0; 1 << 20]);
            if tokio::time::timeout(Duration::from_millis(500), tx.send(&chunk)).await.is_err() {
                full = true;
                break;
            }
        }
        assert!(full, "the link filled up");
        let ctx = w.ctx_arc();
        tokio::time::timeout(Duration::from_secs(20), unpair(&ctx, &laptop.public, "laptop", tx)).await.expect("unpair ends although its ack can't go out");
        assert_eq!(w.daemon.daemon.ops.status("u2").unwrap(), Some(Status::Cancelled));
        assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty());
    }

    /// `unpair_client`'s hello errors after a failed direct leg say so, as `open_client`'s do.
    #[tokio::test]
    async fn an_unpair_hello_error_after_a_failed_direct_leg_is_marked() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        std::fs::remove_file(connector_socket_path(w.root.path())).unwrap();
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let eps = Endpoints { direct: Some(dead), ..w.endpoints(false, true) };
        let e = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&eps, &worker_key(&w), &laptop)).await.unwrap().unwrap_err();
        assert!(e.downcast_ref::<link::NoWelcome>().is_some(), "{e:#}");
        assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "{e:#}");
    }

    /// A key removed while it shook hands hears 4401 `unknown controller` at its hello, not an
    /// unexplained close.
    #[tokio::test]
    async fn a_key_revoked_during_its_handshake_hears_4401() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
        let mut s = dat_remote::noise::connect_ik(l, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
        files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
        w.ctx().refresh().unwrap();
        let e = link::client_hello(&mut s, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_err();
        assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
    }

    /// A removed laptop's retry of its used code within the 5 minutes gets no saved `paired` reply.
    #[tokio::test]
    async fn a_removed_laptop_cannot_replay_its_pairing() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        let (code, h) = owner(w.root.path(), false, vec![true]).await;
        pair(&code, &laptop, "laptop").await.unwrap();
        seen(h).await;
        tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", true)).await.unwrap().unwrap();
        assert!(files::used(w.root.path(), crate::db::now()).is_empty(), "its retry record went with it");
        assert!(pair(&code, &laptop, "laptop").await.is_err());
    }

    #[tokio::test]
    async fn controllers_lists_names_and_fingerprints_without_keys() {
        let d = tempfile::tempdir().unwrap();
        assert!(cli::controllers_text(d.path(), false).unwrap().contains("dat worker pair"));
        let k = Keypair::generate();
        files::controllers(&files::dir(d.path())).add("laptop", &k.public, 1_700_000_000).unwrap();
        let text = cli::controllers_text(d.path(), false).unwrap();
        assert!(text.starts_with("laptop  ") && text.contains(&dat_remote::noise::fingerprint(&k.public)) && text.contains("last seen never"), "{text}");
        let j: Value = serde_json::from_str(&cli::controllers_text(d.path(), true).unwrap()).unwrap();
        assert_eq!(j[0]["name"], json!("laptop"));
        assert_eq!(j[0]["fingerprint"], json!(dat_remote::noise::fingerprint(&k.public)));
        assert!(j[0].get("pubkey").is_none() && j[0].get("last_hs").is_none(), "{j}");
    }

    /// `dat worker pair` with its answers fed by hand: a line typed before the prompt answers nothing.
    #[tokio::test]
    async fn a_line_typed_before_the_prompt_answers_nothing() {
        let w = PairedWorker::start(true).await;
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tx.send("y".to_string()).await.unwrap();
        let root = w.root.path().to_path_buf();
        let p = tokio::spawn(async move { cli::pair_with(&root, opts(false), crate::db::now() + 300, cli::Answers::from_channel(rx)).await });
        let pending = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(p) = files::pending(w.root.path(), crate::db::now()) {
                    return p;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pair writes its code");
        let (url, room) = w.relay.clone().unwrap();
        let code = WorkerCode {
            worker_pubkey: B64.encode(&w.key.public),
            secret: Some(pending.secret),
            exp: Some(pending.exp),
            relay: Some(url),
            room: Some(room),
            direct: None,
            name: cli::code_name(&hostname()),
        };
        let a = attempt(&code, "a");
        eventually(|| ctl::confirming(w.ctx())).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty(), "the early y confirmed nothing");
        tx.send("n".to_string()).await.unwrap();
        let e = tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
        p.abort();
        let _ = p.await;
    }

    #[tokio::test]
    async fn the_welcome_names_the_worker_as_its_code_does() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        assert_eq!(w.open(&laptop, &w.endpoints(true, false)).await.unwrap().welcome.worker, cli::code_name(&hostname()));
    }

    /// A code holder that completes XX and never sends `pair` holds a pairing slot, not a
    /// pre-auth one: at most 4 at once per origin, and ordinary connections are still served.
    #[tokio::test]
    async fn withheld_pair_requests_are_bounded_and_block_nobody_else() {
        let w = PairedWorker::start(false).await;
        let (_s, code) = session(&w, 300).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let secret = code.secret_bytes().unwrap();
        let mut held = vec![];
        for _ in 0..8 {
            let link = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
            let s = dat_remote::noise::connect_pair_keys(link, &Keypair::generate(), &worker_key(&w), &secret, Purpose::Worker).await.unwrap();
            held.push(s);
        }
        let mut refused = 0;
        for s in held.iter_mut() {
            if let Ok(Ok(Some(Ctl::Refused { why }))) = tokio::time::timeout(Duration::from_secs(1), link::recv_ctl(s)).await {
                assert!(why.contains("too many pairing attempts"), "{why}");
                refused += 1;
            }
        }
        assert_eq!(refused, 4, "4 wait for their pair request, the others are turned away");
        w.open(&laptop, &w.endpoints(true, false)).await.expect("an ordinary connection is served meanwhile");
    }

    /// A stale direct address that now answers 426 (it serves something else) is no verdict:
    /// the laptop still reaches its worker through the relay.
    #[tokio::test]
    async fn a_direct_426_still_falls_back_to_the_relay() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let other = tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let _ = dat_remote::ws::accept_path(s, "/v1").await;
            }
        });
        let o = w.open(&laptop, &Endpoints { direct: Some(addr), ..w.endpoints(false, true) }).await.unwrap();
        assert_eq!(o.via, Via::Relay);
        assert!(o.direct_failed);
        other.abort();
        let _ = other.await;
    }

    /// A hello refusal through the relay after a failed direct leg keeps its type and says
    /// the direct leg failed (R1c remembers the dead path across refusals).
    #[tokio::test]
    async fn a_refusal_after_a_failed_direct_leg_keeps_both() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
        let eps = Endpoints { direct: Some(dead), ..w.endpoints(false, true) };
        let e = link::open_client(&eps, &worker_key(&w), &laptop, &Hello { proto: 2, ..Default::default() }).await.err().unwrap();
        assert_eq!(e.downcast_ref::<link::Refusal>().map(|r| r.0.kind.as_str()), Some("no_updater"), "{e:#}");
        assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "{e:#}");
    }

    /// No daemon behind the connector: it closes without a welcome, a typed `NoWelcome`.
    #[tokio::test]
    async fn no_daemon_is_a_typed_no_welcome() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        std::fs::remove_file(connector_socket_path(w.root.path())).unwrap();
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().unwrap();
        assert!(e.downcast_ref::<link::NoWelcome>().is_some(), "{e:#}");
    }

    /// A laptop with an older code while a newer one is pending hears that, not a dropped link.
    #[tokio::test]
    async fn an_older_code_is_refused_in_words() {
        let w = PairedWorker::start(true).await;
        let (_s, old) = session(&w, 300).await;
        let _new = cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap();
        let e = pair(&old, &Keypair::generate(), "laptop").await.unwrap_err();
        assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("newer `dat worker pair`")), "{e:#}");
    }

    /// A running daemon that doesn't speak this protocol is reported, never waited on silently
    /// and never restarted for the owner.
    #[tokio::test]
    async fn a_running_older_daemon_is_reported_not_waited_on() {
        let d = tempfile::tempdir().unwrap();
        cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
        let daemon = crate::worker::testing::old_daemon(d.path(), 2);
        assert!(matches!(probe_daemon(d.path()).await, DaemonSeen::Speaks(2, _)));
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tuning = Tuning { daemon_poll: Duration::from_millis(50), ..Tuning::default() };
        let e = tokio::time::timeout(Duration::from_secs(10), serve(d.path(), Listen::Bound(vec![l]), tuning)).await.expect("serve ends").unwrap_err();
        let e = e.to_string();
        assert!(e.contains("an older dat worker daemon is running for this root") && e.contains("systemctl --user restart dat-worker"), "{e}");
        daemon.abort();
        let _ = daemon.await;
        let none = tempfile::tempdir().unwrap();
        assert_eq!(probe_daemon(none.path()).await, DaemonSeen::Absent);
    }

    /// A controllers.json that can't be read admits nobody, severs the admitted, and the
    /// owner's command hears the error; readable again, the laptop is admitted again.
    #[tokio::test]
    async fn an_unreadable_controllers_file_fails_closed_and_says_so() {
        let w = PairedWorker::start(true).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
        let file = files::dir(w.root.path()).join(files::CONTROLLERS);
        std::fs::write(&file, b"{not json").unwrap();
        let e = tokio::time::timeout(Duration::from_secs(20), ctl::notify_changed(w.root.path())).await.unwrap().unwrap_err();
        assert!(e.to_string().contains("controllers.json"), "{e:#}");
        assert!(c.recv_eventually_none().await, "the admitted connection was severed");
        let e = w.open(&laptop, &w.endpoints(false, true)).await.err().unwrap();
        assert!(e.chain().any(|x| x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
        std::fs::remove_file(&file).unwrap();
        w.admit(&laptop, "laptop").await;
        w.open(&laptop, &w.endpoints(false, true)).await.expect("admitted once the file reads again");
    }

    /// connector-ctl.sock is bound before controllers.json is first read: a `controllers rm`
    /// while the connector waits for its daemon is one more refresh, never "not running".
    #[tokio::test]
    async fn controllers_changed_is_answered_while_the_connector_waits_for_its_daemon() {
        let d = tempfile::tempdir().unwrap();
        cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = d.path().to_path_buf();
        let h = tokio::spawn(async move { serve(&root, Listen::Bound(vec![l]), Tuning { daemon_poll: Duration::from_millis(50), ..Tuning::default() }).await });
        eventually(|| files::ctl_path(d.path()).exists()).await;
        let told = tokio::time::timeout(Duration::from_secs(10), ctl::notify_changed(d.path())).await.unwrap();
        assert!(told.unwrap(), "the waiting connector refreshed");
        assert!(!h.is_finished());
        h.abort();
        let _ = h.await;
    }

    #[tokio::test]
    async fn cancel_principal_without_a_daemon_is_none() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(cli::cancel_principal(d.path(), &proto::key_principal(&[1; 32])).await.unwrap(), None);
        let w = PairedWorker::start(false).await;
        assert_eq!(cli::cancel_principal(w.root.path(), &proto::key_principal(&[1; 32])).await.unwrap(), Some(0));
    }

    // R2c Task 6: a connector that runs the updater (decision 23, spec §9.4 "Crash recovery").

    use crate::update::engine::{Running, UpdateTuning, Updater};
    use crate::update::layout::{Install, Layout};
    use crate::update::manifest::ReleaseInfo;
    use crate::update::state::{self as ustate, Attempt, By, Mode, Repair, Step};
    use crate::update::sys::{Docker as _, UPDATE_UNIT};
    use crate::update::testing::{publish_release, tree, FakeDocker, FakeFetch, FakeSystemd, TestKey};
    use crate::update::version::Release;
    use crate::worker::daemon::{socket_path, spawn_gated_with_release, Handle};

    const ID: &str = "1000-0a0b0c0d";
    /// A build output line decision 6 calls a network cause: the build is retried, never failed.
    const NET: &str = "Temporary failure resolving 'deb.debian.org'";

    fn rel(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    /// A worker root whose asset home (in the same temp dir) has 0.1.0 and 0.2.0 installed, `current` → `at`, the live
    /// tags on `at`'s images, state.json naming 0.1.0 current, and an updater running as release `own` over fakes.
    struct UpFx {
        root: Option<tempfile::TempDir>,
        path: PathBuf,
        layout: Layout,
        docker: Arc<FakeDocker>,
        systemd: Arc<FakeSystemd>,
        fetch: Arc<FakeFetch>,
        key: TestKey,
        up: Arc<Updater>,
    }

    fn up_fx(own: &str, at: &str) -> UpFx {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().to_path_buf();
        let layout = Layout { home: path.join("home") };
        let docker = Arc::new(FakeDocker::new());
        for r in ["0.1.0", "0.2.0"] {
            tree(&layout.asset_root(&rel(r)));
            let info = ReleaseInfo { version: r.into(), proto: proto::VERSION, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
            std::fs::write(layout.release(&rel(r)).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
            for c in crate::update::stage::contexts(&Install::Layout { layout: layout.clone(), version: rel(r) }).unwrap() {
                docker.put(&format!("{}:dat-{r}", c.image), &c.digest);
            }
        }
        for i in crate::worker::status::SETUP_IMAGES {
            docker.tag(&format!("{i}:dat-{at}"), i).unwrap();
        }
        layout.swap_current(&rel(at)).unwrap();
        let s = ustate::State { root: Some(path.clone()), current: Some("0.1.0".into()), ..Default::default() };
        ustate::write(&layout, &s).unwrap();
        let systemd = Arc::new(FakeSystemd::new(path.join("units")));
        let (fetch, key) = (Arc::new(FakeFetch::new()), TestKey::new());
        let up = updater(&path, &layout, &docker, &systemd, &fetch, &key, own);
        UpFx { root: Some(root), path, layout, docker, systemd, fetch, key, up }
    }

    /// An updater running as release `own` over the fixture's fakes.
    fn updater(path: &Path, layout: &Layout, docker: &Arc<FakeDocker>, systemd: &Arc<FakeSystemd>, fetch: &Arc<FakeFetch>, key: &TestKey,
               own: &str) -> Arc<Updater> {
        Arc::new(Updater {
            root: path.to_path_buf(),
            layout: layout.clone(),
            install: Install::Layout { layout: layout.clone(), version: rel(own) },
            docker: docker.clone(),
            systemd: systemd.clone(),
            fetch: fetch.clone(),
            keys: vec![key.public.clone()],
            tuning: UpdateTuning::fast(),
            now: Arc::new(crate::db::now),
            running: Running::default(),
        })
    }

    /// An attempt from 0.1.0 to 0.2.0 by the owner, started now.
    fn open_attempt(step: Step, mode: Mode) -> Attempt {
        Attempt { id: ID.into(), to: "0.2.0".into(), from: "0.1.0".into(), step, mode, by: By::Owner, started_at: crate::db::now(),
            staged: vec![], back: false, waiting_for: None, last_error: None }
    }

    impl UpFx {
        /// The release `own`'s updater, over the same fakes (the connector of another release).
        fn updater_of(&self, own: &str) -> Arc<Updater> {
            updater(&self.path, &self.layout, &self.docker, &self.systemd, &self.fetch, &self.key, own)
        }

        /// Release `r`'s side, as its asset root has it.
        fn side(&self, r: &str) -> Side {
            Side::of(&Install::Layout { layout: self.layout.clone(), version: rel(r) }, proto::VERSION)
        }

        /// The worker on 0.2.0 (current, live tags), 0.1.0 retained as previous.
        fn on_020(&self) {
            self.set(|s| (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into())));
        }

        fn state(&self) -> ustate::State {
            ustate::read(&self.layout).unwrap()
        }

        fn set(&self, f: impl FnOnce(&mut ustate::State)) {
            let mut s = self.state();
            f(&mut s);
            ustate::write(&self.layout, &s).unwrap();
        }

        /// A gated in-process daemon on the worker root whose hello names `release`.
        async fn daemon(&self, release: &str) -> Handle {
            spawn_gated_with_release(&self.path, self.layout.state_json(), release).await.unwrap()
        }

        /// The connector, with this updater, beside `daemon`.
        async fn worker(&mut self, daemon: Handle) -> PairedWorker {
            PairedWorker::start_updating(self.root.take().unwrap(), daemon, self.up.clone()).await
        }

        fn runs(&self) -> Vec<String> {
            self.systemd.calls.lock().unwrap().iter().filter(|c| c.starts_with("run dat-worker-update")).cloned().collect()
        }

        /// A launched apply unit stays active.
        fn runs_stay_active(&self) {
            *self.systemd.on_run.lock().unwrap() = Some(Box::new(|sd: &FakeSystemd, unit: &str| {
                sd.active.lock().unwrap().insert(unit.to_string());
            }));
        }

        fn hold(&self, op: &str) -> PathBuf {
            self.path.join(format!("hold-{op}"))
        }

        /// Starts agent job `op` on daemon.sock (an SSH client), which runs until its hold file appears.
        async fn start_held(&self, op: &str) -> crate::worker::testing::Client {
            let mut c = crate::worker::testing::Client::hello(&socket_path(&self.path)).await;
            let mut job = fake_job(&[], 0);
            job.input["hold"] = json!(self.hold(op));
            c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
            assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
            c
        }

        async fn until(&self, what: &str, f: impl Fn(&ustate::State) -> bool) -> ustate::State {
            for _ in 0..500 {
                let s = self.state();
                if f(&s) {
                    return s;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("never {what}: {:?}", self.state());
        }
    }

    /// The hello's refusal, if `e` is one.
    fn refusal(e: &anyhow::Error) -> Option<&link::Refuse> {
        e.chain().find_map(|c| c.downcast_ref::<link::Refusal>()).map(|r| &r.0)
    }

    fn no_welcome(e: &anyhow::Error) -> bool {
        e.downcast_ref::<link::NoWelcome>().is_some()
    }

    /// Opens as `laptop` until the admission barrier lets it in; meanwhile every answer is `updating` to 0.2.0 or a
    /// close without a welcome.
    async fn open_when_ready(w: &PairedWorker, laptop: &Keypair) -> LineClient {
        for _ in 0..250 {
            match w.open(laptop, &w.endpoints(true, false)).await {
                Ok(o) => return LineClient::hello(o, "x").await,
                Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0") || no_welcome(&e) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("{e:#}"),
            }
        }
        panic!("never admitted");
    }

    /// Once the barrier opens, the update to 0.2.0 refuses the laptop: its start while the drain is set, or (with
    /// nothing running the attempt moves on to `applying`) its hello (R2d decision 3(1)).
    async fn refused_for_the_update(fx: &UpFx, w: &PairedWorker, laptop: &Keypair, id: &str) {
        for _ in 0..250 {
            match w.open(laptop, &w.endpoints(true, false)).await {
                Ok(o) => {
                    let mut c = LineClient::hello(o, "x").await;
                    return assert!(try_start(&mut c, id).await.contains("updating: 0.2.0"), "the re-sent drain refuses");
                }
                Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra == json!({"to": "0.2.0"}).as_object().unwrap().clone())
                    && fx.state().attempt.is_some_and(|a| a.step == Step::Applying) => return,
                Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0") || no_welcome(&e) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("{e:#}"),
            }
        }
        panic!("never refused for the update");
    }

    /// A `start`'s status (an `updating:` refusal is `error: updating: …`).
    async fn try_start(c: &mut LineClient, id: &str) -> String {
        c.send(&Msg::Start { id: id.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }).await;
        match c.recv().await {
            Some(Msg::Started { status, .. }) => status,
            other => panic!("{other:?}"),
        }
    }

    async fn until_done(d: &Handle, op: &str) {
        for _ in 0..500 {
            match d.daemon.ops.status(op).unwrap() {
                Some(Status::Running) => tokio::time::sleep(Duration::from_millis(20)).await,
                other => return assert_eq!(other, Some(Status::Done), "{op}"),
            }
        }
        panic!("{op} never ended");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_owners_update_runs_through_connector_ctl() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        // Recovery at start retains only `current` (and `previous`): 0.2.0 is downloaded again.
        publish_release(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.2.0", r#"{"min_updater": "0.1.0"}"#);
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let a = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap().attempt();
        assert_eq!((a["to"].as_str(), a["from"].as_str(), a["by"].as_str(), a["mode"].as_str()),
            (Some("0.2.0"), Some("0.1.0"), Some("owner"), Some("optional")), "{a}");
        let s = fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await;
        assert_eq!(s.attempt.unwrap().id, a["id"].as_str().unwrap());
        eventually(|| fx.runs().len() == 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owners_update_without_to_uses_the_asked_release() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let e = ctl::request_update(w.root.path(), None, false, false, None).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "no laptop has asked for a release yet: `dat worker update --to <version>`");
        let e = ctl::request_update(w.root.path(), Some("0.1.0".into()), false, false, None).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "already on 0.1.0");
        fx.set(|s| s.asked = Some("0.2.0".into()));
        let a = ctl::request_update(w.root.path(), None, false, true, None).await.unwrap().attempt();
        assert_eq!((a["to"].as_str(), a["mode"].as_str()), (Some("0.2.0"), Some("needed")), "{a}");
    }

    /// The downgrade warning is the connector's, under state.lock: a CLI that reads another home (an unpacked binary
    /// outside the layout, with no home variables) still has to confirm.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_downgrade_from_an_unpacked_cli_is_confirmed_against_the_connectors_current() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        let info = ReleaseInfo { version: "0.2.0".into(), proto: proto::VERSION, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: false };
        std::fs::write(fx.layout.release(&rel("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        fx.set(|s| (s.current, s.previous) = (Some("0.2.0".into()), None));
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let elsewhere = tempfile::tempdir().unwrap();
        let cli_home = Layout { home: elsewhere.path().join("default-home") };
        let root = w.root.path().to_path_buf();
        let e = crate::update::cli::update_in(&cli_home, Some("0.1.0".into()), true, false, None,
            |to, c| ctl::request_update(&root, Some(to), true, false, c)).await.unwrap_err();
        assert!(format!("{e:#}").contains("0.2.0 doesn't allow going back") && format!("{e:#}").contains("--yes"), "{e:#}");
        assert!(fx.state().attempt.is_none(), "nothing started");
        let out = crate::update::cli::update_in(&cli_home, Some("0.1.0".into()), true, true, None,
            |to, c| ctl::request_update(&root, Some(to), true, false, c)).await.unwrap();
        assert!(out.contains("updating to 0.1.0"), "{out}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_connector_refuses_update() {
        let w = PairedWorker::start(false).await;
        let e = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "this worker runs dat from a checkout without self-update");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_connector_resumes_building_without_a_drain() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Building, Mode::Needed)));
        // The build keeps meeting a network outage, so the attempt stays in `building` until the test clears it.
        fx.docker.fail_next("dat/egress", &[NET; 5000]);
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = open_when_ready(&w, &laptop).await;
        let status = try_start(&mut c, "s1").await;
        assert!(!status.contains("updating"), "no drain while building: {status}");
        assert_eq!(fx.state().attempt.unwrap().step, Step::Building);
        fx.docker.fail_build.lock().unwrap().clear();
        fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await;
        eventually(|| fx.runs().len() == 1).await;
        assert!(fx.state().failed.is_empty(), "a restart never marks a version failed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_connector_re_sends_a_drain_before_admitting_anyone() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
        let d = fx.daemon("0.1.0").await;
        let _ssh = fx.start_held("run1").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = open_when_ready(&w, &laptop).await;
        assert!(try_start(&mut c, "s1").await.contains("updating: 0.2.0"), "the first start after the barrier is refused");
        assert!(fx.runs().is_empty(), "run1 still runs");
        std::fs::write(fx.hold("run1"), b"").unwrap();
        until_done(&w.daemon, "run1").await;
        eventually(|| fx.runs().len() == 1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    /// Spec §9.4 step 3: after a daemon restart during a drain, no laptop is admitted until the drain is set again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_restart_during_a_drain_closes_admission_until_it_is_re_sent() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
        let lost = fx.up.pause_when_drain_lost();
        let d = fx.daemon("0.1.0").await;
        let _ssh = fx.start_held("run1").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = open_when_ready(&w, &laptop).await;
        assert!(try_start(&mut c, "s1").await.contains("updating: 0.2.0"));
        // The daemon restarts (a crash, not an update path; its restart fails run1): the drain went with its session.
        w.daemon.halt();
        lost.reached.notified().await;
        let _d2 = fx.daemon("0.1.0").await;
        for _ in 0..3 {
            let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed before the drain is re-sent");
            assert!(refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0"), "{e:#}");
        }
        lost.go.notify_one();
        refused_for_the_update(&fx, &w, &laptop, "s2").await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn applying_with_the_unit_active_is_left_to_it_and_the_marker_is_written() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let d = fx.daemon("0.2.0").await;
        let _w = fx.worker(d).await;
        eventually(|| fx.layout.healthy(ID).exists()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(fx.runs().is_empty(), "the active unit is left to finish");
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn applying_with_the_unit_gone_is_applied_again() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        let d = fx.daemon("0.1.0").await;
        let _w = fx.worker(d).await;
        eventually(|| fx.runs().len() == 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fx.runs().len(), 1, "launched once, then watched");
        assert!(fx.runs()[0].ends_with(&format!("worker update apply {ID}")), "{:?}", fx.runs());
    }

    /// Only the connector of `to` writes the marker: `from`'s (still up, or restarted by a crash loop) never does,
    /// even while the daemon answers `to`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_from_connector_never_writes_the_marker() {
        let mut fx = up_fx("0.1.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let d = fx.daemon("0.2.0").await;
        let _w = fx.worker(d).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!fx.layout.healthy(ID).exists(), "the connector runs 0.1.0");
    }

    /// Spec §12: the relay down during the health window; the marker depends on the daemon only, so it commits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_marker_is_written_with_the_relay_down() {
        let fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        // A relay nobody listens on.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}", dead.local_addr().unwrap());
        drop(dead);
        cli::relay_init(&fx.path, &url, false, None).unwrap();
        let _d = fx.daemon("0.2.0").await;
        // The connector serves through the relay alone, which never answers.
        let (root, up) = (fx.path.clone(), fx.up.clone());
        let connector = tokio::spawn(async move { serve_with(&root, Listen::Bound(vec![]), Tuning::default(), None, Some(up), None).await });
        eventually(|| fx.layout.healthy(ID).exists()).await;
        assert!(!connector.is_finished(), "the connector serves on");
        connector.abort();
    }

    /// Spec §12: a connector restarted while an optional attempt fetches sends no drain, and a compatible laptop's
    /// start is admitted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restarted_connector_resumes_an_optional_fetch_without_a_drain() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        let mut a = open_attempt(Step::Fetching, Mode::Optional);
        (a.to, a.by) = ("0.3.0".into(), By::Controller);
        fx.set(|s| s.attempt = Some(a));
        // Nothing is published for 0.3.0: the fetch keeps meeting a passing error.
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = open_when_ready(&w, &laptop).await;
        let status = try_start(&mut c, "s1").await;
        assert!(!status.contains("updating"), "no drain while fetching: {status}");
        let a = fx.until("a passing error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await.attempt.unwrap();
        assert_eq!(a.step, Step::Fetching);
        assert!(fx.state().failed.is_empty(), "a restart never marks a version failed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_marker_waits_for_the_daemon_of_this_release() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let d = fx.daemon("0.1.0").await;
        let _w = fx.worker(d).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!fx.layout.healthy(ID).exists(), "the daemon answers 0.1.0");
    }

    #[tokio::test]
    async fn update_with_the_connector_stopped_says_how_to_start_it() {
        let d = tempfile::tempdir().unwrap();
        let e = ctl::request_update(d.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "the connector isn't running; `systemctl --user start dat-worker-connector`");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_apply_left_by_a_crash_is_relaunched_with_no_daemon_running() {
        let mut fx = up_fx("0.1.0", "0.2.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        let d = fx.daemon("0.2.0").await;
        d.halt();
        let w = fx.worker(d).await;
        eventually(|| fx.runs().len() == 1).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        for _ in 0..3 {
            let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed");
            let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
            assert_eq!((r.kind.as_str(), &r.extra["to"]), ("updating", &json!("0.2.0")));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connector_in_repair_serves_without_its_daemon() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| {
            s.current = Some("0.2.0".into());
            s.previous = Some("0.1.0".into());
            s.repair = Some(Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
        });
        let d = fx.daemon("0.2.0").await;
        d.halt();
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed");
        let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!((r.kind.as_str(), &r.extra["version"]), ("update_failed", &json!("0.2.0")));
        let e = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
        assert!(format!("{e:#}").contains("needs a manual repair"), "connector-ctl.sock answers: {e:#}");
        assert_eq!(fx.layout.current(), Some(rel("0.2.0")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_redrain_keeps_admission_closed_until_it_succeeds() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.runs_stay_active();
        fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
        let d = fx.daemon("0.1.0").await;
        d.daemon.refuse_drains.store(u32::MAX, Ordering::SeqCst);
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        // Refused twice: the connector retries the drain.
        eventually(|| w.daemon.daemon.refuse_drains.load(Ordering::SeqCst) <= u32::MAX - 2).await;
        for _ in 0..3 {
            let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed while the drain is refused");
            assert!(refusal(&e).is_some_and(|r| r.kind == "updating"), "{e:#}");
        }
        w.daemon.daemon.refuse_drains.store(0, Ordering::SeqCst);
        refused_for_the_update(&fx, &w, &laptop, "s1").await;
        eventually(|| fx.runs().len() == 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connector_restarted_mid_apply_leaves_current_at_to() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let d = fx.daemon("0.2.0").await;
        let _w = fx.worker(d).await;
        eventually(|| fx.layout.healthy(ID).exists()).await;
        assert_eq!(fx.layout.current(), Some(rel("0.2.0")), "the apply unit owns the link while applying");
        assert_eq!(fx.state().current.as_deref(), Some("0.1.0"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_give_up_decides_on_what_runs() {
        // The swap never happened: `failed`, and the gate opens.
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.up.spent_relaunches(ID, 3);
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let s = fx.until("ended", |s| s.attempt.is_none()).await;
        assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
        assert!(s.repair.is_none());
        assert!(fx.runs().is_empty());
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let mut c = open_when_ready(&w, &laptop).await;
        assert!(!try_start(&mut c, "s1").await.contains("updating"), "the gate is open");

        // The link is on `to` and `to` answers: repair there, nothing stopped.
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.up.spent_relaunches(ID, 3);
        let d = fx.daemon("0.2.0").await;
        let _w = fx.worker(d).await;
        let s = fx.until("ended", |s| s.attempt.is_none()).await;
        assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.2.0"));
        assert_eq!(fx.layout.current(), Some(rel("0.2.0")));
        assert!(!fx.systemd.calls.lock().unwrap().iter().any(|c| c.starts_with("systemctl")), "{:?}", fx.systemd.calls.lock().unwrap());
        assert!(fx.runs().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_restart_with_no_attempt_closes_without_a_welcome() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        let d = fx.daemon("0.1.0").await;
        d.halt();
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("no welcome");
        assert!(no_welcome(&e) && refusal(&e).is_none(), "{e:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_active_apply_found_at_start_is_watched() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let d = fx.daemon("0.1.0").await;
        let _w = fx.worker(d).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(fx.runs().is_empty(), "the active unit is left to finish");
        fx.runs_stay_active();
        fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
        eventually(|| fx.runs().len() == 1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    // R2d Task 3: the connector's hello answers with the decision (spec §4.2 step 4, §8, §9.4).

    use crate::update::compat::Side;
    use crate::update::judge::Judge;
    use crate::worker::{WorkerRefused, WorkerUpdating};

    const ARCH: &str = std::env::consts::ARCH;

    /// A laptop on `release` whose setup images have `side`'s contexts.
    fn laptop_hello(release: &str, side: &Side) -> Hello {
        Hello { proto: side.proto, release: Some(release.into()), images: side.contexts.clone(), arch: Some(ARCH.into()) }
    }

    /// `side` with another dat/agent-base context.
    fn other(side: &Side) -> Side {
        let mut s = side.clone();
        s.contexts.insert("dat/agent-base".into(), "another".into());
        s
    }

    /// Opens with `hello` until the answer is more than a close without a welcome (the barrier while recovery runs).
    async fn answer(w: &PairedWorker, laptop: &Keypair, hello: &Hello) -> Result<Opened, anyhow::Error> {
        for _ in 0..250 {
            match w.open_with(laptop, &w.endpoints(true, false), hello).await {
                Err(e) if no_welcome(&e) => tokio::time::sleep(Duration::from_millis(20)).await,
                other => return other,
            }
        }
        panic!("never answered");
    }

    /// The laptop's error for the hello's refusal.
    fn laptop_error(e: &anyhow::Error) -> anyhow::Error {
        crate::worker::refusal("desk-pc", refusal(e).unwrap_or_else(|| panic!("not a refusal: {e:#}")))
    }

    fn refused_kind(e: &anyhow::Error) -> String {
        let le = laptop_error(e);
        le.downcast_ref::<WorkerRefused>().unwrap_or_else(|| panic!("not WorkerRefused: {le:#}")).kind.clone()
    }

    /// Edits 0.3.0's asset root: its dat/agent-base context differs from 0.2.0's.
    fn edit_030(at: &Path) {
        let f = at.join("images/agent-base/Dockerfile");
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str("\n# 0.3.0\n");
        std::fs::write(f, text).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_newer_incompatible_laptop_waits_while_the_worker_updates_and_is_then_welcomed() {
        use crate::update::apply::{apply, ApplyEnv, Applied};
        use crate::update::sys::CONNECTOR_UNIT;
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        fx.runs_stay_active();
        let tgz = crate::update::testing::release_tarball_with("0.3.0", r#"{"min_updater": "0.1.0"}"#, edit_030);
        crate::update::testing::publish(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.3.0", &tgz);
        // The laptop on 0.3.0 runs that release's images.
        let laptop_tree = tempfile::tempdir().unwrap();
        tree(laptop_tree.path());
        edit_030(laptop_tree.path());
        let side_030 = Side::of(&Install::Checkout { asset_root: laptop_tree.path().into() }, proto::VERSION);
        assert_ne!(side_030.contexts["dat/agent-base"], fx.side("0.2.0").contexts["dat/agent-base"]);
        let hello = laptop_hello("0.3.0", &side_030);

        let d = fx.daemon("0.2.0").await;
        let mut w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = answer(&w, &laptop, &hello).await.err().expect("the laptop waits");
        let le = laptop_error(&e);
        assert!(le.is::<WorkerUpdating>(), "{le:#}");
        assert_eq!(le.to_string(), "desk-pc is updating dat to 0.3.0 (downloading)");
        assert_eq!(fx.state().asked.as_deref(), Some("0.3.0"));

        // Fetched, staged, drained, and the apply unit launched.
        let a = fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await.attempt.unwrap();
        assert_eq!((a.to.as_str(), a.by, a.mode), ("0.3.0", By::Controller, Mode::Needed));
        assert!(!a.staged.is_empty() && fx.layout.release(&rel("0.3.0")).join("release.json").is_file());
        eventually(|| fx.runs().len() == 1).await;

        // The apply unit's run: its restart of the connector unit is where the new connector writes the marker.
        let (l, id) = (fx.layout.clone(), a.id.clone());
        *fx.systemd.on_restart.lock().unwrap() = Some(Box::new(move |unit: &str| {
            if unit == CONNECTOR_UNIT {
                std::fs::write(l.healthy(&id), b"").unwrap();
            }
        }));
        let at = fx.layout.clone();
        let running = || -> crate::executor::BoxFut<'static, Option<u64>> { Box::pin(async { Ok(Some(0)) }) };
        let daemon_release = move || -> crate::executor::BoxFut<'static, Option<String>> {
            let at = at.current().map(|r| r.to_string());
            Box::pin(async move { Ok(at) })
        };
        let env = ApplyEnv { root: &fx.path, layout: &fx.layout, docker: &*fx.docker, systemd: &*fx.systemd, tuning: UpdateTuning::fast(),
            running: &running, daemon_release: &daemon_release, log: &|_: &str| {} };
        assert_eq!(apply(&env, &a.id).await.unwrap(), Applied::Committed);
        assert_eq!(fx.state().current.as_deref(), Some("0.3.0"));

        // The connector of 0.3.0 welcomes the laptop.
        w.restart_updating(fx.updater_of("0.3.0")).await;
        let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(o.welcome.release.as_deref(), Some("0.3.0"));
        assert_eq!(o.welcome.update, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_compatible_laptop_runs_a_job_while_an_optional_update_waits_for_idle() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        fx.runs_stay_active();
        publish_release(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.3.0", r#"{"min_updater": "0.1.0"}"#);
        let d = fx.daemon("0.2.0").await;
        let _ssh = fx.start_held("run1").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        // 0.3.0's images are 0.2.0's: the laptop fits.
        let hello = laptop_hello("0.3.0", &fx.side("0.2.0"));
        let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(o.welcome.release.as_deref(), Some("0.2.0"));
        let a = fx.until("draining", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Draining)).await.attempt.unwrap();
        assert_eq!((a.to.as_str(), a.mode, a.by), ("0.3.0", Mode::Optional, By::Controller));
        let mut c = LineClient::hello(o, "x").await;
        assert!(!try_start(&mut c, "s1").await.contains("updating"), "an optional drain refuses no start");
        let mut update = Value::Null;
        for _ in 0..250 {
            let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
            update = o.welcome.update.clone().unwrap_or_default();
            if update["waiting_for"].as_u64().is_some_and(|n| n > 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!((update["state"].as_str(), update["to"].as_str(), update["mode"].as_str()), (Some("draining"), Some("0.3.0"), Some("optional")), "{update}");
        assert!(update["waiting_for"].as_u64().is_some_and(|n| n > 0), "{update}");
        assert!(fx.runs().is_empty(), "the update waits for idle");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_welcome_carries_release_and_update() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        fx.set(|s| s.attempt = Some(open_attempt(Step::Building, Mode::Needed)));
        // The build keeps meeting a network outage: the attempt stays in `building`.
        fx.docker.fail_next("dat/egress", &[NET; 5000]);
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let o = answer(&w, &laptop, &laptop_hello("0.1.0", &fx.side("0.1.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(o.welcome.release.as_deref(), Some("0.1.0"));
        let update = o.welcome.update.clone().expect("an attempt is open");
        assert_eq!((update["state"].as_str(), update["to"].as_str(), update["mode"].as_str()), (Some("building"), Some("0.2.0"), Some("needed")), "{update}");
        fx.docker.fail_build.lock().unwrap().clear();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pruned_images_are_images_missing() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        // Pruned and rebuilt by hand: the live dat/box lost 0.1.0's label.
        fx.docker.put("dat/box", "relabelled");
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = answer(&w, &laptop, &laptop_hello("0.1.0", &fx.side("0.1.0"))).await.err().expect("refused");
        assert_eq!(refused_kind(&e), "images_missing");
        assert_eq!(w.daemon.daemon.sessions_opened(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_r1_laptop_hello_still_works() {
        let mut fx = up_fx("0.1.0", "0.1.0");
        let d = fx.daemon("0.1.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        // No arch, no images, no release: R1's hello.
        let o = answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(o.welcome.proto, proto::VERSION);
        LineClient::hello(o, "x").await;
    }

    #[tokio::test]
    async fn without_a_judge_the_r1_answer_stays() {
        let w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = w.open_with(&laptop, &w.endpoints(true, false), &Hello { proto: 5, ..Default::default() }).await.err().unwrap();
        assert_eq!(refused_kind(&e), "no_updater");
        assert_eq!(w.daemon.daemon.sessions_opened(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_checkout_connector_judges_images_and_answers_no_updater() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("checkout");
        tree(&checkout);
        let install = Install::Checkout { asset_root: checkout };
        let side = Side::of(&install, proto::VERSION);
        let docker = Arc::new(FakeDocker::new());
        for (image, digest) in &side.contexts {
            docker.put(image, digest);
        }
        let judge = Judge::new(root.path().into(), install, Layout { home: root.path().join("home") }, docker, None);
        let d = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let w = PairedWorker::start_judged(root, d, Arc::new(judge)).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&side))).await.err().expect("refused");
        assert_eq!(refused_kind(&e), "no_updater");
        let o = answer(&w, &laptop, &laptop_hello("0.3.0", &side)).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!((o.welcome.release, o.welcome.update), (None, None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hello_during_a_long_setup_local_is_answered_in_time() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        open_when_ready(&w, &laptop).await;
        // `setup --local` holds both locks for minutes.
        let (layout, (tx, rx), (done_tx, done_rx)) = (fx.layout.clone(), std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let holder = std::thread::spawn(move || {
            let _state = ustate::lock(&layout, Duration::from_secs(1)).unwrap();
            let _install = ustate::try_install_lock(&layout).unwrap().expect("install.lock is free");
            tx.send(()).unwrap();
            let _ = done_rx.recv();
        });
        rx.recv().unwrap();
        let before = fx.state();
        let t = std::time::Instant::now();
        let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert!(t.elapsed() < Duration::from_secs(1), "answered in {:?}", t.elapsed());
        assert_eq!(o.welcome.update, None);
        let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
        let r = refusal(&e).unwrap();
        assert_eq!((r.kind.as_str(), &r.extra), ("updating", &serde_json::Map::new()));
        assert_eq!(laptop_error(&e).to_string(), "desk-pc is being updated by its owner (installing dat there)");
        assert_eq!(fx.state(), before, "no attempt, `asked` unchanged");
        done_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repair_is_answered_without_a_daemon() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.set(|s| {
            (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
            s.repair = Some(Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
        });
        let d = fx.daemon("0.2.0").await;
        d.halt();
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        for h in [laptop_hello("0.2.0", &fx.side("0.2.0")), laptop_hello("0.3.0", &other(&fx.side("0.2.0")))] {
            let e = w.open_with(&laptop, &w.endpoints(true, false), &h).await.err().expect("never welcomed");
            let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
            assert_eq!(r.extra["why"], "manual repair");
            assert_eq!(refused_kind(&e), "update_failed");
            assert!(laptop_error(&e).to_string().starts_with("desk-pc needs a manual repair after updating to 0.2.0"), "{:#}", laptop_error(&e));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_revoked_before_its_hello_is_judged_changes_nothing() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        open_when_ready(&w, &laptop).await;
        let before = fx.state();
        let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
        let mut s = dat_remote::noise::connect_ik(l, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
        files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
        w.ctx().refresh().unwrap();
        // A newer incompatible laptop: judged, it would record `asked` and start an update.
        let e = link::client_hello(&mut s, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.unwrap_err();
        assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fx.state(), before, "no `asked`, no attempt");
    }

    /// A worker on 0.2.0 whose controller attempt to 0.2.5 has a staging tag, a laptop admitted once the barrier
    /// opened, and from then on every untag blocked until the returned flag is set (a slow `docker rmi`).
    async fn slow_untag() -> (UpFx, PairedWorker, Keypair, Arc<std::sync::atomic::AtomicBool>) {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        let mut a = open_attempt(Step::Fetching, Mode::Optional);
        (a.to, a.from, a.by) = ("0.2.5".into(), "0.2.0".into(), By::Controller);
        a.staged = vec![format!("dat/box:staging-{ID}")];
        fx.set(|s| s.attempt = Some(a));
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let r = released.clone();
        *fx.docker.on_untag.lock().unwrap() = Some(Box::new(move |_: &str| {
            let t = std::time::Instant::now();
            while !r.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }));
        (fx, w, laptop, released)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_supersede_never_holds_up_a_compatible_laptops_welcome() {
        let (fx, w, laptop, released) = slow_untag().await;
        let t = std::time::Instant::now();
        let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert!(t.elapsed() < Duration::from_secs(1), "welcomed in {:?}", t.elapsed());
        let update = o.welcome.update.expect("the snapshot's attempt");
        assert_eq!((update["state"].as_str(), update["to"].as_str()), (Some("fetching"), Some("0.2.5")), "{update}");
        eventually(|| fx.docker.calls.lock().unwrap().iter().any(|c| c.starts_with("untag dat/box:staging-"))).await;
        released.store(true, Ordering::SeqCst);
        let a = fx.until("superseded", |s| s.attempt.as_ref().is_some_and(|a| a.to == "0.3.0")).await.attempt.unwrap();
        assert_eq!((a.mode, a.by), (Mode::Optional, By::Controller), "the action went on after the welcome");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_supersede_answers_an_incompatible_laptop_in_time() {
        let (fx, w, laptop, released) = slow_untag().await;
        let t = std::time::Instant::now();
        let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
        assert!(t.elapsed() < Duration::from_secs(2), "answered in {:?}", t.elapsed());
        let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!((r.kind.as_str(), json!(r.extra)), ("updating", json!({"to": "0.3.0", "fetching": true})), "still running: decide's answer");
        assert_eq!(laptop_error(&e).to_string(), "desk-pc is updating dat to 0.3.0 (downloading)");
        assert!(fx.docker.calls.lock().unwrap().iter().any(|c| c.starts_with("untag dat/box:staging-")), "the supersede was under way");
        released.store(true, Ordering::SeqCst);
        let a = fx.until("superseded", |s| s.attempt.as_ref().is_some_and(|a| a.to == "0.3.0")).await.attempt.unwrap();
        assert_eq!((a.mode, a.by), (Mode::Needed, By::Controller));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_busy_state_lock_skips_the_action() {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        open_when_ready(&w, &laptop).await;
        // A step being written, or `setup --local` before it takes install.lock: only state.lock is held.
        let (layout, (tx, rx), (done_tx, done_rx)) = (fx.layout.clone(), std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
        let holder = std::thread::spawn(move || {
            let _state = ustate::lock(&layout, Duration::from_secs(1)).unwrap();
            tx.send(()).unwrap();
            let _ = done_rx.recv();
        });
        rx.recv().unwrap();
        let before = fx.state();
        let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
        let r = refusal(&e).unwrap();
        assert_eq!((r.kind.as_str(), json!(r.extra)), ("updating", json!({"to": "0.3.0", "fetching": true})), "skipped: decide's answer");
        let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
        assert_eq!(o.welcome.update, None);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fx.state(), before, "skipped: no attempt, `asked` unchanged");
        done_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    /// A gate for `FakeDocker::on_label`: every label read blocks until it opens (a hung `docker image inspect`);
    /// `entered` counts the reads begun, `most` the most outstanding at once.
    #[derive(Default)]
    struct LabelGate {
        open: std::sync::atomic::AtomicBool,
        entered: AtomicU64,
        now: AtomicU64,
        most: AtomicU64,
    }

    impl LabelGate {
        fn install(docker: &FakeDocker) -> Arc<LabelGate> {
            let g = Arc::new(LabelGate::default());
            let h = g.clone();
            *docker.on_label.lock().unwrap() = Some(Arc::new(move |_: &str| {
                h.entered.fetch_add(1, Ordering::SeqCst);
                let n = h.now.fetch_add(1, Ordering::SeqCst) + 1;
                h.most.fetch_max(n, Ordering::SeqCst);
                let t = std::time::Instant::now();
                while !h.open.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(20) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                h.now.fetch_sub(1, Ordering::SeqCst);
            }));
            g
        }

        /// Opens the gate and waits until no read is outstanding.
        async fn release(&self) {
            self.open.store(true, Ordering::SeqCst);
            eventually(|| self.now.load(Ordering::SeqCst) == 0).await;
        }
    }

    /// A worker on 0.2.0 with a laptop admitted by a hello that judged no image: the label cache is empty.
    async fn cold_labels() -> (UpFx, PairedWorker, Keypair) {
        let mut fx = up_fx("0.2.0", "0.2.0");
        fx.on_020();
        let d = fx.daemon("0.2.0").await;
        let w = fx.worker(d).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
        (fx, w, laptop)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hung_docker_never_holds_up_a_compatible_laptops_welcome() {
        let (fx, w, laptop) = cold_labels().await;
        let gate = LabelGate::install(&fx.docker);
        let hello = laptop_hello("0.2.0", &fx.side("0.2.0"));
        let eps = w.endpoints(true, false);
        let both = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(w.open_with(&laptop, &eps, &hello), w.open_with(&laptop, &eps, &hello))
        }).await;
        gate.release().await;
        let (a, b) = both.expect("both welcomed within 3 s");
        a.unwrap_or_else(|e| panic!("{e:#}"));
        b.unwrap_or_else(|e| panic!("{e:#}"));
        assert!(gate.entered.load(Ordering::SeqCst) >= 1, "the labels were read");
        assert_eq!(gate.most.load(Ordering::SeqCst), 1, "one read in flight for both hellos");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_revoked_while_its_hello_is_judged_changes_nothing() {
        let (fx, w, laptop) = cold_labels().await;
        let gate = LabelGate::install(&fx.docker);
        let before = fx.state();
        // A newer compatible laptop: judged, it would record `asked` and start an optional update.
        let hello = laptop_hello("0.3.0", &fx.side("0.2.0"));
        let eps = w.endpoints(true, false);
        let (opened, ()) = tokio::join!(w.open_with(&laptop, &eps, &hello), async {
            eventually(|| gate.entered.load(Ordering::SeqCst) >= 1).await;
            files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
            w.ctx().refresh().unwrap();
            gate.release().await;
        });
        let e = opened.err().expect("refused");
        assert!(e.chain().any(|c| c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(fx.state(), before, "no `asked`, no attempt");
        assert!(fx.fetch.asked.lock().unwrap().is_empty(), "no driver fetched anything");
    }

    /// `update.auto` in the worker profile (the connector's `listen` kept).
    fn set_auto(fx: &UpFx, on: bool) {
        let p = fx.path.join("config/local/worker/profile.yaml");
        let text = std::fs::read_to_string(&p).unwrap();
        let kept = text.split("update:\n").next().unwrap().to_string();
        std::fs::write(&p, format!("{kept}update:\n  auto: {on}\n")).unwrap();
        assert_eq!(fx.up.settings().auto, on);
    }

    /// A controller attempt `id` to `to`, fetching.
    fn controller_attempt(id: &str, to: &str) -> Attempt {
        Attempt { id: id.into(), to: to.into(), from: "0.2.0".into(), by: By::Controller, ..open_attempt(Step::Fetching, Mode::Optional) }
    }

    /// With `update.auto` off and controller attempt A open, a compatible hello is judged (it would abandon A) and
    /// paused on its label read while `meanwhile` changes the worker; then it goes on.
    async fn abandon_paused(meanwhile: impl FnOnce(&UpFx)) -> (UpFx, PairedWorker) {
        let (fx, w, laptop) = cold_labels().await;
        set_auto(&fx, false);
        fx.set(|s| s.attempt = Some(controller_attempt("1000-0000000a", "0.2.5")));
        let gate = LabelGate::install(&fx.docker);
        let (eps, hello) = (w.endpoints(true, false), laptop_hello("0.2.0", &fx.side("0.2.0")));
        let (opened, ()) = tokio::join!(w.open_with(&laptop, &eps, &hello), async {
            eventually(|| gate.entered.load(Ordering::SeqCst) >= 1).await;
            meanwhile(&fx);
            gate.release().await;
        });
        opened.unwrap_or_else(|e| panic!("{e:#}"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        (fx, w)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_abandon_never_starts_the_attempt_again() {
        // A ended meanwhile and the owner turned automatic updates back on.
        let (fx, _w) = abandon_paused(|fx| {
            fx.set(|s| s.attempt = None);
            set_auto(fx, true);
        }).await;
        assert_eq!(fx.state().attempt, None, "nothing started");
        assert!(fx.fetch.asked.lock().unwrap().is_empty(), "no driver fetched anything");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_abandon_leaves_the_attempt_that_replaced_it() {
        let b = controller_attempt("1001-0000000b", "0.2.6");
        let (fx, _w) = abandon_paused({
            let b = b.clone();
            move |fx| fx.set(|s| s.attempt = Some(b))
        }).await;
        assert_eq!(fx.state().attempt, Some(b), "B untouched");
    }
}
