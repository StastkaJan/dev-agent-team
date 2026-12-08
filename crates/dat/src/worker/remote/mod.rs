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

mod call;
mod conn;
mod connection;
mod executor;
mod transfer;
pub use conn::Conn;
use transfer::*;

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
}

impl Drop for RemoteExecutor {
    fn drop(&mut self) {
        self.drop_connection();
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

#[cfg(test)]
mod tests;
