//! The laptop's end of a worker (spec §4): `RemoteExecutor` sends each `Executor` call as an
//! op over one connection per worker, resumes ops across reconnects from the last applied seq,
//! and writes agent stream lines into this machine's `data/jobs/<id>/stream.jsonl`, so the
//! app's live transcript and quota tracking work unchanged. Each connection has a reader, a
//! writer and a watchdog task. The reader never waits on a consumer; outgoing queues are
//! bounded, and a write that stalls or a silent worker ends the connection.

use super::proto::{self, Line, Msg, SeqGate, LINE_MAX};
use super::mcp_relay;
use super::tunnel;
use super::{WorkerLost, WorkerRestarted};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, ShippedFile, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::{self, Outcome};
use anyhow::{bail, ensure, Context, Result};
use dat_core::stream::parse_line;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot, Semaphore};

const fn ms(test: u64, real: u64) -> Duration {
    Duration::from_millis(if cfg!(test) { test } else { real })
}

const PING_EVERY: Duration = ms(200, 10_000);
/// No line from the worker for this long (two missed pongs): the connection is dead.
const SILENCE_LIMIT: Duration = ms(3_000, 25_000);
/// One message that takes longer than this to write: the connection is hung.
const WRITE_STALL: Duration = ms(2_000, 25_000);
/// A paired transport's silence limit on its decrypted-message clock: past the connector's
/// 30 s ping, since a slow outgoing line holds back the daemon's pong (spec §6.2).
pub(crate) const PAIRED_SILENCE_LIMIT: Duration = if cfg!(test) { Duration::from_millis(5_000) } else { RELEASE_PAIRED_SILENCE };
const RELEASE_PAIRED_SILENCE: Duration = Duration::from_secs(45);
/// Half the 1 Mbit/s floor; 256 KiB/s in tests (decision 11).
const PAIRED_RATE: u64 = if cfg!(test) { 256 << 10 } else { RELEASE_PAIRED_RATE };
const RELEASE_PAIRED_RATE: u64 = 64 << 10;
// The release values, whichever build this is: the silence limit outlasts the pump's 30 s
// ping (whose pong advances the clock) by a margin, and the laptop scales its deadlines at the
// daemon's rate, so neither side gives up on a transfer the other still allows.
const _: () = assert!(RELEASE_PAIRED_SILENCE.as_secs() >= super::link::RELEASE_PING_EVERY.as_secs() + 10);
const _: () = assert!(RELEASE_PAIRED_RATE == super::daemon::RELEASE_SCALE_RATE);
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Chunks queued for one tunnel's local end.
pub const TUNNEL_CAP: usize = 64;
/// Bytes one tunnel may have waiting for its local end; past it only that tunnel fails.
const TUNNEL_BYTES_MAX: usize = if cfg!(test) { 1 << 20 } else { 64 << 20 };
/// Bytes a worker may send through one tunnel in all: a fetch-back of one run's branch (or the
/// worker's side of a code sync) is far smaller, and a worker can't fill the laptop's disk
/// through `git fetch`. Past it, that tunnel fails, and so its fetch. Above `BLOB_MAX`, so a
/// result blob fits; tests keep it small but above their largest blob (9 MiB).
const TUNNEL_TOTAL_MAX: u64 = if cfg!(test) { 16 << 20 } else { 2 << 30 };
/// How long a check of a worker's images (`images_ready`) stands: under a waiting run's
/// probe interval (60 s), so each of its probes checks again.
pub(crate) const IMAGES_FRESH: Duration = ms(1_000, 30_000);
/// The wait before a refused status ask is asked again.
const STATUS_RETRY: Duration = ms(100, 1_500);
/// Follows at once per connection, below the daemon's `MAX_FOLLOWS` (64).
const FOLLOWS: usize = 48;
/// Bytes per `files:` chunk message, well under `proto::CHUNK_MAX`.
const FILES_CHUNK: usize = 256 * 1024;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

#[derive(Debug, Clone)]
pub enum Transport {
    /// A process speaking the RPC on its stdio: `ssh … dat worker rpc --root …`, or
    /// `dat worker rpc --root <dir>` itself for loopback.
    Command(Vec<String>),
    /// In-process Noise to a paired worker's connector: direct first, then its relay (relay spec §4.2).
    Paired(PairedTarget),
    /// The daemon socket directly (in-process tests).
    #[cfg(test)]
    Unix(PathBuf),
}

/// A paired worker as its profile entry pins it.
#[derive(Debug, Clone)]
pub struct PairedTarget {
    pub entry: crate::profile::Paired,
}

impl Transport {
    /// The transport for profile entry `w`.
    pub fn of(w: &crate::profile::Worker) -> Transport {
        match &w.paired {
            Some(p) => Transport::Paired(PairedTarget { entry: p.clone() }),
            None => Transport::Command(w.transport_argv()),
        }
    }
}

/// Reconnect backoff (`base`, doubling up to `max`) and how long a worker may stay unreachable.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub base: Duration,
    pub max: Duration,
    pub give_up: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { base: Duration::from_secs(1), max: Duration::from_secs(30), give_up: Duration::from_secs(15 * 60) }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// `max(base, ceil(encoded_bytes / rate))`: the bytes as they travel (a line as written,
/// a blob as base64). R1a's daemon-side `scaled_by` takes **raw** bytes and encodes inside;
/// this one doesn't, hence the other name.
fn scaled_encoded(base: Duration, encoded_bytes: u64, rate: u64) -> Duration {
    base.max(Duration::from_secs(encoded_bytes.div_ceil(rate)))
}

/// One line's write deadline: `WRITE_STALL`, or scaled on a paired connection.
fn write_deadline(len: usize, scaled: bool) -> Duration {
    if scaled { scaled_encoded(WRITE_STALL, len as u64, super::scale_rate(PAIRED_RATE)) } else { WRITE_STALL }
}

/// The blob collector's limit: 600 s, or scaled by the base64 size on a paired connection.
fn blob_deadline(size: u64, scaled: bool) -> Duration {
    let base = Duration::from_secs(600);
    if scaled { scaled_encoded(base, size.div_ceil(3) * 4, super::scale_rate(PAIRED_RATE)) } else { base }
}

/// `TUNNEL_BYTES_MAX` and `TUNNEL_TOTAL_MAX`; their release values in a test that asked for
/// the release scaling (`worker::release_scaling`).
fn tunnel_caps() -> (usize, u64) {
    #[cfg(test)]
    if super::release_scaling() {
        return (64 << 20, 2 << 30);
    }
    (TUNNEL_BYTES_MAX, TUNNEL_TOTAL_MAX)
}

/// A tunnel's queue between the reader and the tunnel's (bounded) local end.
struct Fwd {
    tx: mpsc::UnboundedSender<Option<Vec<u8>>>,
    queued: Arc<AtomicUsize>,
    /// Bytes taken for the tunnel so far (`TUNNEL_TOTAL_MAX`).
    total: u64,
    task: tokio::task::AbortHandle,
}

impl Fwd {
    fn spawn(out: mpsc::Sender<Option<Vec<u8>>>) -> Fwd {
        let (tx, mut rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
        let queued = Arc::new(AtomicUsize::new(0));
        let q = queued.clone();
        let task = tokio::spawn(async move {
            while let Some(item) = rx.recv().await {
                let (n, end) = (item.as_ref().map_or(0, Vec::len), item.is_none());
                if out.send(item).await.is_err() {
                    return;
                }
                q.fetch_sub(n, Ordering::SeqCst);
                if end {
                    return;
                }
            }
        });
        Fwd { tx, queued, total: 0, task: task.abort_handle() }
    }
}

/// One connection to a worker daemon; dead for good once any of its tasks ends.
pub struct Conn {
    tx: mpsc::Sender<Msg>,
    /// Op id → its followers: a call, and a cancel waiting for the op to end.
    subs: Mutex<HashMap<String, Vec<mpsc::UnboundedSender<Msg>>>>,
    starts: Mutex<HashMap<String, oneshot::Sender<Msg>>>,
    /// Status ask id → its waiting caller (`ask_status`).
    asks: Mutex<HashMap<u64, oneshot::Sender<Value>>>,
    /// Tunnel id → the local end's input (`None` closes it).
    pub(crate) tunnels: Mutex<HashMap<String, mpsc::Sender<Option<Vec<u8>>>>>,
    fwds: Mutex<HashMap<String, Fwd>>,
    follows: Semaphore,
    dead: AtomicBool,
    heard_ms: AtomicU64,
    /// A paired transport's clock: the ms (unix) of the last message that decrypted, which
    /// also counts the connector's pings and bytes of a line still arriving (spec §6.2).
    alive: Option<Arc<AtomicU64>>,
    /// A paired transport: write and blob deadlines scale with size, and the silence limit
    /// is `PAIRED_SILENCE_LIMIT` (spec §6.2).
    scaled: bool,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    child: Mutex<Option<tokio::process::Child>>,
    /// The transport's pid file and the pid in it.
    pid_file: Option<(PathBuf, String)>,
    /// Answers the worker's `McpCall`s; `None` only logs them.
    relay: Option<Arc<mcp_relay::Relay>>,
}

impl Conn {
    fn spawn(r: BufReader<BoxRead>, w: BoxWrite, child: Option<tokio::process::Child>, pid_file: Option<(PathBuf, String)>,
        alive: Option<Arc<AtomicU64>>, relay: Option<Arc<mcp_relay::Relay>>) -> Arc<Conn> {
        let (tx, rx) = mpsc::channel(super::daemon::OUT_CAP);
        let conn = Arc::new(Conn {
            tx, subs: Mutex::new(HashMap::new()), starts: Mutex::new(HashMap::new()), asks: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()),
            fwds: Mutex::new(HashMap::new()), follows: Semaphore::new(FOLLOWS),
            dead: AtomicBool::new(false), heard_ms: AtomicU64::new(now_ms()), scaled: alive.is_some(), alive, tasks: Mutex::new(vec![]), child: Mutex::new(child),
            pid_file, relay,
        });
        let (c1, c2, c3) = (conn.clone(), conn.clone(), conn.clone());
        let reader = tokio::spawn(async move {
            c1.read(r).await;
            c1.kill();
        });
        let writer = tokio::spawn(async move {
            c2.write(w, rx).await;
            c2.kill();
        });
        // Apart from the writer: a write blocked on a hung peer can't hide the silence.
        let limit = if conn.scaled { PAIRED_SILENCE_LIMIT } else { SILENCE_LIMIT };
        let watchdog = tokio::spawn(async move {
            loop {
                tokio::time::sleep(PING_EVERY).await;
                let silent = now_ms().saturating_sub(c3.last_heard());
                if silent > limit.as_millis() as u64 {
                    eprintln!("worker connection: silent for {:.1} s, reconnecting", silent as f32 / 1000.0);
                    c3.kill();
                    return;
                }
            }
        });
        conn.tasks.lock().unwrap().extend([reader.abort_handle(), writer.abort_handle(), watchdog.abort_handle()]);
        conn
    }

    /// The line clock and (paired) the decrypted-message clock, in ms (unix).
    #[cfg(test)]
    pub(crate) fn clocks(&self) -> (u64, Option<u64>) {
        (self.heard_ms.load(Ordering::SeqCst), self.alive.as_ref().map(|a| a.load(Ordering::SeqCst)))
    }

    /// When the worker was last heard from: a whole line, or (paired) any message that decrypted.
    fn last_heard(&self) -> u64 {
        let line = self.heard_ms.load(Ordering::SeqCst);
        self.alive.as_ref().map_or(line, |a| line.max(a.load(Ordering::SeqCst)))
    }

    /// Every line is capped at `LINE_MAX`: an over-long one ends this connection (only).
    async fn read(self: &Arc<Self>, mut r: BufReader<BoxRead>) {
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await {
                Ok(Line::Text(line)) => {
                    self.heard_ms.store(now_ms(), Ordering::SeqCst);
                    match proto::decode(&line) {
                        Ok(m) => self.route(m),
                        Err(e) => eprintln!("worker connection: {e:#}"),
                    }
                }
                Ok(Line::TooLong) => {
                    eprintln!("worker connection: a line longer than {LINE_MAX} bytes; reconnecting");
                    return;
                }
                Ok(Line::Eof) | Err(_) => return,
            }
        }
    }

    async fn write(&self, mut w: BoxWrite, mut rx: mpsc::Receiver<Msg>) {
        use tokio::io::AsyncWriteExt;
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await; // the first tick fires at once
        let mut n = 0u64;
        loop {
            let m = tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => m,
                    None => return,
                },
                _ = ping.tick() => {
                    n += 1;
                    Msg::Ping(n)
                }
            };
            let mut line = proto::encode(&m);
            line.push('\n');
            let deadline = write_deadline(line.len(), self.scaled);
            let write = async {
                w.write_all(line.as_bytes()).await?;
                w.flush().await
            };
            match tokio::time::timeout(deadline, write).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return,
                Err(_) => {
                    eprintln!("worker connection: a write stalled for {} s, reconnecting", deadline.as_secs_f32());
                    return;
                }
            }
        }
    }

    /// Never waits: a slow consumer must not stall the other ops on this connection.
    fn route(self: &Arc<Self>, m: Msg) {
        match m {
            Msg::Started { ref id, .. } => {
                let waiting = self.starts.lock().unwrap().remove(id);
                if let Some(tx) = waiting {
                    let _ = tx.send(m);
                }
            }
            Msg::Event { ref id, .. } | Msg::Result { ref id, .. } => {
                if let Some(subs) = self.subs.lock().unwrap().get_mut(id) {
                    subs.retain(|tx| tx.send(m.clone()).is_ok());
                }
            }
            Msg::Chunk { id, b64, eof, .. } => self.tunnel_chunk(id, &b64, eof),
            Msg::Capacity(v) => {
                let waiting = v.get("id").and_then(Value::as_u64).and_then(|id| self.asks.lock().unwrap().remove(&id));
                if let Some(tx) = waiting {
                    let _ = tx.send(v);
                }
            }
            Msg::McpCall(call) => match &self.relay {
                Some(r) => r.spawn(self.clone(), call),
                None => eprintln!("worker connection: an MCP call (request {}) on a connection without a relay", call.req),
            },
            Msg::Error(e) => {
                eprintln!("worker: {e}");
                // The daemon's answer to a cancel names its op: whoever confirms that cancel hears it.
                if let Some((op, _)) = e.strip_prefix("cancel ").and_then(|r| r.split_once(": ")) {
                    if let Some(subs) = self.subs.lock().unwrap().get_mut(op) {
                        subs.retain(|tx| tx.send(Msg::Error(e.clone())).is_ok());
                    }
                }
            }
            _ => {}
        }
    }

    fn tunnel_chunk(&self, id: String, b64: &str, eof: bool) {
        let mut fwds = self.fwds.lock().unwrap();
        if !fwds.contains_key(&id) {
            let Some(out) = self.tunnels.lock().unwrap().get(&id).cloned() else { return };
            fwds.insert(id.clone(), Fwd::spawn(out));
        }
        let f = fwds.get_mut(&id).expect("inserted above");
        if eof {
            let _ = f.tx.send(None); // the forwarder delivers what is queued, then the close
            fwds.remove(&id);
            self.tunnels.lock().unwrap().remove(&id);
            return;
        }
        let bytes = match proto::unb64(b64) {
            Ok(b) => b,
            Err(e) => return self.fail_tunnel(&mut fwds, &id, &format!("{e:#}")),
        };
        let (bytes_max, total_max) = tunnel_caps();
        if f.queued.load(Ordering::SeqCst) + bytes.len() > bytes_max {
            return self.fail_tunnel(&mut fwds, &id, &format!("its local end is over {} MiB behind", bytes_max >> 20));
        }
        f.total += bytes.len() as u64;
        if f.total > total_max {
            return self.fail_tunnel(&mut fwds, &id, &format!("the worker sent over {} MiB through it", total_max >> 20));
        }
        f.queued.fetch_add(bytes.len(), Ordering::SeqCst);
        let _ = f.tx.send(Some(bytes));
    }

    /// Ends one tunnel: its local end sees the channel close without an eof, the worker a cancel.
    fn fail_tunnel(&self, fwds: &mut HashMap<String, Fwd>, id: &str, why: &str) {
        eprintln!("worker tunnel {id}: {why}");
        if let Some(f) = fwds.remove(id) {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().remove(id);
        let _ = self.tx.try_send(Msg::Cancel { id: id.into() });
    }

    /// Forgets tunnel `id`: its local end's input closes, and chunks still queued for it go.
    pub(crate) fn close_tunnel(&self, id: &str) {
        if let Some(f) = self.fwds.lock().unwrap().remove(id) {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().remove(id);
    }

    pub(crate) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    pub(crate) async fn send(&self, m: Msg) -> bool {
        !self.is_dead() && self.tx.send(m).await.is_ok()
    }

    pub(crate) fn sender(&self) -> mpsc::Sender<Msg> {
        self.tx.clone()
    }

    pub(crate) fn kill(&self) {
        self.dead.store(true, Ordering::SeqCst);
        for t in self.tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        if let Some(c) = self.child.lock().unwrap().as_mut() {
            let _ = c.start_kill();
            if let Some((path, pid)) = &self.pid_file {
                // Only ours: a newer connection may have written its own already.
                if std::fs::read_to_string(path).is_ok_and(|p| &p == pid) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        self.follows.close();
        self.subs.lock().unwrap().clear();
        self.starts.lock().unwrap().clear();
        self.asks.lock().unwrap().clear();
        for (_, f) in self.fwds.lock().unwrap().drain() {
            f.task.abort();
        }
        self.tunnels.lock().unwrap().clear();
    }

    pub(crate) fn subscribe(&self, id: &str) -> mpsc::UnboundedReceiver<Msg> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subs.lock().unwrap().entry(id.into()).or_default().push(tx);
        rx
    }

    /// Forgets `id`'s subscriptions whose receiver is gone (drop it first).
    pub(crate) fn unsubscribe(&self, id: &str) {
        let mut subs = self.subs.lock().unwrap();
        if let Some(v) = subs.get_mut(id) {
            v.retain(|tx| !tx.is_closed());
            if v.is_empty() {
                subs.remove(id);
            }
        }
    }

    /// Asks the worker's status (`Msg::Status`, ask `id`) and waits for its `capacity`. A
    /// worker that predates `status` never answers: the caller bounds the wait.
    async fn ask_status(&self, id: u64) -> Result<super::status::Capacity> {
        let (tx, rx) = oneshot::channel();
        self.asks.lock().unwrap().insert(id, tx);
        let args = super::status::StatusArgs { id, ..Default::default() };
        if !self.send(Msg::Status(serde_json::to_value(args)?)).await {
            self.asks.lock().unwrap().remove(&id);
            bail!("the connection closed");
        }
        let v = rx.await.map_err(|_| anyhow::anyhow!("the connection closed"))?;
        let c: super::status::Capacity = serde_json::from_value(v).context("a status reply it can't read")?;
        if c.error.contains("already in progress") || c.error.contains("ask again") {
            return Err(StatusRefused(c.error).into());
        }
        ensure!(c.error.is_empty(), "{}", c.error);
        Ok(c)
    }

    /// Sends `start` and waits for its `started`; `None` once the connection is gone.
    pub(crate) async fn start_op(&self, id: &str, op: &str, args: &Value) -> Option<Msg> {
        let (tx, rx) = oneshot::channel();
        self.starts.lock().unwrap().insert(id.into(), tx);
        if !self.send(Msg::Start { id: id.into(), op: op.into(), args: args.clone() }).await {
            return None;
        }
        rx.await.ok()
    }

    /// Runs `op` on this connection only, to its verdict: `None` when the connection died
    /// first, `Some(Err(e))` when the worker's verdict is `e`. The one start, follow
    /// (from `from_seq`), event and result loop: `RemoteExecutor::call_on` and the blob
    /// helpers all run it. `on_event` sees each event with its seq. A `"follow refused"` is
    /// this side's failure (the op runs on), so it is an `Err` here, never the op's verdict;
    /// so is the daemon's refusal (`updating:`, `repair:`, `forbidden:`: spec §6.5) of
    /// worker `who`'s op (`start_refused`, `result_forbidden`).
    #[allow(clippy::type_complexity)]
    pub(crate) async fn op_once(self: &Arc<Self>, who: &str, id: &str, op: &str, args: &Value, from_seq: u64,
        on_event: &mut (dyn FnMut(&Arc<Conn>, u64, &Value) -> Result<()> + Send)) -> Result<Option<Result<Value, String>>> {
        let Ok(_follow) = self.follows.acquire().await else { return Ok(None) };
        let mut sub = Subscription { conn: self, id, rx: self.subscribe(id) };
        let rx = &mut sub.rx;
        async {
            let Some(started) = self.start_op(id, op, args).await else { return Ok(None) };
            if let Msg::Started { status, .. } = &started {
                if let Some(refused) = start_refused(who, id, status) {
                    return Err(refused);
                }
                if let Some(e) = status.strip_prefix("error: ") {
                    return Ok(Some(Err(format!("{op}: {e}"))));
                }
            }
            if !self.send(Msg::Follow { id: id.into(), from_seq }).await {
                return Ok(None);
            }
            while let Some(m) = rx.recv().await {
                match m {
                    Msg::Event { seq, data, .. } => on_event(self, seq, &data)?,
                    Msg::Result { ok, err, .. } => {
                        return match err {
                            // Not about the op, which runs on: this side's failure.
                            Some(e) if e.starts_with("follow refused") => bail!("worker {who}: {e}"),
                            Some(e) => match result_forbidden(who, &e) {
                                Some(refused) => Err(refused),
                                None => Ok(Some(Err(e))),
                            },
                            None => Ok(Some(Ok(ok.unwrap_or(Value::Null)))),
                        };
                    }
                    _ => {}
                }
            }
            Ok(None)
        }.await
    }

    /// Uploads `data` as a new blob on worker `who`'s connection (`blob_put`). `None`: the
    /// connection died first. `Err`: the worker refused it (size, digest, slots; or the
    /// daemon's refusal, typed, with no op to cancel), or its tunnel failed (`Transient`). The
    /// upload's chunks come from its session only, so a dead connection leaves the worker
    /// nothing to finish.
    pub(crate) async fn upload_blob(self: &Arc<Self>, who: &str, data: Arc<Vec<u8>>) -> Result<Option<proto::BlobRef>> {
        ensure!(data.len() as u64 <= proto::BLOB_MAX, "{} bytes is over the 256 MiB blob limit", data.len());
        let r = proto::BlobRef::of(&runner::random_key()?, &data);
        let op = runner::random_key()?;
        let mut cancel = CancelOnDrop { conn: self.clone(), op: op.clone(), armed: true };
        // The attempt's chunk sender: it stops with the attempt, however that ends.
        let mut sender = AbortOnDrop(None);
        let res = self.op_once(who, &op, "blob_put", &serde_json::to_value(&r)?, 0, &mut |conn, _, ev| {
            if let Some(e) = ev.get("tunnel_error") {
                return Err(Transient(format!("the blob tunnel failed: {}", e["error"].as_str().unwrap_or_default())).into());
            }
            if ev["blob"] == "send" {
                ensure!(sender.0.is_none(), "the worker asked for the blob twice");
                let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                sender.0 = Some(tokio::spawn(async move {
                    let mut seq = 0;
                    for piece in data.chunks(FILES_CHUNK) {
                        if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                            return;
                        }
                        seq += 1;
                    }
                    let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                }).abort_handle());
            }
            Ok(())
        }).await;
        drop(sender);
        // The daemon's refusal: no op was created (or it is another laptop's), nothing to cancel.
        if res.as_ref().is_err_and(refused) {
            cancel.armed = false;
        }
        match res? {
            Some(Ok(_)) => {
                cancel.armed = false;
                Ok(Some(r))
            }
            Some(Err(e)) => {
                cancel.armed = false;
                Err(anyhow::anyhow!(e))
            }
            None => Ok(None),
        }
    }

    /// A blob through a tunnel named by a new op (`blob_get` with `args`) on worker `who`'s
    /// connection, size and digest checked. `None`: the connection died first. An incomplete
    /// or changed blob is `Transient`; the daemon's refusal is its typed error.
    pub(crate) async fn download_blob(self: &Arc<Self>, who: &str, args: Value, r: &proto::BlobRef) -> Result<Option<Vec<u8>>> {
        r.check()?;
        let id = runner::random_key()?;
        let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
        self.tunnels.lock().unwrap().insert(id.clone(), tx);
        // A caller that gives up (an MCP call's deadline) leaves neither the tunnel nor the op.
        let _tunnel = CloseTunnel { conn: self, id: &id };
        let mut cancel = CancelOnDrop { conn: self.clone(), op: id.clone(), armed: true };
        let size = r.size;
        let collect = async move {
            let mut out = Vec::new();
            while let Some(Some(b)) = rx.recv().await {
                ensure!((out.len() + b.len()) as u64 <= size, "more bytes than the blob's {size}");
                out.extend_from_slice(&b);
            }
            Ok::<_, anyhow::Error>(out)
        };
        let mut no_events = |_: &Arc<Conn>, _: u64, _: &Value| Ok(());
        let run = async {
            let v = self.op_once(who, &id, "blob_get", &args, 0, &mut no_events).await;
            // No bytes will come (a refusal, a failure): `collect` ends now, not at its deadline.
            if !matches!(v, Ok(Some(Ok(_)))) {
                self.close_tunnel(&id);
            }
            v
        };
        let (bytes, verdict) = tokio::join!(tokio::time::timeout(blob_deadline(r.size, self.scaled), collect), run);
        if verdict.as_ref().is_err_and(refused) {
            cancel.armed = false;
        }
        let verdict = verdict?;
        cancel.armed = false;
        match (verdict, bytes) {
            (Some(Ok(_)), Ok(Ok(b))) if b.len() as u64 == r.size && proto::sha256_hex(&b) == r.sha256 => Ok(Some(b)),
            (Some(Err(e)), _) => Err(anyhow::anyhow!(e)),
            (None, _) => Ok(None),
            _ => Err(Transient(format!("blob {} arrived incomplete or changed", r.id)).into()),
        }
    }
}

/// `op_once`'s subscription to its op's messages, dropped however `op_once` ends.
struct Subscription<'a> {
    conn: &'a Conn,
    id: &'a str,
    rx: mpsc::UnboundedReceiver<Msg>,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        self.rx.close();
        self.conn.unsubscribe(self.id);
    }
}

/// `download_blob`'s tunnel, closed however it ends.
struct CloseTunnel<'a> {
    conn: &'a Conn,
    id: &'a str,
}

impl Drop for CloseTunnel<'_> {
    fn drop(&mut self) {
        self.conn.close_tunnel(self.id);
    }
}

/// Cancels a one-connection op (`upload_blob`, `download_blob`) whose caller went away; best
/// effort, since the op dies with its connection anyway.
struct CancelOnDrop {
    conn: Arc<Conn>,
    op: String,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.conn.tx.try_send(Msg::Cancel { id: self.op.clone() });
        }
    }
}

/// The worker is busy answering other status asks (its own limits); asking again soon works.
#[derive(Debug)]
struct StatusRefused(String);
impl std::fmt::Display for StatusRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StatusRefused {}

/// A worker's failure text as an error; a daemon restart becomes `WorkerRestarted`.
pub fn remote_error(worker: &str, err: &str) -> anyhow::Error {
    if err.starts_with("WorkerRestarted") {
        anyhow::Error::new(WorkerRestarted)
    } else {
        anyhow::anyhow!("worker {worker}: {err}")
    }
}

/// A glob job's failure on a worker built before glob layouts: its `JobSpec` has string
/// workspace paths, so a `{"glob": …}` path fails to parse and the daemon answers only `bad
/// agent_job args` (it never runs the job). Said in words the owner can act on; the worker's
/// own text stays in the chain. Anything else passes unchanged.
fn glob_refused(e: anyhow::Error, glob: bool, worker: &str) -> anyhow::Error {
    if !glob || !format!("{e:#}").ends_with("bad agent_job args") { return e; }
    e.context(format!("this job's repository uses a glob layout; worker {worker} runs an older dat that can't read it: \
        update it with `dat worker setup {worker}`"))
}

/// The daemon's refusal of the `start` of op `id`, read from its `Started` status and only from
/// where the daemon puts it (spec §6.5): `error: updating: …` is `WorkerUpdating` naming `id`
/// (no such op was created), `error: forbidden: …` goes through `worker::forbidden`. Any other
/// `error: …` is a verdict about the op.
fn start_refused(worker: &str, id: &str, status: &str) -> Option<anyhow::Error> {
    let e = status.strip_prefix("error: ")?;
    if e.starts_with(proto::UPDATING) {
        return Some(super::updating_at_start(worker, id, e).into());
    }
    if let Some(text) = e.strip_prefix(proto::REPAIR) {
        let text = text.trim_start().to_string();
        return Some(super::WorkerRefused { worker: worker.into(), kind: "update_failed".into(), text, op: Some(id.into()) }.into());
    }
    e.starts_with(proto::FORBIDDEN).then(|| super::forbidden(worker, e))
}

/// A follow's `Result.err` that is the daemon's `forbidden:` (it begins with it), never a job's
/// own failure text that merely contains the word.
fn result_forbidden(worker: &str, err: &str) -> Option<anyhow::Error> {
    err.starts_with(proto::FORBIDDEN).then(|| super::forbidden(worker, err))
}

/// `call_on`'s error is the daemon's refusal (`start_refused`, `result_forbidden`), its only
/// errors that aren't verdicts: nothing to cancel (no op was created, or it is another
/// laptop's, whose cancel would be refused too), and the connection is fine.
fn refused(e: &anyhow::Error) -> bool {
    !super::settled_err(e)
}

/// A start refused (a drain's `updating:` or a `repair:`) before the agent op `op`'s own start (its
/// `files:` or big input going up): the agent op was never created either, so the refusal names it.
/// Only the prelaunch uploads call this; a refused fetch after the launch keeps its own id.
fn retag(mut e: anyhow::Error, op: &str) -> anyhow::Error {
    if let Some(u) = e.downcast_mut::<super::WorkerUpdating>().filter(|u| u.op.is_some()) {
        u.op = Some(op.into());
    } else if let Some(r) = e.downcast_mut::<super::WorkerRefused>().filter(|r| r.op.is_some()) {
        r.op = Some(op.into());
    }
    e
}

/// The worker's verdict on an op.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Ok(Value),
    Err(String),
}

/// `data/workers/ops/<op>.seq`: what of an op this machine has applied. Written atomically.
#[derive(Debug, Default, Serialize, Deserialize)]
struct OpState {
    /// The next event seq to apply.
    next: u64,
    /// Agent jobs: `stream.jsonl`'s length after the last applied line. A resume truncates
    /// it back, so a line written before a crash but not recorded here is written once.
    #[serde(default)]
    offset: Option<u64>,
    /// Agent jobs: the result, kept until the caller `ack`s it.
    #[serde(default)]
    result: Option<Verdict>,
}

/// A worker-supplied stream line as one transcript line.
fn one_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.contains(['\n', '\r']) {
        line.replace('\n', "\\n").replace('\r', "\\r").into()
    } else {
        line.into()
    }
}

/// Cancels the op when its caller goes away mid-call (a stopped run) or fails on this side,
/// not when the process dies: then the op keeps running and a restarted `dat serve` follows
/// it again. Without a live connection the cancel waits for the next one.
struct CancelGuard<'a> {
    exec: &'a RemoteExecutor,
    id: &'a str,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Err(e) = self.exec.cancel_or_defer(self.id) {
                eprintln!("worker {}: cancel {}: {e:#}", self.exec.name, self.id);
            }
        }
    }
}

/// Whether a peered run may be placed on a worker: not before the wire carries peers (protocol 6).
/// The flow keeps piece 2's placement rules while this is false (peers stay on this machine).
/// Task 17 deletes it, with `RemoteExecutor::refuse_peers`.
pub(crate) fn peers_on_workers() -> bool {
    #[cfg(test)]
    if PEERS_ON_WORKERS.with(std::cell::Cell::get) {
        return true;
    }
    proto::VERSION >= 6
}

#[cfg(test)]
thread_local! {
    static PEERS_ON_WORKERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Tests: peered runs may be placed on workers, on this thread (a `#[tokio::test]` runs on one).
#[cfg(test)]
pub(crate) fn allow_peers_on_workers() {
    PEERS_ON_WORKERS.with(|c| c.set(true));
}

/// What a `/refs` sync sent: the branch map and the extra (peer) commits.
type RefsSent = (BTreeMap<String, String>, Vec<String>);

pub struct RemoteExecutor {
    name: String,
    /// The laptop's root: transcripts, op seq files, pending cancels, the transport's pid file.
    root: PathBuf,
    transport: Transport,
    timing: Timing,
    pub(crate) pipe_exe: PathBuf,
    /// Agent jobs at once on this worker (its `jobs:`); `--max-jobs` doesn't count them.
    jobs: Semaphore,
    current: Mutex<Option<Arc<Conn>>>,
    connecting: tokio::sync::Mutex<()>,
    /// When connecting first failed, since the last success: shared by every waiting caller.
    lost_since: Mutex<Option<Instant>>,
    /// The `/refs` branch map this worker last took, per repository: an unchanged one isn't sent again.
    refs_sent: Mutex<HashMap<String, RefsSent>>,
    /// One `/refs` sync of a repository at a time, so its `refs_sent` follows the order the
    /// worker applied them in; other repositories don't wait.
    refs_turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The worker's last status answer about its images (`images_ready`), and when it came.
    /// Held while an ask runs, so one asks at a time.
    images: tokio::sync::Mutex<Option<(Instant, super::status::Capacity)>>,
    /// The last status ask's id on any connection.
    asked: AtomicU64,
    /// Answers this worker's MCP calls under each op's grant; every connection hands them to it.
    pub(crate) relay: Arc<mcp_relay::Relay>,
    /// Tests: runs once, on a new connection, right before it becomes `current`.
    #[cfg(test)]
    before_publish: Mutex<Option<Box<dyn FnOnce(&RemoteExecutor) + Send>>>,
    #[cfg(test)]
    peers_ok: AtomicBool,
}

impl Drop for RemoteExecutor {
    fn drop(&mut self) {
        self.drop_connection();
    }
}

impl RemoteExecutor {
    pub fn new(name: &str, root: &Path, transport: Transport, jobs: usize) -> Result<Self> {
        Ok(Self {
            name: name.into(), root: root.to_path_buf(), transport, timing: Timing::default(),
            pipe_exe: std::env::current_exe()?, jobs: Semaphore::new(jobs.max(1)),
            current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()),
            lost_since: Mutex::new(None),
            refs_sent: Mutex::new(HashMap::new()), refs_turns: Mutex::new(HashMap::new()),
            images: tokio::sync::Mutex::new(None), asked: AtomicU64::new(0),
            relay: Arc::new(mcp_relay::Relay::new(root, name, crate::mcp::agent_endpoint())),
            #[cfg(test)]
            before_publish: Mutex::new(None),
            #[cfg(test)]
            peers_ok: AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    #[cfg(test)]
    pub fn with_pipe_exe(mut self, exe: PathBuf) -> Self {
        self.pipe_exe = exe;
        self
    }

    #[cfg(test)]
    pub fn with_mcp_endpoint(mut self, url: &str) -> Self {
        self.relay = Arc::new(mcp_relay::Relay::new(&self.root, &self.name, url.to_string()));
        self
    }

    /// Who this laptop is to the worker: boxes it starts there are reaped only by it.
    pub fn client_id(&self) -> String {
        super::client_id(&self.root)
    }

    pub(crate) fn live_conn(&self) -> Option<Arc<Conn>> {
        self.current.lock().unwrap().clone().filter(|c| !c.is_dead())
    }

    /// Drops the connection the way a network failure would.
    pub fn drop_connection(&self) {
        if let Some(c) = self.current.lock().unwrap().take() {
            c.kill();
        }
    }

    async fn open(&self) -> Result<Arc<Conn>> {
        type Opened = (BoxRead, BoxWrite, Option<tokio::process::Child>, Option<(PathBuf, String)>, Option<Arc<AtomicU64>>);
        let mut via = None;
        let (r, mut w, child, pid_file, alive): Opened = match &self.transport {
            Transport::Command(argv) => {
                let (prog, rest) = argv.split_first().context("empty worker command")?;
                let mut child = tokio::process::Command::new(prog).args(rest)
                    .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit())
                    .kill_on_drop(true).spawn().with_context(|| format!("start {prog}"))?;
                let dir = self.root.join("data/workers").join(&self.name);
                std::fs::create_dir_all(&dir)?;
                let pid = child.id().unwrap_or(0).to_string();
                std::fs::write(dir.join("rpc.pid"), &pid)?;
                let r = child.stdout.take().context("transport stdout")?;
                let w = child.stdin.take().context("transport stdin")?;
                (Box::new(r), Box::new(w), Some(child), Some((dir.join("rpc.pid"), pid)), None)
            }
            Transport::Paired(t) => {
                let o = super::paired::open(&self.root, &self.name, &t.entry).await?;
                via = Some(o.via);
                (o.r, o.w, None, None, Some(o.heard))
            }
            #[cfg(test)]
            Transport::Unix(p) => {
                let (r, w) = tokio::net::UnixStream::connect(p).await.with_context(|| p.display().to_string())?.into_split();
                (Box::new(r), Box::new(w), None, None, None)
            }
        };
        let mut r = BufReader::new(r);
        let handshake = async {
            proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: self.client_id() }).await?;
            let reply = match tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(&mut r, LINE_MAX)).await.context("no handshake reply")?? {
                Line::Text(l) => l,
                Line::TooLong => bail!("the worker's handshake reply is longer than {LINE_MAX} bytes"),
                Line::Eof => bail!("the worker closed the connection during the handshake"),
            };
            proto::check_hello_reply(&self.name, &proto::decode(&reply)?)
        };
        if let Err(e) = handshake.await {
            if let Some((path, _)) = &pid_file {
                let _ = std::fs::remove_file(path); // the child dies with this scope
            }
            return Err(e);
        }
        if let Some(via) = via {
            self.record_link(via);
        }
        Ok(Conn::spawn(r, w, child, pid_file, alive, Some(self.relay.clone())))
    }

    /// `data/workers/<name>/link.json` `{via, at}` (`at` in unix s): how the runs' connection
    /// reaches the worker. Only this executor's connections write it, never a status probe's.
    fn record_link(&self, via: dat_remote::endpoint::Via) {
        let dir = self.root.join("data/workers").join(&self.name);
        let body = json!({ "via": via.as_str(), "at": crate::db::now() }).to_string();
        let tmp = dir.join(format!("link.json.{}.tmp", std::process::id()));
        let r = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, body)).and_then(|_| std::fs::rename(&tmp, dir.join("link.json")));
        if let Err(e) = r {
            let _ = std::fs::remove_file(&tmp);
            eprintln!("worker {}: couldn't write link.json: {e}", self.name);
        }
    }

    /// One handshake within `limit`, outside `conn`'s reconnect loop (run host spec §3.5). A
    /// live connection answers at once; a new one is kept for the next call. A sibling's
    /// connect in progress is waited for within the same limit: the connection it publishes
    /// answers too (a busy worker is not an unreachable one).
    pub async fn probe(&self, limit: Duration) -> Result<()> {
        if self.live_conn().is_some() {
            return Ok(());
        }
        let connect = async {
            let _one = self.connecting.lock().await;
            if self.live_conn().is_some() {
                return Ok(());
            }
            let c = self.open().await?;
            *self.lost_since.lock().unwrap() = None;
            *self.current.lock().unwrap() = Some(c.clone());
            self.resend_pending_cancels(&c);
            Ok(())
        };
        tokio::time::timeout(limit, connect).await
            .map_err(|_| anyhow::anyhow!("worker {}: no handshake within {:.1} s", self.name, limit.as_secs_f32()))?
    }

    /// Whether this worker has the images `needed` (`worker::stale::needed`) as this laptop's
    /// setup builds them: `Some(why)` when one is out of date, or when they couldn't be judged
    /// (its Docker didn't answer), and the worker takes no run. Asks the worker's status over
    /// the run connection (connecting within `limit`); an answer is reused for `IMAGES_FRESH`.
    /// An ask the worker refuses (busy with others) is retried once; refused again, the last
    /// answer stands, however old. A laptop that can judge no image (no `images/`) asks nothing.
    pub async fn images_ready(&self, limit: Duration, needed: &std::collections::BTreeSet<String>) -> Result<Option<String>> {
        use super::stale::{self, Verdict};
        let expected = stale::expected(&self.root, &self.name);
        if expected.is_empty() {
            return Ok(None);
        }
        let mut last = self.images.lock().await;
        let (cap, asked) = match last.as_ref().filter(|(at, _)| at.elapsed() < IMAGES_FRESH) {
            Some((_, c)) => (c.clone(), false),
            None => {
                let mut r = self.status_once(limit).await;
                if r.as_ref().is_err_and(|e| e.downcast_ref::<StatusRefused>().is_some()) {
                    tokio::time::sleep(STATUS_RETRY).await;
                    r = self.status_once(limit).await;
                }
                match (r, last.as_ref()) {
                    (Ok(c), _) => {
                        *last = Some((Instant::now(), c.clone()));
                        (c, true)
                    }
                    (Err(e), Some((_, c))) if e.downcast_ref::<StatusRefused>().is_some() => (c.clone(), false),
                    (Err(e), _) => return Err(e.context(format!("worker {}: checking its images", self.name))),
                }
            }
        };
        drop(last);
        Ok(match stale::verdict(&expected, &cap) {
            Verdict::Fresh => {
                if asked {
                    stale::save(&self.root, &self.name, &[]);
                }
                None
            }
            Verdict::Stale(all) => {
                if asked {
                    stale::save(&self.root, &self.name, &all);
                }
                let st = stale::only(&all, needed);
                (!st.is_empty()).then(|| stale::why_for(&self.name, &st, matches!(self.transport, Transport::Paired(_))))
            }
            Verdict::Unknown(cause) => Some(stale::unknown_why(&self.name, &cause)),
        })
    }

    /// One status ask over the run connection: the handshake, then the answer, each within `limit`.
    async fn status_once(&self, limit: Duration) -> Result<super::status::Capacity> {
        self.probe(limit).await?;
        let conn = self.live_conn().context("the connection closed")?;
        let id = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let r = tokio::time::timeout(limit, conn.ask_status(id)).await;
        conn.asks.lock().unwrap().remove(&id);
        r.map_err(|_| anyhow::anyhow!("no status answer within {} s", limit.as_secs()))?
    }

    /// The live connection, or a new one, retried with backoff until `timing.give_up` after
    /// the first failure. Callers that waited share that clock: each tries once more, at most.
    pub(crate) async fn conn(&self) -> Result<Arc<Conn>> {
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let _one = self.connecting.lock().await;
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let mut delay = self.timing.base;
        loop {
            match self.open().await {
                Ok(c) => {
                    *self.lost_since.lock().unwrap() = None;
                    #[cfg(test)]
                    if let Some(hook) = self.before_publish.lock().unwrap().take() {
                        hook(self);
                    }
                    // Published first: a cancel recorded from here on finds the connection,
                    // one recorded before is in the dir the resend reads.
                    *self.current.lock().unwrap() = Some(c.clone());
                    self.resend_pending_cancels(&c);
                    return Ok(c);
                }
                // Spec §6.5: these need a person; waits (offline, updating) are retried below.
                Err(e) if super::escalates(&e) => return Err(e),
                Err(e) => {
                    let since = *self.lost_since.lock().unwrap().get_or_insert_with(Instant::now);
                    let lost = since.elapsed();
                    if lost >= self.timing.give_up {
                        return Err(WorkerLost { worker: self.name.clone(), secs: lost.as_secs(), last: format!("{e:#}") }.into());
                    }
                    eprintln!("worker {}: {e:#}; retrying in {:.1} s", self.name, delay.as_secs_f32());
                    tokio::time::sleep(delay.min(self.timing.give_up - lost)).await;
                    delay = (delay * 2).min(self.timing.max);
                }
            }
        }
    }

    fn pending_dir(&self) -> PathBuf {
        self.root.join("data/workers").join(&self.name).join("pending-cancels")
    }

    /// Every pending cancel again, on a new connection: `Cancel` is idempotent.
    fn resend_pending_cancels(&self, c: &Arc<Conn>) {
        let Ok(dir) = std::fs::read_dir(self.pending_dir()) else { return };
        for op in dir.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|o| super::ops::valid_id(o)) {
            self.spawn_cancel(c, &op);
        }
    }

    /// Sends `Cancel` for `op` and follows it to its end in the background: only the worker's
    /// result for it settles the pending cancel (and the op's seq). The daemon refusing the
    /// cancel or its follow (`forbidden:`: another controller's op) says nothing about the op
    /// either: both stay, and the pending file holds why (spec §6.5).
    fn spawn_cancel(&self, c: &Arc<Conn>, op: &str) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return }; // the next connect sends it
        let (c, op, pending, seq) = (c.clone(), op.to_string(), self.pending_dir().join(op), self.seq_file(op));
        let name = self.name.clone();
        rt.spawn(async move {
            // Before the cancel goes out: its refusal comes back at once.
            let mut rx = c.subscribe(&op);
            // The cancel itself waits for no follow permit; only its confirmation does.
            let sent = c.send(Msg::Cancel { id: op.clone() }).await;
            let follow = match sent {
                true => c.follows.acquire().await.ok(),
                false => None,
            };
            // Past every event: the follow answers with the op's result alone.
            if follow.is_some() && c.send(Msg::Follow { id: op.clone(), from_seq: u64::MAX }).await {
                while let Some(m) = rx.recv().await {
                    let refusal = match &m {
                        Msg::Error(e) => e.split_once(": ").map(|(_, r)| r).filter(|r| r.starts_with(proto::FORBIDDEN)),
                        Msg::Result { err: Some(e), .. } => Some(e.as_str()).filter(|e| e.starts_with(proto::FORBIDDEN)),
                        _ => None,
                    };
                    if let Some(r) = refusal {
                        let why = format!("{}; the cancel of {op} stays pending (sent again on each connect): the op runs on there \
                            until it ends, or until the worker's owner removes the controller it belongs to (`dat worker controllers rm`)",
                            super::forbidden(&name, r));
                        eprintln!("{why}");
                        if let Err(e) = std::fs::write(&pending, &why) {
                            eprintln!("worker {name}: {}: {e}", pending.display());
                        }
                        break;
                    }
                    match m {
                        // Says nothing about the op: it stays pending for the next connect.
                        Msg::Result { err: Some(e), .. } if e.starts_with("follow refused") => break,
                        Msg::Result { .. } => {
                            let _ = std::fs::remove_file(&pending);
                            let _ = std::fs::remove_file(&seq);
                            break;
                        }
                        _ => {}
                    }
                }
            }
            drop((rx, follow));
            c.unsubscribe(&op);
        });
    }

    /// Cancels `op` durably: it stays pending until the worker reports the op ended, and goes
    /// out now over a live connection, else on every connect until then. Never waits.
    fn cancel_or_defer(&self, op: &str) -> Result<()> {
        // A stop or a stale op ends its MCP grant at once, before the worker even hears.
        self.relay.revoke(op);
        ensure!(super::ops::valid_id(op), "invalid op id {op:?}");
        std::fs::create_dir_all(self.pending_dir())?;
        std::fs::write(self.pending_dir().join(op), "")?;
        if let Some(c) = self.live_conn() {
            self.spawn_cancel(&c, op);
        }
        Ok(())
    }

    fn seq_file(&self, id: &str) -> PathBuf {
        self.root.join("data/workers/ops").join(format!("{id}.seq"))
    }

    fn load_state(&self, id: &str) -> Result<OpState> {
        let p = self.seq_file(id);
        match std::fs::read_to_string(&p) {
            Ok(s) => serde_json::from_str(&s).with_context(|| p.display().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OpState::default()),
            Err(e) => Err(anyhow::Error::new(e).context(p.display().to_string())),
        }
    }

    fn save_state(&self, id: &str, st: &OpState) -> Result<()> {
        let p = self.seq_file(id);
        std::fs::create_dir_all(p.parent().unwrap_or(&self.root))?;
        super::ops::write_atomic(&p, &serde_json::to_string(st)?).with_context(|| p.display().to_string())
    }

    fn clear_seq(&self, id: &str) {
        if let Err(e) = self.remove_seq(id) {
            eprintln!("worker {}: {e:#}", self.name);
        }
    }

    fn remove_seq(&self, id: &str) -> Result<()> {
        match std::fs::remove_file(self.seq_file(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::new(e).context(self.seq_file(id).display().to_string())),
            _ => Ok(()),
        }
    }

    fn verdict(&self, v: Verdict) -> Result<Value> {
        match v {
            Verdict::Ok(v) => Ok(v),
            Verdict::Err(e) => Err(remote_error(&self.name, &e)),
        }
    }

    /// One attempt on `conn`: the worker's verdict, `Ok(None)` when the connection died
    /// first, the daemon's refusal (`updating:`, `forbidden:`: never a verdict, spec §6.5), or
    /// an error of this side's own (the op still runs then).
    #[allow(clippy::too_many_arguments)]
    async fn call_on(&self, conn: &Arc<Conn>, id: &str, op: &str, args: &Value, gate: &mut SeqGate, mut state: Option<&mut OpState>,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<Option<u64>> + Send)) -> Result<Option<Verdict>> {
        let from_seq = gate.next;
        let verdict = conn.op_once(&self.name, id, op, args, from_seq, &mut |conn, seq, data| {
            if gate.accept(seq)? {
                let offset = on_event(conn, data)?;
                if let Some(st) = state.as_deref_mut() {
                    st.next = gate.next;
                    if offset.is_some() {
                        st.offset = offset;
                    }
                    self.save_state(id, st)?;
                }
            }
            Ok(())
        }).await?;
        Ok(verdict.map(|v| match v {
            Ok(v) => Verdict::Ok(v),
            Err(e) => Verdict::Err(e),
        }))
    }

    /// `call`, with `keep` storing the result until `ack` (agent jobs, which are resumed).
    async fn call_inner(&self, id: &str, op: &str, args: &Value, keep: bool,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<Option<u64>> + Send)) -> Result<Value> {
        let mut state = self.load_state(id)?;
        if let Some(v) = state.result.take() {
            return self.inline(self.verdict(v)?).await;
        }
        let mut gate = SeqGate::new(state.next);
        let mut guard = CancelGuard { exec: self, id, armed: true };
        loop {
            let conn = match self.conn().await {
                Ok(c) => c,
                Err(e) => {
                    // Lost or mismatched, not a verdict: the op may still run, so keep its seq.
                    guard.armed = false;
                    return Err(e);
                }
            };
            // An error here is this side's: the guard cancels the op on the worker. A refusal
            // is returned as it is, on the same connection: no cancel, no kill, no retry.
            let r = self.call_on(&conn, id, op, args, &mut gate, Some(&mut state), on_event).await;
            if r.as_ref().is_err_and(refused) {
                guard.armed = false;
            }
            match r? {
                Some(v) => {
                    guard.armed = false;
                    if keep {
                        state.result = Some(v.clone());
                        self.save_state(id, &state)?;
                        // A confirmed finish or failure ends the op's MCP grant now (run host spec
                        // §6.2), not at the `ack`: the stored result covers a crash before then.
                        self.relay.revoke(id);
                    } else {
                        self.clear_seq(id);
                    }
                    return self.inline(self.verdict(v)?).await;
                }
                None => {
                    conn.kill();
                    tokio::time::sleep(self.timing.base).await; // then resume on a new connection
                }
            }
        }
    }

    /// Starts op `op` as `id` (a no-op if the worker knows it) and follows it to its result,
    /// across reconnects. `on_event` sees each event once, in seq order (spec §4.3).
    pub async fn call(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        self.call_inner(id, op, args, false, &mut |c, v| on_event(c, v).map(|()| None)).await
    }

    /// `dat worker check`'s MCP row (run host spec §6.2): a probe on the worker, through its
    /// forwarder, this connection and the relay, to this laptop's gateway, under grant `m`.
    pub async fn mcp_probe(&self, server: &str, m: &crate::runner::McpJob) -> Result<usize> {
        let grant = m.grant.as_deref().context("a probe needs a worker grant")?;
        let op = runner::random_key()?;
        self.relay.register(&op, grant)?;
        let args = json!({"mcp": crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() },
            "server": server});
        // Never resumed: a dropped probe cancels its worker op.
        let res = self.call_once(&op, "mcp_probe", &args, |_, _| Ok(())).await;
        self.relay.revoke(&op);
        Ok(res?["tools"].as_u64().unwrap_or(0) as usize)
    }

    /// Like `call`, on one connection only: ops whose tunnels die with their connection are
    /// never resumed. A dropped connection or caller cancels the op.
    pub async fn call_once(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let mut guard = CancelGuard { exec: self, id, armed: true };
        let conn = match self.conn().await {
            Ok(c) => c,
            Err(e) => {
                guard.armed = false;
                return Err(e);
            }
        };
        let mut gate = SeqGate::new(0);
        let r = self.call_on(&conn, id, op, args, &mut gate, None, &mut |c, v| on_event(c, v).map(|()| None)).await;
        if r.as_ref().is_err_and(refused) {
            guard.armed = false;
        }
        match r? {
            Some(v) => {
                guard.armed = false;
                self.inline(self.verdict(v)?).await
            }
            None => {
                conn.kill();
                Err(Transient(format!("worker {}: the connection dropped during {op}", self.name)).into())
            }
        }
    }

    /// `v`, or the value a `{"$blob": …}` result stands for, fetched and checked.
    async fn inline(&self, v: Value) -> Result<Value> {
        match proto::as_blob_result(&v) {
            None => Ok(v),
            Some(r) => Ok(serde_json::from_slice(&self.get_blob(&r).await?)?),
        }
    }

    /// Uploads `data` as a new blob (three attempts, each a new blob id); its ref.
    pub async fn put_blob(&self, data: Arc<Vec<u8>>) -> Result<proto::BlobRef> {
        ensure!(data.len() as u64 <= proto::BLOB_MAX, "worker {}: {} bytes is over the 256 MiB blob limit", self.name, data.len());
        let mut last = None;
        for _ in 0..3 {
            let conn = self.conn().await?;
            match conn.upload_blob(&self.name, data.clone()).await {
                Ok(Some(r)) => return Ok(r),
                Ok(None) => {
                    conn.kill();
                    last = Some(anyhow::anyhow!("worker {}: the connection dropped during blob_put", self.name));
                }
                Err(e) if e.downcast_ref::<Transient>().is_some() => last = Some(anyhow::anyhow!("worker {}: {e:#}", self.name)),
                // The daemon's refusal (`updating:`, `repair:`, `forbidden:`), as it is: the caller retags it.
                Err(e) if refused(&e) => return Err(e),
                // A refusal (size, digest, slots): another attempt can't help.
                Err(e) => return Err(remote_error(&self.name, &format!("{e:#}"))),
            }
            eprintln!("worker {}: uploading a blob failed, retrying: {:#}", self.name, last.as_ref().expect("set above"));
        }
        Err(last.expect("three attempts").context(format!("worker {}: uploading a blob failed three times", self.name)))
    }

    /// A stored result blob, through a tunnel named by a new op; size and digest checked.
    pub async fn get_blob(&self, r: &proto::BlobRef) -> Result<Vec<u8>> {
        r.check()?;
        let mut last = None;
        for _ in 0..3 {
            let conn = self.conn().await?;
            match conn.download_blob(&self.name, json!({"op": r.id}), r).await {
                Ok(Some(b)) => return Ok(b),
                Ok(None) => {
                    conn.kill();
                    last = Some(anyhow::anyhow!("worker {}: the connection dropped during blob_get", self.name));
                }
                Err(e) if e.downcast_ref::<Transient>().is_some() => last = Some(anyhow::anyhow!("worker {}: {e:#}", self.name)),
                // The daemon's refusal (a drain's `updating:`): a wait naming this `blob_get`, as it is.
                Err(e) if refused(&e) => return Err(e),
                Err(e) => return Err(remote_error(&self.name, &format!("{e:#}"))),
            }
        }
        Err(last.expect("three attempts"))
    }

    async fn simple<T: DeserializeOwned>(&self, op: &str, args: Value) -> Result<T> {
        let id = runner::random_key()?;
        let v = self.call(&id, op, &args, |_, _| Ok(())).await?;
        serde_json::from_value(v).with_context(|| format!("worker {}: {op} reply", self.name))
    }

    /// Follows agent op `op` (new or known) into job `job`'s transcript on this machine. Its
    /// result stays in the op's seq file until `ack`: a restart before the caller stored it
    /// gets it again without asking the worker. Its box shell's events go to `sink`.
    /// `big_input`, a new job's input over `BLOB_INLINE_MAX`, goes up as `input_blob` only once
    /// a job slot is held: a job queued here never leaves an unclaimed blob for the worker's
    /// hourly sweep (spec §4).
    #[allow(clippy::too_many_arguments)]
    async fn follow_job(&self, op: &str, job: &str, mut args: Value, big_input: Option<Vec<u8>>, on_line: LineSink<'_>,
        sink: &crate::stack::Sink, unstarted: Option<&UnstartedMcp<'_>>) -> Result<Outcome> {
        let mut state = self.load_state(op)?;
        if let Some(v) = state.result.take() {
            // A restart came between storing this verdict and revoking: its grant goes now.
            self.relay.revoke(op);
            return Ok(serde_json::from_value(self.inline(self.verdict(v)?).await?)?);
        }
        let _slot = self.jobs.acquire().await?;
        if let Some(input) = big_input {
            // The job starts only with a complete, checked input. A retry before launch uploads
            // again (a new op); a resume after launch never does (the op is known).
            // A drain's refusal here names `op`, which was never created either (spec §6.5).
            args["input_blob"] = serde_json::to_value(self.put_blob(Arc::new(input)).await.map_err(|e| retag(e, op))?)?;
        }
        let dir = self.root.join("data/jobs").join(job);
        std::fs::create_dir_all(&dir)?;
        let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stream.jsonl"))?;
        let len = transcript.metadata()?.len();
        match state.offset {
            Some(off) if len > off => transcript.set_len(off)?, // a line written but never recorded
            Some(_) => {}
            None => {
                state.offset = Some(len);
                self.save_state(op, &state)?;
            }
        }
        // From here `call_inner`'s `CancelGuard` (and so `cancel_or_defer`) owns the op's end.
        if let Some(u) = unstarted {
            u.disarm();
        }
        let out = self.call_inner(op, "agent_job", &args, true, &mut |_, data| {
            use std::io::Write;
            if data.get("mcp").is_some_and(|v| v == "started") {
                self.relay.started(op);
                return Ok(None);
            }
            if let Some(lost) = data.get("refs_missing").and_then(Value::as_array) {
                // The worker lost these `/refs` copies: the next sync sends them again.
                let mut sent = self.refs_sent.lock().unwrap();
                for name in lost.iter().filter_map(Value::as_str) {
                    sent.remove(name);
                }
                return Ok(None);
            }
            if data.get("box").is_some() {
                forward_box(sink, data);
                return Ok(None);
            }
            let line = one_line(data["line"].as_str().unwrap_or_default());
            writeln!(transcript, "{line}")?;
            transcript.sync_data()?;
            on_line(&line, &parse_line(&line));
            Ok(Some(transcript.metadata()?.len()))
        }).await?;
        Ok(serde_json::from_value(out)?)
    }

    /// An outcome or an error after which the run forgets agent op `op` (`forgets`: a settled
    /// error, or the daemon's refusal of `op`'s own start, so no op was created) ends its MCP
    /// grant first (run host spec §6.2): after that, no recorded op would lead a restarted
    /// serve to it. A lost worker's error, or a wait on another op, keeps it: the op runs on.
    fn revoke_if_settled(&self, op: &str, out: &Result<Outcome>) {
        if out.as_ref().err().is_none_or(|e| super::forgets(Some(op), e)) {
            self.relay.revoke(op);
        }
    }

    /// Runs `git fetch` in the laptop's source through a tunnel to the worker's upload-pack of
    /// the run branch. One connection: a tunnel never resumes.
    pub(crate) async fn fetch_via(&self, spec: &FetchSpec, refspecs: &[String]) -> Result<()> {
        crate::git::check_branch(&spec.branch)?;
        let tmp = tempfile::Builder::new().prefix("dat-tunnel-").tempdir()?;
        let sock = tmp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&sock)?;
        let id = runner::random_key()?;
        let url = tunnel::ext_url(&tunnel::pipe_argv(&self.pipe_exe, &sock, &id));
        let fetch = tunnel::fetch(&spec.source, &url, refspecs, None);
        let serve = self.serve_fetch_back(listener, &id, spec);
        tokio::pin!(fetch, serve);
        // A git that fails first drops `serve`: its tunnel closes and its op is cancelled.
        // A `serve` that fails first closes the git-pipe's socket, and git fails soon after.
        let mut fetched = None;
        let served = tokio::select! {
            s = &mut serve => s,
            f = &mut fetch => {
                f?;
                fetched = Some(Ok(()));
                (&mut serve).await
            }
        };
        let fetched = match fetched {
            Some(f) => f,
            None => fetch.await,
        };
        served?;
        fetched
    }

    /// The laptop's end of one fetch-back tunnel: the git-pipe git started on `listener`, and
    /// the worker's `upload_pack` op (tunnel id = op id) to its result.
    async fn serve_fetch_back(&self, listener: tokio::net::UnixListener, id: &str, spec: &FetchSpec) -> Result<()> {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept()).await
            .map_err(|_| anyhow::anyhow!("git did not start the git-pipe"))??;
        drop(listener);
        let (r, w) = stream.into_split();
        let mut r = BufReader::new(r);
        let header = match tokio::time::timeout(Duration::from_secs(30), proto::read_line_capped(&mut r, LINE_MAX)).await
            .map_err(|_| anyhow::anyhow!("git-pipe: no header"))?? {
            Line::Text(l) => l,
            other => bail!("git-pipe: no header ({other:?})"),
        };
        let Msg::Pipe { id: got, git_protocol } = proto::decode(&header)? else { bail!("git-pipe: unexpected header {header:?}") };
        ensure!(got == id, "git-pipe for tunnel {got:?}, expected {id}");
        let conn = self.conn().await?;
        let Ok(_follow) = conn.follows.acquire().await else { bail!("lost the worker connection during fetch-back") };
        let (tx, rx) = mpsc::channel(TUNNEL_CAP);
        conn.tunnels.lock().unwrap().insert(id.to_string(), tx);
        // Not one of `local`'s tasks: it delivers what the worker sent after the op's result.
        tokio::spawn(tunnel::pump_in(rx, w));
        let mut local = LocalTunnel { conn: conn.clone(), id: id.to_string(), tasks: vec![] };
        let mut sub = conn.subscribe(id);
        // Armed before the start goes out: the op may run even if no `started` comes back.
        let mut cancel = CancelGuard { exec: self, id, armed: true };
        let args = json!({"repo": spec.repo, "branch": spec.branch, "git_protocol": git_protocol});
        let started = conn.start_op(id, "upload_pack", &args).await.context("lost the worker connection")?;
        if let Msg::Started { status, .. } = &started {
            if let Some(refused) = start_refused(&self.name, id, status) {
                cancel.armed = false;
                return Err(refused);
            }
            if let Some(e) = status.strip_prefix("error: ") {
                cancel.armed = false;
                bail!("worker {}: upload_pack: {e}", self.name);
            }
        }
        local.tasks.push(tokio::spawn(tunnel::pump_out(id.to_string(), r, conn.sender())).abort_handle());
        ensure!(conn.send(Msg::Follow { id: id.to_string(), from_seq: 0 }).await, "lost the worker connection during fetch-back");
        loop {
            match sub.recv().await {
                Some(Msg::Result { err: Some(e), .. }) if e.starts_with("follow refused") => bail!("worker {}: {e}", self.name),
                Some(Msg::Result { err: Some(e), .. }) => {
                    cancel.armed = false;
                    return Err(result_forbidden(&self.name, &e).unwrap_or_else(|| remote_error(&self.name, &e)));
                }
                Some(Msg::Result { .. }) => {
                    cancel.armed = false;
                    return Ok(());
                }
                Some(Msg::Event { data, .. }) if data.get("tunnel_error").is_some() => {
                    bail!("worker {}: tunnel failed: {}", self.name, data["tunnel_error"]["error"].as_str().unwrap_or_default())
                }
                Some(_) => {}
                None => bail!("worker {}: lost the connection during fetch-back", self.name),
            }
        }
    }

    /// A worker on protocol 4 would drop `GateSpec.peers` unseen and run without them, so
    /// nothing with peers goes to one. Task 17 removes this when `proto::VERSION` becomes 6.
    fn refuse_peers(&self, peers: usize) -> Result<()> {
        #[cfg(test)]
        if self.peers_ok.load(Ordering::SeqCst) {
            return Ok(());
        }
        ensure!(peers == 0 || proto::VERSION >= 6, "{} (needs worker protocol 6)", crate::executor::PEERS_HERE_ONLY);
        Ok(())
    }

    /// Tests: lets peers through the protocol check, to drive the daemon's own ops.
    #[cfg(test)]
    pub fn allow_peers(&self) {
        self.peers_ok.store(true, Ordering::SeqCst);
    }

    /// `files:` contents to the worker as chunks of one `box_files` op (spec §6.1); the op's
    /// arguments carry only names and sizes. Chunks never resume: a dropped connection is a
    /// new attempt, as with code sync.
    pub(crate) async fn ship_files(&self, key: &str, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        self.ship_files_of(key, None, manifest, data).await
    }

    /// `ship_files` of a peer's files: staged in the peer's own dir.
    pub(crate) async fn ship_peer_files(&self, key: &str, repo: &str, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        self.ship_files_of(key, Some(repo), manifest, data).await
    }

    /// Ships the `files:` a gate names, the primary's and each peer's, and makes `gate` name
    /// the manifests of the bytes shipped (each file is read once).
    async fn ship_gate_files(&self, gate: &mut GateSpec) -> Result<()> {
        if !gate.files.is_empty() {
            let (manifest, data) = super::files::read_for_shipping(&gate.files)?;
            self.ship_files(&gate.key, &manifest, Arc::new(data)).await?;
            gate.files = manifest;
        }
        for p in gate.peers.iter_mut().filter(|p| !p.files.is_empty()) {
            let (manifest, data) = super::files::read_for_shipping(&p.files)?;
            self.ship_peer_files(&gate.key, &p.repo_name, &manifest, Arc::new(data)).await?;
            p.files = manifest;
        }
        Ok(())
    }

    async fn ship_files_of(&self, key: &str, repo: Option<&str>, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        let mut args = json!({"key": key, "files": manifest});
        if let Some(repo) = repo {
            args["repo"] = json!(repo);
        }
        let mut last = None;
        for _ in 0..3 {
            let op = runner::random_key()?;
            // The attempt's chunk sender: it stops with its attempt, however that ends.
            let mut sender = AbortOnDrop(None);
            let r = self.call_once(&op, "box_files", &args, |conn, ev| {
                if let Some(e) = ev.get("tunnel_error") {
                    let why = e["error"].as_str().unwrap_or_default();
                    return Err(Transient(format!("worker {}: the files tunnel failed: {why}", self.name)).into());
                }
                if ev["files"] == "send" {
                    ensure!(sender.0.is_none(), "worker {}: asked for the files twice", self.name);
                    let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                    sender.0 = Some(tokio::spawn(async move {
                        let mut seq = 0;
                        for piece in data.chunks(FILES_CHUNK) {
                            if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                                return;
                            }
                            seq += 1;
                        }
                        let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                    }).abort_handle());
                }
                Ok(())
            }).await;
            drop(sender);
            match r {
                Ok(_) => return Ok(()),
                // A refusal (caps, names, the key) or a lost worker: another attempt can't help.
                Err(e) if e.downcast_ref::<Transient>().is_none() => return Err(e),
                Err(e) => {
                    eprintln!("worker {}: shipping files failed, retrying: {e:#}", self.name);
                    last = Some(e);
                }
            }
        }
        Err(last.expect("three attempts").context(format!("worker {}: shipping `files:` failed three times", self.name)))
    }

    /// The run branch into `refs/dat-incoming/<key>`; after the connectivity check it becomes
    /// `refs/dat/run/<key>` (spec §11a). The refspec is ours, so the worker can't move any other
    /// ref here, and the incoming ref goes on every path out.
    async fn fetch_once(&self, spec: &FetchSpec) -> Result<String> {
        let incoming = format!("refs/dat-incoming/{}", spec.key);
        let _incoming = DeleteRef(&spec.source, incoming.clone());
        let _ = crate::git::delete_ref(&spec.source, &incoming); // a crashed attempt's
        let refspecs = [format!("+refs/heads/{}:{incoming}", spec.branch)];
        self.fetch_via(spec, &refspecs).await?;
        let sha = crate::git::rev_parse(&spec.source, &format!("{incoming}^{{commit}}"))?;
        ensure!(crate::git::valid_sha(&sha), "fetch-back: {sha:?} is not a commit id");
        crate::git::fsck_connectivity(&spec.source, &sha)?;
        crate::git::update_ref(&spec.source, &format!("refs/dat/run/{}", spec.key), &sha)?;
        Ok(sha)
    }
}

/// A connection or tunnel that broke during a `call_once` op: the op never got its verdict, and
/// a new attempt (a new op) may succeed.
#[derive(Debug)]
pub(crate) struct Transient(pub String);

impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Transient {}

/// Aborts a task when dropped.
struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            t.abort();
        }
    }
}

/// Forgets an op's grant record when its job never reached the worker (dropped while queued,
/// or failed before Start). No grant file is live by then; this removes the bound record.
struct UnstartedMcp<'a> {
    relay: &'a mcp_relay::Relay,
    op: &'a str,
    armed: AtomicBool,
}

impl UnstartedMcp<'_> {
    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for UnstartedMcp<'_> {
    fn drop(&mut self) {
        if self.armed.load(Ordering::SeqCst) {
            self.relay.revoke(self.op);
        }
    }
}

/// A worker's box event, as a laptop event row: only a kind stack emits, since the row's
/// kind is the worker's to choose (a forged `job_finished` would count as spend).
fn forward_box(sink: &crate::stack::Sink, data: &Value) {
    match data["box"].as_str() {
        Some(kind) if crate::stack::SINK_KINDS.contains(&kind) => sink(kind, data["data"].clone()),
        Some(kind) => eprintln!("worker box event of unknown kind {:?} dropped", kind.chars().take(64).collect::<String>()),
        None => {}
    }
}

/// One tunnel's local end on this machine. Dropped, it closes the tunnel and stops its
/// tasks (and so the process they hold: upload-pack, or the git-pipe's socket).
struct LocalTunnel {
    conn: Arc<Conn>,
    id: String,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for LocalTunnel {
    fn drop(&mut self) {
        self.tasks.iter().for_each(tokio::task::AbortHandle::abort);
        self.conn.close_tunnel(&self.id);
        self.conn.unsubscribe(&self.id);
    }
}

/// Serves one tunnel of a worker's fetch from this machine: upload-pack on `git_dir`, showing
/// only the refs under `show`, in protocol v0 whatever the worker asks for.
fn serve_upload_pack(conn: &Arc<Conn>, id: &str, git_dir: &Path, show: &str) -> Result<LocalTunnel> {
    ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
    let mut child = tunnel::upload_pack_cmd(git_dir, show).spawn().context("git upload-pack")?;
    let (tx, rx) = mpsc::channel(TUNNEL_CAP);
    {
        let mut tunnels = conn.tunnels.lock().unwrap();
        ensure!(!tunnels.contains_key(id), "tunnel {id} is open already");
        tunnels.insert(id.to_string(), tx);
    }
    let mut local = LocalTunnel { conn: conn.clone(), id: id.to_string(), tasks: vec![] };
    let stdin = child.stdin.take().context("upload-pack stdin")?;
    let stdout = child.stdout.take().context("upload-pack stdout")?;
    local.tasks.push(tokio::spawn(tunnel::pump_in(rx, stdin)).abort_handle());
    let (c, tid) = (conn.clone(), id.to_string());
    // Owns the child: aborting it kills upload-pack (`kill_on_drop`).
    local.tasks.push(tokio::spawn(async move {
        tunnel::pump_out(tid, stdout, c.sender()).await;
        let _ = child.wait().await;
    }).abort_handle());
    Ok(local)
}

/// Deletes a ref of the laptop's checkout when dropped.
struct DeleteRef<'a>(&'a Path, String);

impl Drop for DeleteRef<'_> {
    fn drop(&mut self) {
        let _ = crate::git::delete_ref(self.0, &self.1);
    }
}

impl Executor for RemoteExecutor {
    fn worker(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let _refs_turn = match &spec.branches {
                None => None,
                Some(b) => {
                    let lock = self.refs_turns.lock().unwrap().entry(spec.repo.clone()).or_default().clone();
                    let turn = lock.lock_owned().await;
                    if self.refs_sent.lock().unwrap().get(&spec.repo).is_some_and(|(sb, se)| sb == b && *se == spec.extra) {
                        return Ok(());
                    }
                    // Unknown until this sync ends: one that fails may still have landed.
                    self.refs_sent.lock().unwrap().remove(&spec.repo);
                    Some(turn)
                }
            };
            for w in &spec.wants {
                ensure!(crate::git::valid_sha(w), "{w:?} is not a commit id");
            }
            let git_dir = crate::git::common_dir(&spec.source)?;
            let mut last = None;
            let mut stale: Option<String> = None;
            // A dropped transfer is retried as a new op: git discards partial packs (spec §5)
            // and a tunnel never outlives its connection.
            for _ in 0..3 {
                if let Some(old) = stale.take() {
                    let _ = self.cancel(&old).await;
                }
                let op = runner::random_key()?;
                let mut attempt = spec.clone();
                attempt.export = runner::random_key()?;
                // Made before the refs: they go however this attempt ends.
                let _exports = tunnel::Unexport::new(&git_dir, &attempt.export);
                tunnel::export(&git_dir, &attempt.export, &attempt.wants)?;
                let show = format!("refs/dat-export/{}/", attempt.export);
                let args = serde_json::to_value(&attempt)?;
                let mut served: Option<LocalTunnel> = None;
                let r = self.call_once(&op, "sync_code", &args, |conn, data| {
                    if let Some(t) = data.get("tunnel") {
                        // The daemon's pipe ids are good once: one tunnel per attempt.
                        ensure!(served.is_none(), "worker {}: a second tunnel in one code sync", self.name);
                        served = Some(serve_upload_pack(conn, t["id"].as_str().unwrap_or_default(), &git_dir, &show)?);
                    }
                    if let Some(e) = data.get("tunnel_error") {
                        bail!("worker {}: tunnel failed: {}", self.name, e["error"].as_str().unwrap_or_default());
                    }
                    Ok(())
                }).await;
                drop(served); // upload-pack goes before its exports
                match r {
                    Ok(_) => {
                        if let Some(b) = &spec.branches {
                            self.refs_sent.lock().unwrap().insert(spec.repo.clone(), (b.clone(), spec.extra.clone()));
                        }
                        return Ok(());
                    }
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: code sync failed, retrying: {e:#}", self.name);
                        stale = Some(op);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: code sync failed three times", self.name)))
        })
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            crate::git::check_branch(&spec.branch)?;
            crate::stack::check_key(&spec.key)?;
            let mut last = None;
            for _ in 0..3 {
                match self.fetch_once(spec).await {
                    Ok(sha) => return Ok(Some(sha)),
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: fetch-back failed, retrying: {e:#}", self.name);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: fetch-back failed three times", self.name)))
        })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { self.simple("prepare_worktree", serde_json::to_value(spec)?).await })
    }

    fn prepare_peer_worktrees<'a>(&'a self, spec: &'a crate::executor::PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        Box::pin(async move {
            self.refuse_peers(spec.peers.len())?;
            self.simple("prepare_peer_worktrees", serde_json::to_value(spec)?).await
        })
    }

    /// The peer's files first (its code is on the worker already: the flow synced it), then the
    /// worker stops its box if it runs, moves the checkout and rebuilds a ready box.
    fn refresh_peer<'a>(&'a self, spec: &'a GateSpec, repo: &'a str, sha: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.refuse_peers(spec.peers.len())?;
            let mut spec = spec.clone();
            self.ship_gate_files(&mut spec).await?;
            let id = runner::random_key()?;
            self.call(&id, "refresh_peer", &json!({"spec": spec, "repo": repo, "sha": sha}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await.map(drop)
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("restart", json!({"wt": wt, "branch": branch, "base": base})).await.map(drop) })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("forget", json!({"key": key})).await.map(drop) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            runner::job_dir(&self.root, &spec.id, &spec.input)?;
            let mut spec = spec;
            // The box a shell call makes takes the `files:` staged by then: they go first, as
            // for a gate, and the shell's gate names the manifest of the bytes shipped.
            if let Some(shell) = spec.shell.as_mut() {
                self.refuse_peers(shell.gate.peers.len())?;
                // Before `op`'s start: a drain's refusal names `op` (never created either).
                self.ship_gate_files(&mut shell.gate).await.map_err(|e| retag(e, op))?;
            }
            let input = serde_json::to_vec(&spec.input)?;
            let big_input = (input.len() > proto::BLOB_INLINE_MAX).then(|| {
                spec.input = Value::Null;
                input
            });
            let mut unstarted = None;
            if let Some(m) = spec.mcp.as_ref() {
                let grant = m.grant.as_deref().with_context(|| format!("worker {}: an MCP job without a laptop grant record", self.name))?;
                // Bound and answered before Start: the op may call as soon as its container runs.
                self.relay.register(op, grant)?;
                // Until the job is on the worker, nothing else would revoke this: a stop while it waits
                // for a job slot never reaches `cancel_or_defer`. `follow_job` disarms it once
                // `call_inner` (and its `CancelGuard`) owns the op.
                unstarted = Some(UnstartedMcp { relay: &self.relay, op, armed: AtomicBool::new(true) });
                spec.worker_mcp = Some(crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() });
            }
            let args = serde_json::to_value(&spec)?;
            let out = self.follow_job(op, &spec.id, args, big_input, on_line, &sink, unstarted.as_ref()).await;
            self.revoke_if_settled(op, &out);
            out.map_err(|e| glob_refused(e, spec.agent.workspace.has_glob(), &self.name))
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        // A known id is never started twice, so no arguments (and no token) are needed.
        Box::pin(async move {
            let out = self.follow_job(op, job, Value::Null, None, on_line, &sink, None).await;
            self.revoke_if_settled(op, &out);
            out
        })
    }

    fn ack(&self, op: &str) -> Result<()> {
        self.relay.revoke(op);
        self.remove_seq(op)
    }

    fn mcp_restore(&self, op: &str, grant: &str) -> Result<()> {
        self.relay.register(op, grant)
    }

    /// Returns at once: without a live connection the cancel goes out on the next one.
    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.cancel_or_defer(op) })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            self.refuse_peers(spec.peers.len())?;
            // Read once: the manifest the gate names is that of the bytes shipped.
            let mut spec = spec.clone();
            self.ship_gate_files(&mut spec).await?;
            let id = runner::random_key()?;
            let v = self.call(&id, "gate", &json!({"spec": spec, "kind": kind}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await?;
            Ok(serde_json::from_value(v)?)
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move { self.simple("git", json!({"wt": wt, "op": op})).await })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = runner::random_key()?;
            self.call(&id, "sweep", &json!({"key": key}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await.map(drop)
        })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("teardown", json!({"key": key})).await.map(drop) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { self.simple("reap", json!({"keep": keep})).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::{self, socket_path};
    use crate::worker::testing::{fake_job, files_under, FakeExecutor};
    use dat_core::stream::Signal;
    use tokio::io::AsyncBufReadExt;
    use super::proto::McpCall;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    /// An older worker's parse failure of a glob job says what to do; other failures, and the
    /// same text for a job without globs, pass unchanged.
    #[test]
    fn a_glob_job_refused_by_an_older_worker_says_update_it() {
        let e = glob_refused(remote_error("desk", "bad agent_job args"), true, "desk");
        let s = format!("{e:#}");
        assert!(s.starts_with("this job's repository uses a glob layout; worker desk runs an older dat") && s.contains("`dat worker setup desk`")
            && s.ends_with("worker desk: bad agent_job args"), "{s}");
        assert!(crate::worker::settled_err(&e) && !crate::worker::escalates(&e), "still a verdict about the op, as before");
        assert_eq!(format!("{:#}", glob_refused(remote_error("desk", "bad agent_job args"), false, "desk")), "worker desk: bad agent_job args");
        assert_eq!(format!("{:#}", glob_refused(remote_error("desk", "boom"), true, "desk")), "worker desk: boom");
    }

    fn fast() -> Timing {
        Timing { base: Duration::from_millis(50), max: Duration::from_millis(200), give_up: Duration::from_secs(10) }
    }

    #[test]
    fn a_worker_can_only_send_box_event_kinds_stack_emits() {
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| s.lock().unwrap().push((kind.to_string(), data)));
        for kind in ["box_up", "job_finished", "box_failed", "", "box_down2"] {
            forward_box(&sink, &json!({"box": kind, "data": {"k": kind}}));
        }
        forward_box(&sink, &json!({"line": "x"}));
        let kinds: Vec<String> = seen.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(kinds, ["box_up", "box_failed"]);
        assert_eq!(seen.lock().unwrap()[1].1, json!({"k": "box_failed"}));
    }

    async fn pair() -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor) {
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        (laptop, worker, d, r)
    }

    fn lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("l{i}")).collect()
    }

    fn job(lines: &[String], gap_ms: u64) -> JobSpec {
        fake_job(&lines.iter().map(String::as_str).collect::<Vec<_>>(), gap_ms)
    }

    /// The op's status on the worker, once it is `want` (or after 5 s).
    async fn status_becomes(d: &daemon::Handle, id: &str, want: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let s = d.daemon.ops.status(id).unwrap().map(|s| s.as_str().to_string()).unwrap_or_default();
            if s == want || Instant::now() > deadline {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn set(images: &[&str]) -> std::collections::BTreeSet<String> {
        images.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn a_worker_whose_images_are_not_this_laptops_is_not_ready() {
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let docker = crate::worker::testing::labelled_docker(bin.path());
        let _d = daemon::spawn_reporting(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into(), &docker).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        let base = set(&["dat/agent-base", "dat/proxy"]);
        let ready = |needed: std::collections::BTreeSet<String>| {
            let r = &r;
            async move { r.images_ready(Duration::from_secs(5), &needed).await.unwrap() }
        };
        assert_eq!(ready(base.clone()).await, None, "no images/ here: nothing to judge");
        crate::worker::testing::laptop_with_images(laptop.path());
        let mut labels = crate::worker::stale::expected(laptop.path(), "w");
        labels.insert("dat/agent-base".into(), "0123456789abcdef".into());
        labels.remove("dat/egress");
        crate::worker::testing::set_labels(bin.path(), &labels);
        let why = ready(base.clone()).await.expect("stale");
        assert_eq!(why, "images out of date on w (dat/agent-base) — run `dat worker setup w`", "dat/egress isn't needed");
        assert_eq!(ready(set(&["dat/egress"])).await.as_deref(), Some("images out of date on w (dat/egress) — run `dat worker setup w`"));
        assert_eq!(ready(set(&["dat/box"])).await, None);
        let all = set(crate::worker::status::SETUP_IMAGES);
        assert_eq!(crate::worker::stale::load(laptop.path(), "w", &all, false).as_deref(),
            Some("images out of date on w (dat/egress, dat/agent-base) — run `dat worker setup w`"), "the whole list is kept for `dat hosts`");
        // Setup rebuilt them: the answer stands for a while, then the worker is asked again.
        crate::worker::testing::set_labels(bin.path(), &crate::worker::stale::expected(laptop.path(), "w"));
        assert_eq!(ready(base.clone()).await.as_deref(), Some(why.as_str()));
        tokio::time::sleep(IMAGES_FRESH).await;
        assert_eq!(ready(base.clone()).await, None);
        assert_eq!(crate::worker::stale::load(laptop.path(), "w", &all, false), None);
    }

    #[tokio::test]
    async fn a_worker_without_docker_is_unknown_and_its_verdict_stays() {
        let (laptop, _worker, _d, r) = pair().await; // the test daemon has no Docker
        crate::worker::testing::laptop_with_images(laptop.path());
        crate::worker::stale::save(laptop.path(), "w", &["dat/agent-base".into()]);
        let why = r.images_ready(Duration::from_secs(5), &set(&["dat/agent-base"])).await.unwrap();
        assert_eq!(why.as_deref(), Some("couldn't check the images on w: its Docker isn't answering"));
        assert!(crate::worker::stale::load(laptop.path(), "w", &set(&["dat/agent-base"]), false).is_some(), "not saved over");
    }

    /// A worker that answers the handshake, then each status ask with the next of `answers`
    /// (`None`: refused as busy).
    async fn status_worker(dir: &Path, answers: Vec<Option<Value>>) -> PathBuf {
        let sock = dir.join("status.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let answers = Arc::new(Mutex::new(std::collections::VecDeque::from(answers)));
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let answers = answers.clone();
                tokio::spawn(async move {
                    let (r, mut w) = s.into_split();
                    let mut lines = BufReader::new(r).lines();
                    while let Ok(Some(l)) = lines.next_line().await {
                        let reply = match proto::decode(&l) {
                            Ok(Msg::Hello { .. }) => Msg::Ok(json!({"version": proto::VERSION, "worker": "s"})),
                            Ok(Msg::Status(a)) => {
                                let id = a["id"].as_u64().unwrap();
                                match answers.lock().unwrap().pop_front().flatten() {
                                    Some(mut c) => {
                                        c["id"] = json!(id);
                                        Msg::Capacity(c)
                                    }
                                    None => Msg::Capacity(json!({"id": id, "error": "status: two answers are being prepared already; ask again"})),
                                }
                            }
                            Ok(Msg::Ping(n)) => Msg::Pong(n),
                            _ => continue,
                        };
                        if proto::write_msg(&mut w, &reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        sock
    }

    #[tokio::test]
    async fn a_busy_worker_is_asked_again_and_else_its_last_answer_stands() {
        let tmp = tempfile::tempdir().unwrap();
        crate::worker::testing::laptop_with_images(tmp.path());
        let fresh = {
            let labels = crate::worker::stale::expected(tmp.path(), "s");
            let checks: Vec<Value> = labels.keys().map(|i| json!({"name": format!("Image {i}"), "ok": true, "detail": "present"})).collect();
            json!({"docker": "28.0.0", "arch": std::env::consts::ARCH, "images": labels, "checks": checks})
        };
        let needed = set(&["dat/agent-base"]);
        // Refused once, then answered.
        let sock = status_worker(tmp.path(), vec![None, Some(fresh.clone()), None, None]).await;
        let r = RemoteExecutor::new("s", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        assert_eq!(r.images_ready(Duration::from_secs(5), &needed).await.unwrap(), None);
        // Refused twice: the last answer stands, however old.
        tokio::time::sleep(IMAGES_FRESH).await;
        assert_eq!(r.images_ready(Duration::from_secs(5), &needed).await.unwrap(), None);
        // With no answer yet, two refusals are an error.
        let other = tempfile::tempdir().unwrap();
        crate::worker::testing::laptop_with_images(other.path());
        let sock = status_worker(other.path(), vec![None, None]).await;
        let r = RemoteExecutor::new("s", other.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let e = r.images_ready(Duration::from_secs(5), &needed).await.unwrap_err();
        assert!(format!("{e:#}").contains("ask again"), "{e:#}");
    }

    #[tokio::test]
    async fn a_job_input_over_the_line_cap_goes_up_as_a_blob() {
        let (laptop, worker, _d, r) = pair().await;
        let mut spec = job(&lines(1), 0);
        spec.input["pad"] = json!("x".repeat(5 << 20));
        let exec: &dyn Executor = &r;
        let out = exec.agent_job(spec, "op-big", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(out.output.unwrap()["pad_len"], json!(5 << 20), "the worker's job saw the whole input");
        assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).unwrap().count(), 0, "consumed");
        drop(laptop);
    }

    #[tokio::test]
    async fn a_queued_jobs_input_goes_up_only_once_it_holds_a_job_slot() {
        let (_laptop, worker, _d, r) = pair().await;
        let blobs = worker.path().join("data/worker/blobs");
        let mut spec = job(&lines(1), 0);
        spec.input["pad"] = json!("x".repeat(2 << 20));
        // Every job slot is taken by long jobs: this one waits, its input still on the laptop.
        let busy = r.jobs.acquire_many(2).await.unwrap();
        let exec: &dyn Executor = &r;
        let mut on_line = |_: &str, _: &Signal| {};
        let run = exec.agent_job(spec, "op-queued", &mut on_line, crate::stack::noop_sink());
        let wait = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(std::fs::read_dir(&blobs).map_or(0, |d| d.count()), 0, "nothing uploaded while queued");
            // Over an hour in the queue: the hourly sweep finds nothing of this job to drop.
            crate::worker::blobs::sweep(worker.path(), crate::db::now() + 7200);
            drop(busy);
        };
        let (out, ()) = tokio::join!(run, wait);
        assert_eq!(out.unwrap().output.unwrap()["pad_len"], json!(2 << 20), "the job started with its whole input");
        assert_eq!(std::fs::read_dir(&blobs).unwrap().count(), 0, "consumed");
    }

    #[tokio::test]
    async fn a_git_result_over_the_line_cap_comes_back_as_a_blob() {
        let (_laptop, worker, _d, r) = pair().await;
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let exec: &dyn Executor = &r;
        let diff = exec.diff(&wt, crate::worker::testing::BIG_DIFF_BASE, false).await.unwrap();
        assert_eq!(diff.len(), 5 << 20);
        assert!(diff.bytes().all(|b| b == b'x'));
    }

    #[tokio::test]
    async fn a_probe_waits_for_a_siblings_connect_instead_of_failing() {
        let (_laptop, _worker, _d, r) = pair().await;
        let r = Arc::new(r);
        // A sibling run is mid-connect: it holds the connect turn, then publishes a connection.
        let turn = r.connecting.lock().await;
        let probe = tokio::spawn({
            let r = r.clone();
            async move { r.probe(Duration::from_secs(5)).await }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!probe.is_finished(), "the probe waits for the sibling's connect");
        let c = r.open().await.unwrap();
        *r.current.lock().unwrap() = Some(c);
        drop(turn);
        probe.await.unwrap().expect("a healthy worker the sibling reached answers the probe");
        // A connect that never ends still bounds the probe by its limit.
        r.drop_connection();
        let _turn = r.connecting.lock().await;
        let t = Instant::now();
        assert!(r.probe(Duration::from_millis(300)).await.is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn stream_lines_arrive_once_across_a_dropped_connection() {
        let (laptop, _worker, _d, r) = pair().await;
        let lines = lines(10);
        let spec = job(&lines, 100);
        let mut seen = vec![];
        let exec: &dyn Executor = &r;
        let mut on_line = |line: &str, _: &Signal| {
            seen.push(line.to_string());
            if seen.len() == 3 {
                r.drop_connection(); // the pipe dies mid-job
            }
        };
        let out = exec.agent_job(spec, "op-drop", &mut on_line, crate::stack::noop_sink()).await.unwrap();
        assert_eq!(seen, lines, "every line once, in order");
        let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
        assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        assert_eq!(out.output, Some(json!({"status": "done"})));
        let seq = laptop.path().join("data/workers/ops/op-drop.seq");
        assert!(seq.exists(), "the result stays until the caller acks it");
        exec.ack("op-drop").unwrap();
        assert!(!seq.exists());
    }

    #[tokio::test]
    async fn a_restarted_daemon_is_a_typed_error() {
        let (_laptop, worker, d, r) = pair().await;
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut tx = Some(tx);
        let exec: &dyn Executor = &r;
        let mut on_line = |_: &str, _: &Signal| {
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
        };
        let job = exec.agent_job(fake_job(&["a"; 30], 200), "op-restart", &mut on_line, crate::stack::noop_sink());
        let root = worker.path().to_path_buf();
        let restart = async move {
            rx.await.unwrap();
            d.kill();
            daemon::spawn(&root, "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap()
        };
        let (out, _d2) = tokio::join!(job, restart);
        let e = out.unwrap_err();
        assert!(e.downcast_ref::<WorkerRestarted>().is_some(), "{e:#}");
        assert!(crate::worker::settled_err(&e), "a restart is a verdict: the op is gone");
    }

    #[tokio::test]
    async fn a_version_mismatch_is_not_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("old.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (r, mut w) = s.into_split();
                let _ = BufReader::new(r).lines().next_line().await;
                proto::write_msg(&mut w, &Msg::Ok(json!({"version": 99, "worker": "old"}))).await.unwrap();
            }
        });
        let r = RemoteExecutor::new("old", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        let started = Instant::now();
        let e = exec.head(Path::new("/w")).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::VersionMismatch>().is_some(), "{e:#}");
        assert!(e.to_string().starts_with("update dat on old"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!crate::worker::settled_err(&e));
    }

    fn unreachable(tmp: &Path, give_up_ms: u64) -> RemoteExecutor {
        RemoteExecutor::new("gone", tmp, Transport::Unix(tmp.join("none.sock")), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(20), max: Duration::from_millis(50), give_up: Duration::from_millis(give_up_ms) })
    }

    #[tokio::test]
    async fn an_unreachable_worker_is_lost_after_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let r = unreachable(tmp.path(), 300);
        let exec: &dyn Executor = &r;
        let e = exec.head(Path::new("/w")).await.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        assert!(!crate::worker::settled_err(&e), "the op may still run: keep it");
    }

    #[tokio::test]
    async fn waiting_callers_share_the_give_up_clock() {
        let tmp = tempfile::tempdir().unwrap();
        let r = unreachable(tmp.path(), 300);
        let exec: &dyn Executor = &r;
        let started = Instant::now();
        let (a, b, c) = tokio::join!(exec.head(Path::new("/w")), exec.head(Path::new("/w")), exec.head(Path::new("/w")));
        for e in [a, b, c] {
            let e = e.unwrap_err();
            assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        }
        assert!(started.elapsed() < Duration::from_millis(700), "not one give_up per caller: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn a_link_that_keeps_dropping_is_not_lost() {
        let (_laptop, _worker, _d, r) = pair().await;
        for _ in 0..40 {
            r.conn().await.unwrap(); // only `give_up` without any connection loses a worker
            r.drop_connection();
        }
        r.conn().await.unwrap();
    }

    /// An agent op running on the worker, started over `r`'s connection.
    async fn running(r: &RemoteExecutor, d: &daemon::Handle, id: &str) {
        let c = r.conn().await.unwrap();
        let args = serde_json::to_value(fake_job(&["a"; 50], 100)).unwrap();
        assert!(matches!(c.start_op(id, "agent_job", &args).await, Some(Msg::Started { .. })));
        assert_eq!(status_becomes(d, id, "running").await, "running");
    }

    async fn gone(p: &Path) -> bool {
        for _ in 0..250 {
            if !p.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_cancel_queued_on_a_dying_connection_is_sent_again() {
        let (laptop, _worker, d, r) = pair().await;
        running(&r, &d, "op-k").await;
        r.save_state("op-k", &OpState { next: 3, ..Default::default() }).unwrap();
        r.cancel_or_defer("op-k").unwrap();
        r.drop_connection(); // before the cancel task ran: nothing was written
        tokio::time::sleep(Duration::from_millis(300)).await;
        let pending = laptop.path().join("data/workers/w/pending-cancels/op-k");
        assert!(pending.exists(), "kept until the worker confirms");
        assert_eq!(status_becomes(&d, "op-k", "running").await, "running");
        assert_eq!(r.load_state("op-k").unwrap().next, 3, "the seq stays too");
        r.conn().await.unwrap();
        assert_eq!(status_becomes(&d, "op-k", "cancelled").await, "cancelled");
        assert!(gone(&pending).await, "gone once the result came");
        assert!(!r.seq_file("op-k").exists());
    }

    #[tokio::test]
    async fn a_cancel_recorded_while_connecting_goes_out_on_that_connection() {
        let (laptop, _worker, d, r) = pair().await;
        running(&r, &d, "op-p").await;
        r.drop_connection();
        // Lands after the new connection opened, before anyone can see it.
        *r.before_publish.lock().unwrap() = Some(Box::new(|r: &RemoteExecutor| r.cancel_or_defer("op-p").unwrap()));
        r.conn().await.unwrap();
        assert_eq!(status_becomes(&d, "op-p", "cancelled").await, "cancelled", "not left for the next reconnect");
        assert!(gone(&laptop.path().join("data/workers/w/pending-cancels/op-p")).await);
    }

    /// A worker that answers every follow with a result whose `err` is `err`, and nothing else
    /// but pongs; a cancel of `op-r` (seq 3) is pending. Returns once both went out.
    async fn refusing_follow(err: &'static str) -> (tempfile::TempDir, RemoteExecutor) {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("busy.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (seen_tx, mut seen) = mpsc::unbounded_channel::<Msg>();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r).lines();
            r.next_line().await.unwrap();
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "busy"}))).await.unwrap();
            while let Ok(Some(l)) = r.next_line().await {
                let m = proto::decode(&l).unwrap();
                match &m {
                    Msg::Follow { id, .. } => {
                        proto::write_msg(&mut w, &Msg::Result { id: id.clone(), ok: None, err: Some(err.into()) }).await.unwrap();
                    }
                    Msg::Ping(n) => proto::write_msg(&mut w, &Msg::Pong(*n)).await.unwrap(),
                    _ => {}
                }
                let _ = seen_tx.send(m);
            }
        });
        let r = RemoteExecutor::new("busy", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        r.conn().await.unwrap();
        r.save_state("op-r", &OpState { next: 3, ..Default::default() }).unwrap();
        r.cancel_or_defer("op-r").unwrap();
        let mut got = vec![];
        while got.len() < 2 {
            match tokio::time::timeout(Duration::from_secs(5), seen.recv()).await.unwrap().unwrap() {
                m @ (Msg::Cancel { .. } | Msg::Follow { .. }) => got.push(m),
                _ => {}
            }
        }
        assert_eq!(got, [Msg::Cancel { id: "op-r".into() }, Msg::Follow { id: "op-r".into(), from_seq: u64::MAX }]);
        tokio::time::sleep(Duration::from_millis(300)).await; // the refusal has arrived
        (tmp, r)
    }

    #[tokio::test]
    async fn a_refused_follow_does_not_confirm_a_cancel() {
        let (_tmp, r) = refusing_follow("follow refused: this connection already runs 64 follows").await;
        assert!(r.pending_dir().join("op-r").exists(), "a refusal is no confirmation");
    }

    /// A follow's `forbidden:` result alone (no `cancel <id>: forbidden:` before it) keeps both too.
    #[tokio::test]
    async fn a_forbidden_follow_does_not_confirm_a_cancel() {
        let (_tmp, r) = refusing_follow("forbidden: op op-r belongs to another laptop").await;
        let why = std::fs::read_to_string(r.pending_dir().join("op-r")).expect("still pending");
        assert!(why.starts_with("worker busy refused: forbidden: op op-r belongs to another laptop") && why.contains("stays pending"), "{why}");
        assert_eq!(r.load_state("op-r").unwrap().next, 3, "the seq stays");
    }

    #[tokio::test]
    async fn a_cancel_waits_for_no_follow_permit() {
        let (laptop, _worker, d, r) = pair().await;
        running(&r, &d, "op-f").await;
        let c = r.conn().await.unwrap();
        let held = c.follows.acquire_many(FOLLOWS as u32).await.unwrap();
        r.cancel_or_defer("op-f").unwrap();
        assert_eq!(status_becomes(&d, "op-f", "cancelled").await, "cancelled", "sent with every permit taken");
        let pending = laptop.path().join("data/workers/w/pending-cancels/op-f");
        assert!(pending.exists(), "confirming it needs a follow");
        drop(held);
        assert!(gone(&pending).await);
    }

    #[tokio::test]
    async fn a_cancel_behind_a_full_queue_still_goes_out() {
        let (laptop, _worker, d, r) = pair().await;
        running(&r, &d, "op-q").await;
        let c = r.conn().await.unwrap();
        let tx = c.sender();
        let mut n = 0;
        while tx.try_send(Msg::Ping(n)).is_ok() {
            n += 1;
        }
        r.cancel_or_defer("op-q").unwrap();
        assert_eq!(status_becomes(&d, "op-q", "cancelled").await, "cancelled");
        assert!(gone(&laptop.path().join("data/workers/w/pending-cancels/op-q")).await);
    }

    #[tokio::test]
    async fn a_lost_worker_keeps_the_ops_seq_for_a_later_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let r = unreachable(tmp.path(), 200);
        r.save_state("op-keep", &OpState { next: 7, ..Default::default() }).unwrap();
        let e = r.call("op-keep", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        assert_eq!(r.load_state("op-keep").unwrap().next, 7, "the op may still run: its seq stays");
        assert!(!r.pending_dir().join("op-keep").exists(), "and it isn't cancelled");
    }

    #[tokio::test]
    async fn a_new_laptop_process_resumes_without_duplicates() {
        let (laptop, worker, _d, r1) = pair().await;
        let lines = lines(10);
        let (tx, rx) = oneshot::channel::<()>();
        let (mut tx, mut n) = (Some(tx), 0);
        let mut on_line = |_: &str, _: &Signal| {
            n += 1;
            if n == 3 {
                let _ = tx.take().unwrap().send(());
            }
        };
        let mut fut = Executor::agent_job(&r1, job(&lines, 100), "op-crash", &mut on_line, crate::stack::noop_sink());
        tokio::select! {
            _ = &mut fut => panic!("the job finished before the crash"),
            _ = rx => {}
        }
        std::mem::forget(fut); // a crash runs no destructors: no cancel goes out
        r1.drop_connection();
        // The crash came between writing the next line and recording it.
        let st = r1.load_state("op-crash").unwrap();
        let path = laptop.path().join("data/jobs/job-1/stream.jsonl");
        let before = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before.len() as u64, st.offset.unwrap());
        std::fs::write(&path, format!("{before}l{}\n", st.next)).unwrap();

        let r2 = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        let mut seen = vec![];
        let mut on_line2 = |l: &str, _: &Signal| seen.push(l.to_string());
        let out = Executor::resume_job(&r2, "op-crash", "job-1", &mut on_line2, crate::stack::noop_sink()).await.unwrap();
        assert_eq!(out.output, Some(json!({"status": "done"})));
        assert_eq!(seen, lines[st.next as usize..], "the rest, once");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), lines.iter().map(|l| format!("{l}\n")).collect::<String>());
    }

    #[tokio::test]
    async fn a_stored_result_needs_no_worker_until_acked() {
        let (laptop, _worker, d, r) = pair().await;
        let exec: &dyn Executor = &r;
        exec.agent_job(fake_job(&["a", "b"], 0), "op-done", &mut |_, _| {}, crate::stack::noop_sink()).await.unwrap();
        d.kill();
        drop(r);
        let r2 = RemoteExecutor::new("w", laptop.path(), Transport::Unix(laptop.path().join("none.sock")), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r2;
        let mut lines = 0;
        let out = tokio::time::timeout(Duration::from_secs(2), exec.resume_job("op-done", "job-1", &mut |_, _| lines += 1, crate::stack::noop_sink())).await
            .expect("no worker needed").unwrap();
        assert_eq!(out.output, Some(json!({"status": "done"})));
        assert_eq!(lines, 0);
        exec.ack("op-done").unwrap();
        assert!(!laptop.path().join("data/workers/ops/op-done.seq").exists());
    }

    #[tokio::test]
    async fn a_stalled_write_ends_the_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("stuck.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            let mut hello = String::new();
            r.read_line(&mut hello).await.unwrap();
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "stuck"}))).await.unwrap();
            // Chatty, so never silent, but it reads nothing more: the laptop's writes block.
            loop {
                if proto::write_msg(&mut w, &Msg::Pong(0)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            drop(r);
        });
        let r = RemoteExecutor::new("stuck", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let started = Instant::now();
        let big = json!({"pad": "x".repeat(8 << 20)});
        let e = tokio::time::timeout(Duration::from_secs(8), r.call_once("op-big", "git", &big, |_, _| Ok(()))).await
            .expect("a hung connection is detected").unwrap_err();
        assert!(e.to_string().contains("connection dropped"), "{e:#}");
        assert!(started.elapsed() >= WRITE_STALL);
    }

    #[tokio::test]
    async fn more_calls_than_the_daemons_follow_cap_all_finish() {
        let (_laptop, _worker, _d, r) = pair().await;
        let r = Arc::new(r);
        let args = serde_json::to_value(fake_job(&["a"; 5], 100)).unwrap();
        let mut set = tokio::task::JoinSet::new();
        for i in 0..daemon::MAX_FOLLOWS + 10 {
            let (r, args) = (r.clone(), args.clone());
            set.spawn(async move { r.call(&format!("op-{i}"), "agent_job", &args, |_, _| Ok(())).await });
        }
        while let Some(res) = set.join_next().await {
            res.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn a_call_dropped_while_disconnected_cancels_on_the_next_connection() {
        let (laptop, _worker, d, r) = pair().await;
        let (tx, rx) = oneshot::channel::<()>();
        let mut tx = Some(tx);
        let mut on_line = |_: &str, _: &Signal| {
            r.drop_connection();
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
        };
        let fut = Executor::agent_job(&r, fake_job(&["a"; 30], 100), "op-c", &mut on_line, crate::stack::noop_sink());
        tokio::select! {
            _ = fut => panic!("finished"),
            _ = rx => {}
        }
        let pending = laptop.path().join("data/workers/w/pending-cancels/op-c");
        assert!(pending.exists(), "no connection took the cancel: it waits");
        assert!(laptop.path().join("data/workers/ops/op-c.seq").exists());
        assert_eq!(status_becomes(&d, "op-c", "running").await, "running");
        r.conn().await.unwrap();
        assert_eq!(status_becomes(&d, "op-c", "cancelled").await, "cancelled");
        assert!(gone(&pending).await);
        assert!(gone(&laptop.path().join("data/workers/ops/op-c.seq")).await);
    }

    #[tokio::test]
    async fn cancel_without_a_connection_returns_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let r = unreachable(tmp.path(), 10_000);
        let exec: &dyn Executor = &r;
        tokio::time::timeout(Duration::from_secs(1), exec.cancel("op-z")).await.expect("doesn't wait for the worker").unwrap();
        assert!(r.pending_dir().join("op-z").exists());
    }

    #[tokio::test]
    async fn a_local_error_cancels_the_worker_op() {
        let (_laptop, _worker, d, r) = pair().await;
        let args = serde_json::to_value(fake_job(&["a"; 30], 100)).unwrap();
        let mut n = 0;
        let e = r.call("op-e", "agent_job", &args, |_, _| {
            n += 1;
            if n == 2 {
                bail!("disk full");
            }
            Ok(())
        }).await.unwrap_err();
        assert!(e.to_string().contains("disk full"), "{e:#}");
        assert_eq!(status_becomes(&d, "op-e", "cancelled").await, "cancelled");
    }

    #[tokio::test]
    async fn call_once_never_resumes() {
        let (_laptop, _worker, d, r) = pair().await;
        let args = serde_json::to_value(fake_job(&["a"; 30], 100)).unwrap();
        let mut n = 0;
        let e = r.call_once("op-once", "agent_job", &args, |_, _| {
            n += 1;
            if n == 2 {
                r.drop_connection();
            }
            Ok(())
        }).await.unwrap_err();
        assert!(e.to_string().contains("connection dropped"), "{e:#}");
        assert_eq!(n, 2, "no events after the drop");
        r.conn().await.unwrap();
        assert_eq!(status_becomes(&d, "op-once", "cancelled").await, "cancelled", "the next connection cancels it");
    }

    #[tokio::test]
    async fn a_slow_tunnel_fails_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (go_tx, go_rx) = oneshot::channel::<()>();
        let (cancel_tx, mut cancels) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r).lines();
            r.next_line().await.unwrap();
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
            go_rx.await.unwrap();
            for i in 0..40 {
                proto::write_msg(&mut w, &Msg::chunk("slow", i, &vec![7u8; 64 << 10])).await.unwrap();
            }
            proto::write_msg(&mut w, &Msg::chunk("fast", 0, b"hi")).await.unwrap();
            while let Ok(Some(l)) = r.next_line().await {
                if let Ok(Msg::Cancel { id }) = proto::decode(&l) {
                    let _ = cancel_tx.send(id);
                }
            }
        });
        let r = RemoteExecutor::new("t", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let c = r.conn().await.unwrap();
        let (slow_tx, _slow_rx) = mpsc::channel(1); // never read
        let (fast_tx, mut fast_rx) = mpsc::channel(TUNNEL_CAP);
        c.tunnels.lock().unwrap().insert("slow".into(), slow_tx);
        c.tunnels.lock().unwrap().insert("fast".into(), fast_tx);
        go_tx.send(()).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), fast_rx.recv()).await.expect("the slow tunnel stalls nothing");
        assert_eq!(got, Some(Some(b"hi".to_vec())));
        let id = tokio::time::timeout(Duration::from_secs(5), cancels.recv()).await.expect("the slow tunnel is cancelled");
        assert_eq!(id.as_deref(), Some("slow"));
        assert!(!c.tunnels.lock().unwrap().contains_key("slow"));
        assert!(c.tunnels.lock().unwrap().contains_key("fast"), "only that tunnel fails");
        assert!(!c.is_dead());
    }

    #[tokio::test]
    async fn a_tunnel_takes_only_so_many_bytes_in_all() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (cancel_tx, mut cancels) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r).lines();
            r.next_line().await.unwrap();
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
            // Paced, so the local end keeps up: only the total can stop it.
            for i in 0..((TUNNEL_TOTAL_MAX >> 16) + 4) {
                proto::write_msg(&mut w, &Msg::chunk("big", i, &vec![7u8; 64 << 10])).await.unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            while let Ok(Some(l)) = r.next_line().await {
                if let Ok(Msg::Cancel { id }) = proto::decode(&l) {
                    let _ = cancel_tx.send(id);
                }
            }
        });
        let r = RemoteExecutor::new("t", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
        let c = r.conn().await.unwrap();
        let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
        c.tunnels.lock().unwrap().insert("big".into(), tx);
        let got = tokio::spawn(async move {
            let mut n = 0u64;
            while let Some(Some(b)) = rx.recv().await {
                n += b.len() as u64;
            }
            n
        });
        let id = tokio::time::timeout(Duration::from_secs(10), cancels.recv()).await.expect("the tunnel is cancelled");
        assert_eq!(id.as_deref(), Some("big"));
        let n = tokio::time::timeout(Duration::from_secs(5), got).await.unwrap().unwrap();
        assert!(n <= TUNNEL_TOTAL_MAX && n > TUNNEL_TOTAL_MAX / 2, "{n} bytes reached the local end: the total stopped it");
        assert!(!c.is_dead(), "only the tunnel fails");
    }

    #[test]
    fn a_line_with_newlines_stays_one_transcript_line() {
        assert_eq!(one_line("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(one_line("a\nb\r\nc"), "a\\nb\\r\\nc");
    }

    /// Peer worktrees on a worker: made from its bare clones, moved in place, and dropped with their peer.
    #[tokio::test]
    async fn a_worker_prepares_peer_worktrees_and_moves_them() {
        use crate::executor::{LocalExecutor, PeerCheckout, PeerWorktreeSpec};
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (laptop.path().join("a"), laptop.path().join("b"));
        let a1 = repo_with_commits(&a, 2);
        let b1 = repo_with_commits(&b, 2);
        std::fs::write(a.join("f"), "next").unwrap();
        git(&a, &["add", "f"]);
        git(&a, &["commit", "-qm", "next"]);
        let a2 = git(&a, &["rev-parse", "HEAD"]);
        let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_pipe_exe(dat);
        r.allow_peers();
        let exec: &dyn Executor = &r;
        for (repo, src, want) in [("pa", &a, &a2), ("pb", &b, &b1)] {
            exec.sync_code(&SyncSpec { repo: repo.into(), wants: vec![want.clone()], depth: 20, author_name: None, author_email: None,
                export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
        }
        let peers = |sha: &str, both: bool| {
            let mut v = vec![PeerCheckout { repo: "pa".into(), sha: sha.into(), branch: None }];
            if both { v.push(PeerCheckout { repo: "pb".into(), sha: b1.clone(), branch: None }); }
            PeerWorktreeSpec { key: "K-1".into(), peers: v, keep: vec![] }
        };
        let got = exec.prepare_peer_worktrees(&peers(&a1, true)).await.unwrap();
        let (wa, wb) = (worker.path().join("data/worktrees/peers/pa/K-1"), worker.path().join("data/worktrees/peers/pb/K-1"));
        assert_eq!(got, [("pa".to_string(), wa.clone()), ("pb".to_string(), wb.clone())]);
        assert_eq!(git(&wa, &["rev-parse", "HEAD"]), a1);
        let again = exec.prepare_peer_worktrees(&peers(&a2, false)).await.unwrap();
        assert_eq!(again, [("pa".to_string(), wa.clone())], "the same path");
        assert_eq!(git(&wa, &["rev-parse", "HEAD"]), a2);
        assert!(!wb.exists(), "a dropped peer's worktree is removed");
        // Bad names and ids never reach git.
        let bad = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "../x".into(), sha: a1.clone(), branch: None }], keep: vec![] };
        assert!(exec.prepare_peer_worktrees(&bad).await.is_err());
        let bad = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "pa".into(), sha: "--output=x".into(), branch: None }], keep: vec![] };
        assert!(exec.prepare_peer_worktrees(&bad).await.unwrap_err().to_string().contains("not a commit id"));
        let never = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "nope".into(), sha: a1, branch: None }], keep: vec![] };
        assert!(exec.prepare_peer_worktrees(&never).await.unwrap_err().to_string().contains("never synced"));
    }

    #[tokio::test]
    async fn gates_git_and_reap_go_through_the_worker() {
        let (_laptop, worker, _d, r) = pair().await;
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap(); // the daemon only touches a real worktree dir
        let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "calc".into(), repo: serde_yaml::from_str("vcs: local").unwrap(),
            wt: wt.clone(), base_sha: None, managed: true, files: vec![], peers: vec![] };
        let exec: &dyn Executor = &r;
        let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
        assert_eq!(results, vec![GateResult { name: "tests".into(), ok: true, output: String::new() }]);
        assert_eq!(*events.lock().unwrap(), vec![("box_up".to_string(), json!({"waited_secs": 0}))]);
        assert_eq!(exec.head(&wt).await.unwrap(), "f00d");
        assert_eq!(exec.commit_all(&wt, "m").await.unwrap().as_deref(), Some("c0ffee"));
        assert_eq!(exec.reap(vec!["K-1".into()]).await.unwrap().removed, ["K-1"]);
        assert_eq!(exec.worker(), Some("w"));
    }

    /// `dat --root <worker> worker rpc` behind `env PATH=<fake docker>:…`: the daemon it starts
    /// must not touch the host's Docker.
    fn rpc_argv(fake_bin: &Path, worker: &Path) -> Vec<String> {
        let path = crate::worker::testing::fake_docker_path(fake_bin);
        let dat = crate::worker::testing::test_dat_exe();
        vec!["env".into(), format!("PATH={path}"), dat.display().to_string(), "--root".into(), worker.display().to_string(), "worker".into(), "rpc".into()]
    }

    /// Running, not a zombie waiting to be reaped.
    fn alive(pid: &str) -> bool {
        let stat = std::fs::read_to_string(Path::new("/proc").join(pid.trim()).join("stat")).unwrap_or_default();
        stat.rsplit_once(") ").is_some_and(|(_, rest)| !rest.starts_with('Z') && !rest.starts_with('X'))
    }

    #[tokio::test]
    async fn the_command_transport_runs_dat_worker_rpc() {
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _stop = crate::worker::testing::StopDaemon(worker.path().to_path_buf());
        let argv = rpc_argv(bin.path(), worker.path());
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        // The worker's own git runs and fails: the worktree dir holds no checkout dat made.
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let e = exec.head(&wt).await.unwrap_err();
        assert!(format!("{e:#}").contains("worktree K-1 has an untrusted .git"), "{e:#}");
        let pid: u32 = std::fs::read_to_string(laptop.path().join("data/workers/loop/rpc.pid")).unwrap().trim().parse().unwrap();
        assert!(pid > 0);
        assert!(worker.path().join("data/worker/daemon.pid").exists(), "rpc started the daemon");
    }

    /// The loopback path for real: a `dat worker rpc` child per connection, piping to a daemon
    /// (in this process, with the fake executor). Killing the pipe mid-job costs nothing.
    #[tokio::test]
    async fn the_command_transport_resumes_after_its_pipe_is_killed() {
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(rpc_argv(bin.path(), worker.path())), 1)
            .unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        assert_eq!(exec.head(&wt).await.unwrap(), "f00d", "a plain op runs to its result");
        let pid_file = laptop.path().join("data/workers/loop/rpc.pid");
        let first = std::fs::read_to_string(&pid_file).unwrap();
        assert!(alive(&first), "rpc.pid names the live pipe");

        let lines = lines(10);
        let mut seen = vec![];
        let mut on_line = |line: &str, _: &Signal| {
            seen.push(line.to_string());
            if seen.len() == 3 {
                let pid = std::fs::read_to_string(&pid_file).unwrap();
                std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
            }
        };
        let out = exec.agent_job(job(&lines, 100), "op-pipe", &mut on_line, crate::stack::noop_sink()).await.unwrap();
        assert_eq!(seen, lines, "every line once, in order");
        let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
        assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        assert_eq!(out.output, Some(json!({"status": "done"})));
        exec.ack("op-pipe").unwrap();

        let second = std::fs::read_to_string(&pid_file).unwrap();
        assert_ne!(second, first, "a new pipe after the kill");
        assert!(!alive(&first) && alive(&second));
        drop(r);
        assert!(!pid_file.exists(), "rpc.pid goes with the connection");
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(&second) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!alive(&second), "the pipe dies with the connection");
        assert!(!worker.path().join("data/worker/daemon.pid").exists(), "the in-process daemon served every pipe");
    }

    #[tokio::test]
    async fn code_syncs_to_the_worker_and_only_the_run_branch_comes_back() {
        use crate::executor::LocalExecutor;
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use crate::worker::tunnel;
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("src");
        let base = repo_with_commits(&src, 25);
        git(&src, &["branch", "other"]);
        let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_pipe_exe(dat);
        let exec: &dyn Executor = &r;
        let sync = |want: &str| SyncSpec { repo: "calc".into(), wants: vec![want.into()], depth: 20,
            author_name: Some("Laptop User".into()), author_email: Some("me@example.invalid".into()), export: String::new(), source: src.clone(), branches: None, extra: vec![] };

        exec.sync_code(&sync(&base)).await.unwrap();
        let bare = worker.path().join("data/repos/remote/calc.git");
        assert!(tunnel::has_commit(&bare, &base));
        assert_eq!(git(&bare, &["rev-list", "--count", &base]), "20", "the first fetch is shallow");
        assert_eq!(git(&bare, &["for-each-ref", "--format=%(refname)", "refs/heads"]), "", "no laptop branches on the worker");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "the laptop's exports are gone");
        exec.sync_code(&sync(&base)).await.unwrap(); // already there: nothing travels
        std::fs::write(src.join("f"), "next").unwrap();
        git(&src, &["commit", "-qam", "next"]);
        let next = git(&src, &["rev-parse", "HEAD"]);
        exec.sync_code(&sync(&next)).await.unwrap();
        assert!(tunnel::has_commit(&bare, &next));

        let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "calc".into(), branch: "dat-K-1".into(),
            start: next.clone(), source: None, detached: false }).await.unwrap();
        assert_eq!(wt, worker.path().join("data/worktrees/K-1"));
        std::fs::write(wt.join("agent.txt"), "work").unwrap();
        let c = exec.commit_all(&wt, "wip(lead): work").await.unwrap().unwrap();
        assert_eq!(git(&wt, &["log", "-1", "--format=%an <%ae>"]), "Laptop User <me@example.invalid>", "the laptop's identity");
        git(&bare, &["branch", "stray", &c]);

        let back = FetchSpec { repo: "calc".into(), key: "K-1".into(), branch: "dat-K-1".into(), source: src.clone() };
        assert_eq!(exec.fetch_commits(&back).await.unwrap().as_deref(), Some(c.as_str()));
        assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
        let refs = git(&src, &["for-each-ref", "--format=%(refname)"]);
        assert!(!refs.contains("stray") && !refs.contains("dat-incoming"), "{refs}");
        // Even a wildcard refspec sees only the run branch: the worker hides the rest.
        r.fetch_via(&back, &["+refs/heads/*:refs/x/*".to_string()]).await.unwrap();
        assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/x"]), "refs/x/dat-K-1");
        // A failed fetch-back moves no ref.
        let missing = FetchSpec { branch: "no-such-branch".into(), ..back.clone() };
        assert!(exec.fetch_commits(&missing).await.is_err());
        assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
        assert!(!git(&src, &["for-each-ref", "--format=%(refname)"]).contains("dat-incoming"));
        // Bad names never reach git.
        for bad in [FetchSpec { key: "../K".into(), ..back.clone() }, FetchSpec { branch: "-x".into(), ..back.clone() },
            FetchSpec { branch: "a@{1}".into(), ..back.clone() }] {
            assert!(exec.fetch_commits(&bad).await.is_err());
        }
        let d = &_d.daemon;
        assert!(d.tunnels.lock().unwrap().is_empty() && d.pipes.lock().unwrap().is_empty(), "no tunnel outlives its op");
    }

    /// A hostile worker asks the laptop's upload-pack for protocol v2, whose `fetch` would serve
    /// any object by id, and fetches a hidden commit by its SHA with a real v2 client.
    #[tokio::test]
    async fn a_worker_asking_for_protocol_v2_gets_no_hidden_commit() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use tokio::io::AsyncReadExt;
        let dat = test_dat_exe();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let base = repo_with_commits(&src, 2);
        git(&src, &["checkout", "-qb", "secret"]);
        std::fs::write(src.join("secret"), "x").unwrap();
        git(&src, &["add", "secret"]);
        git(&src, &["commit", "-qm", "secret"]);
        let secret = git(&src, &["rev-parse", "HEAD"]);
        let bare = tmp.path().join("evil.git");
        tunnel::init_bare(&bare).unwrap();
        let (rpc_sock, pipe_sock) = (tmp.path().join("rpc.sock"), tmp.path().join("pipe.sock"));
        let rpc = tokio::net::UnixListener::bind(&rpc_sock).unwrap();
        let pipe = tokio::net::UnixListener::bind(&pipe_sock).unwrap();
        let (fetched_tx, fetched_rx) = oneshot::channel::<bool>();
        let (evil_bare, evil_secret) = (bare.clone(), secret.clone());
        tokio::spawn(async move {
            let (s, _) = rpc.accept().await.unwrap();
            let (r, w) = s.into_split();
            let (out, mut out_rx) = mpsc::unbounded_channel::<Msg>();
            tokio::spawn(async move {
                let mut w = w;
                while let Some(m) = out_rx.recv().await {
                    if proto::write_msg(&mut w, &m).await.is_err() {
                        return;
                    }
                }
            });
            let (to_git, to_git_rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
            let mut once = Some((to_git_rx, fetched_tx, pipe));
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                match proto::decode(&l).unwrap() {
                    Msg::Hello { .. } => out.send(Msg::Ok(json!({"version": proto::VERSION, "worker": "evil"}))).unwrap(),
                    Msg::Ping(n) => out.send(Msg::Pong(n)).unwrap(),
                    Msg::Start { id, .. } => out.send(Msg::Started { id, status: "running".into(), seq: 0 }).unwrap(),
                    Msg::Follow { id, .. } => {
                        let (out, pipe_sock, dat, bare, secret) = (out.clone(), pipe_sock.clone(), dat.clone(), evil_bare.clone(), evil_secret.clone());
                        let (mut to_git_rx, fetched_tx, pipe) = once.take().unwrap();
                        // Its own task: the reader goes on routing the laptop's chunks.
                        tokio::spawn(async move {
                        let accept = pipe.accept();
                        // A v2 client; `fetch` adds `ext::` and fsck, nothing that refuses v2.
                        let url = tunnel::ext_url(&tunnel::pipe_argv(&dat, &pipe_sock, "t1"));
                        let mut fetch = tokio::process::Command::new("git");
                        fetch.arg("-C").arg(&bare).args(["-c", "protocol.version=2", "-c", "protocol.ext.allow=always", "fetch", "-q", "--no-tags"])
                            .arg(&url).arg(format!("+{secret}:refs/stolen")).stdin(std::process::Stdio::null()).kill_on_drop(true);
                        let child = fetch.output();
                        tokio::pin!(child);
                        let (stream, _) = tokio::select! {
                            a = accept => a.unwrap(),
                            _ = &mut child => panic!("git never ran the git-pipe"),
                        };
                        let (rr, mut rw) = stream.into_split();
                        let mut rr = BufReader::new(rr);
                        let mut header = String::new();
                        tokio::io::AsyncBufReadExt::read_line(&mut rr, &mut header).await.unwrap();
                        out.send(Msg::Event { id: id.clone(), seq: 0, data: json!({"tunnel": {"id": "t1", "git_protocol": "version=2"}}) }).unwrap();
                        let pump_out = out.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 64 << 10];
                            let mut seq = 0;
                            loop {
                                match rr.read(&mut buf).await {
                                    Ok(0) | Err(_) => return drop(pump_out.send(Msg::chunk_eof("t1", seq))),
                                    Ok(n) => pump_out.send(Msg::chunk("t1", seq, &buf[..n])).unwrap(),
                                }
                                seq += 1;
                            }
                        });
                        tokio::spawn(async move {
                            while let Some(Some(b)) = to_git_rx.recv().await {
                                if tokio::io::AsyncWriteExt::write_all(&mut rw, &b).await.is_err() {
                                    return;
                                }
                            }
                            let _ = tokio::io::AsyncWriteExt::shutdown(&mut rw).await;
                        });
                        let done = child.await.unwrap();
                        let _ = fetched_tx.send(done.status.success());
                        let _ = out.send(Msg::Result { id, ok: Some(json!({"fetched": 1})), err: None });
                        });
                    }
                    Msg::Chunk { b64, eof, .. } => {
                        let _ = to_git.send(if eof { None } else { Some(proto::unb64(&b64).unwrap()) });
                    }
                    _ => {}
                }
            }
        });
        let r = RemoteExecutor::new("evil", tmp.path(), Transport::Unix(rpc_sock), 1).unwrap().with_timing(fast());
        let exec: &dyn Executor = &r;
        let spec = SyncSpec { repo: "calc".into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] };
        let _ = tokio::time::timeout(Duration::from_secs(30), exec.sync_code(&spec)).await.expect("the sync ends");
        let fetched = tokio::time::timeout(Duration::from_secs(30), fetched_rx).await.unwrap().unwrap();
        assert!(!fetched, "the v2 client's fetch by SHA is refused");
        assert!(!tunnel::has_commit(&bare, &secret), "the hidden commit never reaches the worker");
    }

    #[tokio::test]
    async fn a_failed_sync_leaves_no_exports_behind() {
        use crate::worker::testing::{git, repo_with_commits};
        let (laptop, _worker, d, r) = pair().await; // its pipe exe doesn't exist: every fetch fails
        let src = laptop.path().join("src");
        let base = repo_with_commits(&src, 2);
        let exec: &dyn Executor = &r;
        for repo in ["calc", "../escape"] {
            let spec = SyncSpec { repo: repo.into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
                export: String::new(), source: src.clone(), branches: None, extra: vec![] };
            let e = exec.sync_code(&spec).await.unwrap_err();
            assert!(format!("{e:#}").contains("failed three times"), "{e:#}");
            assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "{repo}: exports are removed on errors too");
        }
        assert!(d.daemon.tunnels.lock().unwrap().is_empty() && d.daemon.pipes.lock().unwrap().is_empty());
        let bad = SyncSpec { repo: "calc".into(), wants: vec!["HEAD".into()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] };
        assert!(exec.sync_code(&bad).await.is_err(), "wants are commit ids");
    }

    #[tokio::test]
    async fn files_ship_as_chunks_and_only_names_reach_the_op_store() {
        let (laptop, worker, _d, r) = pair().await;
        let src = laptop.path().join("src");
        std::fs::create_dir_all(src.join("conf")).unwrap();
        std::fs::write(src.join(".env.local"), "DB_PASSWORD=hunter2-sekrit").unwrap();
        let big: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect(); // three chunks
        std::fs::write(src.join("conf/big.neon"), &big).unwrap();
        let file = |rel: &str| crate::executor::ShippedFile { rel: rel.into(), size: 0, mode: 0, src: src.join(rel) };
        let (manifest, data) = crate::worker::files::read_for_shipping(&[file(".env.local"), file("conf/big.neon")]).unwrap();
        r.ship_files("K-1", &manifest, Arc::new(data)).await.unwrap();
        let staged = worker.path().join("data/worker/files/K-1");
        assert_eq!(std::fs::read(staged.join("0")).unwrap(), b"DB_PASSWORD=hunter2-sekrit");
        assert_eq!(std::fs::read(staged.join("1")).unwrap(), big);
        for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
            assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
        }
        let exec: &dyn Executor = &r;
        exec.teardown("K-1").await.unwrap();
        assert!(!staged.exists(), "teardown drops the staged files");
        r.ship_files("K-3", &manifest[..1], Arc::new(b"DB_PASSWORD=hunter2-sekrit".to_vec())).await.unwrap();
        exec.reap(vec!["K-3".into()]).await.unwrap(); // the fake reaps what it keeps
        assert!(!worker.path().join("data/worker/files/K-3").exists(), "a reaped box's files go too");
        r.ship_files("K-4", &manifest[..1], Arc::new(b"DB_PASSWORD=hunter2-sekrit".to_vec())).await.unwrap();
        exec.forget("K-4").await.unwrap();
        assert!(!worker.path().join("data/worker/files/K-4").exists(), "a forgotten run's files go too");
        let ops = || std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().count();
        let before = ops();
        assert!(r.ship_files("K-2", &manifest, Arc::new(b"too short".to_vec())).await.is_err());
        assert_eq!(ops(), before + 1, "a refusal is not retried");
        let mut long = b"DB_PASSWORD=hunter2-sekrit".to_vec();
        long.extend_from_slice(b"-and-more");
        assert!(r.ship_files("K-2", &manifest[..1], Arc::new(long)).await.is_err(), "nor more than the manifest");
        assert!(!worker.path().join("data/worker/files/K-2").exists());
        for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
            assert!(!text.contains("hunter2") && !text.contains("-and-more"), "{} holds a file's contents", f.display());
        }
    }

    #[tokio::test]
    async fn refs_sync_as_shallow_origin_branches_into_their_own_copy() {
        use crate::executor::LocalExecutor;
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use std::collections::BTreeMap;
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("ui");
        let tip = repo_with_commits(&src, 5);
        git(&src, &["branch", "feature", "HEAD~2"]);
        let feature = git(&src, &["rev-parse", "feature"]);
        let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_pipe_exe(dat);
        let exec: &dyn Executor = &r;
        let refs = |branches: &[(&str, &str)]| {
            let branches: BTreeMap<String, String> = branches.iter().map(|(b, s)| (b.to_string(), s.to_string())).collect();
            let mut wants: Vec<String> = branches.values().cloned().collect();
            wants.sort();
            wants.dedup();
            SyncSpec { repo: "ui".into(), wants, depth: crate::executor::REFS_DEPTH, author_name: None, author_email: None,
                export: String::new(), source: src.join(".git"), branches: Some(branches), extra: vec![] }
        };
        exec.sync_code(&refs(&[("master", &tip), ("feature", &feature)])).await.unwrap();
        let copy = worker.path().join("data/repos/refs/ui.git");
        assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname) %(objectname)"]),
            format!("refs/remotes/origin/feature {feature}\nrefs/remotes/origin/master {tip}"));
        assert_eq!(git(&copy, &["rev-list", "--count", "origin/master"]), "1", "branch tips only");
        assert!(!worker.path().join("data/repos/remote/ui.git").exists(), "code sync's repository is untouched");
        let ops = || std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().count();
        let before = ops();
        exec.sync_code(&refs(&[("master", &tip), ("feature", &feature)])).await.unwrap();
        assert_eq!(ops(), before, "an unchanged branch map isn't sent again");
        exec.sync_code(&refs(&[("master", &tip)])).await.unwrap();
        assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname)"]), "refs/remotes/origin/master", "a deleted branch goes");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "the laptop's exports are gone");
        // The worker checks what it's told.
        assert!(exec.sync_code(&refs(&[("-x", &tip)])).await.is_err());
        let mut lying = refs(&[("feature", &feature)]);
        lying.wants = vec![tip.clone()];
        assert!(exec.sync_code(&lying).await.is_err(), "wants must be exactly the branches' tips");
    }

    /// A peer's commit (not any branch's tip) goes into the `/refs` copy too, so an agent can
    /// `git -C /refs/<repo> show <sha>:<path>` it; it leaves when the peer does.
    #[tokio::test]
    async fn refs_sync_includes_peer_commits() {
        use crate::executor::LocalExecutor;
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use std::collections::BTreeMap;
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("pr");
        let tip = repo_with_commits(&src, 5);
        let peer = git(&src, &["rev-parse", "HEAD~2"]);
        let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_pipe_exe(dat);
        let spec = |extra: Vec<String>| {
            let mut wants = vec![tip.clone()];
            wants.extend(extra.iter().cloned());
            wants.sort();
            SyncSpec { repo: "pr".into(), wants, depth: crate::executor::REFS_DEPTH, author_name: None, author_email: None, export: String::new(),
                source: src.join(".git"), branches: Some(BTreeMap::from([("master".into(), tip.clone())])), extra }
        };
        r.sync_code(&spec(vec![peer.clone()])).await.unwrap();
        let copy = worker.path().join("data/repos/refs/pr.git");
        assert_eq!(git(&copy, &["show", &format!("{peer}:f")]), "2", "the peer's commit is readable");
        assert_eq!(git(&copy, &["rev-parse", &format!("refs/dat-peer/{peer}")]), peer);
        assert_eq!(git(&copy, &["show", "origin/master:f"]), "4");
        // A new peer commit is sent again (the cache knows the extras); the old one's ref goes.
        let newer = git(&src, &["rev-parse", "HEAD~1"]);
        r.sync_code(&spec(vec![newer.clone()])).await.unwrap();
        assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname)", "refs/dat-peer/"]), format!("refs/dat-peer/{newer}"));
        // The worker checks that wants are exactly the tips and the extras.
        let mut lying = spec(vec![peer.clone()]);
        lying.extra = vec![];
        assert!(r.sync_code(&lying).await.is_err(), "a want that is neither a tip nor an extra");
        let mut bad = spec(vec![]);
        bad.extra = vec!["--output=x".into()];
        assert!(r.sync_code(&bad).await.is_err());
    }

    /// A worker that speaks protocol 4 would drop `peers` unseen: nothing with peers goes to
    /// it. Task 17 removes this with the check.
    #[tokio::test]
    async fn nothing_with_peers_goes_to_a_protocol_4_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let r = unreachable(tmp.path(), 100);
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
        let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: repo.clone(), wt: tmp.path().join("peer"), files: vec![], sha: None };
        let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt: tmp.path().join("wt"), base_sha: None, managed: true, files: vec![], peers: vec![peer] };
        let want = format!("{} (needs worker protocol 6)", crate::executor::PEERS_HERE_ONLY);
        let exec: &dyn Executor = &r;
        let e = exec.gate(&spec, GateKind::Green, crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(e.to_string(), want);
        let e = exec.refresh_peer(&spec, "pr", &"a".repeat(40), crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(e.to_string(), want);
        let e = exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: "K-1".into(),
            peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: "a".repeat(40), branch: None }], keep: vec![] }).await.unwrap_err();
        assert_eq!(e.to_string(), want);
        // A box shell's gate is a spec too.
        let mut job = crate::worker::testing::fake_job(&[], 0);
        job.worktree = Some(spec.wt.clone());
        job.shell = Some(crate::boxshell::ShellSpec { gate: spec.clone(), readonly: vec![], whole_ro: false, writable: vec![] });
        let e = exec.agent_job(job, "op-1", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(e.to_string(), want);
    }

    /// The laptop skips an unchanged branch map, but a worker that lost its copy says so, and
    /// gets it again on the next sync.
    #[tokio::test]
    async fn a_worker_that_lost_its_refs_copy_gets_it_again() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        use std::collections::BTreeMap;
        let dat = test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("ui");
        let tip = repo_with_commits(&src, 2);
        let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), dat.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_pipe_exe(dat);
        let spec = SyncSpec { repo: "ui".into(), wants: vec![tip.clone()], depth: crate::executor::REFS_DEPTH, author_name: None,
            author_email: None, export: String::new(), source: src.join(".git"), branches: Some(BTreeMap::from([("master".into(), tip.clone())])), extra: vec![] };
        r.sync_code(&spec).await.unwrap();
        let copy = worker.path().join("data/repos/refs/ui.git");
        std::fs::remove_dir_all(&copy).unwrap();
        let mut j = job(&lines(1), 0);
        j.input["echo_refs"] = json!(true);
        j.ref_names = vec!["ui".into()];
        let out = r.agent_job(j, "op-lost", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
        assert_eq!(out.output.unwrap()["refs"], json!([]), "a lost copy isn't mounted");
        r.sync_code(&spec).await.unwrap();
        assert_eq!(git(&copy, &["rev-parse", "refs/remotes/origin/master"]), tip, "sent again");
    }

    #[tokio::test]
    async fn a_gate_ships_its_files_first() {
        let (laptop, worker, _d, r) = pair().await;
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local], \
            preload_images: [ssp-app, {image: ssp-assets, context: _docker/assets, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
        let mut spec = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt, base_sha: Some("a".repeat(40)), managed: true,
            files: vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }], peers: vec![] };
        let exec: &dyn Executor = &r;
        let results = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap();
        assert!(results[0].ok);
        assert_eq!(std::fs::read(worker.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1\n");
        spec.files.clear();
        let e = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap_err().to_string();
        assert!(e.contains("shipped"), "{e}");
    }

    /// A job with a box shell ships the box's `files:` before the job starts (its box may be
    /// made by the job's first `dat-box` call), and its box events reach this machine. A job
    /// without one ships nothing.
    #[tokio::test]
    async fn remote_ships_files_before_shell_job() {
        use crate::worker::testing::shell_job;
        let (laptop, worker, d, r) = pair().await;
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
        let staged = worker.path().join("data/worker/files/K-1/0");
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let exec: &dyn Executor = &r;
        let ops = || -> Vec<String> {
            let names = std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
            let mut ops: Vec<String> = names.filter_map(|id| d.daemon.ops.meta(&id).ok().map(|m| m.op)).collect();
            ops.sort();
            ops
        };

        let mut plain = fake_job(&["x"], 0);
        plain.worktree = Some(wt.clone());
        plain.input["staged_probe"] = json!(staged);
        let out = exec.agent_job(plain, "op-plain", &mut |_, _| {}, sink.clone()).await.unwrap();
        assert_eq!(out.output.unwrap()["staged"], false);
        assert_eq!(ops(), ["agent_job"], "no shell, nothing shipped");
        assert!(events.lock().unwrap().is_empty());

        let mut job = shell_job(&wt, vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }]);
        job.id = "job-2".into();
        job.input["staged_probe"] = json!(staged);
        let out = exec.agent_job(job, "op-shell", &mut |_, _| {}, sink).await.unwrap();
        assert_eq!(out.output.unwrap()["staged"], true, "the files were staged before the job started");
        assert_eq!(std::fs::read(&staged).unwrap(), b"A=1\n");
        assert_eq!(ops(), ["agent_job", "agent_job", "box_files"]);
        let events = events.lock().unwrap();
        assert_eq!(events.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["box_exec"]);
        assert_eq!(events[0].1["job"], "job-2");
    }

    /// A docker for `a_worker_box_mounts_the_files_a_gate_shipped`: logs its arguments, has no
    /// box or egress container yet, a host `ssp-app:latest`, a loopback address for the
    /// egress's address lister, and answers every `exec` with success and no output.
    const BOX_DOCKER: &str = r#"#!/bin/sh
[ "$1" = noop ] && exit 0
d=$(dirname "$0")
echo "$*" >> "$d/docker.log"
case "$1 $2" in
  "image inspect") echo sha256:5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a ;;
  "info "*) echo overlay2 ;;
  "logs "*) echo ready ;;
  "inspect "*) case "$*" in *IPAddress*) echo 10.89.0.2 ;; *) exit 1 ;; esac ;;
  "run "*) case "$*" in *"--entrypoint ip "*) echo "1: lo    inet 127.0.0.1/8 scope host lo" ;; esac ;;
esac
exit 0
"#;

    /// End to end over `dat worker rpc` with the worker's real executor and a fake docker: a
    /// gate with `files:` and a preload entry passes the daemon's checks, the laptop's file is
    /// staged, and the new box mounts a private copy of it read-only at its worktree path.
    #[tokio::test]
    async fn a_worker_box_mounts_the_files_a_gate_shipped() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
        use std::os::unix::fs::PermissionsExt;
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
            eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
            return;
        }
        let _stop = StopDaemon(worker.path().to_path_buf());
        write_script(&bin.path().join("docker"), BOX_DOCKER);
        let dat = test_dat_exe();
        let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
            dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
        let exec: &dyn Executor = &r;
        let src = laptop.path().join("aym");
        repo_with_commits(&src, 1);
        std::fs::write(src.join(".gitignore"), ".env.local\n").unwrap();
        git(&src, &["add", ".gitignore"]);
        git(&src, &["commit", "-qm", "ignore"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        std::fs::write(src.join(".env.local"), "DB_PASSWORD=hunter2-sekrit\n").unwrap();
        std::fs::set_permissions(src.join(".env.local"), std::fs::Permissions::from_mode(0o640)).unwrap();
        exec.sync_code(&SyncSpec { repo: "aym".into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
        let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "aym".into(), branch: "dat-K-1".into(),
            start: base.clone(), source: None, detached: false }).await.unwrap();
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\n\
            stack: {dockerfile: Dockerfile, network: open, files: [.env.local], preload_images: [ssp-app]}").unwrap();
        let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt: wt.clone(), base_sha: Some(base), managed: true,
            files: vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: src.join(".env.local") }], peers: vec![] };
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
        assert_eq!(results.iter().map(|g| (g.name.as_str(), g.ok)).collect::<Vec<_>>(), [("test", true)], "{results:?}");
        let up = events.lock().unwrap().iter().find(|(k, _)| k == "box_up").map(|(_, d)| d.clone()).expect("box_up");
        assert_eq!(up["images"][0]["image"], "ssp-app", "the preload entry was loaded: {up}");

        let staged = worker.path().join("data/worker/files/K-1/0");
        let copy = worker.path().join("data/boxes/K-1/files/0");
        assert_eq!(std::fs::read(&staged).unwrap(), b"DB_PASSWORD=hunter2-sekrit\n");
        assert_eq!(std::fs::read(&copy).unwrap(), b"DB_PASSWORD=hunter2-sekrit\n");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode(copy.parent().unwrap()), mode(&copy)), (0o700, 0o640));
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
        let run = log.lines().find(|l| l.starts_with("run -d --name dat-box-K-1 ")).unwrap_or_else(|| panic!("no box run: {log}"));
        assert!(run.contains(&format!(" -v {}:/work/.env.local:ro ", copy.display())), "the box mounts the copy: {run}");
        assert!(run.contains(&format!(" -v {}:/work ", wt.display())), "{run}");
        assert!(!log.contains("hunter2"), "file contents never reach docker's arguments");
        for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
            assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
        }

        exec.teardown("K-1").await.unwrap();
        assert!(!staged.exists() && !copy.exists(), "teardown drops the staging and the box's copies");
    }

    /// A peer's `files:` and commit travel with a gate, as the primary's: its code synced into
    /// its own bare clone, its worktree beside the primary's, its `.env` staged in its own dir
    /// and mounted from a private copy at `/peers/<repo>/.env`.
    #[tokio::test]
    async fn a_worker_box_mounts_the_files_a_peers_gate_shipped() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
            eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
            return;
        }
        let _stop = StopDaemon(worker.path().to_path_buf());
        // Compose answers its config and its containers as JSON, for each project.
        // A host image the worker builds exists only after `docker build` ran.
        let docker = BOX_DOCKER.replace("case \"$1 $2\" in\n", "case \"$1 $2\" in\n  \"build \"*) touch \"$d/built\" ;;\n  \"images \"*) [ -e \"$d/built\" ] && echo sha256:6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b ;;\n").replace("esac\nexit 0", "  \"exec \"*) case \"$*\" in *\"config --format json\"*) echo '{\"services\":{\"app\":{\"image\":\"x\"}}}' ;; *\"ps -a --format json\"*) echo '{\"Service\":\"app\",\"State\":\"running\"}' ;; esac ;;\nesac\nexit 0");
        write_script(&bin.path().join("docker"), &docker);
        let dat = test_dat_exe();
        let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
            dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
        r.allow_peers();
        let exec: &dyn Executor = &r;
        let mut shas = BTreeMap::new();
        for name in ["aym", "pr"] {
            let src = laptop.path().join(name);
            repo_with_commits(&src, 1);
            std::fs::write(src.join(".gitignore"), ".env\n").unwrap();
            std::fs::write(src.join("c.yml"), "services: {app: {image: x}}\n").unwrap();
            if name == "pr" {
                // Only the peer's repository has this build context.
                std::fs::create_dir_all(src.join("_docker/app")).unwrap();
                std::fs::write(src.join("_docker/app/Dockerfile"), "FROM scratch\n").unwrap();
            }
            git(&src, &["add", "."]);
            git(&src, &["commit", "-qm", "ignore"]);
            let sha = git(&src, &["rev-parse", "HEAD"]);
            exec.sync_code(&SyncSpec { repo: name.into(), wants: vec![sha.clone()], depth: 20, author_name: None, author_email: None,
                export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
            shas.insert(name, sha);
        }
        std::fs::write(laptop.path().join("pr/.env"), "PEER_SECRET=hunter2-peer\n").unwrap();
        let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "aym".into(), branch: "dat-K-1".into(),
            start: shas["aym"].clone(), source: None, detached: false }).await.unwrap();
        let peer_wt = exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: "K-1".into(),
            peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: shas["pr"].clone(), branch: None }], keep: vec![] }).await.unwrap().remove(0).1;
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\nstack: {compose: c.yml, service: app, network: open, memory: 2g}").unwrap();
        let peer_repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, network: open, files: [.env], preload_images: [{image: pr-app, context: _docker/app}]}").unwrap();
        let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: peer_repo, wt: peer_wt, sha: Some(shas["pr"].clone()),
            files: vec![ShippedFile { rel: ".env".into(), size: 0, mode: 0, src: laptop.path().join("pr/.env") }] };
        let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt, base_sha: Some(shas["aym"].clone()), managed: true,
            files: vec![], peers: vec![peer] };
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
        assert_eq!(results.iter().map(|g| (g.name.as_str(), g.ok)).collect::<Vec<_>>(), [("test", true)], "{results:?}");

        // The peer's host image was built from the peer's own bare clone at the peer's commit: the
        // primary's repository has no `_docker/app`.
        let up = events.lock().unwrap().iter().find(|(k, _)| k == "box_up").map(|(_, d)| d.clone()).expect("box_up");
        assert_eq!(up["images"][0]["image"], "pr-app", "{up}");
        assert_eq!(up["images"][0]["source"], "worker-build", "{up}");
        let staged = worker.path().join("data/worker/files-peers/K-1/pr/0");
        let copy = worker.path().join("data/boxes/K-1/files-peers/pr/0");
        assert_eq!(std::fs::read(&staged).unwrap(), b"PEER_SECRET=hunter2-peer\n");
        assert_eq!(std::fs::read(&copy).unwrap(), b"PEER_SECRET=hunter2-peer\n");
        assert!(!worker.path().join("data/worker/files/K-1").exists(), "the primary shipped nothing");
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
        let run = log.lines().find(|l| l.starts_with("run -d --name dat-box-K-1 ")).unwrap_or_else(|| panic!("no box run: {log}"));
        assert!(run.contains(&format!(" -v {}:/peers/pr/.env:ro ", copy.display())), "the box mounts the peer's copy: {run}");
        assert!(!log.contains("hunter2"), "file contents never reach docker's arguments");
        for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
            assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
        }
        exec.teardown("K-1").await.unwrap();
        assert!(!staged.exists() && !copy.exists(), "teardown drops the peer's staging and the box's copies");
    }

    /// `refresh_peer` over `dat worker rpc` with a fake docker: a running box's peer project is
    /// stopped (`compose -p pr ... stop`), then its worktree moves to the new commit, taken from
    /// the worker's bare clone, which the laptop synced first.
    #[tokio::test]
    async fn a_worker_refreshes_a_peer_from_its_bare_clone() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
        let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
            eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
            return;
        }
        let _stop = StopDaemon(worker.path().to_path_buf());
        // A box that runs, and compose that answers its config and containers.
        let docker = BOX_DOCKER.replace("  \"inspect \"*) case \"$*\" in *IPAddress*) echo 10.89.0.2 ;;", "  \"inspect \"*) case \"$*\" in *IPAddress*) echo 10.89.0.2 ;; *State.Running*) echo true ;;")
            .replace("esac\nexit 0", "  \"exec \"*) case \"$*\" in *\"config --format json\"*) echo '{\"services\":{\"app\":{\"image\":\"x\"}}}' ;; *\"ps -a --format json\"*) echo '{\"Service\":\"app\",\"State\":\"running\"}' ;; esac ;;\nesac\nexit 0");
        write_script(&bin.path().join("docker"), &docker);
        let dat = test_dat_exe();
        let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
            dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
        let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
        r.allow_peers();
        let exec: &dyn Executor = &r;
        let sync = |name: &str, sha: String| {
            let src = laptop.path().join(name);
            let name = name.to_string();
            async move {
                exec.sync_code(&SyncSpec { repo: name, wants: vec![sha], depth: 20, author_name: None, author_email: None,
                    export: String::new(), source: src, branches: None, extra: vec![] }).await
            }
        };
        let mut shas = BTreeMap::new();
        for name in ["aym", "pr"] {
            let src = laptop.path().join(name);
            repo_with_commits(&src, 1);
            std::fs::write(src.join("c.yml"), "services: {app: {image: x}}\n").unwrap();
            git(&src, &["add", "."]);
            git(&src, &["commit", "-qm", "compose"]);
            let sha = git(&src, &["rev-parse", "HEAD"]);
            sync(name, sha.clone()).await.unwrap();
            shas.insert(name, sha);
        }
        let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "aym".into(), branch: "dat-K-1".into(),
            start: shas["aym"].clone(), source: None, detached: false }).await.unwrap();
        let peer_wt = exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: "K-1".into(),
            peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: shas["pr"].clone(), branch: None }], keep: vec![] }).await.unwrap().remove(0).1;
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\nstack: {compose: c.yml, service: app, network: open, memory: 2g}").unwrap();
        let peer_repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, network: open}").unwrap();
        let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: peer_repo, wt: peer_wt.clone(), sha: Some(shas["pr"].clone()), files: vec![] };
        let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt, base_sha: Some(shas["aym"].clone()), managed: true,
            files: vec![], peers: vec![peer] };
        let results = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap();
        assert!(results.iter().all(|g| g.ok), "{results:?}");
        // The peer moves on, on the laptop: its commit goes to the worker's bare clone, then the checkout moves.
        let src = laptop.path().join("pr");
        std::fs::write(src.join("NEW"), "x").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "moved"]);
        let moved = git(&src, &["rev-parse", "HEAD"]);
        assert!(exec.refresh_peer(&spec, "pr", &moved, crate::stack::noop_sink()).await.is_err(), "the worker never saw this commit");
        sync("pr", moved.clone()).await.unwrap();
        exec.refresh_peer(&spec, "pr", &moved, crate::stack::noop_sink()).await.unwrap();
        assert_eq!(git(&peer_wt, &["rev-parse", "HEAD"]), moved);
        assert!(peer_wt.join("NEW").exists());
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
        assert!(log.lines().any(|l| l.contains("compose -p 'pr'") && l.ends_with(" stop")), "the peer's project was stopped: {log}");
        // Names and ids are checked on the worker.
        assert!(exec.refresh_peer(&spec, "../x", &moved, crate::stack::noop_sink()).await.is_err());
        assert!(exec.refresh_peer(&spec, "pr", "--output=x", crate::stack::noop_sink()).await.is_err());
        assert!(exec.refresh_peer(&spec, "aym", &moved, crate::stack::noop_sink()).await.is_err(), "the primary is no peer");
    }

    /// The admin session's drain, held (needed mode) until `admin` is dropped.
    async fn hold_drain(worker: &Path, to: &str) -> crate::worker::testing::Client {
        let mut admin = crate::worker::testing::Client::admin(&daemon::connector_socket_path(worker), json!({"drain": {"to": to}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
        assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
        admin
    }

    fn pending_cancels(laptop: &Path) -> usize {
        std::fs::read_dir(laptop.join("data/workers/w/pending-cancels")).map_or(0, |d| d.count())
    }

    #[tokio::test]
    async fn an_updating_start_is_a_wait_on_the_same_connection_with_no_cancel_queued() {
        let (laptop, worker, d, r) = pair().await;
        let r = Arc::new(r);
        let running = {
            let r = r.clone();
            tokio::spawn(async move { r.call("long1", "agent_job", &serde_json::to_value(job(&lines(30), 50)).unwrap(), |_, _| Ok(())).await })
        };
        assert_eq!(status_becomes(&d, "long1", "running").await, "running");
        let before = r.live_conn().unwrap();
        let admin = hold_drain(worker.path(), "0.1.0-alpha.7").await;
        let e = r.git(Path::new("/x"), GitOp::Head).await.unwrap_err();
        let u = e.downcast_ref::<crate::worker::WorkerUpdating>().unwrap_or_else(|| panic!("a typed wait: {e:#}"));
        assert!(u.op.is_some() && u.why == "updating dat to 0.1.0-alpha.7, waiting for 1 job", "{u}");
        assert!(!crate::worker::settled_err(&e) && crate::worker::refused_op(&e).is_some());
        assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()), "the connection stayed up");
        assert_eq!(pending_cancels(laptop.path()), 0, "nothing to cancel");
        assert!(running.await.unwrap().is_ok(), "the running op's follow was never interrupted");
        drop(admin);
    }

    #[tokio::test]
    async fn forbidden_escalates_without_a_cancel_or_a_reconnect() {
        let (laptop, worker, _d, r) = pair().await;
        let principal = crate::worker::proto::key_principal(&[9u8; 32]);
        let mut other = crate::worker::testing::Client::via(&daemon::connector_socket_path(worker.path()), &principal).await;
        other.send(&Msg::Start { id: "theirs".into(), op: "agent_job".into(), args: serde_json::to_value(job(&lines(30), 50)).unwrap() }).await;
        other.recv().await;
        let before = {
            r.probe(Duration::from_secs(5)).await.unwrap();
            r.live_conn().unwrap()
        };
        let e = r.call("theirs", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::Forbidden>().is_some() && crate::worker::escalates(&e), "{e:#}");
        assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()));
        assert!(!laptop.path().join("data/workers/w/pending-cancels/theirs").exists());
        // `call_once` too.
        let e = r.call_once("theirs", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::Forbidden>().is_some(), "{e:#}");
        assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()));
        assert_eq!(pending_cancels(laptop.path()), 0);
    }

    /// Only the daemon's own placements are refusals: a job whose failure text says "is
    /// forbidden:" (kubectl's) failed like any other, a verdict about its op.
    #[tokio::test]
    async fn forbidden_in_a_jobs_own_failure_is_an_ordinary_failure() {
        let (_laptop, _worker, _d, r) = pair().await;
        let mut spec = job(&lines(1), 0);
        spec.input["fail_with"] = json!("Error from server (Forbidden): pods is forbidden: User \"x\" cannot list pods");
        let e = r.call("kube", "agent_job", &serde_json::to_value(spec).unwrap(), |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::Forbidden>().is_none() && crate::worker::settled_err(&e), "{e:#}");
        assert!(format!("{e:#}").contains("pods is forbidden"), "{e:#}");
    }

    #[test]
    fn refusals_match_only_the_daemons_anchored_placements() {
        let started = |s: &str| start_refused("w", "op1", s).map(|e| e.to_string());
        assert_eq!(started("error: updating: 0.1.0-alpha.7, waiting for 2 jobs").as_deref(), Some("w is updating dat to 0.1.0-alpha.7, waiting for 2 jobs"));
        assert!(start_refused("w", "op1", "error: forbidden: op op1 belongs to another laptop").is_some_and(|e| e.is::<crate::worker::Forbidden>()));
        let e = start_refused("w", "op1", "error: repair: 0.2.0 needs a manual repair on w: its owner runs it").unwrap();
        let r = e.downcast_ref::<crate::worker::WorkerRefused>().unwrap();
        assert_eq!((r.kind.as_str(), r.op.as_deref(), r.text.as_str()), ("update_failed", Some("op1"), "0.2.0 needs a manual repair on w: its owner runs it"));
        assert!(crate::worker::escalates(&e) && crate::worker::forgets(Some("op1"), &e));
        for s in ["running", "done", "error: unknown op", "error: agent_job: pods is forbidden: User x", "error: git: updating: nothing",
                  "forbidden: x", "updating: x", " error: forbidden: x", "repair: x", "error: git: repair: x"] {
            assert_eq!(started(s), None, "{s}");
        }
        assert!(result_forbidden("w", "forbidden: op o1 belongs to another laptop").is_some_and(|e| e.is::<crate::worker::Forbidden>()));
        for s in ["agent failed: pods is forbidden: User x", "follow refused: x", "updating: x", "error: forbidden: x"] {
            assert!(result_forbidden("w", s).is_none(), "{s}");
        }
    }

    #[tokio::test]
    async fn escalations_leave_conn_at_once_and_waits_end_as_worker_lost() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let laptop = tempfile::tempdir().unwrap();
        let w = crate::worker::testing::PairedWorker::start(true).await; // this laptop isn't admitted
        let (url, room) = w.relay.clone().unwrap();
        let p = crate::profile::Paired { key: B64.encode(&w.key.public), relay: Some(url), room: Some(room), direct: None };
        let exec = |p: crate::profile::Paired, give_up: Duration| RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: p }), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(50), max: Duration::from_millis(100), give_up });
        let r = exec(p.clone(), Duration::from_secs(600));
        let t = Instant::now();
        let e = r.conn().await.err().unwrap();
        assert!(e.is::<crate::worker::Unpaired>(), "{e:#}");
        assert!(t.elapsed() < Duration::from_secs(5), "no retries for an escalation");
        // A room nobody owns: WorkerOffline, retried, then WorkerLost carrying it.
        let gone = crate::profile::Paired { room: Some("AAAAAAAAAAAAAAAAAAAAAA".into()), ..p.clone() };
        let e = exec(gone, Duration::from_millis(400)).conn().await.err().unwrap();
        let lost = e.downcast_ref::<WorkerLost>().unwrap_or_else(|| panic!("waits end as WorkerLost: {e:#}"));
        assert!(lost.last.contains("offline"), "{}", lost.last);
        // Admitted, then removed a moment ago: the daemon's tombstone (`forbidden: … was just
        // revoked`) is a wait, not an escalation.
        let me = crate::worker::paired::laptop_key(laptop.path()).unwrap();
        w.admit(&me, "laptop").await;
        crate::worker::connector::cli::cancel_principal(w.root.path(), &crate::worker::proto::key_principal(&me.public)).await.unwrap();
        let e = exec(p, Duration::from_millis(400)).conn().await.err().unwrap();
        let lost = e.downcast_ref::<WorkerLost>().unwrap_or_else(|| panic!("the tombstone waits: {e:#}"));
        assert!(lost.last.contains("was just revoked"), "{}", lost.last);
    }

    /// A finished agent op whose result is spilled, fetched while a drain is held: the refused
    /// op is the `blob_get`, so the agent op and its verdict are kept for the resume.
    #[tokio::test]
    async fn a_spilled_result_is_fetched_during_a_drain_and_the_op_is_kept() {
        let (laptop, worker, d, r) = pair().await;
        let r = Arc::new(r);
        // `FakeExecutor` returns `input.output`: over BLOB_INLINE_MAX, so the daemon spills it.
        // 10 lines 200 ms apart: the drain is certainly set while the job still runs.
        let mut spec = job(&lines(10), 200);
        spec.input["output"] = json!({"big": "b".repeat(1_200_000)});
        let follow = {
            let r = r.clone();
            tokio::spawn(async move { r.agent_job(spec, "big-op", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await })
        };
        assert_eq!(status_becomes(&d, "big-op", "running").await, "running");
        let mut admin = hold_drain(worker.path(), "x").await;
        assert_eq!(admin.recv().await, Some(Msg::Running(1)), "the drain was set while big-op ran");
        // The job ends; fetching its spilled result is a new op, refused like any other (R1a decision 3).
        let e = follow.await.unwrap().unwrap_err();
        assert_eq!(d.daemon.ops.status("big-op").unwrap().map(|s| s.as_str()), Some("done"));
        let refused = crate::worker::refused_op(&e).unwrap_or_else(|| panic!("a start-time refusal: {e:#}")).to_string();
        assert_ne!(refused, "big-op", "the refused op is the blob_get, not the agent op");
        assert!(!crate::worker::forgets(Some("big-op"), &e), "Flow keeps the agent op");
        assert!(laptop.path().join("data/workers/ops/big-op.seq").exists(), "its verdict is kept for the resume");
        assert_eq!(pending_cancels(laptop.path()), 0);
        // After the update the resume fetches the result without starting the job again.
        drop(admin);
        let mut out = None;
        for _ in 0..50 {
            match r.resume_job("big-op", "job-1", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await {
                Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(Duration::from_millis(50)).await,
                o => {
                    out = Some(o);
                    break;
                }
            }
        }
        assert_eq!(out.expect("the drain lifted").unwrap().output.unwrap()["big"].as_str().map(str::len), Some(1_200_000));
    }

    /// Uploads made before the agent op's own start (a big input's `blob_put`, a shell's
    /// `box_files`) refused by a drain: the agent op was never created either, so the error
    /// names it and Flow forgets it. Not retried (a drain is a wait), nothing to cancel.
    #[tokio::test]
    async fn an_upload_refused_before_the_agent_start_names_the_agent_op() {
        let (laptop, worker, _d, r) = pair().await;
        let admin = hold_drain(worker.path(), "0.1.0-alpha.7").await;
        let mut big = job(&lines(1), 0);
        big.input["pad"] = json!("p".repeat(proto::BLOB_INLINE_MAX + 1));
        let e = r.agent_job(big, "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(crate::worker::refused_op(&e), Some("op-big"), "{e:#}");
        assert!(crate::worker::forgets(Some("op-big"), &e));
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
        let shell = crate::worker::testing::shell_job(&wt, vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }]);
        let e = r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(crate::worker::refused_op(&e), Some("op-shell"), "{e:#}");
        let ops = std::fs::read_dir(worker.path().join("data/worker/ops")).map_or(0, |d| d.count());
        assert_eq!(ops, 0, "no op was created");
        assert_eq!(pending_cancels(laptop.path()), 0);
        drop(admin);
    }

    /// The same for a `repair:` refusal (a broken update state on the worker): the upload's refusal names the
    /// never-started agent op, so Flow forgets it, and after the repair the job starts fresh with its own args.
    #[tokio::test]
    async fn an_upload_refused_for_a_repair_names_the_agent_op() {
        let (laptop, worker, gate) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = gate.path().join("state.json");
        std::fs::write(&state, "{not json").unwrap();
        let _d = daemon::spawn_gated(worker.path(), state.clone()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        let mut big = job(&lines(1), 0);
        big.input["pad"] = json!("p".repeat(proto::BLOB_INLINE_MAX + 1));
        let e = r.agent_job(big.clone(), "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::WorkerRefused>().is_some(), "{e:#}");
        assert_eq!(crate::worker::refused_op(&e), Some("op-big"), "{e:#}");
        assert!(crate::worker::forgets(Some("op-big"), &e));
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
        let files = vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }];
        let shell = crate::worker::testing::shell_job(&wt, files.clone());
        let e = r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
        assert_eq!(crate::worker::refused_op(&e), Some("op-shell"), "{e:#}");
        assert!(crate::worker::forgets(Some("op-shell"), &e));
        let ops = std::fs::read_dir(worker.path().join("data/worker/ops")).map_or(0, |d| d.count());
        assert_eq!(ops, 0, "no op was created");
        assert_eq!(pending_cancels(laptop.path()), 0);
        // Repaired: the same ops start fresh, with their input and files.
        std::fs::remove_file(&state).unwrap();
        let out = r.agent_job(big, "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
        assert!(out.output.is_some(), "{out:?}");
        let shell = crate::worker::testing::shell_job(&wt, files);
        r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
    }

    #[test]
    fn paired_deadlines_scale_with_size() {
        let rate = 64 << 10;
        let stall = Duration::from_secs(25);
        assert_eq!(scaled_encoded(stall, 1 << 20, rate), stall, "a 1 MiB line keeps 25 s");
        assert_eq!(scaled_encoded(stall, 4 << 20, rate).as_secs(), 64, "a 4 MiB line at the floor");
        let blob = scaled_encoded(Duration::from_secs(600), (256u64 << 20).div_ceil(3) * 4, rate); // ceil(5461.3)
        assert_eq!(blob.as_secs(), 5462, "a 256 MiB blob, as base64");
        assert_eq!(write_deadline(1 << 20, false), WRITE_STALL);
        assert_eq!(blob_deadline(1 << 20, false), Duration::from_secs(600));
        assert_eq!(write_deadline(4 << 20, false), WRITE_STALL, "ssh and command: never scale");
        assert_eq!(blob_deadline(256 << 20, false), Duration::from_secs(600));
        assert_eq!(write_deadline(4 << 20, true), scaled_encoded(WRITE_STALL, 4 << 20, PAIRED_RATE));
        assert_eq!(blob_deadline(256 << 20, true), scaled_encoded(Duration::from_secs(600), (256u64 << 20).div_ceil(3) * 4, PAIRED_RATE));
    }

    /// Bytes of one line arrive slowly: a paired connection whose clock moves stays up, a plain one dies.
    #[tokio::test]
    async fn a_paired_connection_lives_on_decrypted_bytes_not_lines() {
        for paired in [true, false] {
            let (ours, mut theirs) = tokio::io::duplex(1 << 16);
            let (r, w) = tokio::io::split(ours);
            let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
            let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), None, None, alive.clone(), None);
            let feed = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                for _ in 0..25 {
                    let _ = theirs.write_all(b"xxxx").await; // never a newline
                    if let Some(a) = &alive {
                        a.store(now_ms(), Ordering::SeqCst)
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                theirs
            });
            tokio::time::sleep(SILENCE_LIMIT + Duration::from_secs(1)).await;
            assert_eq!(c.is_dead(), !paired, "paired: {paired}");
            c.kill();
            drop(feed.await.unwrap());
        }
    }

    /// The connector pings every 30 s and a slow outgoing line holds back the daemon's pong:
    /// a paired connection's clock gets `PAIRED_SILENCE_LIMIT` (45 s), not `SILENCE_LIMIT`.
    #[tokio::test]
    async fn a_paired_connection_gets_the_longer_silence_limit() {
        assert!(PAIRED_SILENCE_LIMIT > SILENCE_LIMIT + Duration::from_secs(1));
        let (ours, _theirs) = tokio::io::duplex(1 << 16);
        let (r, w) = tokio::io::split(ours);
        let alive = Some(Arc::new(AtomicU64::new(now_ms())));
        let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), None, None, alive, None);
        tokio::time::sleep(SILENCE_LIMIT + Duration::from_millis(500)).await;
        assert!(!c.is_dead(), "past SILENCE_LIMIT, within the paired one");
        tokio::time::sleep(PAIRED_SILENCE_LIMIT - SILENCE_LIMIT + Duration::from_millis(500)).await;
        assert!(c.is_dead(), "past the paired silence limit");
        c.kill();
    }

    /// A 2 MiB line toward a reader at 512 KiB/s takes 4 s: past WRITE_STALL (2 s in tests), within the scaled 8 s.
    #[tokio::test]
    async fn a_paired_write_gets_the_scaled_deadline() {
        for paired in [true, false] {
            let (ours, theirs) = tokio::io::duplex(64 << 10);
            let (r, w) = tokio::io::split(ours);
            let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
            let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), None, None, alive.clone(), None);
            let (mut tr, mut tw) = tokio::io::split(theirs);
            // Reads the slow way: 64 KiB every 125 ms, 512 KiB/s.
            let reader = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = vec![0u8; 64 << 10];
                loop {
                    if matches!(tr.read(&mut buf).await, Ok(0) | Err(_)) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(125)).await;
                }
            });
            // Keeps both silence clocks fresh, so only the write deadline can end the connection:
            // a complete line every 500 ms, and the paired clock every 100 ms.
            let keep = tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                for i in 0..60u64 {
                    if i % 5 == 0 && tw.write_all(b"{\"pong\":1}\n").await.is_err() {
                        return;
                    }
                    if let Some(a) = &alive {
                        a.store(now_ms(), Ordering::SeqCst)
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
            assert!(c.send(Msg::Error("e".repeat(2 << 20))).await);
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(c.is_dead(), !paired, "paired: {paired}");
            c.kill();
            for h in [reader, keep] {
                h.abort();
                let _ = h.await;
            }
        }
    }

    /// A worker grant on the laptop for server `loki` (deadline `deadline` s), as flow makes it.
    fn grant(laptop: &Path, deadline: u64) -> crate::runner::McpJob {
        let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}}}").unwrap();
        let mut a = crate::worker::testing::agent();
        a.timeout_secs = 600;
        let tools = [("loki".to_string(), vec!["q".to_string()])].into();
        let m = crate::mcp::worker_grant(laptop, &cfg, "K-1-lead-x", &a, &tools).unwrap();
        // Short deadlines for tests: rewrite the record's.
        let id = m.grant.clone().unwrap();
        let p = laptop.join(format!("data/mcp/worker/{id}.json"));
        let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        v["deadlines"]["loki"] = json!(deadline);
        std::fs::write(&p, v.to_string()).unwrap();
        m
    }

    /// Grant record `id` once it is live (or after 5 s).
    async fn live_record(laptop: &Path, id: &str) -> crate::mcp::WorkerGrant {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match crate::mcp::load_worker_grant(laptop, id) {
                Ok(g) if g.expires.is_some() || Instant::now() > deadline => return g,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    async fn mcp_pair(mode: crate::worker::testing::HttpMode) -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor, crate::worker::testing::FakeHttp) {
        let gw = crate::worker::testing::FakeHttp::start(mode).await;
        let (laptop, worker, d, r) = pair().await;
        let r = r.with_mcp_endpoint(&gw.url);
        (laptop, worker, d, r, gw)
    }

    fn mcp_spec(worker: &Path, m: &crate::runner::McpJob, calls: Value) -> JobSpec {
        let mut spec = job(&lines(1), 0);
        spec.mcp = Some(m.clone());
        spec.input = json!({"mcp_calls": calls, "mcp_socket": crate::worker::mcp_fwd::socket_path(worker)});
        spec
    }

    #[tokio::test]
    async fn an_mcp_probe_goes_through_the_worker_to_the_laptops_gateway() {
        let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Tools(3)).await;
        let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}, l: {}}}").unwrap();
        let m = crate::mcp::probe_grant(laptop.path(), &cfg, "loki").unwrap();
        assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a probe's grant is live at once");
        assert_eq!(r.mcp_probe("loki", &m).await.unwrap(), 3);
        let methods: Vec<String> = gw.seen().iter().map(|s| serde_json::from_slice::<Value>(&s.body).unwrap()["method"].as_str().unwrap().into()).collect();
        assert_eq!(methods, ["initialize", "tools/list"]);
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "revoked after the probe");
        let _ = worker;
    }

    #[tokio::test]
    async fn an_mcp_call_reaches_the_laptops_gateway_under_its_grant_and_comes_back() {
        let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "q"}}}]));
        // A few lines before the call: time to see the record while the job runs.
        (spec.input["lines"], spec.input["gap_ms"]) = (json!(lines(4)), json!(100));
        let exec: &dyn Executor = &r;
        let before = crate::db::now() as u64;
        let mut on_line = |_: &str, _: &Signal| {};
        let (out, g) = tokio::join!(exec.agent_job(spec, "op-m1", &mut on_line, Arc::new(|_, _| {})),
            live_record(laptop.path(), m.grant.as_deref().unwrap()));
        assert_eq!(out.unwrap().output.unwrap()["mcp_replies"][0]["result"]["echo"].as_u64().map(|n| n > 0), Some(true));
        let seen = gw.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path, "/loki");
        let h = |n: &str| seen[0].headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        assert_eq!(h("host").as_deref(), Some("127.0.0.1"), "the gateway allows only its own host names");
        assert_eq!(h("authorization"), Some(format!("Bearer {}", m.key)));
        assert_eq!(g.op.as_deref(), Some("op-m1"));
        assert!(g.expires.is_some_and(|e| e >= before + 900), "live from the job's start");
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a confirmed finish revokes it");
        exec.ack("op-m1").unwrap();
        let seq = std::fs::read_dir(laptop.path().join("data/workers/ops")).into_iter().flatten().flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect::<String>();
        assert!(!seq.contains(&m.key) && !seq.contains("tools/call"), "nothing of the call is kept here either");
    }

    #[tokio::test]
    async fn a_verdict_revokes_the_ops_grant_before_any_ack() {
        let (laptop, worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/call"}}]));
        let exec: &dyn Executor = &r;
        let out = exec.agent_job(spec, "op-v", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "the verdict ends the grant, not the ack");
        assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
        // The result stays until the ack. A crash after it was stored but before the revoke:
        // the restored grant goes again when the stored result is read.
        let again = grant(laptop.path(), 5);
        exec.mcp_restore("op-v", again.grant.as_deref().unwrap()).unwrap();
        r.relay.started("op-v");
        assert!(crate::mcp::grant_path(laptop.path(), &again.key).exists());
        let resumed = exec.resume_job("op-v", "job-1", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(format!("{resumed:?}"), format!("{out:?}"), "the stored result");
        assert!(!crate::mcp::grant_path(laptop.path(), &again.key).exists());
        assert!(crate::mcp::load_worker_grant(laptop.path(), again.grant.as_deref().unwrap()).is_err());
    }

    #[tokio::test]
    async fn an_error_the_run_takes_as_settled_revokes_the_ops_grant() {
        let (laptop, _worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        let exec: &dyn Executor = &r;
        exec.mcp_restore("op-s", m.grant.as_deref().unwrap()).unwrap();
        r.relay.started("op-s");
        // An op this side can't follow (its seq file is unreadable): the run forgets it, so
        // nothing after this would revoke its grant if a crash came first.
        std::fs::create_dir_all(laptop.path().join("data/workers/ops")).unwrap();
        std::fs::write(laptop.path().join("data/workers/ops/op-s.seq"), "not json").unwrap();
        let e = exec.resume_job("op-s", "job-1", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap_err();
        assert!(crate::worker::settled_err(&e), "{e:#}");
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
        assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
    }

    /// A worker that starts every op and then never ends one: its blob transfers never finish.
    /// The ids of the ops it is told to cancel go to the receiver.
    async fn stalling_worker(dir: &Path) -> (PathBuf, mpsc::UnboundedReceiver<String>) {
        let sock = dir.join("stall.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (cancel_tx, cancels) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r).lines();
            r.next_line().await.unwrap();
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
            while let Ok(Some(l)) = r.next_line().await {
                match proto::decode(&l) {
                    Ok(Msg::Start { id, .. }) => proto::write_msg(&mut w, &Msg::Started { id, status: "running".into(), seq: 0 }).await.unwrap(),
                    Ok(Msg::Cancel { id }) => { let _ = cancel_tx.send(id); }
                    _ => {}
                }
            }
        });
        (sock, cancels)
    }

    #[tokio::test]
    async fn an_mcp_exchange_whose_blobs_stall_ends_by_its_deadline_and_frees_its_slot() {
        let laptop = tempfile::tempdir().unwrap();
        let (sock, mut cancels) = stalling_worker(laptop.path()).await;
        let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Big(2 << 20)).await;
        let r = RemoteExecutor::new("t", laptop.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast()).with_mcp_endpoint(&gw.url);
        let m = grant(laptop.path(), 1);
        r.relay.register("op-b", m.grant.as_deref().unwrap()).unwrap();
        let conn = r.conn().await.unwrap();
        let auth = vec![("authorization".to_string(), format!("Bearer {}", m.key))];
        let body = br#"{"jsonrpc":"2.0","id":9}"#;
        // A request blob the worker never finishes sending: not made, by the deadline.
        let call = McpCall { req: "q1".into(), op: "op-b".into(), server: "loki".into(), headers: auth.clone(), body: String::new(),
            blob: Some(proto::BlobRef::of("b1", body)) };
        let t = Instant::now();
        let reply = tokio::time::timeout(Duration::from_secs(5), r.relay.answer(&conn, call)).await.expect("bounded by the deadline");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::NOT_MADE), "{v}");
        assert!(gw.seen().is_empty(), "never sent after the deadline");
        assert!(tokio::time::timeout(Duration::from_secs(2), cancels.recv()).await.unwrap().is_some(), "its transfer is cancelled");
        assert!(conn.tunnels.lock().unwrap().is_empty() && conn.subs.lock().unwrap().is_empty(), "nothing of it is left");
        // A reply blob the worker never takes: outcome unknown (the request went), by the deadline.
        let call = McpCall { req: "q2".into(), op: "op-b".into(), server: "loki".into(), headers: auth, body: B64.encode(body), blob: None };
        let t = Instant::now();
        let reply = tokio::time::timeout(Duration::from_secs(5), r.relay.answer(&conn, call)).await.expect("bounded by the deadline");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN), "{v}");
        assert_eq!(gw.seen().len(), 1);
        assert!(tokio::time::timeout(Duration::from_secs(2), cancels.recv()).await.unwrap().is_some(), "its upload is cancelled");
        assert!(conn.subs.lock().unwrap().is_empty(), "nothing of it is left");
    }

    #[tokio::test]
    async fn a_call_that_doesnt_match_the_ops_grant_is_refused_on_the_laptop() {
        let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
        let conn = r.conn().await.unwrap();
        let call = |op: &str, server: &str, key: &str| McpCall { req: "q1".into(), op: op.into(), server: server.into(),
            headers: vec![("authorization".into(), format!("Bearer {key}"))], body: B64.encode(br#"{"id":1}"#), blob: None };
        for (op, server, key) in [("op-y", "loki", m.key.as_str()), ("op-x", "other", m.key.as_str()), ("op-x", "loki", "stolen-key-0123456789")] {
            let reply = r.relay.answer(&conn, call(op, server, key)).await;
            let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
            assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED), "{op} {server}");
        }
        assert!(gw.seen().is_empty(), "nothing reached the gateway");
    }

    #[tokio::test]
    async fn the_relay_sends_exactly_the_grants_key_and_refuses_a_second_authorization() {
        let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
        let conn = r.conn().await.unwrap();
        let call = |headers: Vec<(String, String)>| McpCall { req: "q1".into(), op: "op-x".into(), server: "loki".into(), headers, body: B64.encode(br#"{"id":1}"#), blob: None };
        let auth = |k: &str| ("Authorization".to_string(), format!("Bearer {k}"));
        // Two Authorization headers, the grant's first: refused, nothing sent.
        let reply = r.relay.answer(&conn, call(vec![auth(&m.key), auth("someone-elses-key-0123456789")])).await;
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
        assert!(gw.seen().is_empty());
        // One: the gateway sees the grant's key, once.
        r.relay.answer(&conn, call(vec![auth(&m.key)])).await;
        let seen = gw.seen();
        let auths: Vec<_> = seen[0].headers.iter().filter(|(k, _)| k == "authorization").collect();
        assert_eq!(auths.len(), 1);
        assert_eq!(auths[0].1, format!("Bearer {}", m.key));
    }

    #[tokio::test]
    async fn mcp_bodies_over_one_mib_travel_as_blobs_both_ways() {
        let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Big(3 << 20)).await;
        let m = grant(laptop.path(), 5);
        let pad = "z".repeat(2 << 20);
        let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "params": {"pad": pad}}}]));
        let exec: &dyn Executor = &r;
        let out = exec.agent_job(spec, "op-big-mcp", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(out.output.unwrap()["mcp_replies"][0]["result"]["pad"].as_str().map(str::len), Some(3 << 20));
        assert!(gw.seen()[0].body.len() > 2 << 20, "the gateway got the whole request");
        assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).map_or(0, |d| d.count()), 0, "both blobs taken");
    }

    #[tokio::test]
    async fn a_gateway_that_never_answers_gives_outcome_unknown_once() {
        let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Hang).await;
        let m = grant(laptop.path(), 1);
        let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 4, "method": "tools/call"}}]));
        let exec: &dyn Executor = &r;
        let out = exec.agent_job(spec, "op-hang", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
        assert_eq!(out.output.unwrap()["mcp_replies"][0]["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
        assert_eq!(gw.seen().len(), 1, "sent once, never again");
    }

    #[tokio::test]
    async fn a_queued_mcp_job_holds_no_live_grant() {
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
        let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_mcp_endpoint(&gw.url));
        // One job slot: a slow job holds it.
        let (r1, slow) = (r.clone(), job(&lines(20), 100));
        let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let m = grant(laptop.path(), 5);
        let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
        spec.id = "job-2".into(); // its own job dir and transcript, apart from the slow job's "job-1"
        (spec.input["lines"], spec.input["gap_ms"]) = (json!(lines(4)), json!(100));
        let (r2, key) = (r.clone(), m.key.clone());
        let queued_at = crate::db::now() as u64;
        let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!crate::mcp::grant_path(laptop.path(), &key).exists(), "queued: no live grant, so no expiry runs");
        let queued = crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap();
        assert_eq!(queued.op.as_deref(), Some("op-queued"), "bound to its op while it waits");
        assert_eq!(queued.expires, None, "bound, not live");
        first.await.unwrap().unwrap();
        let g = live_record(laptop.path(), m.grant.as_deref().unwrap()).await;
        second.await.unwrap().unwrap();
        // The slow job ran ~2 s after `queued_at`: an expiry from the start is at least 1 s later.
        assert!(g.expires.unwrap() > queued_at + 600 + 300, "expiry from the start, after the wait");
    }

    #[tokio::test]
    async fn a_queued_mcp_job_that_is_stopped_forgets_its_grant_record() {
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
        let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
            .with_timing(fast()).with_mcp_endpoint(&gw.url));
        let (r1, slow) = (r.clone(), job(&lines(20), 100));
        let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let m = grant(laptop.path(), 5);
        let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
        spec.id = "job-2".into();
        let r2 = r.clone();
        let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap().op.as_deref(), Some("op-queued"));
        second.abort(); // a stop while it waits for the job slot: no worker op yet, so no cancel either
        let _ = second.await;
        assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err(), "the bound record goes with the job");
        first.await.unwrap().unwrap();
    }

    #[test]
    fn the_default_relay_answers_through_the_agent_listener_not_the_hosts_gateway_port() {
        let laptop = tempfile::tempdir().unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Command(vec!["true".into()]), 1).unwrap();
        assert_eq!(r.relay.endpoint(), "http://127.0.0.1:8782");
        assert_eq!(r.relay.endpoint(), crate::mcp::agent_endpoint());
        assert!(!r.relay.endpoint().contains("8781"), "8781 answers the host's own agents");
    }

    #[tokio::test]
    async fn a_call_on_an_expired_grant_is_refused_on_the_laptop() {
        let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        let id = m.grant.as_deref().unwrap();
        // A restored grant whose expiry has passed: `activate_worker_grant` writes no grant file.
        let p = laptop.path().join(format!("data/mcp/worker/{id}.json"));
        let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        v["expires"] = json!(crate::db::now() as u64 - 1);
        std::fs::write(&p, v.to_string()).unwrap();
        r.relay.register("op-old", id).unwrap();
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
        let conn = r.conn().await.unwrap();
        let call = McpCall { req: "q1".into(), op: "op-old".into(), server: "loki".into(),
            headers: vec![("authorization".into(), format!("Bearer {}", m.key))], body: B64.encode(br#"{"id":1}"#), blob: None };
        let reply = r.relay.answer(&conn, call).await;
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
        assert!(gw.seen().is_empty(), "nothing reached the gateway");
    }

    #[tokio::test]
    async fn the_laptop_refuses_a_fifth_call_in_flight_for_one_op() {
        let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Hang).await;
        let m = grant(laptop.path(), 5);
        r.relay.register("op-5", m.grant.as_deref().unwrap()).unwrap();
        let conn = r.conn().await.unwrap();
        let call = |i: usize| McpCall { req: format!("q{i}"), op: "op-5".into(), server: "loki".into(),
            headers: vec![("authorization".into(), format!("Bearer {}", m.key))], body: B64.encode(format!(r#"{{"id":{i}}}"#)), blob: None };
        // Four the gateway holds: past the worker's own limit, the laptop's stands on its own.
        let held: Vec<_> = (0..4).map(|i| {
            let (relay, conn, c) = (r.relay.clone(), conn.clone(), call(i));
            tokio::spawn(async move { relay.answer(&conn, c).await })
        }).collect();
        for _ in 0..200 {
            if gw.seen().len() == 4 { break; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(gw.seen().len(), 4);
        let reply = r.relay.answer(&conn, call(4)).await;
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
        assert!(v["error"]["message"].as_str().unwrap().contains("at most 4"), "{v}");
        assert_eq!(gw.seen().len(), 4, "the fifth never reached the gateway");
        held.iter().for_each(|h| h.abort());
    }

    #[tokio::test]
    async fn a_cancel_revokes_the_ops_grant_at_once() {
        let (laptop, _worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
        let m = grant(laptop.path(), 5);
        let id = m.grant.as_deref().unwrap();
        r.relay.register("op-c", id).unwrap();
        r.relay.started("op-c");
        assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists(), "live");
        // A stop (or a stale op): the grant ends before the worker even hears.
        Executor::cancel(&r, "op-c").await.unwrap();
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
        assert!(crate::mcp::load_worker_grant(laptop.path(), id).is_err(), "its record goes too");
    }

    #[tokio::test]
    async fn a_revoke_that_wins_the_race_leaves_no_live_grant() {
        let laptop = tempfile::tempdir().unwrap();
        let m = grant(laptop.path(), 5);
        let relay = Arc::new(super::mcp_relay::Relay::new(laptop.path(), "w", "http://127.0.0.1:1".into()));
        relay.register("op-r", m.grant.as_deref().unwrap()).unwrap();
        relay.revoke("op-r");
        relay.started("op-r"); // a late `started` for a revoked op
        assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
        assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
    }
}
