//! The connector layer between a laptop and a paired worker's connector (spec §4.2 steps 4-6,
//! §6.1, §6.2): JSON control messages beside the RPC bytes, the hello, and the byte pumps.

use anyhow::{anyhow, bail, Result};
use dat_remote::endpoint::{Endpoints, Via};
use dat_remote::noise::{Keypair, Link, Purpose, Secure, SecureRx, SecureTx};
use dat_remote::wire::{Frame, MAX_STREAM};
use dat_remote::ws::WsLink;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use crate::worker::proto::Range;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

/// The connector layer's JSON messages beside the RPC bytes (spec §6.1). One object per message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ctl {
    Hello(Hello),
    Welcome(Welcome),
    Refuse(Refuse),
    Ping(u64),
    Pong(u64),
    Eof(bool),
    Pair { controller: String },
    Paired(Value),
    Refused { why: String },
    Unpair {},
    Unpaired(bool),
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Hello {
    /// The laptop's highest protocol version: all a worker from before ranges reads.
    pub proto: u32,
    /// The laptop's protocol range (ADR 0017); absent from a laptop before ranges, which speaks `proto` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Range>,
    /// The laptop's optional message types (ADR 0017).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caps: Vec<String>,
    #[serde(default)]
    pub release: Option<String>,
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// The laptop's arch (R2d decision 1); absent from an R1 laptop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
}

impl Hello {
    /// This laptop's hello: its protocol range and caps, the rest left for the caller.
    pub fn ours() -> Hello {
        let p = crate::worker::proto::SUPPORTED;
        Hello { proto: p.max, protocol: Some(p), caps: crate::worker::proto::caps(), ..Default::default() }
    }

    /// The laptop's protocol range.
    pub fn range(&self) -> Range {
        self.protocol.unwrap_or(Range::exact(self.proto))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    pub worker: String,
    /// The worker's current release (null for a checkout).
    #[serde(default)]
    pub release: Option<String>,
    pub proto: u32,
    /// The open update attempt (R2d decision 9): `{"state", "to", "mode", "waiting_for"?}`; absent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Value>,
    /// Decision 7: `{"id", "expires_at"}` when the worker's relay token expires within 14 days or has expired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_token: Option<Value>,
}

/// A refusal kind of spec §8 and its fields; `extra` keeps the kind's own (`to`, `waiting_for`, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Refuse {
    pub kind: String,
    #[serde(default)]
    pub detail: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// The worker refused the hello: R1c turns it into `WorkerUpdating` or `WorkerRefused`.
#[derive(Debug)]
pub struct Refusal(pub Refuse);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "worker refused: {}: {}", self.0.kind, self.0.detail)
    }
}

impl std::error::Error for Refusal {}

/// The worker closed the link during the connector hello, with neither a welcome nor a
/// refusal: its daemon isn't there (restarting, or not started yet). Retry later.
#[derive(Debug)]
pub struct NoWelcome;

impl std::fmt::Display for NoWelcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the worker closed the connection during the connector hello (its daemon may be restarting)")
    }
}

impl std::error::Error for NoWelcome {}

/// Largest connector-layer JSON message (spec §6.1).
pub const JSON_CAP: usize = 64 << 10;
/// The encrypted `ping` interval (spec §4.2 step 6).
pub const PING_EVERY: Duration = if cfg!(test) { Duration::from_millis(200) } else { RELEASE_PING_EVERY };
/// `PING_EVERY` in a release build: the laptop's paired silence limit is pinned above it.
pub const RELEASE_PING_EVERY: Duration = Duration::from_secs(30);
/// Bytes queued toward the daemon per connection before the pump stops reading the link (§6.2).
pub const QUEUE_MAX: usize = 8 << 20;
/// The laptop's duplex buffer (§6.1).
pub const DUPLEX: usize = 1 << 20;
/// The laptop waits this long for `welcome`.
pub const HELLO_LIMIT: Duration = Duration::from_secs(10);
/// The worker closes a connection nothing decrypted on for this long (3 missed pings).
const WORKER_SILENCE: Duration = if cfg!(test) { Duration::from_secs(5) } else { Duration::from_secs(90) };
/// How long the pump waits for the down task to send a 4401 or hand back its sender.
const HANDOFF_LIMIT: Duration = Duration::from_secs(5);

/// This dat's release tag (`DAT_RELEASE` at build time), none for a dev build.
pub fn release() -> Option<String> {
    option_env!("DAT_RELEASE").map(String::from)
}

fn frame(m: &Ctl) -> Frame {
    Frame::Json(serde_json::to_value(m).expect("connector messages serialize: every map key is a string"))
}

fn parse(v: Value) -> Result<Ctl> {
    serde_json::from_value(v).map_err(|_| anyhow!("worker link: unexpected message"))
}

pub async fn send_ctl<L: Link>(s: &mut Secure<L>, m: &Ctl) -> Result<()> {
    s.send(&frame(m)).await
}

/// The next connector-layer message; stream bytes or a terminal frame here are an error.
pub async fn recv_ctl<L: Link>(s: &mut Secure<L>) -> Result<Option<Ctl>> {
    match s.recv().await? {
        None => Ok(None),
        Some(Frame::Json(v)) => parse(v).map(Some),
        Some(_) => bail!("worker link: unexpected bytes on the connector layer"),
    }
}

/// Laptop: send `hello`, wait for `welcome` (or `Refusal`), all within `HELLO_LIMIT`.
pub async fn client_hello<L: Link>(s: &mut Secure<L>, hello: &Hello) -> Result<Welcome> {
    hello_by(s, hello, tokio::time::Instant::now() + HELLO_LIMIT).await
}

/// `client_hello` ending by `deadline`, its send included. A close without an answer is
/// `NoWelcome` (a 4401 stays `ws::Refused`).
async fn hello_by<L: Link>(s: &mut Secure<L>, hello: &Hello, deadline: tokio::time::Instant) -> Result<Welcome> {
    let answer = tokio::time::timeout_at(deadline, async {
        send_ctl(s, &Ctl::Hello(hello.clone())).await?;
        recv_ctl(s).await
    })
    .await
    .map_err(|_| anyhow!("the worker didn't answer the connector hello in time"))?;
    match answer {
        Ok(Some(Ctl::Welcome(w))) => Ok(w),
        Ok(Some(Ctl::Refuse(r))) => Err(Refusal(r).into()),
        Ok(_) => Err(NoWelcome.into()),
        Err(e) if e.chain().any(|c| c.is::<dat_remote::ws::Refused>()) => Err(e),
        Err(e) => Err(e.context(NoWelcome)),
    }
}

type Queued = (Vec<u8>, OwnedSemaphorePermit);

/// The pump's queue toward the daemon's socket, bounded in bytes.
pub(crate) struct ByteQueue {
    max: usize,
    room: Arc<Semaphore>,
    tx: Mutex<Option<mpsc::UnboundedSender<Queued>>>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Queued>>,
}

impl ByteQueue {
    pub(crate) fn new(max: usize) -> ByteQueue {
        let (tx, rx) = mpsc::unbounded_channel();
        ByteQueue { max, room: Arc::new(Semaphore::new(max)), tx: Mutex::new(Some(tx)), rx: tokio::sync::Mutex::new(rx) }
    }

    /// Room for `len` bytes; cancel-safe. A chunk over `max` is a bug (parts are at most
    /// `MAX_STREAM`), so it is clamped rather than waited on forever.
    pub(crate) async fn reserve(&self, len: usize) -> OwnedSemaphorePermit {
        debug_assert!(len <= self.max, "a {len}-byte chunk over the {}-byte queue", self.max);
        let n = len.min(self.max) as u32;
        self.room.clone().acquire_many_owned(n).await.expect("the semaphore is never closed")
    }

    /// Queue bytes room was reserved for; dropped once the queue is closed.
    pub(crate) fn send_reserved(&self, bytes: Vec<u8>, permit: OwnedSemaphorePermit) {
        if let Some(tx) = self.tx.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = tx.send((bytes, permit));
        }
    }

    /// Waits for room, then queues.
    pub(crate) async fn push(&self, bytes: Vec<u8>) {
        let permit = self.reserve(bytes.len()).await;
        self.send_reserved(bytes, permit);
    }

    /// No more bytes: `pop` returns `None` once the queued ones are taken.
    pub(crate) fn close(&self) {
        self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// The next chunk (its room is freed), or `None` once closed and empty.
    pub(crate) async fn pop(&self) -> Option<Vec<u8>> {
        self.rx.lock().await.recv().await.map(|(b, _room)| b)
    }
}

/// Why a worker pump ended.
pub enum Ended<S> {
    Closed,
    Revoked,
    Unpair(SecureTx<S>),
}

/// What the worker's down task sends or does besides the daemon's bytes.
enum Down {
    Pong(u64),
    /// Close the link with 4401 `unknown controller`, then end.
    Revoke,
    /// End and hand the sender back.
    Stop,
}

enum UpEnd {
    Closed,
    Unpair,
}

/// The worker's liveness view of the laptop: when a message last decrypted, and whether the
/// up task is waiting on its own queue (our backpressure, not the laptop's silence).
struct Watch {
    base: Instant,
    heard_ms: AtomicU64,
    waiting: AtomicBool,
}

impl Watch {
    fn note(&self, at: Instant) {
        let ms = at.saturating_duration_since(self.base).as_millis() as u64;
        self.heard_ms.fetch_max(ms, Ordering::SeqCst);
    }

    fn silent(&self) -> bool {
        if self.waiting.load(Ordering::SeqCst) {
            return false;
        }
        let now = self.base.elapsed().as_millis() as u64;
        now.saturating_sub(self.heard_ms.load(Ordering::SeqCst)) > WORKER_SILENCE.as_millis() as u64
    }
}

/// Laptop → daemon: reads the link without ever waiting on the down direction.
async fn worker_up<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut rx: SecureRx<S>,
    queue: Arc<ByteQueue>,
    replies: mpsc::Sender<Down>,
    watch: Arc<Watch>,
) -> UpEnd {
    let mut eof = false;
    loop {
        let f = rx.recv().await;
        watch.note(rx.last_decrypted());
        match f {
            Ok(Some(Frame::Stream(b))) if !eof => {
                watch.waiting.store(true, Ordering::SeqCst);
                queue.push(b).await;
                watch.waiting.store(false, Ordering::SeqCst);
                // The laptop couldn't be heard while we didn't read: its silence starts now.
                watch.note(Instant::now());
            }
            Ok(Some(Frame::Json(v))) => match parse(v) {
                // Never wait on the down direction: with 8 pongs pending, the next ping is answered.
                Ok(Ctl::Ping(n)) => {
                    let _ = replies.try_send(Down::Pong(n));
                }
                // A laptop answering this side's pings: decrypting it was the point.
                Ok(Ctl::Pong(_)) => {}
                Ok(Ctl::Eof(true)) if !eof => {
                    eof = true;
                    queue.close();
                }
                Ok(Ctl::Unpair {}) => return UpEnd::Unpair,
                _ => return UpEnd::Closed,
            },
            _ => return UpEnd::Closed,
        }
    }
}

/// The queue into the daemon's socket; the laptop's EOF becomes the socket's half-close.
async fn worker_write(queue: Arc<ByteQueue>, mut w: tokio::net::unix::OwnedWriteHalf) -> std::io::Result<()> {
    while let Some(b) = queue.pop().await {
        w.write_all(&b).await?;
    }
    w.shutdown().await
}

/// Daemon → laptop, plus pongs, its own `ping` every `PING_EVERY` and the pump's orders. The
/// only task that awaits `tx.send`. The pings go down whatever waits up (spec §4.2 step 6): a
/// laptop whose own pings sit behind a long outgoing line still hears the worker.
async fn worker_down<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut tx: SecureTx<S>,
    mut r: tokio::net::unix::OwnedReadHalf,
    mut orders: mpsc::Receiver<Down>,
) -> Option<SecureTx<S>> {
    let mut buf = vec![0u8; MAX_STREAM];
    let mut eof = false;
    let mut pings = 0u64;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        let f = tokio::select! {
            _ = tick.tick() => {
                pings += 1;
                frame(&Ctl::Ping(pings))
            }
            n = r.read(&mut buf), if !eof => match n {
                Ok(0) => {
                    eof = true;
                    frame(&Ctl::Eof(true))
                }
                Ok(n) => Frame::Stream(buf[..n].to_vec()),
                Err(_) => return None,
            },
            o = orders.recv() => match o {
                Some(Down::Pong(n)) => frame(&Ctl::Pong(n)),
                Some(Down::Revoke) => {
                    tx.refuse("unknown controller").await;
                    return None;
                }
                Some(Down::Stop) => return Some(tx),
                None => return None,
            },
        };
        if tx.send(&f).await.is_err() {
            return None;
        }
    }
}

/// Worker: Noise ⇄ connector.sock until either side ends, `revoked` fires, or the laptop sends `unpair`.
/// Two independent directions (round-2 N3): neither a full queue toward the daemon nor a
/// blocked send toward the laptop ever stops the other direction.
pub async fn worker_pump<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut s: Secure<WsLink<S>>,
    sock: tokio::net::UnixStream,
    revoked: impl Future<Output = ()> + Send,
) -> Ended<S> {
    s.cap_json(JSON_CAP);
    let (tx, rx) = s.split();
    let (sr, sw) = sock.into_split();
    let watch = Arc::new(Watch { base: Instant::now(), heard_ms: AtomicU64::new(0), waiting: AtomicBool::new(false) });
    let queue = Arc::new(ByteQueue::new(QUEUE_MAX));
    let (orders, orders_rx) = mpsc::channel(8);
    let mut up = tokio::spawn(worker_up(rx, queue.clone(), orders.clone(), watch.clone()));
    let mut writer = tokio::spawn(worker_write(queue, sw));
    let mut down = tokio::spawn(worker_down(tx, sr, orders_rx));
    // A pump dropped mid-way (its connector stopped) takes its tasks, and so both legs, along.
    let _tasks = AbortOnDrop(vec![up.abort_handle(), writer.abort_handle(), down.abort_handle()]);
    let mut written = false;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    tokio::pin!(revoked);
    // Every arm that awaits `down` breaks out, so it is never polled after it completed.
    let end = loop {
        tokio::select! {
            _ = &mut revoked => {
                // Nothing the laptop sends after the revoke may reach the daemon, even while
                // the 4401 waits behind a down send.
                up.abort();
                writer.abort();
                let _ = tokio::time::timeout(HANDOFF_LIMIT, async {
                    if orders.send(Down::Revoke).await.is_ok() {
                        let _ = (&mut down).await;
                    }
                })
                .await;
                break Ended::Revoked;
            }
            u = &mut up => {
                if let Ok(UpEnd::Unpair) = u {
                    let handoff = tokio::time::timeout(HANDOFF_LIMIT, async {
                        orders.send(Down::Stop).await.ok()?;
                        (&mut down).await.ok().flatten()
                    });
                    if let Ok(Some(tx)) = handoff.await {
                        break Ended::Unpair(tx);
                    }
                }
                break Ended::Closed;
            }
            w = &mut writer, if !written => match w {
                Ok(Ok(())) => written = true,
                _ => break Ended::Closed,
            },
            _ = &mut down => break Ended::Closed,
            _ = tick.tick() => if watch.silent() {
                break Ended::Closed;
            },
        }
    };
    // Bytes still queued toward the daemon are dropped, not drained: callers must not assume
    // a laptop's last bytes reached the socket once the link ended.
    up.abort();
    writer.abort();
    down.abort();
    end
}

/// Aborts its tasks when dropped.
struct AbortOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.iter().for_each(tokio::task::AbortHandle::abort);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Duplex → the laptop's link, plus a `ping` every `PING_EVERY`. Says on `half` once the
/// duplex's EOF went out.
async fn client_up<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut tx: SecureTx<S>,
    mut r: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    half: mpsc::Sender<()>,
) {
    let mut buf = vec![0u8; MAX_STREAM];
    let mut eof = false;
    let mut pings = 0u64;
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + PING_EVERY, PING_EVERY);
    loop {
        let (f, last) = tokio::select! {
            n = r.read(&mut buf), if !eof => match n {
                Ok(0) => {
                    eof = true;
                    (frame(&Ctl::Eof(true)), true)
                }
                Err(_) => return,
                Ok(n) => (Frame::Stream(buf[..n].to_vec()), false),
            },
            _ = tick.tick() => {
                pings += 1;
                (frame(&Ctl::Ping(pings)), false)
            }
        };
        if tx.send(&f).await.is_err() {
            return;
        }
        if last {
            let _ = half.send(()).await;
        }
    }
}

/// The laptop's link → duplex. Notes each decrypted message in `heard`; says on `half` that the
/// worker's EOF arrived. A blocked duplex write stops reading the link, never the up direction.
async fn client_down<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut rx: SecureRx<S>,
    mut w: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    heard: Arc<AtomicU64>,
    half: mpsc::Sender<()>,
) {
    loop {
        let f = rx.recv().await;
        let ago = rx.last_decrypted().elapsed().as_millis() as u64;
        heard.fetch_max(now_ms().saturating_sub(ago), Ordering::SeqCst);
        match f {
            Ok(Some(Frame::Stream(b))) => {
                if w.write_all(&b).await.is_err() {
                    return;
                }
            }
            Ok(Some(Frame::Json(v))) => match parse(v) {
                // The connector's own pings (spec §4.2 step 6) only advance `heard`, above: a
                // pong would wait up behind whatever the laptop sends.
                Ok(Ctl::Pong(_) | Ctl::Ping(_)) => {}
                Ok(Ctl::Eof(true)) => {
                    let _ = w.shutdown().await;
                    let _ = half.send(()).await;
                }
                _ => return,
            },
            _ => return,
        }
    }
}

/// Laptop: Noise ⇄ the far half of a duplex; `heard` holds the ms (unix) of the last decrypted message.
pub async fn client_pump<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    s: Secure<WsLink<S>>,
    near: tokio::io::DuplexStream,
    heard: Arc<AtomicU64>,
) {
    let (tx, rx) = s.split();
    let (r, w) = tokio::io::split(near);
    let (half, mut halves) = mpsc::channel::<()>(2);
    let mut up = tokio::spawn(client_up(tx, r, half.clone()));
    let mut down = tokio::spawn(client_down(rx, w, heard, half));
    let _tasks = AbortOnDrop(vec![up.abort_handle(), down.abort_handle()]);
    // Both EOFs crossed: the connection is done, and dropping it closes the link.
    let mut done = 0;
    loop {
        tokio::select! {
            _ = &mut up => break,
            _ = &mut down => break,
            Some(()) = halves.recv() => {
                done += 1;
                if done == 2 {
                    break;
                }
            }
        }
    }
    up.abort();
    down.abort();
}

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// A laptop's connection to a paired worker, past the connector hello: the RPC's bytes.
/// `r` and `w` own its pump together: once both are dropped, the pump is aborted and the link
/// dropped, whatever the worker does. Shutting `w` down is a half-close; `r` still reads.
pub struct Opened {
    pub r: BoxRead,
    pub w: BoxWrite,
    pub via: Via,
    pub welcome: Welcome,
    /// The ms (unix) of the last message that decrypted.
    pub heard: Arc<AtomicU64>,
    /// The direct leg was tried and failed (R1c remembers a dead direct path).
    pub direct_failed: bool,
}

/// A failed open's context layer: whether the direct leg was tried and failed. A dial failure
/// always carries it; an error after the dial (a hello refusal, `NoWelcome`, a timeout)
/// carries it when the direct leg failed. Find it with `e.downcast_ref::<DirectFailed>()`.
#[derive(Debug, Clone, Copy)]
pub struct DirectFailed(pub bool);

impl std::fmt::Display for DirectFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0 { "the worker's direct address failed" } else { "no connection to the worker" })
    }
}

impl std::error::Error for DirectFailed {}

/// Aborts the laptop's pump when the last half of its connection is dropped.
struct PumpOwner(tokio::task::AbortHandle);

impl Drop for PumpOwner {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One half of an `Opened`, sharing the ownership of its pump.
struct Owned<T> {
    io: T,
    _pump: Arc<PumpOwner>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Owned<T> {
    fn poll_read(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Owned<T> {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// Direct first (3 s with a relay to fall back on), then `/v1/dial/<room>`; IK under the
/// pinned `key`; the connector hello; then `client_pump` on a 1 MiB duplex. Dial, Noise and
/// the hello end within `HELLO_LIMIT` (10 s) together.
///
/// Errors R1c maps (all found with `downcast_ref` on the error, through its context layers):
/// - `DirectFailed(bool)`: see its doc; a dial failure always has it.
/// - `ws::Refused(reason)`, a 4401 from the worker: `unknown controller` (not paired, or
///   removed), `clock skew`, `replayed handshake`, `key mismatch` (msg1 didn't decrypt under the
///   worker's key: the usual shape of a pin that isn't this worker's).
/// - `noise::KeyMismatch`: msg2 didn't decrypt under the pinned key (the other shape).
/// - `Refusal`: the worker refused the hello (`refuse {kind}`; R1: `no_updater`).
/// - `NoWelcome`: closed during the hello without an answer (its daemon isn't there): retry.
/// - `ws::RelayClosed(why)`: the relay turned the dial away for now (no connector on the
///   room: "host offline", "relay busy", "relay timed out"): retry.
///
/// Anything else is a dial or timeout error in words ("…timed out", "…in time").
pub async fn open_client(eps: &Endpoints, key: &[u8; 32], me: &Keypair, hello: &Hello) -> Result<Opened> {
    open_within(eps, key, me, hello, HELLO_LIMIT).await
}

async fn open_within(eps: &Endpoints, key: &[u8; 32], me: &Keypair, hello: &Hello, limit: Duration) -> Result<Opened> {
    let deadline = tokio::time::Instant::now() + limit;
    // With a relay, a failure is the relay leg's: a wrong machine at the direct address never
    // decides the outcome (spec §8 "falls back, none").
    let legs = dat_remote::endpoint::connect_legs(eps, "/v1/worker", "/v1/dial/", deadline, |l| async move {
        dat_remote::noise::connect_ik(l, me, key, Purpose::Worker).await
    })
    .await;
    let direct_failed = legs.direct_failed;
    let (mut s, via) = legs.result.map_err(|e| e.context(DirectFailed(direct_failed)))?;
    s.cap_json(JSON_CAP);
    let welcome = hello_by(&mut s, hello, deadline).await.map_err(|e| if direct_failed { e.context(DirectFailed(true)) } else { e })?;
    let (near, far) = tokio::io::duplex(DUPLEX);
    let heard = Arc::new(AtomicU64::new(now_ms()));
    let pump = Arc::new(PumpOwner(tokio::spawn(client_pump(s, far, heard.clone())).abort_handle()));
    let (r, w) = tokio::io::split(near);
    let (r, w) = (Owned { io: r, _pump: pump.clone() }, Owned { io: w, _pump: pump });
    Ok(Opened { r: Box::new(r), w: Box::new(w), via, welcome, heard, direct_failed })
}

/// The worker refused this pairing attempt: why.
#[derive(Debug)]
pub struct PairRefused(pub String);

impl std::fmt::Display for PairRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PairRefused {}

/// A pairing's 4401s in words: as `PairRefused`.
fn pair_refusal(e: anyhow::Error) -> anyhow::Error {
    let why = e.chain().find_map(|c| c.downcast_ref::<dat_remote::ws::Refused>()).map(|r| r.0.as_str());
    match why {
        Some("no pairing open") => PairRefused("no pairing is open on the worker: the code expired, or its `dat worker pair` ended".into()).into(),
        // The PSK didn't match (spec §5.2): another code's secret.
        Some("code used or expired") => {
            PairRefused("this code isn't the worker's open pairing: it was used, it expired, or a newer `dat worker pair` replaced it".into()).into()
        }
        _ => e,
    }
}

/// XXpsk3 under the code's key and secret, then `pair`; the worker's `paired` reply. The dial,
/// the handshake and the request go out within `HELLO_LIMIT`; then it waits for the answer (the
/// worker's owner confirms meanwhile) until the code's expiry plus 30 s.
///
/// Errors R1c maps: `PairRefused(why)` (the worker's words, or one of its 4401s worded:
/// no pairing open, another code), `noise::KeyMismatch` (the worker's key isn't the code's),
/// and the dial's errors as for `open_client` (without `DirectFailed`).
pub async fn pair_client(code: &crate::worker::paircode::WorkerCode, me: &Keypair, controller: &str) -> Result<Value> {
    anyhow::ensure!(code.is_pairing(), "an endpoints code pairs nothing: ask the worker's owner for `dat worker pair`");
    let (key, secret) = (code.key(), code.secret_bytes().expect("a pairing code has a secret"));
    let deadline = tokio::time::Instant::now() + HELLO_LIMIT;
    let legs = dat_remote::endpoint::connect_legs(&code.endpoints(), "/v1/worker", "/v1/dial/", deadline, |l| async move {
        dat_remote::noise::connect_pair_keys(l, me, &key, &secret, Purpose::Worker).await
    })
    .await;
    let (mut s, _) = legs.result.map_err(pair_refusal)?;
    s.cap_json(JSON_CAP);
    let sent = tokio::time::timeout_at(deadline, send_ctl(&mut s, &Ctl::Pair { controller: controller.into() }))
        .await
        .map_err(|_| anyhow!("the worker didn't take the pairing request in time"))?;
    if let Err(e) = sent {
        // A worker that refused msg3 may have closed before the request went out: its reason
        // is still on the link.
        let refused = tokio::time::timeout(Duration::from_secs(2), recv_ctl(&mut s)).await;
        return Err(pair_refusal(match refused {
            Ok(Err(r)) => r,
            _ => e,
        }));
    }
    let left = code.exp.unwrap_or(0).saturating_sub(crate::db::now()).max(0) as u64;
    let limit = Duration::from_secs(left + 30);
    let answer = tokio::time::timeout(limit, recv_ctl(&mut s)).await.map_err(|_| anyhow!("the worker didn't answer the pairing in {} s", limit.as_secs()))?;
    match answer.map_err(pair_refusal)? {
        Some(Ctl::Paired(v)) => Ok(v),
        Some(Ctl::Refused { why }) => Err(PairRefused(why).into()),
        _ => bail!("the worker closed the connection before it answered the pairing"),
    }
}

/// How long the laptop waits for `unpaired`, after the request went out.
pub const UNPAIR_LIMIT: Duration = Duration::from_secs(5);

/// The laptop's best-effort `unpair` (spec §5.5): IK under the pinned `key`, the connector
/// hello, `unpair`, all within `HELLO_LIMIT`; then up to 5 s for the answer.
///
/// `Ok(true)`: the worker removed this laptop's key (it answers once the removal and its
/// reload are done; it then closes the key's connections and cancels its running ops). `Ok(false)`
/// or a timeout: the outcome is unknown, not "the key stays". Errors as for `open_client`.
pub async fn unpair_client(eps: &Endpoints, key: &[u8; 32], me: &Keypair) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + HELLO_LIMIT;
    let legs = dat_remote::endpoint::connect_legs(eps, "/v1/worker", "/v1/dial/", deadline, |l| async move {
        dat_remote::noise::connect_ik(l, me, key, Purpose::Worker).await
    })
    .await;
    let direct_failed = legs.direct_failed;
    let (mut s, _) = legs.result.map_err(|e| e.context(DirectFailed(direct_failed)))?;
    s.cap_json(JSON_CAP);
    let hello = Hello::ours();
    hello_by(&mut s, &hello, deadline).await.map_err(|e| if direct_failed { e.context(DirectFailed(true)) } else { e })?;
    tokio::time::timeout_at(deadline, send_ctl(&mut s, &Ctl::Unpair {})).await.map_err(|_| anyhow!("the worker didn't take the unpair request in time"))??;
    let answer = tokio::time::timeout(UNPAIR_LIMIT, async {
        loop {
            match s.recv().await? {
                Some(Frame::Json(v)) => match parse(v)? {
                    Ctl::Unpaired(ok) => return Ok(ok),
                    Ctl::Ping(n) => send_ctl(&mut s, &Ctl::Pong(n)).await?,
                    _ => {}
                },
                Some(_) => {}
                None => return Ok(false),
            }
        }
    });
    answer.await.unwrap_or(Ok(false))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dat_remote::noise::{Keypair, Purpose};
    use dat_remote::wire::Frame;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// (laptop end, worker end) of one worker-purpose IK channel over a loopback WebSocket. The
    /// pumps take `Secure<WsLink<S>>`; `dat` doesn't depend on tokio-tungstenite, so the
    /// stream types stay `impl`.
    async fn secure_pair() -> (
        Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>,
        Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>,
    ) {
        let (worker, laptop) = (Keypair::generate(), Keypair::generate());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let wk = worker.clone();
        let srv = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
            match dat_remote::noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await.unwrap() {
                dat_remote::noise::Accepted::Device(s, _) => s,
                _ => panic!("a device handshake"),
            }
        });
        let link = dat_remote::ws::dial_path(&addr, "/v1/worker").await.unwrap();
        let cl = dat_remote::noise::connect_ik(link, &laptop, &worker.public, Purpose::Worker).await.unwrap();
        (cl, srv.await.unwrap())
    }

    const T: Duration = Duration::from_secs(5);

    /// The next pong, past the connector's own pings.
    pub(crate) async fn pong<L: Link>(s: &mut Secure<L>) -> u64 {
        loop {
            match recv_ctl(s).await.unwrap() {
                Some(Ctl::Ping(_)) => continue,
                Some(Ctl::Pong(n)) => return n,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn connector_messages_have_fixed_spellings() {
        let j = |m: &Ctl| serde_json::to_value(m).unwrap();
        assert_eq!(
            j(&Ctl::Hello(Hello { proto: 4, release: Some("0.1.0-alpha.6".into()), images: [("dat/agent-base".into(), "sha".into())].into(), arch: None, ..Default::default() })),
            json!({"hello": {"proto": 4, "release": "0.1.0-alpha.6", "images": {"dat/agent-base": "sha"}}})
        );
        let with_arch = json!({"hello": {"proto": 4, "release": "0.2.0", "images": {"dat/box": "b"}, "arch": "x86_64"}});
        let h: Ctl = serde_json::from_value(with_arch.clone()).unwrap();
        assert!(matches!(&h, Ctl::Hello(h) if h.arch.as_deref() == Some("x86_64")));
        assert_eq!(j(&h), with_arch, "arch round-trips");
        let r1: Ctl = serde_json::from_value(json!({"hello": {"proto": 4, "release": "0.1.0", "images": {}}})).unwrap();
        assert!(matches!(r1, Ctl::Hello(Hello { arch: None, .. })), "an R1 laptop's hello has no arch");
        assert_eq!(j(&Ctl::Welcome(Welcome { worker: "desk-pc".into(), release: None, proto: 4, update: None, relay_token: None })), json!({"welcome": {"worker": "desk-pc", "release": null, "proto": 4}}));
        let r: Ctl = serde_json::from_value(json!({"refuse": {"kind": "updating", "detail": "", "to": "0.1.0-alpha.7", "waiting_for": 2}})).unwrap();
        let Ctl::Refuse(r) = r else { panic!() };
        assert_eq!((r.kind.as_str(), r.extra["waiting_for"].as_u64()), ("updating", Some(2)));
        assert_eq!(j(&Ctl::Eof(true)), json!({"eof": true}));
        assert_eq!(j(&Ctl::Pair { controller: "laptop".into() }), json!({"pair": {"controller": "laptop"}}));
        assert_eq!(j(&Ctl::Unpair {}), json!({"unpair": {}}));
        assert_eq!(j(&Ctl::Ping(4)), json!({"ping": 4}));
    }

    #[tokio::test]
    async fn bytes_cross_both_pumps_in_order_with_eof_both_ways() {
        let (laptop, worker) = secure_pair().await;
        let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
        let (near, far) = tokio::io::duplex(DUPLEX);
        let heard = Arc::new(AtomicU64::new(0));
        let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock_conn, std::future::pending()).await, Ended::Closed) });
        let cp = tokio::spawn(client_pump(laptop, far, heard.clone()));
        let (mut nr, mut nw) = tokio::io::split(near);
        let (mut dr, mut dw) = sock_daemon.into_split();
        let up: Vec<u8> = (0..(4u32 << 20) + 17).map(|i| (i % 251) as u8).collect(); // a 4 MiB RPC line spans ~64 parts
        let up2 = up.clone();
        let writer = tokio::spawn(async move {
            nw.write_all(&up2).await.unwrap();
            nw.shutdown().await.unwrap();
        });
        let mut got = vec![];
        // 4 MiB through two Noise pumps in a debug build, maybe beside other test processes.
        const T: Duration = Duration::from_secs(20);
        tokio::time::timeout(T, dr.read_to_end(&mut got)).await.unwrap().unwrap();
        assert_eq!(got, up, "laptop → daemon, then the laptop's EOF as the socket's");
        dw.write_all(b"pong\n").await.unwrap();
        dw.shutdown().await.unwrap();
        let mut back = vec![];
        tokio::time::timeout(T, nr.read_to_end(&mut back)).await.unwrap().unwrap();
        assert_eq!(back, b"pong\n");
        writer.await.unwrap();
        assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
        tokio::time::timeout(T, cp).await.unwrap().unwrap();
        assert!(heard.load(Ordering::SeqCst) > 0, "decrypted messages were noted");
    }

    #[tokio::test]
    async fn the_worker_layer_refuses_terminal_frames_and_big_json() {
        for bad in [Frame::Term { session: 1, data: vec![1] }, Frame::Json(json!({"unpair": {"pad": "x".repeat(70_000)}}))] {
            let (mut laptop, worker) = secure_pair().await;
            let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
            let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, std::future::pending()).await, Ended::Closed) });
            laptop.send(&bad).await.unwrap();
            assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap(), "{bad:?} ends the connection");
        }
    }

    #[tokio::test]
    async fn a_revoked_connection_is_closed_with_4401() {
        let (mut laptop, worker) = secure_pair().await;
        let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let wp = tokio::spawn(async move {
            matches!(
                worker_pump(worker, sock, async {
                    let _ = rx.await;
                })
                .await,
                Ended::Revoked
            )
        });
        tx.send(()).unwrap();
        assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
        let e = tokio::time::timeout(T, laptop.recv()).await.unwrap().unwrap_err();
        assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
    }

    #[tokio::test]
    async fn pings_are_answered_beside_the_stream() {
        let (mut laptop, worker) = secure_pair().await;
        let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
        let wp = tokio::spawn(worker_pump(worker, sock, std::future::pending()));
        send_ctl(&mut laptop, &Ctl::Ping(7)).await.unwrap();
        assert_eq!(tokio::time::timeout(T, pong(&mut laptop)).await.unwrap(), 7);
        wp.abort();
        let _ = wp.await;
    }

    /// Spec §4.2 step 6, both ways: the connector pings the laptop every `PING_EVERY` on its
    /// own, also while the laptop's bytes (and pings) wait behind a full queue toward a daemon
    /// that doesn't read: the laptop still hears the worker (R1c G9).
    #[tokio::test]
    async fn the_connector_pings_while_its_up_queue_is_full() {
        let (laptop, worker) = secure_pair().await;
        let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
        let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
        let (mut tx, mut rx) = laptop.split();
        let sent = Arc::new(AtomicU64::new(0));
        let s2 = sent.clone();
        let up = tokio::spawn(async move {
            loop {
                if tx.send(&Frame::Stream(vec![1u8; 32 << 10])).await.is_err() {
                    return;
                }
                s2.fetch_add(32 << 10, Ordering::SeqCst);
            }
        });
        // The queue (8 MiB) and every buffer on the way are full: the laptop's sends stall.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let before = sent.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(500)).await;
            if before > QUEUE_MAX as u64 && sent.load(Ordering::SeqCst) == before {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the laptop's sends never stalled");
        }
        let mut pings = vec![];
        while pings.len() < 3 {
            match tokio::time::timeout(T, rx.recv()).await.expect("a ping within 5 s").unwrap() {
                Some(Frame::Json(v)) => match parse(v).unwrap() {
                    Ctl::Ping(n) => pings.push(n),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }
        assert!(pings.windows(2).all(|w| w[0] < w[1]), "{pings:?}");
        let stalled = sent.load(Ordering::SeqCst);
        assert!(stalled > QUEUE_MAX as u64, "still stalled: {stalled}");
        drop(sock_daemon);
        for h in [wp.abort_handle(), up.abort_handle()] {
            h.abort();
        }
        let _ = wp.await;
        let _ = up.await;
    }

    #[tokio::test]
    async fn the_queue_toward_the_daemon_is_bounded() {
        let q = ByteQueue::new(QUEUE_MAX);
        q.push(vec![0; QUEUE_MAX - 10]).await;
        let full = tokio::time::timeout(Duration::from_millis(200), q.push(vec![0; 11])).await;
        assert!(full.is_err(), "the pump stops reading the relay leg once 8 MiB wait");
        assert_eq!(q.pop().await.map(|b| b.len()), Some(QUEUE_MAX - 10));
        tokio::time::timeout(T, q.push(vec![0; 11])).await.unwrap();
    }

    /// A full queue toward a daemon that doesn't read must not stop the daemon → laptop direction.
    #[tokio::test]
    async fn a_full_up_queue_still_carries_bytes_down() {
        let (laptop, worker) = secure_pair().await;
        let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
        let (near, far) = tokio::io::duplex(DUPLEX);
        let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
        let cp = tokio::spawn(client_pump(laptop, far, Arc::new(AtomicU64::new(0))));
        let (mut nr, mut nw) = tokio::io::split(near);
        let (_dr, mut dw) = sock_daemon.into_split(); // the "daemon" never reads up
        // Far more than the queue plus every socket and duplex buffer on the way can hold.
        let up = tokio::spawn(async move {
            let _ = nw.write_all(&vec![1u8; QUEUE_MAX + (64 << 20)]).await;
            nw
        });
        let down: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect();
        let d2 = down.clone();
        let writer = tokio::spawn(async move {
            dw.write_all(&d2).await.unwrap();
            dw
        });
        let mut got = vec![0u8; down.len()];
        // Debug-build crypto on one thread: the down bytes finish only after the up queue filled.
        tokio::time::timeout(Duration::from_secs(30), nr.read_exact(&mut got)).await.expect("down bytes arrive while the up queue is full").unwrap();
        assert_eq!(got, down);
        for h in [wp.abort_handle(), cp.abort_handle(), up.abort_handle(), writer.abort_handle()] {
            h.abort()
        }
        let _ = wp.await;
        let _ = cp.await;
        let _ = up.await;
        let _ = writer.await;
    }

    /// While the 4401 waits behind a down send the laptop doesn't read, nothing more it sends
    /// reaches the daemon.
    #[tokio::test]
    async fn after_a_revoke_no_laptop_bytes_reach_the_daemon() {
        let (mut laptop, worker) = secure_pair().await;
        let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
        let (mut dr, mut dw) = sock_daemon.into_split();
        let (fire, rx) = tokio::sync::oneshot::channel::<()>();
        let wp = tokio::spawn(async move {
            matches!(
                worker_pump(worker, sock_conn, async {
                    let _ = rx.await;
                })
                .await,
                Ended::Revoked
            )
        });
        // The laptop never reads, so the down task ends up stuck in its send.
        let flood = tokio::spawn(async move {
            let _ = dw.write_all(&vec![2u8; 64 << 20]).await;
            dw
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        fire.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        laptop.send(&Frame::Stream(b"{\"start\":{}}\n".to_vec())).await.unwrap();
        let mut buf = [0u8; 64];
        // EOF, or a reset once the connector drops the socket with the flood unread.
        if let Ok(n) = tokio::time::timeout(T, dr.read(&mut buf)).await.expect("the socket closes at once") {
            assert_eq!(n, 0, "got {:?} after the revoke", String::from_utf8_lossy(&buf[..n]));
        }
        assert!(tokio::time::timeout(Duration::from_secs(10), wp).await.unwrap().unwrap());
        flood.abort();
        let _ = flood.await;
    }

    #[tokio::test]
    async fn client_hello_takes_a_welcome_a_refusal_or_times_out() {
        let (mut laptop, mut worker) = secure_pair().await;
        let hello = Hello { proto: 4, ..Default::default() };
        let w = Welcome { worker: "desk-pc".into(), release: None, proto: 4, update: None, relay_token: None };
        let answer = Ctl::Welcome(w.clone());
        let srv = tokio::spawn(async move {
            assert_eq!(recv_ctl(&mut worker).await.unwrap(), Some(Ctl::Hello(Hello { proto: 4, ..Default::default() })));
            send_ctl(&mut worker, &answer).await.unwrap();
            worker
        });
        assert_eq!(tokio::time::timeout(T, client_hello(&mut laptop, &hello)).await.unwrap().unwrap(), w);
        drop(srv.await.unwrap());

        let (mut laptop, mut worker) = secure_pair().await;
        let srv = tokio::spawn(async move {
            recv_ctl(&mut worker).await.unwrap();
            let r = serde_json::from_value(json!({"refuse": {"kind": "no_updater", "detail": "update dat on desk-pc"}})).unwrap();
            send_ctl(&mut worker, &r).await.unwrap();
            worker
        });
        let e = tokio::time::timeout(T, client_hello(&mut laptop, &hello)).await.unwrap().unwrap_err();
        let r = e.downcast_ref::<Refusal>().expect("a typed refusal");
        assert_eq!((r.0.kind.as_str(), e.to_string()), ("no_updater", "worker refused: no_updater: update dat on desk-pc".to_string()));
        drop(srv.await.unwrap());

        let (mut laptop, _worker) = secure_pair().await;
        // The worker never answers (HELLO_LIMIT itself is 10 s).
        let e = tokio::time::timeout(T, hello_by(&mut laptop, &hello, tokio::time::Instant::now() + Duration::from_millis(300))).await.unwrap().unwrap_err();
        assert!(e.to_string().contains("didn't answer the connector hello"), "{e:#}");
    }

    #[tokio::test]
    async fn an_unpair_hands_back_a_usable_sender() {
        let (mut laptop, worker) = secure_pair().await;
        let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
        let wp = tokio::spawn(worker_pump(worker, sock, std::future::pending()));
        send_ctl(&mut laptop, &Ctl::Unpair {}).await.unwrap();
        let Ended::Unpair(mut tx) = tokio::time::timeout(T, wp).await.unwrap().unwrap() else { panic!("not an unpair") };
        tx.send(&frame(&Ctl::Unpaired(true))).await.unwrap();
        assert_eq!(tokio::time::timeout(T, recv_ctl(&mut laptop)).await.unwrap().unwrap(), Some(Ctl::Unpaired(true)));
    }

    /// A connector that stops (its task aborted) ends both legs: the pump's own tasks go with it.
    #[tokio::test]
    async fn dropping_a_pump_ends_both_legs() {
        let (laptop, worker) = secure_pair().await;
        let (mut sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
        let (near, far) = tokio::io::duplex(DUPLEX);
        let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
        let cp = tokio::spawn(client_pump(laptop, far, Arc::new(AtomicU64::new(0))));
        tokio::time::sleep(Duration::from_millis(100)).await;
        wp.abort();
        let _ = wp.await;
        let mut buf = vec![];
        tokio::time::timeout(T, sock_daemon.read_to_end(&mut buf)).await.expect("the daemon's socket closes").unwrap();
        let (mut nr, _nw) = tokio::io::split(near);
        tokio::time::timeout(T, nr.read_to_end(&mut buf)).await.expect("the laptop's connection ends").unwrap();
        cp.abort();
        let _ = cp.await;
    }

    type WorkerEnd = Secure<WsLink<tokio::net::TcpStream>>;

    /// A worker's direct listener on 127.0.0.1 for one connection: IK under `worker`, then
    /// `then` with the channel.
    async fn fake_worker<F, Fut>(worker: &Keypair, then: F) -> (Endpoints, tokio::task::JoinHandle<()>)
    where
        F: FnOnce(WorkerEnd) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let eps = Endpoints::from(l.local_addr().unwrap().to_string());
        let wk = worker.clone();
        let h = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
            let Ok(dat_remote::noise::Accepted::Device(s, _)) = dat_remote::noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await else {
                panic!("a device handshake")
            };
            then(s).await
        });
        (eps, h)
    }

    async fn welcome(s: &mut WorkerEnd) {
        assert!(matches!(recv_ctl(s).await.unwrap(), Some(Ctl::Hello(_))));
        send_ctl(s, &Ctl::Welcome(Welcome { worker: "w".into(), release: None, proto: 4, update: None, relay_token: None })).await.unwrap();
    }

    /// Reads (pings, EOFs, bytes) until the laptop's side is gone.
    async fn until_closed(s: &mut WorkerEnd) {
        while let Ok(Some(_)) = s.recv().await {}
    }

    fn pin(k: &Keypair) -> [u8; 32] {
        k.public.clone().try_into().unwrap()
    }

    fn hello3() -> Hello {
        Hello { proto: 4, ..Default::default() }
    }

    /// Dropping both halves ends the connection even when the worker never sends its EOF.
    #[tokio::test]
    async fn dropping_an_opened_connection_ends_it_whatever_the_worker_does() {
        let (worker, laptop) = (Keypair::generate(), Keypair::generate());
        let (eps, srv) = fake_worker(&worker, |mut s| async move {
            welcome(&mut s).await;
            until_closed(&mut s).await;
        })
        .await;
        let o = open_within(&eps, &pin(&worker), &laptop, &hello3(), T).await.unwrap();
        drop(o);
        tokio::time::timeout(T, srv).await.expect("dropping both halves closed the link").unwrap();
    }

    /// The laptop's EOF is a half-close: what the worker sends after it still arrives.
    #[tokio::test]
    async fn a_half_closed_opened_connection_still_reads() {
        let (worker, laptop) = (Keypair::generate(), Keypair::generate());
        let (eps, srv) = fake_worker(&worker, |mut s| async move {
            welcome(&mut s).await;
            loop {
                match s.recv().await.unwrap() {
                    Some(Frame::Json(v)) if v == json!({"eof": true}) => break,
                    Some(_) => {}
                    None => panic!("closed before the laptop's EOF"),
                }
            }
            s.send(&Frame::Stream(b"late".to_vec())).await.unwrap();
            send_ctl(&mut s, &Ctl::Eof(true)).await.unwrap();
            until_closed(&mut s).await;
        })
        .await;
        let mut o = open_within(&eps, &pin(&worker), &laptop, &hello3(), T).await.unwrap();
        o.w.shutdown().await.unwrap();
        let mut got = vec![];
        tokio::time::timeout(T, o.r.read_to_end(&mut got)).await.unwrap().unwrap();
        assert_eq!(got, b"late");
        drop(o);
        tokio::time::timeout(T, srv).await.expect("the link closed").unwrap();
    }

    /// A WebSocket server for one connection on `path` that never answers; says when the
    /// laptop let go of the socket.
    async fn silent(path: &'static str) -> (String, tokio::sync::oneshot::Receiver<()>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let mut link = dat_remote::ws::accept_path(s, path).await.unwrap();
            while let Ok(Some(_)) = dat_remote::noise::Link::recv(&mut link).await {}
            let _ = tx.send(());
        });
        (addr, rx)
    }

    const ROOM: &str = "AAAAAAAAAAAAAAAAAAAAAA";

    /// Dial, Noise and the whole hello (its send too) end by the deadline, and the socket is let go.
    #[tokio::test]
    async fn a_silent_worker_is_given_up_on_in_time() {
        let (worker, laptop) = (Keypair::generate(), Keypair::generate());
        let limit = Duration::from_millis(500);
        let (direct, direct_closed) = silent("/v1/worker").await;
        let (relay, relay_closed) = silent("/v1/dial/AAAAAAAAAAAAAAAAAAAAAA").await;
        let relay_only = Endpoints { direct: None, relay: Some((format!("ws://{relay}"), ROOM.into())) };
        for (eps, closed) in [(Endpoints::from(direct), direct_closed), (relay_only, relay_closed)] {
            let t0 = std::time::Instant::now();
            let r = tokio::time::timeout(T, open_within(&eps, &pin(&worker), &laptop, &hello3(), limit)).await.expect("the open ends by its deadline");
            assert!(r.is_err() && t0.elapsed() < Duration::from_secs(3), "{eps:?}: {:?}", t0.elapsed());
            tokio::time::timeout(T, closed).await.expect("the socket was let go").unwrap();
        }
        // A worker that completes Noise, then never reads: the hello's send stalls.
        let (go, gone) = tokio::sync::oneshot::channel::<()>();
        let (eps, srv) = fake_worker(&worker, |mut s| async move {
            let _ = gone.await;
            until_closed(&mut s).await;
        })
        .await;
        let big = Hello { proto: 4, images: [("pad".to_string(), "x".repeat(24 << 20))].into(), ..Default::default() };
        let t0 = std::time::Instant::now();
        let r = tokio::time::timeout(T, open_within(&eps, &pin(&worker), &laptop, &big, limit)).await.expect("a stalled hello send ends by the deadline");
        assert!(r.is_err() && t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        go.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(30), srv).await.expect("the socket was let go").unwrap();
    }

    #[tokio::test]
    async fn a_silent_laptop_is_closed_after_worker_silence() {
        let (_laptop, worker) = secure_pair().await;
        let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
        let t0 = std::time::Instant::now();
        let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, std::future::pending()).await, Ended::Closed) });
        assert!(tokio::time::timeout(WORKER_SILENCE + T, wp).await.unwrap().unwrap());
        assert!(t0.elapsed() >= WORKER_SILENCE, "closed after {:?}", t0.elapsed());
    }
}
