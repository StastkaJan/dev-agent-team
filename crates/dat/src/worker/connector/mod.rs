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

mod admission;
mod pairing;
mod probe;
mod relay;
mod serve;
use admission::*;
use pairing::*;
pub(crate) use probe::*;
use relay::*;
pub use serve::*;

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

#[cfg(test)]
mod tests;
