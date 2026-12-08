//! `dat worker daemon` (spec §4.1): owns the work on a worker. Listens on
//! `data/worker/daemon.sock` (0600, in a 0700 dir); each connection is a laptop session with a
//! reader task and a writer task. Ops run in their own tasks, so a dropped connection costs
//! nothing: the laptop follows them again after reconnecting. One daemon serves every laptop;
//! op ids are random, and a session's principal (`key:<id>` from the connector's preamble on
//! `connector.sock`, or an SSH laptop's `hello.client`) owns its ops, boxes, jobs and blobs
//! (relay spec §5.3, `op_access`). The `daemon.sock` refusals of a `key:` principal stop
//! `dat worker rpc` from naming one; they don't stop a process of the worker's own Unix user,
//! which can open the 0600 `connector.sock` and write any preamble, so they are no security
//! boundary against that user (plan decision 12). Everything an op gets from a laptop is
//! checked here before the executor sees it.

use super::ops::{Meta, OpResult, OpStore, Status};
use super::proto::{self, Line, Msg, SeqGate, LINE_MAX};
use super::tunnel;
use crate::executor::{Executor, GateKind, GateSpec, GitOp, JobSpec, LocalExecutor, SyncSpec, WorktreeSpec};
use crate::profile::{Boxes, PreloadImage};
use anyhow::{anyhow, bail, ensure, Context, Result};
use dat_core::stream::Signal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::AbortHandle;
#[cfg(test)]
use tokio::task::JoinHandle;

mod admin;
mod dispatch;
mod run_op;
mod session;
mod startup;
mod transfer;
mod worktrees;
use run_op::*;
use session::*;
pub use startup::*;
pub(crate) use transfer::*;

/// Messages queued for one connection; producers (followers, tunnel pumps) wait when it's full.
pub const OUT_CAP: usize = 256;
/// A connection that sends no `hello` within this long is dropped.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// How long `cancel_principal` refuses a new `via` for the principal it revoked (the tombstone).
pub(crate) const REVOKED_FOR: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(HELLO_TIMEOUT.as_secs() + 30) };
/// Follows one connection may run at once.
pub const MAX_FOLLOWS: usize = 64;

pub fn socket_path(root: &Path) -> PathBuf {
    root.join("data/worker/daemon.sock")
}

/// The connector's door to this daemon (0600): `via` preambles and `admin` only (relay spec §4.1).
pub fn connector_socket_path(root: &Path) -> PathBuf {
    root.join("data/worker/connector.sock")
}

/// Spec §5.3: between SSH sessions (and ops with no owner) anyone may, as before v4; a
/// paired principal on either side needs an exact match.
pub(crate) fn op_access(owner: Option<&str>, client: &str, paired: bool) -> bool {
    match owner {
        None => !paired,
        Some(o) => paired && o == client,
    }
}

/// Which socket a session came in on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Door {
    Daemon,
    Connector,
}

/// One laptop connection: who it is and where its messages go.
#[derive(Clone)]
pub(crate) struct Session {
    pub id: u64,
    /// The principal: `key:<id>` for a paired session, `hello.client` for an SSH one. Boxes
    /// it starts are its own.
    pub client: String,
    /// True for a `key:` principal (a connector.sock session with a preamble).
    pub paired: bool,
    /// The protocol version the hello agreed (ADR 0017): a message that changes within the
    /// supported range branches on it.
    #[allow(dead_code)] // one version is supported today
    pub version: u32,
    pub tx: mpsc::Sender<Msg>,
    /// At most `MAX_FOLLOWS` follows at once on this connection.
    follows: Arc<Semaphore>,
    /// One `status` answer at a time on this connection, from the ask until its reply is
    /// queued: a laptop that asks and never reads holds one answer, never a pile of them.
    status: Arc<Semaphore>,
}

impl Session {
    async fn send(&self, m: Msg) {
        let _ = self.tx.send(m).await;
    }
}

#[cfg(test)]
impl Session {
    pub(crate) fn for_test(id: u64, client: &str, tx: mpsc::Sender<Msg>) -> Session {
        Session { id, client: client.into(), paired: proto::is_key_principal(client), version: proto::VERSION, tx, follows: Arc::new(Semaphore::new(MAX_FOLLOWS)), status: Arc::new(Semaphore::new(1)) }
    }
}

/// An op running in this process: followers wait on `notify` (the next seq, or `u64::MAX` once
/// it ended).
struct Live {
    notify: watch::Sender<u64>,
    task: AbortHandle,
}

/// One git tunnel end on this worker: a pipe socket (the worker's fetch) or upload-pack
/// (the laptop's fetch-back).
pub(crate) struct Tunnel {
    /// Bytes for the local end; `None` closes its input.
    to_local: mpsc::Sender<Option<Vec<u8>>>,
    /// The local end's output, pumped to the session that sends this tunnel's first chunk.
    from_local: Option<Box<dyn AsyncRead + Send + Unpin>>,
    owner: Option<u64>,
    /// The session that started the tunnel's op: the tunnel dies with it, owner or not, and
    /// only it may send the tunnel's chunks.
    op_session: u64,
    seq_in: SeqGate,
    /// The op the tunnel serves: it hears when the tunnel fails.
    op: String,
    /// Bytes this tunnel may still take, when capped (`box_files`: its manifest's total). A
    /// chunk past it fails the tunnel before it is queued, so nothing past the cap is buffered.
    budget: Option<u64>,
}

/// `m`'s guard, poisoned or not: `end_session` runs while a panic unwinds, maybe one that
/// poisoned `m`, and a second panic there would abort the daemon.
fn unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An admin session's drain (spec §9.4 step 3): while one is held, every `start` that would
/// create an op is refused `updating:`. It lives only as long as its admin session.
#[derive(Default)]
struct DrainState {
    /// The admin session whose drain is set, and the version its refusals name.
    held: Option<(u64, String)>,
    /// An `if_idle` drain waiting for no op to run.
    waiting: Option<(u64, String)>,
}

/// `{"drain": …}` of an admin request; without `if_idle`, the needed mode.
#[derive(Deserialize)]
struct DrainReq {
    to: String,
    #[serde(default)]
    if_idle: bool,
}

pub struct Daemon {
    pub root: PathBuf,
    name: String,
    exec: Arc<dyn Executor>,
    pub(crate) ops: OpStore,
    /// `dat` binary git runs as the tunnel pipe (code sync).
    pipe_exe: PathBuf,
    live: Mutex<HashMap<String, Live>>,
    pub(crate) tunnels: Mutex<HashMap<String, Tunnel>>,
    /// Tunnel id → (the `sync_code` op whose git fetch will run the pipe, its session).
    pub(crate) pipes: Mutex<HashMap<String, (String, u64)>>,
    /// Session id → its reader and writer tasks.
    sessions: Mutex<HashMap<u64, Vec<AbortHandle>>>,
    /// Paired session id → its `key:` principal, so `cancel_principal` can end its sessions.
    principals: Mutex<HashMap<u64, String>>,
    /// Principals `cancel_principal` revoked lately → until when a `via` naming them is refused.
    /// Taken only under `principals` (lock order: principals → revoked).
    revoked: Mutex<HashMap<String, tokio::time::Instant>>,
    next_session: AtomicU64,
    /// Paired sessions opened on connector.sock (a `via` then a `hello`); probes and admin sessions never count.
    paired_sessions: AtomicU64,
    /// The drain flag. Held by `start` from its drain check until its op is in `live`.
    /// Lock order: drain → sessions → live, never the reverse.
    drain: Mutex<DrainState>,
    /// `live.len()`, sent under the `live` guard on every change.
    running: watch::Sender<usize>,
    /// `data/worktrees` as given and resolved: a worktree's parent is exactly one of them.
    worktrees: Vec<PathBuf>,
    /// Held across owner-file writes and a reap's snapshot of them, so a reap can't take a box
    /// that is being claimed.
    owners_lock: tokio::sync::Mutex<()>,
    /// Worktree key → held for a whole agent job or gate, so one can't swap a workspace path
    /// for a symlink between another's checks and its mounts.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Held while a job dir's `.owner` is checked and written.
    jobs_lock: Mutex<()>,
    /// `FILES_AT_ONCE` permits: one per `box_files` shipment, from asking for its bytes until
    /// they are staged (or dropped).
    files_slots: Arc<Slots>,
    /// `BLOBS_AT_ONCE` permits: one per `blob_put` upload. Blobs stream to disk, so they don't
    /// take the in-RAM `files_slots`.
    blob_slots: Arc<Slots>,
    /// Status answers being prepared at once: each runs a few bounded docker calls.
    status_slots: Arc<Semaphore>,
    /// Status answers spawned and not yet queued, every session's.
    pub(crate) status_pending: AtomicUsize,
    /// The `docker` this daemon cleans up and thaws this root's boxes with. `None` in
    /// in-process tests: they must not touch the host's real containers.
    host_docker: Option<String>,
    /// `update/state.json` of this worker's asset home (decision 3), read by every `start` (the gate). `None` only
    /// when no home can be found (no absolute `HOME` nor home variable), when `DAT_WORKER_HOME` is relative (refused
    /// by `Layout::from_env`), and in in-process tests. A daemon that isn't
    /// a layout release (a checkout's, an SSH-spawned one) reads the environment's home, by default
    /// `~/.local/share/dat-worker`: a state there that names another root gates nothing, but a broken one closes it.
    update_state: Option<PathBuf>,
    /// This daemon's release, as its hello says and the gate compares: `link::release()`, or a test's.
    dat_release: Option<String>,
    /// Tests hold this to keep sessions from reading their first line: what a busy accept
    /// loop or an unscheduled reader looks like.
    #[cfg(test)]
    pub(crate) first_lines: tokio::sync::RwLock<()>,
    /// Tests: this many drain requests are refused (each one counts it down).
    #[cfg(test)]
    pub(crate) refuse_drains: std::sync::atomic::AtomicU32,
    /// Live MCP calls' routes (`mcp_fwd`): bearer key → its job's laptop connection.
    pub(crate) mcp: Arc<super::mcp_fwd::Routes>,
    /// The forwarder socket's accept task.
    mcp_listener: Mutex<Option<AbortHandle>>,
    /// This worker's tmux (ADR 0007): agent jobs run in sessions. `None`: as children, and a
    /// restart fails them.
    tmux: Option<Arc<dat_remote::server::term::Tmux>>,
}

pub struct Handle {
    pub daemon: Arc<Daemon>,
    #[cfg(test)]
    accept: Vec<JoinHandle<()>>,
    /// Ops the previous daemon left running, now failed with `WorkerRestarted`.
    pub restarted: Vec<(String, Meta)>,
    /// Agent jobs the previous daemon left running in tmux sessions, followed on (ADR 0007).
    pub adopted: Vec<String>,
}

#[cfg(test)]
impl Handle {
    /// Stops like SIGKILL would: no more connections, sessions dropped, op tasks aborted,
    /// nothing written. A daemon spawned on the same root afterwards fails those ops.
    pub fn kill(self) {
        self.halt();
    }

    /// `kill`, keeping the handle (a test's daemon that is down while the handle lives on).
    pub fn halt(&self) {
        self.accept.iter().for_each(JoinHandle::abort);
        if let Some(l) = self.daemon.mcp_listener.lock().unwrap().take() {
            l.abort();
        }
        for (_, tasks) in self.daemon.sessions.lock().unwrap().drain() {
            tasks.iter().for_each(AbortHandle::abort);
        }
        for (_, l) in self.daemon.live.lock().unwrap().drain() {
            l.task.abort();
        }
    }
}

/// Starts serving `root` in this process. Ops the previous daemon left running are failed.
/// In-process daemons are for tests; `run` is the real one.
#[cfg(test)]
pub async fn spawn(root: &Path, name: &str, exec: Arc<dyn Executor>, pipe_exe: PathBuf) -> Result<Handle> {
    serve(root, name, exec, pipe_exe, None, None, crate::worker::link::release(), None).await
}

/// `spawn` whose `start`s pass `gate` over `state_json` (decision 3: tests pass a temp file, never the real home).
#[cfg(test)]
pub async fn spawn_gated(root: &Path, state_json: PathBuf) -> Result<Handle> {
    let exec = Arc::new(crate::worker::testing::FakeExecutor);
    serve(root, "test-worker", exec, PathBuf::from("/nonexistent/dat"), None, Some(state_json), crate::worker::link::release(), None).await
}

/// `spawn_gated` whose hello and gate use `release` instead of `link::release()` (tests never depend on `DAT_RELEASE`).
#[cfg(test)]
pub async fn spawn_gated_with_release(root: &Path, state_json: PathBuf, release: &str) -> Result<Handle> {
    let exec = Arc::new(crate::worker::testing::FakeExecutor);
    serve(root, "test-worker", exec, PathBuf::from("/nonexistent/dat"), None, Some(state_json), Some(release.into()), None).await
}

/// `spawn` whose status reports `docker`'s (a `testing::labelled_docker`) images.
#[cfg(test)]
pub async fn spawn_reporting(root: &Path, name: &str, exec: Arc<dyn Executor>, pipe_exe: PathBuf, docker: &Path) -> Result<Handle> {
    serve(root, name, exec, pipe_exe, Some(docker.display().to_string()), None, crate::worker::link::release(), None).await
}

/// `spawn` with a (fake) host docker: stale cleanup, thaws.
#[cfg(test)]
async fn spawn_with_docker(root: &Path, exec: Arc<dyn Executor>, docker: &str) -> Result<Handle> {
    serve(root, "test-worker", exec, PathBuf::from("/nonexistent/dat"), Some(docker.into()), None, crate::worker::link::release(), None).await
}

/// `spawn_with_docker` with the (fake) tmux `tmux`: jobs run in sessions and are followed on.
#[cfg(test)]
async fn spawn_with_tmux(root: &Path, exec: Arc<dyn Executor>, docker: &str, tmux: &Path) -> Result<Handle> {
    let tmux = super::tmux::probe(root, tmux);
    serve(root, "test-worker", exec, PathBuf::from("/nonexistent/dat"), Some(docker.into()), None, crate::worker::link::release(), tmux).await
}

#[cfg(test)]
mod tests;
