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
pub(crate) mod tests;
