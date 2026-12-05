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

/// How long a chunk may wait for a tunnel's local end before that tunnel fails. The session's
/// reader waits meanwhile (backpressure to the laptop), so this stays well below the laptop's
/// silence limit.
const TUNNEL_STALL: Duration = Duration::from_millis(if cfg!(test) { 1_000 } else { 15_000 });

/// How long `box_files` waits for each chunk, and for a free shipment slot, before it fails.
const FILES_WAIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });
/// A shipment's whole transfer, from its first chunk, and its wait for the key's turn: 8 MiB
/// takes seconds on a LAN, so a laptop that trickles can't hold its buffer for long. On a
/// `key:` session the transfer deadline scales with size (`deadline_for`); the turn wait doesn't.
const FILES_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 120 });
/// `box_files` shipments buffered at once on this worker, all laptops together: each holds at
/// most `files::MAX_TOTAL_BYTES` (8 MiB), so 32 MiB in all.
const FILES_AT_ONCE: usize = 4;
/// A `blob_put` upload's whole transfer: up to 256 MiB, streamed to disk. Scaled with size on
/// a `key:` session (`deadline_for`).
const BLOB_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 600 });
/// `blob_put` uploads at once on this worker, all laptops together.
const BLOBS_AT_ONCE: usize = 4;
/// Half the supported 1 Mbit/s floor (spec §6.2); 256 KiB/s in tests.
const SCALE_RATE: u64 = if cfg!(test) { 256 << 10 } else { RELEASE_SCALE_RATE };
/// `SCALE_RATE` in a release build: the laptop's `PAIRED_RATE` is pinned to it.
pub(crate) const RELEASE_SCALE_RATE: u64 = 64 << 10;
/// Local finishing or staging after a receive, at most (spec §6.2's margin).
const FINISH_MARGIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

/// `max(base, base64 bytes of raw / rate)`.
fn scaled_by(base: Duration, raw_bytes: u64, rate: u64) -> Duration {
    base.max(Duration::from_secs((raw_bytes.div_ceil(3) * 4).div_ceil(rate)))
}

/// `scaled_by(base, raw, SCALE_RATE)` on a `key:` session; `base` on an SSH one.
fn deadline_for(me: &Session, base: Duration, raw_bytes: u64) -> Duration {
    if me.paired { scaled_by(base, raw_bytes, super::scale_rate(SCALE_RATE)) } else { base }
}

/// How long a slot can be held: the first-chunk wait, the receive, a `box_files` turn wait, the finish.
fn slot_lifetime(receive: Duration, turn: bool) -> Duration {
    FILES_WAIT + receive + if turn { FILES_DEADLINE } else { Duration::ZERO } + FINISH_MARGIN
}

/// A counted set of transfer slots that remembers when each holder is done at the latest, so a
/// `key:` session can wait for a slow holder instead of giving up after `FILES_WAIT`.
pub(crate) struct Slots {
    sem: Arc<Semaphore>,
    /// Holder id -> when its slot is free at the latest.
    holders: Mutex<HashMap<u64, tokio::time::Instant>>,
    next: AtomicU64,
}

/// A held slot: frees the permit and its holder entry when dropped.
pub(crate) struct SlotGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    slots: Arc<Slots>,
    id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.slots.holders.lock().unwrap().remove(&self.id);
    }
}

impl Slots {
    pub(crate) fn new(n: usize) -> Arc<Slots> {
        Arc::new(Slots { sem: Arc::new(Semaphore::new(n)), holders: Mutex::new(HashMap::new()), next: AtomicU64::new(0) })
    }

    /// SSH (`scaled` false): waits `FILES_WAIT`. Paired: waits until the latest holder's end,
    /// at least `FILES_WAIT`, computed once when the wait starts. `lifetime` is how long the
    /// new holder may keep the slot. `Err` is how long it waited in vain.
    pub(crate) async fn acquire(self: &Arc<Self>, scaled: bool, lifetime: Duration) -> Result<SlotGuard, Duration> {
        let now = tokio::time::Instant::now();
        let wait = if scaled {
            let latest = self.holders.lock().unwrap().values().max().copied();
            latest.map_or(FILES_WAIT, |t| t.saturating_duration_since(now).max(FILES_WAIT))
        } else {
            FILES_WAIT
        };
        let Ok(Ok(permit)) = tokio::time::timeout(wait, self.sem.clone().acquire_owned()).await else { return Err(wait) };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.holders.lock().unwrap().insert(id, tokio::time::Instant::now() + lifetime);
        Ok(SlotGuard { _permit: permit, slots: self.clone(), id })
    }
}
/// `status` answers prepared at once on this worker, all laptops together.
const STATUS_AT_ONCE: usize = 2;
/// Staged files of a key with no box, untouched this long, go at the next reap.
const STAGED_STALE: Duration = Duration::from_secs(3600);
/// Staged files and box file copies of a key with no box container, untouched this long, go
/// at the daemon's hourly cleanup, whoever owns the key: a laptop that never comes back sends
/// no reap, and every other laptop's reap keeps its keys.
const FILES_ORPHANED: Duration = Duration::from_secs(24 * 3600);

/// The laptop's `git_protocol` is ignored, if sent: the tunnel speaks protocol v0 (see `tunnel`).
#[derive(Deserialize)]
struct UploadArgs {
    repo: String,
    branch: String,
}

/// Removes a tunnel (and its pending pipe) when its op ends, however it ends.
struct TunnelCleanup<'a> {
    daemon: &'a Daemon,
    id: String,
}

impl Drop for TunnelCleanup<'_> {
    fn drop(&mut self) {
        self.daemon.pipes.lock().unwrap().remove(&self.id);
        self.daemon.tunnels.lock().unwrap().remove(&self.id);
    }
}

/// `end_session` however a session task ends: returned, panicked, or aborted (even before its
/// first poll, since the task owns it from the start). No drain, principal or tunnel outlives it.
struct EndOnDrop(Arc<Daemon>, u64);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.end_session(self.1);
    }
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

/// `spawn`; with `host_docker`, what the previous daemon left behind goes too (`remove_stale`),
/// before the socket binds, so no new op can race those leftovers.
#[allow(clippy::too_many_arguments, reason = "each is a test seam of the real daemon's")]
async fn serve(root: &Path, name: &str, exec: Arc<dyn Executor>, pipe_exe: PathBuf, host_docker: Option<String>,
               update_state: Option<PathBuf>, dat_release: Option<String>, tmux: Option<Arc<dat_remote::server::term::Tmux>>) -> Result<Handle> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ops = OpStore::new(root)?;
    let given = root.join("data/worktrees");
    std::fs::create_dir_all(&given)?;
    let worktrees = vec![given.clone(), std::fs::canonicalize(&given)?];
    // Jobs whose session runs on (or ended while no daemon read it) are followed on, not failed;
    // only with a host docker, which reads their login back and removes their container.
    let adopting = match (&tmux, &host_docker) {
        (Some(t), Some(_)) => adoptable(root, &ops, t),
        _ => vec![],
    };
    let restarted = ops.fail_running(&adopting.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>())?;
    for (_, meta) in &restarted {
        // A lost job's session and its raw output go with it.
        if let (Some(t), Some(name)) = (&tmux, &meta.session) {
            t.kill_job(name);
        }
        if let Some(job) = meta.job.as_ref().filter(|j| super::ops::valid_id(j)) {
            let _ = std::fs::remove_dir_all(super::tmux::Spool::of(&root.join("data/jobs").join(job)).dir());
        }
    }
    if let Some(docker) = host_docker.clone() {
        // A box the old daemon froze when it died; first, so the cleanup sees it running.
        thaw(&host_docker, root).await;
        let keep: Vec<String> = adopting.iter().filter_map(|(_, m)| m.job.as_ref().map(|j| format!("dat-{j}"))).collect();
        let (r, lost) = (root.to_path_buf(), restarted.clone());
        tokio::task::spawn_blocking(move || remove_stale_with(&docker, &r, &lost, &keep)).await?;
        stop_crashed_shells(root).await;
    }
    // Box shells' socket dirs and guard stores: no job runs yet.
    crate::boxshell::reap_leftovers(root);
    // A daemon killed while staging left contents no teardown removes; no op runs yet.
    super::files::sweep_incoming(root);
    // Likewise a host build's context (`data/worker/build/ctx-*`), which holds shipped files.
    super::images::sweep_contexts(root);
    // Uploads the old daemon was receiving; finished ones wait for their job (spec §4).
    super::blobs::drop_parts(root);
    let sock = socket_path(root);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("listen on {}", sock.display()))?;
    if let Err(e) = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)) {
        drop(listener);
        let _ = std::fs::remove_file(&sock);
        return Err(e).with_context(|| format!("chmod {}", sock.display()));
    }
    let connector = bind_connector(&connector_socket_path(root));
    let daemon = Arc::new(Daemon {
        root: root.to_path_buf(), name: name.into(), exec, ops, pipe_exe,
        live: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()), pipes: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()), principals: Mutex::new(HashMap::new()), revoked: Mutex::new(HashMap::new()), next_session: AtomicU64::new(1), paired_sessions: AtomicU64::new(0),
        drain: Mutex::new(DrainState::default()), running: watch::channel(0).0,
        worktrees, owners_lock: tokio::sync::Mutex::new(()), turns: Mutex::new(HashMap::new()),
        jobs_lock: Mutex::new(()), host_docker, update_state, dat_release,
        files_slots: Slots::new(FILES_AT_ONCE),
        blob_slots: Slots::new(BLOBS_AT_ONCE),
        status_slots: Arc::new(Semaphore::new(STATUS_AT_ONCE)), status_pending: AtomicUsize::new(0),
        #[cfg(test)]
        first_lines: tokio::sync::RwLock::new(()),
        #[cfg(test)]
        refuse_drains: std::sync::atomic::AtomicU32::new(0),
        mcp: Default::default(), mcp_listener: Mutex::new(None), tmux,
    });
    *daemon.mcp_listener.lock().unwrap() = Some(super::mcp_fwd::listen(daemon.clone())?);
    let mut accept = vec![tokio::spawn(accept_loop(daemon.clone(), listener, Door::Daemon))];
    if let Some(connector) = connector {
        accept.push(tokio::spawn(accept_loop(daemon.clone(), connector, Door::Connector)));
    }
    #[cfg(not(test))]
    drop(accept); // the tasks run on, detached
    let adopted = adopting.into_iter().map(|(id, meta)| {
        daemon.adopt(&id, meta);
        id
    }).collect();
    Ok(Handle { daemon, #[cfg(test)] accept, restarted, adopted })
}

/// `connector.sock`, 0600. `None`, logged and with no socket file left, when it can't be set up
/// (say its path is over `sun_path`'s limit while daemon.sock's isn't): SSH sessions don't need
/// it, so the daemon serves on, and paired use finds no connector.sock.
fn bind_connector(csock: &Path) -> Option<UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::remove_file(csock);
    let bound = UnixListener::bind(csock).with_context(|| format!("listen on {}", csock.display())).and_then(|l| {
        std::fs::set_permissions(csock, std::fs::Permissions::from_mode(0o600)).with_context(|| format!("chmod {}", csock.display()))?;
        Ok(l)
    });
    match bound {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("worker daemon: {e:#}; serving daemon.sock only, without paired laptops");
            let _ = std::fs::remove_file(csock);
            None
        }
    }
}

/// Takes `l`'s connections for as long as the daemon runs, each a session through `door`.
async fn accept_loop(d: Arc<Daemon>, l: UnixListener, door: Door) {
    loop {
        match l.accept().await {
            Ok((stream, _)) => d.clone().open_session(stream, door),
            Err(e) => {
                eprintln!("worker daemon: accept: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Decision 1's gate for a daemon of `root` at `release`: `None` admits; `Some(text)` is the
/// refusal (`updating: …` or `repair: …`, decision 2). No file admits.
pub(crate) fn gate(state_json: &Path, root: &Path, release: Option<&str>, live: usize) -> Option<String> {
    use crate::update::state::Step;
    let s = match crate::update::state::read_path(state_json) {
        Ok(s) => s,
        Err(e) => return Some(format!("{} update/state.json on {} can't be read: {e:#}; its owner runs `dat worker setup --local` \
            from a release tarball there, which sets the file aside", proto::REPAIR, crate::worker::hostname())),
    };
    if let Some(theirs) = &s.root {
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if canon(theirs) != canon(root) {
            return None; // another state root's install (round-1 cd-M8)
        }
    }
    // A dev build (`release` None) is gated by (a) and unknown steps only; (b) and (c) never match it, which is
    // fine: only release tarballs populate a layout.
    if let Some(a) = &s.attempt {
        match a.step {
            Step::Applying => return Some(proto::updating_text(&a.to, live)),
            Step::RollingBack if release == Some(a.to.as_str()) => return Some(proto::updating_text(&a.to, live)),
            // A newer release's step: it may be an apply this build can't tell apart, so fail closed (D23).
            Step::Unknown => return Some(proto::updating_text(&a.to, live)),
            _ => {}
        }
    }
    match &s.repair {
        Some(r) if release == Some(r.version.as_str()) => Some(format!("{} {} needs a manual repair on {}: its owner runs \
            `dat worker setup --local` from a release tarball there", proto::REPAIR, r.version, crate::worker::hostname())),
        _ => None,
    }
}

/// `data/worker/daemon.lock`, held: `None` when another daemon of `root` holds it.
pub(crate) fn lock_root(root: &Path) -> Result<Option<std::fs::File>> {
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("daemon.lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).context("lock data/worker/daemon.lock"),
    }
}

/// `dat worker daemon`: one per worker root; a second one exits at once. The lock is taken
/// before anything opens the op store, so two stores never share a root.
pub async fn run(root: &Path) -> Result<()> {
    let Some(_lock) = lock_root(root)? else {
        eprintln!("dat worker daemon already runs for {}", root.display());
        return Ok(());
    };
    // Config first: a daemon that can't start leaves no pid file naming a dead process.
    let exec = Arc::new(LocalExecutor { root: root.to_path_buf(), boxes: worker_boxes(root)?, owned_only: true });
    let pipe_exe = std::env::current_exe()?;
    let pid_file = root.join("data/worker/daemon.pid");
    std::fs::write(&pid_file, std::process::id().to_string())?;
    // Decision 3: the asset home of this binary, else the environment's (`Layout::from_env`, by default
    // `~/.local/share/dat-worker`), so a checkout's daemon is gated too; no findable home, or a relative `DAT_WORKER_HOME`, means no gate.
    let update_state = crate::update::layout::Layout::for_process().ok().map(|l| l.state_json());
    let tmux = super::tmux::probe(root, Path::new("tmux"));
    let handle = match serve(root, &crate::worker::hostname(), exec, pipe_exe, Some("docker".into()), update_state, crate::worker::link::release(), tmux).await {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&pid_file);
            return Err(e);
        }
    };
    for (id, meta) in &handle.restarted {
        eprintln!("op {id} ({}) failed: the daemon restarted", meta.op);
    }
    for id in &handle.adopted {
        eprintln!("op {id} (agent_job) runs on in its tmux session: followed on");
    }
    eprintln!("dat worker daemon: {} on {}", crate::worker::hostname(), socket_path(root).display());
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        thaw(&handle.daemon.host_docker, root).await;
        super::blobs::sweep(root, crate::db::now());
        match handle.daemon.ops.cleanup(crate::db::now()) {
            Ok(ids) => {
                for id in ids {
                    if let Err(e) = handle.daemon.abandon(&id) {
                        eprintln!("abandon op {id}: {e:#}");
                    }
                }
            }
            Err(e) => eprintln!("op cleanup: {e:#}"),
        }
        match tokio::task::spawn_blocking(crate::stack::list).await {
            Ok(Ok(boxes)) => handle.daemon.drop_orphaned_files(&boxes.into_iter().map(|b| b.key).collect::<Vec<_>>()).await,
            Ok(Err(e)) => eprintln!("files cleanup: listing boxes: {e:#}"),
            Err(e) => eprintln!("files cleanup: {e}"),
        }
    }
}

/// Unpauses this root's boxes that a late `docker pause` or a dead daemon left frozen
/// (`runner::thaw_stranded`; never unlabelled ones, which may be a laptop's). As on the laptop,
/// at start and on every reap: a frozen box fails every gate exec into it.
async fn thaw(docker: &Option<String>, root: &Path) {
    let Some(docker) = docker.clone() else { return };
    let r = root.to_path_buf();
    let thawed = tokio::task::spawn_blocking(move || crate::runner::thaw_stranded_with(&docker, &r, false, crate::runner::FREEZE.call)).await;
    match thawed {
        Ok(boxes) => boxes.iter().for_each(|b| eprintln!("worker daemon: thawed {b}: it was left frozen")),
        Err(e) => eprintln!("worker daemon: thaw of frozen boxes: {e}"),
    }
}

/// Running agent ops of a previous daemon whose job can be followed on: a session that runs (or
/// ended, its exit code written) and an `adopt.json` (`runner::start_session`).
fn adoptable(root: &Path, ops: &OpStore, tmux: &dat_remote::server::term::Tmux) -> Vec<(String, Meta)> {
    let Ok(ids) = ops.ids() else { return vec![] };
    ids.into_iter().filter(|id| ops.status(id).ok().flatten() == Some(Status::Running)).filter_map(|id| {
        let meta = ops.meta(&id).ok()?;
        let (name, job) = (meta.session.as_ref()?, meta.job.as_ref().filter(|j| super::ops::valid_id(j))?);
        let spool = super::tmux::Spool::of(&root.join("data/jobs").join(job));
        (meta.op == "agent_job" && spool.adopt().is_file() && (spool.exit().exists() || tmux.has_session(name))).then_some((id, meta))
    }).collect()
}

/// What a killed daemon leaves behind (its `ContainerCleanup`s never ran): this root's agent and
/// gate containers, all stale since no op runs yet, and the allowlists of the agent jobs it lost.
/// Only this root's: a loopback laptop shares the Docker and the allowlist dir.
/// Containers named in `keep` (followed-on jobs') stay.
fn remove_stale_with(docker: &str, root: &Path, restarted: &[(String, Meta)], keep: &[String]) {
    let limit = crate::runner::FREEZE.call;
    // By root id, else by the canonical absolute path (`runner::root_match`). A container
    // without either label is never this cleanup's to remove.
    let format = format!("{{{{.Names}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
    let ps = ["ps", "-a", "--filter", "label=dat.job", "--format", &format];
    let listed = match crate::runner::docker_output_sync(docker, &ps, limit) {
        Some((st, out)) if st.success() => Some(out),
        Some((st, _)) => {
            eprintln!("worker daemon: docker ps failed ({st}); stale containers stay");
            None
        }
        None => {
            eprintln!("worker daemon: docker ps did not finish; stale containers stay");
            None
        }
    };
    if let Some(out) = listed {
        for line in out.lines() {
            let (id, cols) = line.split_once('\t').unwrap_or((line, ""));
            if id.is_empty() || keep.iter().any(|k| k == id) || crate::runner::root_match_columns(root, cols) != crate::runner::RootMatch::Ours {
                continue;
            }
            match crate::runner::docker_output_sync(docker, &["rm", "-f", id], limit) {
                Some((st, _)) if st.success() => eprintln!("worker daemon: removed stale container {id}"),
                _ => eprintln!("worker daemon: could not remove stale container {id}"),
            }
        }
    }
    for (_, meta) in restarted {
        if let Some(key) = meta.proxy_key.as_ref().filter(|k| crate::stack::valid_key(k)) {
            let _ = std::fs::remove_file(root.join("data/proxy/allow").join(key));
        }
    }
    // Gates the dead daemon ran in this root's boxes run on in there, untimed.
    crate::stack::stop_all_leftover_gates_with(docker, root, false, LEFTOVER_GATES_LIMIT);
}

/// Box shells the dead daemon never closed may have left writers in their boxes: stopped
/// before any op uses those worktrees again (`boxshell::stop_after_crash`).
async fn stop_crashed_shells(root: &Path) {
    for (key, wt) in crashed_shells(root) {
        if let Err(err) = crate::boxshell::stop_after_crash(root, &key, &wt).await {
            eprintln!("worker daemon: stopping the box a crashed box shell of {key} left: {err:#}");
        }
    }
}

/// Each `<key>.box-shell` marker's run key and worktree: beside `data/worktrees/<key>`, and beside
/// a writable peer's `data/worktrees/peers/<repo>/<key>`.
fn crashed_shells(root: &Path) -> Vec<(String, PathBuf)> {
    let top = root.join("data/worktrees");
    let peers = std::fs::read_dir(top.join("peers")).into_iter().flatten().flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path());
    std::iter::once(top.clone()).chain(peers).flat_map(|dir| {
        std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(move |e| {
            let key = e.file_name().to_str()?.strip_suffix(".box-shell")?.to_string();
            Some((key.clone(), dir.join(key)))
        })
    }).collect()
}

/// Each box's stop of leftover gates: a kill pass per inner container, a second apart.
const LEFTOVER_GATES_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

/// The worker owner's box limits (spec §9): `boxes:` in `<root>/config/local/worker/profile.yaml`.
/// The laptop can't raise them.
pub fn worker_boxes(root: &Path) -> Result<Boxes> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(Boxes::default());
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    let boxes: Boxes = match doc.get("boxes") {
        Some(b) => serde_yaml::from_value(b.clone()).with_context(|| format!("{}: boxes", p.display()))?,
        None => Boxes::default(),
    };
    boxes.check().with_context(|| format!("{}: boxes", p.display()))?;
    Ok(boxes)
}

/// The worker owner's cap on agent jobs at once (spec §4.4, §9): `jobs_max` beside `boxes:`.
/// Reported in status; Plan 3 enforces it.
pub fn worker_jobs_max(root: &Path) -> Result<Option<usize>> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(None);
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    match doc.get("jobs_max") {
        None => Ok(None),
        Some(v) => {
            let n: usize = serde_yaml::from_value(v.clone()).with_context(|| format!("{}: jobs_max", p.display()))?;
            ensure!(n >= 1, "{}: jobs_max must be at least 1", p.display());
            Ok(Some(n))
        }
    }
}

#[derive(Deserialize)]
struct GateArgs {
    spec: GateSpec,
    kind: GateKind,
}

#[derive(Deserialize)]
struct RefreshPeerArgs {
    spec: GateSpec,
    repo: String,
    sha: String,
}

#[derive(Deserialize)]
struct GitArgs {
    wt: PathBuf,
    op: GitOp,
}

#[derive(Deserialize)]
struct RestartArgs {
    wt: PathBuf,
    branch: String,
    base: String,
}

#[derive(Deserialize)]
struct KeyArgs {
    key: String,
}

#[derive(Deserialize)]
struct ReapArgs {
    keep: Vec<String>,
}

#[derive(Deserialize)]
struct BoxFilesArgs {
    key: String,
    files: Vec<crate::executor::ShippedFile>,
    /// A peer's files; none: the primary's.
    #[serde(default)]
    repo: Option<String>,
}

fn args<T: serde::de::DeserializeOwned>(op: &str, v: Value) -> Result<T> {
    serde_json::from_value(v).with_context(|| format!("{op}: bad arguments"))
}

fn too_long() -> Msg {
    Msg::Error(format!("rpc: line longer than {LINE_MAX} bytes; closing the session"))
}

/// A session's opening line (`what` names it in errors), within `HELLO_TIMEOUT`; `None` at EOF.
/// An over-long one is answered, and ends the session.
async fn first_line(r: &mut BufReader<OwnedReadHalf>, w: &mut OwnedWriteHalf, what: &str) -> Result<Option<String>> {
    let line = tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(r, LINE_MAX))
        .await
        .map_err(|_| anyhow!("no {what} within {} s", HELLO_TIMEOUT.as_secs()))?;
    match line? {
        Line::Eof => Ok(None),
        Line::Text(l) => Ok(Some(l)),
        Line::TooLong => {
            proto::write_msg(w, &too_long()).await?;
            let _ = w.shutdown().await;
            drain(r).await;
            bail!("{what} longer than {LINE_MAX} bytes");
        }
    }
}

/// A session's writer task: writes `rx` to `w` until the queue closes or a write fails. Sending
/// `true` on the returned `close` makes it write what is queued already, then shut `w`.
fn spawn_writer(mut w: OwnedWriteHalf, mut rx: mpsc::Receiver<Msg>) -> (tokio::task::JoinHandle<()>, watch::Sender<bool>) {
    let (close, mut closing) = watch::channel(false);
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = closing.changed() => {
                    while let Ok(m) = rx.try_recv() {
                        if proto::write_msg(&mut w, &m).await.is_err() {
                            return;
                        }
                    }
                    let _ = w.shutdown().await;
                    return;
                }
                m = rx.recv() => match m {
                    Some(m) if proto::write_msg(&mut w, &m).await.is_ok() => {}
                    _ => return,
                },
            }
        }
    });
    (writer, close)
}

/// Writes the refusal `text`, then closes the session; the peer reads it before the close.
async fn refuse(r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf, text: String) -> Result<()> {
    proto::write_msg(&mut w, &Msg::Error(text)).await?;
    let _ = w.shutdown().await;
    drain(r).await;
    Ok(())
}

/// Discards what the peer still sends, briefly: closing a unix socket with unread input
/// resets the connection, and the peer would lose the error it was just sent.
async fn drain<R: AsyncRead + Unpin>(r: R) {
    let _ = tokio::time::timeout(Duration::from_secs(1), tokio::io::copy(&mut r.take(LINE_MAX as u64), &mut tokio::io::sink())).await;
}

/// Image names reach `docker run` as arguments: no options, no splitting.
fn check_image(what: &str, image: &str) -> Result<()> {
    ensure!(!image.starts_with('-') && !image.chars().any(char::is_whitespace), "{what} image {image:?} is not an image name");
    Ok(())
}

/// `text` with every secret blanked (`runner::redact`'s `<redacted>`; an empty secret is skipped).
fn redact_all(text: &str, secrets: &[String]) -> String {
    secrets.iter().fold(text.to_string(), |t, s| crate::runner::redact(&t, s))
}

/// Every string in `v` (keys too) with every secret blanked.
fn redact_value(v: Value, secrets: &[String]) -> Value {
    match v {
        Value::String(t) => Value::String(redact_all(&t, secrets)),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| redact_value(x, secrets)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (redact_all(&k, secrets), redact_value(x, secrets))).collect()),
        other => other,
    }
}

/// `fut`, with a panic in it as `Err(())`: a panicking op still finishes (failed), so its
/// followers hear, instead of waiting for the hourly cleanup. The panic hook already printed it.
struct CatchPanic<F>(std::pin::Pin<Box<F>>);

impl<F: std::future::Future> std::future::Future for CatchPanic<F> {
    type Output = Result<F::Output, ()>;

    fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Self::Output> {
        let fut = self.get_mut().0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.poll(cx))) {
            Ok(p) => p.map(Ok),
            Err(_) => std::task::Poll::Ready(Err(())),
        }
    }
}

fn commit_id(rev: &str) -> Result<()> {
    ensure!(crate::git::valid_sha(rev), "{rev:?} is not a commit id");
    Ok(())
}

/// A `/refs` sync names at most `MAX_REF_BRANCHES` valid branches and as many `extra` commits
/// (peers'), and wants exactly the tips and the extras.
fn check_ref_branches(branches: &BTreeMap<String, String>, wants: &[String], extra: &[String]) -> Result<()> {
    ensure!(extra.len() <= crate::executor::MAX_REF_BRANCHES, "refs: {} extra commits; at most {}", extra.len(), crate::executor::MAX_REF_BRANCHES);
    for sha in extra {
        commit_id(sha)?;
    }
    ensure!(branches.len() <= crate::executor::MAX_REF_BRANCHES, "refs: {} branches; at most {}", branches.len(), crate::executor::MAX_REF_BRANCHES);
    for (b, sha) in branches {
        crate::git::check_branch(b)?;
        commit_id(sha)?;
    }
    let mut want: Vec<&String> = wants.iter().collect();
    want.sort();
    want.dedup();
    let mut named: Vec<&String> = branches.values().chain(extra).collect();
    named.sort();
    named.dedup();
    ensure!(want == named, "refs: the wanted commits are not the branches' tips and the extra commits");
    Ok(())
}

impl Daemon {
    /// The running count (`live.len()`), for tests outside this module.
    #[cfg(test)]
    pub(crate) fn running_count(&self) -> usize {
        self.live.lock().unwrap().len()
    }

    /// `blob_put` slots free now.
    #[cfg(test)]
    pub(crate) fn blob_slots_free(&self) -> usize {
        self.blob_slots.sem.available_permits()
    }

    /// Paired sessions opened so far: a `via` whose second line was a `hello`.
    #[cfg(test)]
    pub(crate) fn sessions_opened(&self) -> u64 {
        self.paired_sessions.load(Ordering::SeqCst)
    }

    fn open_session(self: Arc<Self>, stream: UnixStream, door: Door) {
        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        let this = self.clone();
        // Registered before the task can run: an `end_session` (its own, or `cancel_principal`'s)
        // always finds it, and nothing re-creates the entry afterwards (`add_task`).
        let mut sessions = self.sessions.lock().unwrap();
        let end = EndOnDrop(self.clone(), id);
        let task = tokio::spawn(async move {
            let _end = end;
            if let Err(e) = this.clone().session(id, stream, door).await {
                eprintln!("worker daemon: session {id}: {e:#}");
            }
        });
        sessions.insert(id, vec![task.abort_handle()]);
    }

    /// Adds a task to live session `sid`; false (and the task aborted) once it ended.
    fn add_task(&self, sid: u64, task: AbortHandle) -> bool {
        match self.sessions.lock().unwrap().get_mut(&sid) {
            Some(tasks) => {
                tasks.push(task);
                true
            }
            None => {
                task.abort();
                false
            }
        }
    }

    /// Idempotent, and safe while a panic unwinds (`EndOnDrop`).
    fn end_session(&self, id: u64) {
        let tasks = unpoisoned(&self.sessions).remove(&id);
        if let Some(tasks) = tasks {
            tasks.iter().for_each(AbortHandle::abort); // the writer goes with the reader
        }
        unpoisoned(&self.principals).remove(&id);
        let lifted = {
            let mut d = unpoisoned(&self.drain);
            if d.waiting.as_ref().is_some_and(|(s, _)| *s == id) {
                d.waiting = None;
            }
            let held = d.held.as_ref().is_some_and(|(s, _)| *s == id);
            if held {
                d.held = None;
            }
            held
        };
        if lifted {
            eprintln!("worker daemon: drain lifted (its admin session ended)");
        }
        // Tunnels never outlive their connection: both gits fail, the laptop starts a new op.
        unpoisoned(&self.pipes).retain(|_, (_, s)| *s != id);
        unpoisoned(&self.tunnels).retain(|_, t| t.owner != Some(id) && t.op_session != id);
        // Its MCP calls in flight hear "outcome unknown"; its routes wait for their laptop.
        self.mcp.session_ended(id);
    }

    async fn session(self: Arc<Self>, sid: u64, stream: UnixStream, door: Door) -> Result<()> {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        #[cfg(test)]
        drop(self.first_lines.read().await);
        let what = if door == Door::Connector { "via or admin" } else { "hello" };
        let Some(first) = first_line(&mut r, &mut w, what).await? else { return Ok(()) };
        match (door, proto::decode(&first)?) {
            (Door::Daemon, Msg::Hello { client, .. }) if proto::is_key_principal(&client) => {
                refuse(r, w, format!("{} the client `key:…` names a paired laptop; an SSH session can't", proto::FORBIDDEN)).await
            }
            (Door::Daemon, Msg::Hello { protocol, client, .. }) => self.hello(sid, protocol, client, false, r, w).await,
            (Door::Daemon, Msg::Pipe { id, git_protocol }) => self.pipe_session(id, git_protocol, r, w),
            (Door::Daemon, m @ (Msg::Via { .. } | Msg::Admin(_))) => {
                let what = if matches!(m, Msg::Via { .. }) { "via" } else { "admin" };
                refuse(r, w, format!("{} {what} is taken only on connector.sock", proto::FORBIDDEN)).await
            }
            (Door::Connector, Msg::Via { principal, .. }) if !proto::is_key_principal(&principal) => {
                refuse(r, w, format!("{} a preamble's principal is `key:` and 64 hex digits", proto::FORBIDDEN)).await
            }
            (Door::Connector, Msg::Via { principal, controller }) => {
                // Before any await, under the lock `cancel_principal` takes: a `cancel_principal`
                // from now on ends this session, and one that ran lately left a tombstone.
                let revoked = {
                    let mut principals = self.principals.lock().unwrap();
                    let mut revoked = self.revoked.lock().unwrap();
                    let now = tokio::time::Instant::now();
                    revoked.retain(|_, until| *until > now);
                    let hit = revoked.contains_key(&principal);
                    if !hit {
                        principals.insert(sid, principal.clone());
                    }
                    hit
                };
                if revoked {
                    // The laptop shows this: a re-paired laptop's first minute is refused too.
                    let why = "this laptop was removed from the worker a moment ago; if it was paired again since, try again in a minute";
                    return refuse(r, w, format!("{} {principal} was just revoked: {why}", proto::FORBIDDEN)).await;
                }
                let Some(second) = first_line(&mut r, &mut w, "hello after the preamble").await? else { return Ok(()) };
                match proto::decode(&second) {
                    Ok(Msg::Hello { protocol, client, .. }) => {
                        self.paired_sessions.fetch_add(1, Ordering::SeqCst);
                        // The laptop chose `client`, and maybe `controller` (each up to LINE_MAX): log
                        // at most 200 chars of each, escaped, so neither forges a log line.
                        let shown: String = client.chars().take(200).collect();
                        let controller: String = controller.chars().take(200).collect();
                        eprintln!("worker daemon: session {sid}: {controller:?} ({principal}); its hello names {shown:?}");
                        self.hello(sid, protocol, principal, true, r, w).await
                    }
                    _ => refuse(r, w, "rpc: expected hello after the connector's preamble".into()).await,
                }
            }
            (Door::Connector, Msg::Admin(req)) => self.admin_session(sid, req, r, w).await,
            (Door::Connector, _) => refuse(r, w, "rpc: connector.sock takes via or admin first: a preamble or an admin request".into()).await,
            (Door::Daemon, other) => bail!("expected hello, got {other:?}"),
        }
    }

    /// Answers `hello`; when the laptop's protocol range overlaps ours, serves the session as `principal`.
    async fn hello(self: Arc<Self>, sid: u64, theirs: proto::Range, principal: String, paired: bool, r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) -> Result<()> {
        let (reply, agreed) = proto::hello_reply(theirs, &self.name, self.dat_release.as_deref());
        proto::write_msg(&mut w, &reply).await?;
        let Some(version) = agreed else {
            return Ok(()); // the laptop reports "update dat on <worker>"
        };
        self.rpc_loop(sid, principal, paired, version, r, w).await
    }

    /// An admin session (plan decision 2): `first`, then any further `admin` lines.
    ///
    /// Replies, for R2's parser: every request line gets exactly one reply, `{"ok":…}` or
    /// `{"error":…}`, in the order the requests came, so a client pairs them by count:
    /// - `cancel_principal`: `{"ok":{"cancelled":N}}`;
    /// - an accepted drain: `{"ok":{"drain":"held"}}` (needed mode), followed at once by
    ///   `{"drained":true}`, or `{"ok":{"drain":"waiting"}}` (`if_idle`);
    /// - a refused drain, a bad or unknown request: `{"error":"admin: …"}` (or the decode error).
    ///
    /// `{"running":N}` and `{"drained":true}` are pushes, never replies: the drain's watcher
    /// sends `running` once after the drain's reply and at each change, and `drained` when an
    /// `if_idle` drain is granted (always after a `running: 0`). Pushes may fall between later
    /// replies; they are told apart by kind.
    async fn admin_session(self: Arc<Self>, sid: u64, first: Value, mut r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Msg>(OUT_CAP);
        let (writer, close) = spawn_writer(w, rx);
        if !self.add_task(sid, writer.abort_handle()) {
            return Ok(());
        }
        self.handle_admin(sid, first, &tx).await;
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await? {
                Line::Eof => return Ok(()),
                Line::Text(line) => match proto::decode(&line) {
                    Ok(Msg::Admin(req)) => self.handle_admin(sid, req, &tx).await,
                    Ok(_) => { let _ = tx.send(Msg::Error("admin: unknown request".into())).await; }
                    Err(e) => { let _ = tx.send(Msg::Error(format!("{e:#}"))).await; }
                },
                Line::TooLong => {
                    // Written before `end_session` aborts the writer.
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        let _ = tx.send(too_long()).await;
                        let _ = close.send(true);
                        let _ = writer.await;
                    })
                    .await;
                    drain(r).await;
                    bail!("a line longer than {LINE_MAX} bytes");
                }
            }
        }
    }

    async fn handle_admin(self: &Arc<Self>, sid: u64, req: Value, tx: &mpsc::Sender<Msg>) {
        // A panic a test can inject: what a bug's `unwrap` would do to the session task.
        #[cfg(test)]
        if req.get("panic_for_test").is_some() {
            panic!("an admin request panicked (injected by a test)");
        }
        if let Some(p) = req.get("cancel_principal") {
            let reply = match p.as_str().filter(|p| proto::is_key_principal(p)) {
                Some(p) => Msg::Ok(json!({"cancelled": self.cancel_principal(p)})),
                None => Msg::Error("admin: cancel_principal takes a key: principal".into()),
            };
            let _ = tx.send(reply).await;
        } else if req.get("running").is_some() {
            // Decision 20: the apply unit waits for this to reach 0 before any restart.
            let n = self.live.lock().unwrap().len();
            let _ = tx.send(Msg::Ok(json!({"running": n}))).await;
        } else if let Some(d) = req.get("drain") {
            if let Err(e) = self.start_drain(sid, d.clone(), tx).await {
                let _ = tx.send(Msg::Error(format!("admin: {e:#}"))).await;
            }
        } else {
            let _ = tx.send(Msg::Error("admin: unknown request".into())).await;
        }
    }

    /// Ends `p`'s sessions, then cancels its running ops (plan decision 10); how many.
    /// Decision 10 keeps no deny list. What it adds is a tombstone, bounded to `REVOKED_FOR`:
    /// a connector may have written `via` + `hello` + `start` for `p` before the key was removed,
    /// and those lines can still wait unread in a connector.sock connection, with no entry in
    /// `principals` yet. A `via` naming `p` within the window is refused `forbidden:`; after it,
    /// the same key is taken again as normal (a re-pairing of the same laptop).
    fn cancel_principal(&self, p: &str) -> usize {
        let ids: Vec<u64> = {
            let principals = self.principals.lock().unwrap();
            let mut revoked = self.revoked.lock().unwrap();
            let now = tokio::time::Instant::now();
            revoked.retain(|_, until| *until > now);
            revoked.insert(p.to_string(), now + REVOKED_FOR);
            principals.iter().filter(|(_, c)| *c == p).map(|(id, _)| *id).collect()
        };
        for id in ids {
            self.end_session(id);
        }
        // No `start` is between its drain check and its `live` insert while this is held, the
        // sessions it could come from are gone, and the tombstone refuses a `via` not read yet:
        // the snapshot is every op `p` will have.
        let _gate = self.drain.lock().unwrap();
        let live: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let mut n = 0;
        for id in live {
            match self.ops.meta(&id) {
                Ok(m) if m.owner.as_deref() == Some(p) => match self.cancel(&id) {
                    Ok(true) => n += 1,
                    Ok(false) => {} // it ended on its own since the snapshot
                    Err(e) => eprintln!("worker daemon: cancel_principal: op {id}: {e:#}"),
                },
                Ok(_) => {}
                Err(e) => eprintln!("worker daemon: cancel_principal: op {id}: {e:#}"),
            }
        }
        eprintln!("worker daemon: cancel_principal {p}: {n} running ops cancelled");
        n
    }

    /// Sets (needed mode) or waits for (`if_idle`) this session's drain, then pushes the
    /// running count at once and on each change, granting a waiting drain once it is 0.
    ///
    /// The count is `live`, and "no op runs" isn't strictly "no op work runs": `stop` removes a
    /// cancelled op from `live` and aborts its task at once, but abort doesn't stop a
    /// `spawn_blocking` closure, so a `box_files` staging copy (or a blob's `finish`, a result's
    /// `spill`) may still run when `Running(0)` goes out. A restart then cuts it short, and the
    /// next daemon's start-up sweeps (`files::sweep_incoming`, `blobs::drop_parts`) take what it
    /// left half-done. R2 may count in-flight blocking work in `running` if it needs the strict
    /// form.
    async fn start_drain(self: &Arc<Self>, sid: u64, d: Value, tx: &mpsc::Sender<Msg>) -> Result<()> {
        let req: DrainReq = serde_json::from_value(d).context("drain")?;
        #[cfg(test)]
        if self.refuse_drains.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            bail!("drain refused by the test hook");
        }
        let n = req.to.chars().count();
        ensure!(n > 0 && n <= 64 && !req.to.chars().any(char::is_control), "drain: `to` is 1 to 64 printable characters");
        {
            let mut g = self.drain.lock().unwrap();
            if let Some((s, _)) = g.held.as_ref().or(g.waiting.as_ref()) {
                bail!("{}", if *s == sid { "this session already holds a drain" } else { "a drain is already held by another admin session" });
            }
            if req.if_idle {
                g.waiting = Some((sid, req.to));
            } else {
                g.held = Some((sid, req.to));
            }
        }
        // The request's reply, before the watcher can push anything (M2).
        let _ = tx.send(Msg::Ok(json!({"drain": if req.if_idle { "waiting" } else { "held" }}))).await;
        if !req.if_idle {
            let _ = tx.send(Msg::Drained(true)).await;
        }
        let (this, tx) = (self.clone(), tx.clone());
        let mut rx = self.running.subscribe();
        let watcher = tokio::spawn(async move {
            loop {
                rx.borrow_and_update();
                // The count the grant was decided on: `Running(0)` always comes before `Drained`.
                let (n, granted) = this.try_grant(sid);
                if tx.send(Msg::Running(n as u64)).await.is_err() {
                    return;
                }
                if granted && tx.send(Msg::Drained(true)).await.is_err() {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        });
        self.add_task(sid, watcher.abort_handle()); // aborted if the session ended: its drain is cleared
        Ok(())
    }

    /// The running count, and whether `sid`'s waiting `if_idle` drain was granted on it (only
    /// at 0), both under `start`'s locks.
    fn try_grant(&self, sid: u64) -> (usize, bool) {
        let mut g = self.drain.lock().unwrap();
        let n = self.live.lock().unwrap().len();
        if n > 0 || g.waiting.as_ref().is_none_or(|(s, _)| *s != sid) {
            return (n, false);
        }
        g.held = g.waiting.take();
        (n, true)
    }

    /// Reads and dispatches; a separate writer task drains the session's queue, so a slow
    /// socket never blocks the reader and the reader never blocks the writer.
    /// Every line is capped at `LINE_MAX`: an over-long one ends this session (after an error
    /// the writer delivers), never the daemon.
    async fn rpc_loop(self: Arc<Self>, sid: u64, client: String, paired: bool, version: u32, mut r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Msg>(OUT_CAP);
        let (writer, close) = spawn_writer(w, rx);
        if !self.add_task(sid, writer.abort_handle()) {
            return Ok(()); // ended meanwhile (`cancel_principal`)
        }
        let me = Session { id: sid, client, paired, version, tx, follows: Arc::new(Semaphore::new(MAX_FOLLOWS)), status: Arc::new(Semaphore::new(1)) };
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await? {
                Line::Eof => return Ok(()),
                Line::Text(line) => match proto::decode(&line) {
                    Ok(msg) => self.handle(&me, msg).await,
                    Err(e) => me.send(Msg::Error(format!("{e:#}"))).await,
                },
                Line::TooLong => {
                    let _ = tokio::time::timeout(Duration::from_secs(5), async {
                        me.send(too_long()).await;
                        let _ = close.send(true);
                        let _ = writer.await;
                    })
                    .await;
                    drain(r).await;
                    bail!("a line longer than {LINE_MAX} bytes");
                }
            }
        }
    }

    async fn handle(self: &Arc<Self>, me: &Session, msg: Msg) {
        match msg {
            Msg::Start { id, op, args } => {
                let reply = self.start(me, id, op, args);
                me.send(reply).await;
            }
            // Its owner is checked in `follow_inner`, once the op exists (M4).
            Msg::Follow { id, from_seq } => {
                // A laptop that reconnected follows its op again: its MCP calls go here now.
                // Only its owner's session (spec §5.3): `rebind` also matches the principal.
                if !matches!(self.may_touch(&id, me), Ok(Some(false))) {
                    self.mcp.rebind(&id, me);
                }
                match me.follows.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let (this, tx, client, paired) = (self.clone(), me.tx.clone(), me.client.clone(), me.paired);
                        tokio::spawn(async move {
                            this.follow(id, from_seq, tx, &client, paired).await;
                            drop(permit);
                        });
                    }
                    // Tagged with the id, so the caller waiting on it hears; the op itself runs on.
                    Err(_) => {
                        let err = format!("follow refused: this connection already runs {MAX_FOLLOWS} follows");
                        me.send(Msg::Result { id, ok: None, err: Some(err) }).await
                    }
                }
            }
            Msg::McpReply(r) => {
                // A late reply's blob would sit until the hourly sweep: delete it now (owner = this laptop).
                if let Some(b) = self.mcp.reply(me.id, r) {
                    let (root, client) = (self.root.clone(), me.client.clone());
                    tokio::task::spawn_blocking(move || {
                        let _ = super::blobs::take(&root, &b, &client);
                    });
                }
            }
            Msg::Cancel { id } if matches!(self.may_touch(&id, me), Ok(Some(false))) => {
                me.send(Msg::Error(format!("cancel {id}: {} op {id} belongs to another laptop", proto::FORBIDDEN))).await
            }
            Msg::Cancel { id } => {
                if let Err(e) = self.cancel(&id) {
                    me.send(Msg::Error(format!("cancel {id}: {e:#}"))).await;
                }
            }
            Msg::Ping(n) => me.send(Msg::Pong(n)).await,
            Msg::Chunk { id, seq, b64, eof } => self.chunk_in(me, &id, seq, &b64, eof).await,
            Msg::Status(args) => self.status(me, args).await,
            other => me.send(Msg::Error(format!("unexpected message {other:?}"))).await,
        }
    }

    /// Starts `op` unless `id` is known; either way answers with the op's state.
    fn start(self: &Arc<Self>, me: &Session, id: String, op: String, args: Value) -> Msg {
        if let Some(known) = self.dedupe(&id, me) {
            return known;
        }
        // Held until the op is in `live`, so neither an `if_idle` grant nor `cancel_principal`'s
        // snapshot falls between this check and the insert.
        let gate = self.drain.lock().unwrap();
        // `cancel_principal` ends a revoked principal's sessions before it takes the gate: a
        // start already read off one of them creates nothing.
        if !self.sessions.lock().unwrap().contains_key(&me.id) {
            return Msg::Started { id, status: "error: the session ended".into(), seq: 0 };
        }
        if let Some((_, to)) = &gate.held {
            return Msg::Started { id, status: format!("error: {}", proto::updating_text(to, self.live.lock().unwrap().len())), seq: 0 };
        }
        // The on-disk gate (decision 1), under the same drain guard: an apply in progress, a rollback away from
        // this release, or a repair of it refuses every new op. The small blocking read under the drain mutex is
        // deliberate: it keeps the check and the op's creation atomic against a drain or `cancel_principal`.
        if let Some(p) = &self.update_state {
            if let Some(text) = crate::worker::daemon::gate(p, &self.root, self.dat_release.as_deref(), self.live.lock().unwrap().len()) {
                return Msg::Started { id, status: format!("error: {text}"), seq: 0 };
            }
        }
        // Recorded for a restarted daemon's cleanup, so only names it may use; `run_op` refuses
        // the job when they aren't valid.
        let mut args = args;
        let (job, proxy_key) = match op.as_str() {
            "agent_job" => {
                // The proxy key names an allowlist file of this worker: the daemon picks it, so
                // no laptop can name (or overwrite) another job's.
                let key = match crate::runner::random_key() {
                    Ok(k) => k,
                    Err(e) => return Msg::Started { id, status: format!("error: proxy key: {e:#}"), seq: 0 },
                };
                if let Some(o) = args.as_object_mut() {
                    o.insert("proxy_key".into(), json!(key));
                }
                // Only a job id this laptop owns goes into the meta a restart cleans up after;
                // `run_op` fails the op otherwise.
                let job = args["id"].as_str().filter(|j| super::ops::valid_id(j) && self.claim_job(j, &me.client).is_ok());
                (job.map(String::from), Some(key))
            }
            _ => (None, None),
        };
        let session = job.as_deref().filter(|_| self.tmux.is_some()).and_then(dat_remote::server::term::job_session);
        let meta = Meta { op: op.clone(), created: crate::db::now(), job, proxy_key, owner: me.paired.then(|| me.client.clone()), session };
        match self.ops.create(&id, &meta) {
            Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
            // A racing create of the same id: whose it is decides the answer, as above.
            Ok(false) => return self.dedupe(&id, me).unwrap_or_else(|| self.started(&id)),
            Ok(true) => {}
        }
        let (notify, _) = watch::channel(0u64);
        // An MCP job's laptop connection is tracked from here, before anything it awaits: a
        // reconnect's Follow during the wait is what its route starts with (spec §6.2).
        let follower = (op == "agent_job" && !args["worker_mcp"].is_null()).then(|| self.mcp.follow(&id, me));
        let mut live = self.live.lock().unwrap();
        let (this, owner, task_id) = (self.clone(), me.clone(), id.clone());
        let task = tokio::spawn(async move {
            let _follower = follower;
            let run = this.clone().run_op(task_id.clone(), op, args, owner);
            this.op_task(task_id, run).await;
        });
        live.insert(id.clone(), Live { notify, task: task.abort_handle() });
        self.running.send_replace(live.len());
        drop(live);
        drop(gate);
        self.started(&id)
    }

    /// Runs op `id` to its verdict: stored (spilled when large), its followers woken, out of `live`.
    async fn op_task(self: Arc<Self>, id: String, run: impl std::future::Future<Output = Result<Value>>) {
        let result: OpResult = match CatchPanic(Box::pin(run)).await {
            Ok(r) => r.map_err(|e| format!("{e:#}")),
            // Without the payload: it could quote anything, the job's token among it.
            Err(()) => Err("the op panicked on the worker; its daemon log says where".into()),
        };
        let result = match result {
            Ok(v) => self.spill(&id, v).await,
            e => e,
        };
        let status = if result.is_ok() { Status::Done } else { Status::Failed };
        if let Err(e) = self.ops.finish(&id, &result, status) {
            eprintln!("worker daemon: op {id}: {e:#}");
        }
        let mut live = self.live.lock().unwrap();
        if let Some(l) = live.remove(&id) {
            l.notify.send_replace(u64::MAX);
        }
        self.running.send_replace(live.len());
    }

    /// Follows on agent op `id`, whose job a previous daemon started in a tmux session (ADR 0007):
    /// its stdout past the lines the op already holds becomes the op's next events, its end the
    /// op's verdict. Follow, cancel and status treat it as any running op. What the old daemon
    /// held in memory is gone: the job's worktree turn (a gate on its worktree no longer waits).
    fn adopt(self: &Arc<Self>, id: &str, meta: Meta) {
        let (Some(tmux), Some(docker), Some(job)) = (self.tmux.clone(), self.host_docker.clone(), meta.job.clone()) else { return };
        let seen = self.ops.reader(id).and_then(|mut r| r.read_new()).map_or(0, |ev| ev.iter().filter(|(_, d)| d.get("line").is_some()).count());
        let allow = self.root.join("data/proxy/allow").join(meta.proxy_key.as_deref().filter(|k| crate::stack::valid_key(k)).unwrap_or("-"));
        let job_dir = self.root.join("data/jobs").join(&job);
        let emit = self.emitter(id);
        let run = async move {
            let out = crate::runner::adopt(&docker, tmux, &job_dir, &job, seen, allow, |line, _| emit(json!({"line": line}))).await
                .with_context(|| crate::worker::RESTARTED)?;
            Ok(serde_json::to_value(out)?)
        };
        let mut live = self.live.lock().unwrap();
        let (notify, _) = watch::channel(0u64);
        let task = tokio::spawn(self.clone().op_task(id.to_string(), run));
        live.insert(id.to_string(), Live { notify, task: task.abort_handle() });
        self.running.send_replace(live.len());
    }

    /// A result over `BLOB_INLINE_MAX` goes to the op's `result.blob`; the op's result names it.
    /// Only a spilled result leaves the runtime (write and hash): any other result is stored as
    /// soon as its op returns, so ops waiting on its turn still see it first.
    async fn spill(&self, id: &str, v: Value) -> OpResult {
        let text = serde_json::to_string(&v).map_err(|e| e.to_string())?;
        if text.len() <= proto::BLOB_INLINE_MAX {
            return Ok(v);
        }
        if text.len() as u64 > proto::BLOB_MAX {
            return Err(format!("the result of {} bytes is over the 256 MiB limit", text.len()));
        }
        let path = self.ops.blob_path(id).map_err(|e| format!("{e:#}"))?;
        let id = id.to_string();
        tokio::task::spawn_blocking(move || {
            super::ops::write_atomic(&path, &text).map_err(|e| format!("storing the result: {e:#}"))?;
            Ok(proto::blob_result(&proto::BlobRef::of(&id, text.as_bytes())))
        }).await.unwrap_or_else(|e| Err(format!("storing the result: {e}")))
    }

    /// `start` of an id that exists: its state for a session that may touch it, `forbidden:`
    /// otherwise. `None` when there is no such op yet.
    fn dedupe(&self, id: &str, me: &Session) -> Option<Msg> {
        match self.may_touch(id, me) {
            Ok(Some(true)) => Some(self.started(id)),
            Ok(Some(false)) => Some(Msg::Started { id: id.into(), status: format!("error: {} op {id} belongs to another laptop", proto::FORBIDDEN), seq: 0 }),
            Ok(None) => None,
            Err(e) => Some(Msg::Started { id: id.into(), status: format!("error: {e:#}"), seq: 0 }),
        }
    }

    /// `Ok(None)` when the op doesn't exist; `Ok(Some(false))` when `me` may not touch it.
    fn may_touch(&self, id: &str, me: &Session) -> Result<Option<bool>> {
        if self.ops.status(id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(op_access(self.ops.meta(id)?.owner.as_deref(), &me.client, me.paired)))
    }

    fn started(&self, id: &str) -> Msg {
        let status = match self.ops.status(id) {
            Ok(Some(s)) => s.as_str().to_string(),
            Ok(None) => "error: unknown op".into(),
            Err(e) => format!("error: {e:#}"),
        };
        Msg::Started { id: id.into(), status, seq: self.ops.next_seq(id).unwrap_or(0) }
    }

    /// Stores an event of op `id` and wakes its followers.
    pub fn emit(&self, id: &str, data: Value) -> Result<()> {
        let seq = self.ops.append(id, &data)?;
        if let Some(l) = self.live.lock().unwrap().get(id) {
            l.notify.send_replace(seq + 1);
        }
        Ok(())
    }

    fn emitter(self: &Arc<Self>, id: &str) -> impl Fn(Value) + Send + Sync + 'static {
        let (d, id) = (self.clone(), id.to_string());
        move |data| {
            if let Err(e) = d.emit(&id, data) {
                eprintln!("worker daemon: op {id}: event lost: {e:#}");
            }
        }
    }

    fn box_sink(self: &Arc<Self>, id: &str) -> crate::stack::Sink {
        let emit = self.emitter(id);
        Arc::new(move |kind: &str, data: Value| emit(json!({"box": kind, "data": data})))
    }

    /// The laptop names worktrees by path; only a run's own may be touched: a real directory
    /// right in `data/worktrees`, named by a box key (`key`, when the op names one too), of
    /// a run no other laptop owns. Anything below one is the agent's to plant symlinks in.
    async fn own_worktree(&self, wt: &Path, key: Option<&str>, client: &str) -> Result<String> {
        let not = || format!("{} is not a worktree of this worker", wt.display());
        let plain = wt.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        let up = |p: &Path, n: usize| -> Option<PathBuf> { p.ancestors().nth(n).map(Path::to_path_buf) };
        let in_worktrees = |p: Option<PathBuf>| p.is_some_and(|p| self.worktrees.contains(&p));
        let real_dir = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        // `data/worktrees/<key>`, or a peer's: `data/worktrees/peers/<repo>/<key>`.
        let peer = plain && wt.parent().and_then(Path::file_name).and_then(|n| n.to_str()).is_some_and(crate::peers::name_ok)
            && wt.ancestors().nth(2).and_then(Path::file_name).is_some_and(|n| n == "peers")
            && in_worktrees(up(wt, 3));
        ensure!(plain && (peer || in_worktrees(wt.parent().map(Path::to_path_buf))), not());
        let name = wt.file_name().and_then(|n| n.to_str()).filter(|n| crate::stack::valid_key(n) && *n != "chat").ok_or_else(|| anyhow!(not()))?;
        ensure!(real_dir(wt) && (!peer || [1, 2].iter().all(|n| up(wt, *n).is_some_and(|p| real_dir(&p)))), not());
        if let Some(k) = key {
            ensure!(k == name, "{} is not the worktree of {k}", wt.display());
        }
        self.claim(name, client).await?;
        Ok(name.to_string())
    }

    /// Waits for `key`'s turn; agent jobs and gates on one worktree run one after the other.
    async fn turn(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self.turns.lock().unwrap().entry(key.to_string()).or_default().clone();
        lock.lock_owned().await
    }

    /// `key`'s staged files are written (`box_files`, which holds the key's turn too) or removed
    /// (teardown, forget, reap) under this lock, so a removal never lands before a racing
    /// shipment's rename. Removals don't take the turn: that would wait behind a running job.
    /// The lock lives in `files::staging_lock`, by staging dir, so a worker box's
    /// `stack::ensure` copies the staged files under it too.
    async fn staging_lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        super::files::staging_lock(&self.root.join("data/worker/files").join(key)).await
    }

    /// Drops `key`'s staged files (spec §6.1: they go with the box).
    async fn drop_staged(&self, key: &str) {
        let _staging = self.staging_lock(key).await;
        super::files::remove_staged(&self.root, key);
    }

    /// Staged files no box was made from: keys this reap doesn't keep, without a box dir,
    /// untouched for `STAGED_STALE` (a shipment the gate then refused, or a run that ended).
    async fn drop_stale_staged(&self, keep: &[String]) {
        // The primary's staging and the key's peer staging: stale when none of them is fresh.
        let stale = |key: &str| {
            let dirs = ["data/worker/files", "data/worker/files-peers"].map(|d| self.root.join(d).join(key));
            let old = dirs.iter().filter_map(|d| std::fs::symlink_metadata(d).and_then(|m| m.modified()).ok())
                .all(|t| t.elapsed().is_ok_and(|age| age >= STAGED_STALE));
            old && !self.root.join("data/boxes").join(key).exists()
        };
        let mut keys: Vec<String> = ["data/worker/files", "data/worker/files-peers"].iter()
            .flat_map(|d| std::fs::read_dir(self.root.join(d)).into_iter().flatten().flatten())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|k| crate::stack::valid_key(k) && !keep.contains(k))
            .collect();
        keys.sort();
        keys.dedup();
        for key in keys {
            let _staging = self.staging_lock(&key).await;
            if stale(&key) {
                super::files::remove_staged(&self.root, &key);
            }
        }
    }

    /// `FILES_ORPHANED` staged files and box file copies (`data/boxes/<key>/files`) of keys
    /// without a container in `live` and whose turn is free (no job, gate or shipment of the key
    /// runs), under the key's staging lock. Ownership doesn't count: staging is sent again
    /// before every gate, and copies are only read by a box that exists.
    async fn drop_orphaned_files(&self, live: &[String]) {
        let old = |p: &Path| std::fs::symlink_metadata(p).and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= FILES_ORPHANED));
        let names = |dir: &str| -> Vec<String> {
            std::fs::read_dir(self.root.join(dir)).into_iter().flatten().flatten()
                .filter_map(|e| e.file_name().to_str().map(String::from)).collect()
        };
        let mut keys = names("data/worker/files");
        keys.extend(names("data/worker/files-peers"));
        keys.extend(names("data/boxes"));
        keys.sort();
        keys.dedup();
        for key in keys.into_iter().filter(|k| crate::stack::valid_key(k) && !live.contains(k)) {
            let lock = self.turns.lock().unwrap().entry(key.clone()).or_default().clone();
            let Ok(_turn) = lock.try_lock_owned() else { continue };
            let _staging = self.staging_lock(&key).await;
            for dir in [self.root.join("data/worker/files").join(&key), self.root.join("data/worker/files-peers").join(&key),
                self.root.join("data/boxes").join(&key).join("files"), self.root.join("data/boxes").join(&key).join("files-peers")] {
                if old(&dir) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }

    fn owners_dir(&self) -> PathBuf {
        self.root.join("data/worker/owners")
    }

    fn owner_of(&self, key: &str) -> Option<String> {
        std::fs::read_to_string(self.owners_dir().join(key)).ok()
    }

    fn check_owner_locked(&self, key: &str, client: &str) -> Result<()> {
        if let Some(o) = self.owner_of(key) {
            ensure!(o == client, "box/run {key} belongs to another laptop");
        }
        Ok(())
    }

    /// Makes `client` the owner of `key` unless another client is.
    async fn claim(&self, key: &str, client: &str) -> Result<()> {
        let _one = self.owners_lock.lock().await;
        self.check_owner_locked(key, client)?;
        if self.owner_of(key).is_none() {
            std::fs::create_dir_all(self.owners_dir())?;
            std::fs::write(self.owners_dir().join(key), client)?;
        }
        Ok(())
    }

    fn worktree_exists(&self, key: &str) -> bool {
        std::fs::symlink_metadata(self.root.join("data/worktrees").join(key)).is_ok()
    }

    /// Frees `key` if `client` owns it; with `always` false only once its worktree is gone.
    async fn release(&self, key: &str, client: &str, always: bool) {
        let _one = self.owners_lock.lock().await;
        self.release_locked(key, client, always);
    }

    fn release_locked(&self, key: &str, client: &str, always: bool) {
        if self.owner_of(key).as_deref() == Some(client) && (always || !self.worktree_exists(key)) {
            let _ = std::fs::remove_file(self.owners_dir().join(key));
        }
    }

    /// `data/jobs/<job>` is the laptop's that used it first (its `.owner` file).
    fn claim_job(&self, job: &str, client: &str) -> Result<()> {
        let _one = self.jobs_lock.lock().unwrap();
        let dir = self.root.join("data/jobs").join(job);
        if let Ok(o) = std::fs::read_to_string(dir.join(".owner")) {
            ensure!(o == client, "job {job} belongs to another laptop");
            return Ok(());
        }
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".owner"), client)?;
        Ok(())
    }

    /// Box key → the client that started it.
    fn owners(&self) -> Vec<(String, String)> {
        std::fs::read_dir(self.owners_dir()).into_iter().flatten().flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), std::fs::read_to_string(e.path()).ok()?)))
            .collect()
    }

    /// Agent jobs running here, every laptop's, and those of `client`'s.
    /// Agent jobs running, `client`'s among them, and the tmux sessions of `client`'s.
    fn job_counts(&self, client: &str) -> (usize, usize, Vec<String>) {
        let ids: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let (mut all, mut mine, mut sessions) = (0, 0, vec![]);
        for id in ids {
            let Ok(meta) = self.ops.meta(&id) else { continue };
            if meta.op != "agent_job" {
                continue;
            }
            all += 1;
            let owner = |j: &String| std::fs::read_to_string(self.root.join("data/jobs").join(j).join(".owner")).ok();
            if meta.job.as_ref().and_then(owner).is_some_and(|o| o == client) {
                mine += 1;
                sessions.extend(meta.session);
            }
        }
        sessions.sort();
        (all, mine, sessions)
    }

    /// Answers `status` off the reader (proto `Msg::Status`): every reply is a `capacity`
    /// tagged with the ask's id. Refused at once while this connection has an answer in flight,
    /// or while `STATUS_AT_ONCE` answers are being prepared worker-wide.
    async fn status(self: &Arc<Self>, me: &Session, args: Value) {
        use super::status::Capacity;
        let id = args.get("id").and_then(Value::as_u64).unwrap_or(0);
        let reply = |c: Capacity| Msg::Capacity(serde_json::to_value(c).unwrap_or(Value::Null));
        let refuse = |why: &str| reply(Capacity::refused(id, format!("status: {why}")));
        let Ok(mine) = me.status.clone().try_acquire_owned() else {
            return me.send(refuse("status already in progress on this connection")).await;
        };
        let Ok(slot) = self.status_slots.clone().try_acquire_owned() else {
            return me.send(refuse("two answers are being prepared already; ask again")).await;
        };
        self.status_pending.fetch_add(1, Ordering::SeqCst);
        let (this, tx, client) = (self.clone(), me.tx.clone(), me.client.clone());
        tokio::spawn(async move {
            let c = this.answer_status(&client, args).await.unwrap_or_else(|e| Capacity::refused(id, format!("status: {e:#}")));
            drop(slot);
            let _ = tx.send(reply(c)).await;
            this.status_pending.fetch_sub(1, Ordering::SeqCst);
            drop(mine);
        });
    }

    /// `status` for `client` (spec §7.3). An error may quote the asker's own values; never the
    /// worker's files or Docker output.
    async fn answer_status(&self, client: &str, args: Value) -> Result<super::status::Capacity> {
        let args: super::status::StatusArgs = serde_json::from_value(args).map_err(|_| anyhow!("bad arguments"))?;
        super::status::check_args(&args)?;
        // Named, not quoted: a YAML error holds the file's text and the worker's own path.
        let (limits, max) = worker_boxes(&self.root).and_then(|b| crate::stack::limits(&b))
            .and_then(|l| Ok((l, worker_jobs_max(&self.root)?)))
            .map_err(|_| anyhow!("the worker's config/local/worker/profile.yaml has an invalid `boxes:` or `jobs_max`; fix it on the worker"))?;
        let facts = super::status::gather(self.host_docker.as_deref(), &self.root).await;
        let (running, mine, sessions) = self.job_counts(client);
        let jobs = super::status::Jobs { running, mine, max, sessions };
        let ops = self.live.lock().unwrap().len();
        Ok(super::status::capacity(&facts, &args, &limits, jobs, ops, &self.owners(), client, &self.root.join("data/worktrees")))
    }

    async fn run_op(self: Arc<Self>, id: String, op: String, a: Value, owner: Session) -> Result<Value> {
        let exec = self.exec.clone();
        Ok(match op.as_str() {
            "agent_job" => {
                // A serde error could quote a value, the token among them.
                let mut spec: JobSpec = serde_json::from_value(a).map_err(|_| anyhow!("bad agent_job args"))?;
                if let Some(r) = spec.input_blob.take() {
                    ensure!(spec.input.is_null(), "agent_job: input and input_blob both given");
                    let (root, client) = (self.root.clone(), owner.client.clone());
                    let bytes = tokio::task::spawn_blocking(move || super::blobs::take(&root, &r, &client)).await??;
                    spec.input = serde_json::from_slice(&bytes).map_err(|_| anyhow!("agent_job: input blob is not JSON"))?;
                }
                let mut secrets = vec![spec.token.1.clone()];
                secrets.extend(spec.worker_mcp.as_ref().map(|m| m.key.clone()));
                let out = self.agent_job(&id, spec, &owner).await.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
                redact_value(out, &secrets)
            }
            "mcp_probe" => {
                #[derive(Deserialize)]
                struct ProbeArgs {
                    mcp: crate::executor::WorkerMcp,
                    server: String,
                }
                // A serde error could quote the key.
                let p: ProbeArgs = serde_json::from_value(a).map_err(|_| anyhow!("bad mcp_probe args"))?;
                super::mcp_fwd::check_worker_mcp(&p.mcp)?;
                ensure!(p.mcp.servers.contains(&p.server), "mcp_probe: {} isn't one of its servers", p.server);
                let (endpoint, one) = self.ensure_forwarder().await?;
                let secrets = [p.mcp.key.clone()];
                let _route = self.mcp.add(&p.mcp.key, &id, "probe", &p.mcp.servers, &owner)?;
                drop(one);
                let n = match self.host_docker.clone() {
                    Some(docker) => super::mcp_fwd::probe_container(&docker, &endpoint, &p.server, &p.mcp.key).await,
                    None => super::mcp_fwd::probe_in_process(&self.root, &p.mcp.key, &p.server).await,
                }.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
                json!({"tools": n})
            }
            "gate" => {
                let mut g: GateArgs = args(&op, a)?;
                self.check_gate(&mut g.spec, &owner.client).await?;
                let _turn = self.turn(&g.spec.key).await;
                serde_json::to_value(exec.gate(&g.spec, g.kind, self.box_sink(&id)).await?)?
            }
            "git" => {
                let g: GitArgs = args(&op, a)?;
                let key = self.own_worktree(&g.wt, None, &owner.client).await?;
                match &g.op {
                    GitOp::Diff { base, .. } | GitOp::Squash { base, .. } | GitOp::ChangedFiles { base } => commit_id(base)?,
                    GitOp::ResetTo { sha } | GitOp::PutBack { base: sha, .. } => commit_id(sha)?,
                    GitOp::Rebase { from, onto } => {
                        commit_id(from)?;
                        commit_id(onto)?;
                    }
                    GitOp::Head | GitOp::CommitAll { .. } | GitOp::SnapshotTree | GitOp::IsClean => {}
                }
                let _turn = self.turn(&key).await;
                serde_json::to_value(exec.git(&g.wt, g.op).await?)?
            }
            "refresh_peer" => {
                let mut r: RefreshPeerArgs = args(&op, a)?;
                ensure!(crate::peers::name_ok(&r.repo), "peer {:?}: invalid repository name", r.repo);
                commit_id(&r.sha)?;
                self.check_gate(&mut r.spec, &owner.client).await?;
                ensure!(r.spec.peers.iter().any(|p| p.repo_name == r.repo), "peer {}: not part of this run", r.repo);
                let _turn = self.turn(&r.spec.key).await;
                exec.refresh_peer(&r.spec, &r.repo, &r.sha, self.box_sink(&id)).await?;
                Value::Null
            }
            "prepare_peer_worktrees" => {
                let spec: crate::executor::PeerWorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                for p in &spec.peers {
                    ensure!(crate::peers::name_ok(&p.repo), "peer {:?}: invalid repository name", p.repo);
                    commit_id(&p.sha)?;
                    if let Some(b) = &p.branch {
                        crate::git::check_branch(b)?;
                    }
                }
                for repo in &spec.keep {
                    ensure!(crate::peers::name_ok(repo), "peer {repo:?}: invalid repository name");
                }
                self.claim(&spec.key, &owner.client).await?;
                let _turn = self.turn(&spec.key).await;
                serde_json::to_value(exec.prepare_peer_worktrees(&spec).await?)?
            }
            "prepare_worktree" => {
                let mut spec: WorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                if spec.detached {
                    ensure!(spec.branch.is_empty(), "a detached checkout names no branch");
                } else {
                    crate::git::check_branch(&spec.branch)?;
                }
                commit_id(&spec.start)?;
                self.claim(&spec.key, &owner.client).await?;
                spec.source = None; // a worker only has the bare repo the tunnel filled
                serde_json::to_value(exec.prepare_worktree(&spec).await?)?
            }
            "restart" => {
                let r: RestartArgs = args(&op, a)?;
                let key = self.own_worktree(&r.wt, None, &owner.client).await?;
                crate::git::check_branch(&r.branch)?;
                commit_id(&r.base)?;
                let _turn = self.turn(&key).await;
                exec.restart(&r.wt, &r.branch, &r.base).await?;
                Value::Null
            }
            "forget" | "sweep" | "teardown" => {
                let k: KeyArgs = args(&op, a)?;
                crate::stack::check_key(&k.key)?;
                self.claim(&k.key, &owner.client).await?;
                match op.as_str() {
                    "forget" => exec.forget(&k.key).await?,
                    "sweep" => exec.sweep(&k.key, self.box_sink(&id)).await?,
                    _ => exec.teardown(&k.key).await?,
                }
                // Forget removes the worktree: the key is free. A torn-down box's run goes on.
                // The box's `files:` go with it (spec §6.1); the next box gets a new shipment.
                match op.as_str() {
                    "forget" => {
                        self.drop_staged(&k.key).await;
                        self.release(&k.key, &owner.client, true).await
                    }
                    "teardown" => {
                        self.drop_staged(&k.key).await;
                        self.release(&k.key, &owner.client, false).await
                    }
                    _ => {}
                }
                Value::Null
            }
            "reap" => {
                let r: ReapArgs = args(&op, a)?;
                thaw(&self.host_docker, &self.root).await;
                let one = self.owners_lock.lock().await;
                // Only this laptop's boxes go: every box another client started stays.
                let mut keep = r.keep;
                keep.extend(self.owners().into_iter().filter(|(_, c)| c != &owner.client).map(|(k, _)| k));
                keep.sort();
                keep.dedup();
                let reaped = exec.reap(keep.clone()).await?;
                let removed: Vec<&String> = reaped.removed.iter().filter(|k| crate::stack::valid_key(k)).collect();
                // Staged files go before the key is released, as in teardown: once released,
                // another laptop may claim it and stage its own. No cycle: `stage` never waits
                // for the owners lock while it holds the staging lock.
                for k in &removed {
                    self.drop_staged(k).await;
                    self.release_locked(k, &owner.client, false);
                }
                drop(one);
                self.drop_stale_staged(&keep).await;
                serde_json::to_value(reaped)?
            }
            "sync_code" => self.sync(&id, args(&op, a)?, owner.id).await?,
            "upload_pack" => self.upload_pack(&id, args(&op, a)?, owner).await?,
            "box_files" => self.box_files(&id, args(&op, a)?, owner).await?,
            "blob_put" => {
                let r: proto::BlobRef = args(&op, a)?;
                r.check()?;
                ensure!(super::ops::valid_id(&id), "invalid tunnel id {id:?}");
                let deadline = deadline_for(&owner, BLOB_DEADLINE, r.size);
                let _slot = self.blob_slots.acquire(owner.paired, slot_lifetime(deadline, false)).await
                    .map_err(|_| anyhow!("blob: {BLOBS_AT_ONCE} uploads at once already on this worker; try again later"))?;
                let mut inc = super::blobs::Incoming::create(&self.root, &r, &owner.client)?;
                self.receive_chunks(&id, &owner, r.size, json!({"blob": "send"}), "blob", deadline, &mut |b| inc.write(b)).await?;
                tokio::task::spawn_blocking(move || inc.finish()).await??;
                json!({"blob": r.id})
            }
            // Only the op's owner, by spec §5.3's table (`op_access`).
            "blob_get" => {
                #[derive(Deserialize)]
                struct GetArgs {
                    #[serde(default)]
                    op: Option<String>,
                    #[serde(default)]
                    blob: Option<proto::BlobRef>,
                }
                let g: GetArgs = args(&op, a)?;
                let (reader, size): (Box<dyn tokio::io::AsyncRead + Send + Unpin>, u64) = match (g.op, g.blob) {
                    (Some(o), None) => {
                        ensure!(self.may_touch(&o, &owner)? != Some(false), "{} op {o} belongs to another laptop", proto::FORBIDDEN);
                        let path = self.ops.blob_path(&o)?;
                        let file = tokio::fs::File::open(&path).await.map_err(|_| anyhow!("op {o} has no stored result blob"))?;
                        let size = file.metadata().await?.len();
                        (Box::new(file), size)
                    }
                    // A blob this worker stored for this laptop (an MCP request body): taken once.
                    (None, Some(r)) => {
                        let (root, client) = (self.root.clone(), owner.client.clone());
                        let bytes = tokio::task::spawn_blocking(move || super::blobs::take(&root, &r, &client)).await??;
                        let size = bytes.len() as u64;
                        (Box::new(std::io::Cursor::new(bytes)), size)
                    }
                    _ => bail!("blob_get: name an op or a blob"),
                };
                tunnel::pump_out(id.clone(), reader, owner.tx.clone()).await;
                json!({"size": size})
            }
            // The self-update harness's running op (R2d decision 12): no Docker, only time. A build without
            // DAT_E2E_HOOKS=1 refuses it as any unknown op.
            "e2e_sleep" if super::e2e::hooks() => {
                let s: super::e2e::SleepArgs = args(&op, a)?;
                self.emit(&id, json!({"e2e_sleep": s.duration().as_secs()}))?;
                tokio::time::sleep(s.duration()).await;
                json!({"slept": s.duration().as_secs()})
            }
            other => bail!("unknown op {other}"),
        })
    }

    /// A laptop's gate inputs (a gate's, or a box shell's), made fit to run here: its own
    /// worktree, no laptop checkout or `setup_host`, and only what this worker builds.
    async fn check_gate(&self, spec: &mut GateSpec, client: &str) -> Result<()> {
        crate::stack::check_key(&spec.key)?;
        super::files::check_manifest(&spec.files)?;
        self.own_worktree(&spec.wt, Some(&spec.key), client).await?;
        if let Some(t) = &spec.target {
            ensure!(*t == spec.repo_name || spec.peers.iter().any(|p| p.repo_name == *t), "gate target {t:?} is neither the run's repository nor one of its peers");
        }
        for p in &mut spec.peers {
            ensure!(crate::peers::name_ok(&p.repo_name), "peer {:?}: invalid repository name", p.repo_name);
            self.own_worktree(&p.wt, Some(&spec.key), client).await?;
            ensure!(p.wt.parent().and_then(Path::file_name).is_some_and(|n| *n == *p.repo_name), "peer {}: worktree {} is another repository's", p.repo_name, p.wt.display());
            p.repo.source = None;
            ensure!(p.repo.commands.setup_host.is_none(), "peer {}: `setup_host` runs with the laptop's credentials; not on a worker", p.repo_name);
            super::files::check_manifest(&p.files).with_context(|| format!("peer {}", p.repo_name))?;
            // A peer's `files:` patterns are present exactly when the files it names were shipped.
            let patterns = p.repo.stack.as_ref().is_some_and(|s| !s.files.is_empty());
            ensure!(patterns != p.files.is_empty(),
                "peer {}: stack `files:` must come with the files the laptop shipped ({} patterns, {} files)", p.repo_name,
                p.repo.stack.as_ref().map_or(0, |s| s.files.len()), p.files.len());
            if let Some(sha) = &p.sha {
                commit_id(sha)?;
            }
            if let Some(st) = &p.repo.stack {
                for entry in &st.preload_images {
                    check_image("preload", entry.image())?;
                    super::images::check_entry(entry)?;
                    ensure!(spec.base_sha.is_some() || matches!(entry, PreloadImage::Plain(_)),
                        "peer {}: preload image {} is built at the run's base commit, and this gate names no base commit", p.repo_name, entry.image());
                }
            }
            p.repo.check_stack()?;
            check_image("peer", &p.repo.image)?;
        }
        let repo = &mut spec.repo;
        repo.source = None; // the laptop's checkout; nothing of it is here
        ensure!(repo.commands.setup_host.is_none(), "`setup_host` runs with the laptop's credentials; not on a worker");
        // `files:` come as the manifest of what the laptop shipped (checked above); host
        // images are built here only for local image names, plain contexts and ARG names
        // (spec §6).
        match &repo.stack {
            Some(st) => {
                ensure!(st.files.is_empty() == spec.files.is_empty(),
                    "stack `files:` must come with the files the laptop shipped ({} patterns, {} files)", st.files.len(), spec.files.len());
                for entry in &st.preload_images {
                    check_image("preload", entry.image())?;
                    super::images::check_entry(entry)?;
                    // A worker builds from its own repo at the run's base, never the branch.
                    ensure!(spec.base_sha.is_some() || matches!(entry, PreloadImage::Plain(_)),
                        "preload image {} is built at the run's base commit, and this gate names no base commit", entry.image());
                }
            }
            None => ensure!(spec.files.is_empty(), "`files:` were shipped for a repository without a stack"),
        }
        repo.check_stack()?;
        check_image("repo", &repo.image)?;
        if let Some(base) = &spec.base_sha {
            commit_id(base)?;
        }
        Ok(())
    }

    /// A job's box shell (spec §4.2) runs the job's own stack: a gate's inputs on the job's
    /// worktree, guarding the job's own workspace paths, for a role the laptop gives one to.
    async fn check_shell(&self, job: &mut JobSpec, client: &str) -> Result<()> {
        let Some(shell) = job.shell.as_mut() else { return Ok(()) };
        ensure!(job.worktree.as_ref() == Some(&shell.gate.job_wt()?), "a box shell runs on the job's worktree");
        self.check_gate(&mut shell.gate, client).await?;
        let a = &job.agent;
        // The target's repo decides, as on the laptop: a peer chunk's shell is the peer's.
        ensure!(crate::boxshell::enabled(shell.gate.target_repo()?), "a box shell needs `agent_shell` or configured plain-repository checks");
        ensure!(a.tools.iter().any(|t| t == "Bash"), "a box shell is for roles with Bash");
        ensure!(!a.egress.is_empty(), "a box shell is for roles with egress");
        let ws = &a.workspace;
        ws.check_globs()?;
        ensure!(ws.mode != "none" && shell.readonly == ws.readonly && shell.writable == ws.writable && shell.whole_ro == (ws.mode == "ro"),
            "a box shell guards the job's own workspace paths");
        Ok(())
    }

    async fn agent_job(self: &Arc<Self>, id: &str, spec: JobSpec, owner: &Session) -> Result<Value> {
        // Both name files on this host (data/jobs/<id>, the proxy allowlist) and a container.
        crate::stack::check_key(&spec.id)?;
        // The op store records it to clean up after a restart: no dots there.
        ensure!(super::ops::valid_id(&spec.id), "invalid job id {:?}: use ASCII letters, digits, `-` and `_`", spec.id);
        crate::stack::check_key(&spec.proxy_key)?;
        crate::runner::check_token_var(&spec.token.0)?;
        check_image("agent", &spec.agent.image)?;
        if let Some(m) = &spec.worker_mcp {
            super::mcp_fwd::check_worker_mcp(m)?;
        }
        ensure!(spec.refs.is_empty(), "/refs mounts can't come from the laptop: its paths mean nothing here");
        let mut spec = spec;
        spec.refs = self.ref_mounts(&spec.ref_names)?;
        spec.tmux = self.tmux.clone();
        let lost: Vec<String> = spec.ref_names.iter().filter(|n| !spec.refs.iter().any(|(m, _)| m == *n)).cloned().collect();
        let mut _turn = None;
        if let Some(wt) = &spec.worktree {
            let key = self.own_worktree(wt, None, &owner.client).await?;
            _turn = Some(self.turn(&key).await);
            crate::runner::check_workspace(&spec.agent, wt)?;
        }
        self.check_shell(&mut spec, &owner.client).await?;
        self.claim_job(&spec.id, &owner.client)?;
        let mut secrets = vec![spec.token.1.clone()];
        // The laptop's endpoint is never used: this daemon names its own forwarder. The route
        // is keyed by this op's id, the one the laptop follows (and rebinds by).
        let _route = match spec.worker_mcp.take() {
            Some(m) => {
                let (endpoint, one) = self.ensure_forwarder().await?;
                let guard = self.mcp.add(&m.key, id, &spec.id, &m.servers, owner)?;
                drop(one);
                secrets.push(m.key.clone());
                spec.mcp = Some(crate::runner::McpJob { key: m.key, servers: m.servers, endpoint: Some(endpoint), grant: None });
                Some(guard)
            }
            None => None,
        };
        let emit = self.emitter(id);
        if !lost.is_empty() {
            // The laptop skips unchanged `/refs`: these it must send again.
            emit(json!({"refs_missing": lost}));
        }
        let mut sink = |line: &str, _: &Signal| emit(json!({"line": redact_all(line, &secrets)}));
        if _route.is_some() {
            // The job's start, not its queueing: the laptop's grant goes live from here.
            emit(json!({"mcp": "started"}));
        }
        // A shell's calls run in the job's turn, which it holds already; their box events go
        // to the laptop as the op's events, blanked like the lines (an agent's command may
        // name the key or the token).
        let boxes = {
            let (inner, secrets) = (self.box_sink(id), secrets.clone());
            let s: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| inner(kind, redact_value(data, &secrets)));
            s
        };
        Ok(serde_json::to_value(self.exec.agent_job(spec, id, &mut sink, boxes).await?)?)
    }

    /// The forwarder's endpoint, its container ensured first (spec §6.2): re-checked at each MCP
    /// job's start, since placement is only advisory. Without a host docker (in-process tests)
    /// nothing runs, and the agent is the test's own client of the socket. The caller holds the
    /// returned lock until its route is added: another job's start must count that route as
    /// live, or it could replace the forwarder under it.
    async fn ensure_forwarder(&self) -> Result<(String, tokio::sync::MutexGuard<'_, ()>)> {
        let one = self.mcp.forwarder.lock().await;
        let Some(docker) = self.host_docker.clone() else {
            return Ok((format!("http://{}:8080", super::mcp_fwd::forwarder_name(&self.root)?), one));
        };
        let (root, live) = (self.root.clone(), self.mcp.live());
        let endpoint = tokio::task::spawn_blocking(move || super::mcp_fwd::ensure_forwarder(&docker, &root, live)).await?
            .map_err(|e| anyhow!("the MCP forwarder: {e:#}"))?;
        Ok((endpoint, one))
    }

    /// The laptop names the `/refs` it synced; this worker mounts its own copies of those that
    /// exist (spec §11a): real directories, never symlinks out of `data/repos/refs`.
    fn ref_mounts(&self, names: &[String]) -> Result<Vec<(String, PathBuf)>> {
        ensure!(names.len() <= 256, "{} /refs repositories; at most 256", names.len());
        let local = LocalExecutor::new(&self.root, Default::default());
        let mut out: Vec<(String, PathBuf)> = vec![];
        for n in names {
            let dir = local.refs_repo(n)?;
            let real_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
            if real_dir && dir.join("HEAD").is_file() && !out.iter().any(|(m, _)| m == n) {
                out.push((n.clone(), dir));
            }
        }
        Ok(out)
    }

    /// A git-pipe process git started for a `sync_code` fetch: register its tunnel and tell the
    /// laptop, which starts upload-pack and sends the first chunk. Each pipe id is good once.
    fn pipe_session(&self, id: String, git_protocol: String, r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (op, op_session) = self.pipes.lock().unwrap().remove(&id).with_context(|| format!("git-pipe for unknown tunnel {id:?}"))?;
        let (tx, rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        {
            // Under the tunnels lock: `end_session` either sees this tunnel or ran before the check.
            let mut tunnels = self.tunnels.lock().unwrap();
            ensure!(self.sessions.lock().unwrap().contains_key(&op_session), "tunnel {id}: its session is gone");
            tunnels.insert(id.clone(), Tunnel { to_local: tx, from_local: Some(Box::new(r)), owner: None, op_session, seq_in: SeqGate::new(0), op: op.clone(), budget: None });
        }
        tokio::spawn(tunnel::pump_in(rx, w));
        self.emit(&op, json!({"tunnel": {"id": id, "git_protocol": git_protocol}}))
    }

    /// A bad or stalled chunk fails its tunnel (and so the git using it), never the session.
    /// Only the session the tunnel belongs to can fail it. Its op hears why.
    fn drop_tunnel(&self, session: u64, id: &str, why: &str) {
        let gone = {
            let mut tunnels = self.tunnels.lock().unwrap();
            match tunnels.get(id) {
                Some(t) if t.op_session == session => tunnels.remove(id),
                _ => None,
            }
        };
        if let Some(t) = gone {
            eprintln!("worker daemon: tunnel {id} dropped: {why}");
            let _ = self.emit(&t.op, json!({"tunnel_error": {"id": id, "error": why}}));
        }
    }

    async fn chunk_in(&self, me: &Session, id: &str, seq: u64, b64: &str, eof: bool) {
        let data = if eof {
            None
        } else {
            match proto::unb64(b64) {
                Ok(d) => Some(d),
                Err(e) => return self.drop_tunnel(me.id, id, &format!("{e:#}")),
            }
        };
        let found = {
            let mut tunnels = self.tunnels.lock().unwrap();
            // Another session's tunnel is no tunnel to this one.
            match tunnels.get_mut(id).filter(|t| t.op_session == me.id) {
                None => None,
                Some(t) => {
                    let fresh = t.seq_in.accept(seq);
                    let mut over = false;
                    if let Ok(true) = fresh {
                        if let Some(r) = t.from_local.take() {
                            t.owner = Some(me.id);
                            tokio::spawn(tunnel::pump_out(id.to_string(), r, me.tx.clone()));
                        }
                        // A capped tunnel counts each chunk before it is queued.
                        if let (Some(left), Some(d)) = (t.budget.as_mut(), &data) {
                            match left.checked_sub(d.len() as u64) {
                                Some(rest) => *left = rest,
                                None => over = true,
                            }
                        }
                    }
                    Some((fresh, t.to_local.clone(), over))
                }
            }
        };
        match found {
            None if !eof => me.send(Msg::chunk_eof(id, 0)).await, // gone: stop the laptop's end
            None | Some((Ok(false), _, _)) => {}
            Some((Ok(true), _, true)) => self.drop_tunnel(me.id, id, "more bytes than its manifest declares"),
            // Waits briefly while the local end is behind: backpressure, through the socket, to
            // the laptop. A local end that stays stuck fails its tunnel alone.
            Some((Ok(true), tx, false)) => match tx.try_send(data) {
                Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                Err(mpsc::error::TrySendError::Full(data)) => {
                    if let Err(e) = tx.send_timeout(data, TUNNEL_STALL).await {
                        if matches!(e, mpsc::error::SendTimeoutError::Timeout(_)) {
                            self.drop_tunnel(me.id, id, &format!("its local end took nothing for {} ms", TUNNEL_STALL.as_millis()));
                        }
                    }
                }
            },
            Some((Err(e), _, _)) => self.drop_tunnel(me.id, id, &format!("{e:#}")),
        }
    }

    /// Laptop → worker (spec §5): fetch the wanted commits into the bare repo, by the export
    /// refs the laptop made for this attempt, through a tunnel to its upload-pack. Shallow at
    /// `depth` the first time; later fetches send only what git negotiates as missing.
    /// `refs/dat-sync/<sha>` keeps each synced commit reachable. A `/refs` sync (`branches`) goes
    /// to the repository's own copy instead, at depth 1, whose branches it then sets (spec §11a).
    /// Depth 1 is this worker's own rule: the laptop's upload-pack serves any `deepen`, so a
    /// hostile worker could take the exported tips' whole history.
    async fn sync(&self, op: &str, spec: SyncSpec, session: u64) -> Result<Value> {
        ensure!(spec.depth >= 1, "sync: depth must be at least 1");
        ensure!(super::ops::valid_id(&spec.export), "sync: invalid export id {:?}", spec.export);
        for w in &spec.wants {
            commit_id(w)?;
        }
        let local = LocalExecutor::new(&self.root, Default::default());
        // `/refs` copies are shared by every run: one sync of a repository at a time.
        let mut _turn = None;
        let bare = match &spec.branches {
            None => local.bare_repo(&spec.repo)?,
            Some(b) => {
                ensure!(spec.depth == crate::executor::REFS_DEPTH, "refs: depth must be {}", crate::executor::REFS_DEPTH);
                check_ref_branches(b, &spec.wants, &spec.extra)?;
                let dir = local.refs_repo(&spec.repo)?;
                _turn = Some(self.turn(&format!("refs:{}", spec.repo)).await);
                dir
            }
        };
        tunnel::init_bare(&bare)?;
        if spec.branches.is_none() {
            // Commits made here carry the laptop user's identity, as local runs do (spec §11a).
            for (key, value) in [("user.name", &spec.author_name), ("user.email", &spec.author_email)] {
                if let Some(v) = value {
                    tunnel::set_config(&bare, key, v)?;
                }
            }
        }
        let missing: Vec<&String> = spec.wants.iter().filter(|w| !tunnel::has_commit(&bare, w)).collect();
        if !missing.is_empty() {
            let tid = format!("{op}-t");
            ensure!(super::ops::valid_id(&tid), "sync: op id {op:?} is too long for a tunnel id");
            let _cleanup = TunnelCleanup { daemon: self, id: tid.clone() };
            self.pipes.lock().unwrap().insert(tid.clone(), (op.to_string(), session));
            let url = tunnel::ext_url(&tunnel::pipe_argv(&self.pipe_exe, &socket_path(&self.root), &tid));
            let refspecs: Vec<String> = missing.iter().map(|w| format!("+refs/dat-export/{}/{w}:refs/dat-sync/{w}", spec.export)).collect();
            tunnel::fetch(&bare, &url, &refspecs, Some(spec.depth)).await?;
            for w in &missing {
                ensure!(tunnel::has_commit(&bare, w), "sync: {w} still missing after the fetch");
            }
        }
        if let Some(b) = &spec.branches {
            tunnel::set_origin_branches(&bare, b)?;
            tunnel::set_peer_refs(&bare, &spec.extra)?;
        }
        Ok(json!({"fetched": missing.len()}))
    }

    /// Worker → laptop: upload-pack on the bare repo, showing only the run's branch; its
    /// stdio is tunnel `id` of the session that started the op.
    async fn upload_pack(&self, id: &str, a: UploadArgs, owner: Session) -> Result<Value> {
        let bare = LocalExecutor::new(&self.root, Default::default()).bare_repo(&a.repo)?;
        ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", a.repo);
        crate::git::check_branch(&a.branch)?;
        ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
        let mut child = tunnel::upload_pack_cmd(&bare, &format!("refs/heads/{}", a.branch)).spawn().context("git upload-pack")?;
        let (tx, rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        let _cleanup = TunnelCleanup { daemon: self, id: id.to_string() };
        self.tunnels.lock().unwrap().insert(id.to_string(), Tunnel {
            to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0), op: id.to_string(), budget: None,
        });
        tokio::spawn(tunnel::pump_in(rx, child.stdin.take().context("upload-pack stdin")?));
        let pump = tokio::spawn(tunnel::pump_out(id.to_string(), child.stdout.take().context("upload-pack stdout")?, owner.tx.clone()));
        let status = child.wait().await;
        let _ = pump.await;
        let status = status?;
        ensure!(status.success(), "git upload-pack exited with {status}");
        Ok(Value::Null)
    }

    /// Laptop → worker `files:` of one box (spec §6.1): names and sizes in the arguments, the
    /// contents as this op's chunks, staged in `data/worker/files/<key>` for the box's next
    /// (re)build. The op is a tunnel of its own session, so no other session can feed it, and
    /// its byte budget is the manifest's total: a chunk past it fails the op before it is
    /// buffered. Nothing of the contents reaches the op's events, result or this log.
    ///
    /// Staging holds `key`'s turn, which a gate holds around `exec.gate`, and its staging lock,
    /// which `stack::ensure` holds around `verify_staged` → `copy_into`: a box is never made of
    /// two shipments. The turn is taken once every byte is here, so a slow laptop never holds it.
    async fn box_files(&self, id: &str, a: BoxFilesArgs, owner: Session) -> Result<Value> {
        crate::stack::check_key(&a.key)?;
        super::files::check_manifest(&a.files)?;
        if let Some(repo) = &a.repo {
            ensure!(crate::peers::name_ok(repo), "peer {repo:?}: invalid repository name");
        }
        ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
        self.claim(&a.key, &owner.client).await?;
        let total: u64 = a.files.iter().map(|f| f.size).sum();
        // A worker buffers at most `FILES_AT_ONCE` shipments; the slot is held until they are staged.
        let deadline = deadline_for(&owner, FILES_DEADLINE, total);
        let slot = self.files_slots.acquire(owner.paired, slot_lifetime(deadline, true)).await
            .map_err(|wait| anyhow!("box files: {FILES_AT_ONCE} shipments at once already on this worker for {} s; try again later", wait.as_secs()))?;
        let mut data = Vec::new();
        self.receive_chunks(id, &owner, total, json!({"files": "send"}), "box files", deadline, &mut |b| {
            data.extend_from_slice(b);
            Ok(())
        }).await?;
        let turn = tokio::time::timeout(FILES_DEADLINE, self.turn(&a.key)).await
            .map_err(|_| anyhow!("box files: {} stayed busy with a gate or job for {} s", a.key, FILES_DEADLINE.as_secs()))?;
        let staging = self.staging_lock(&a.key).await;
        let (root, key, n) = (self.root.clone(), a.key.clone(), a.files.len());
        let (files, repo) = (a.files, a.repo);
        // Disk work off the runtime. The locks and the slot go with it: they are held until it
        // is done, even if this op is cancelled meanwhile.
        tokio::task::spawn_blocking(move || {
            let _held = (turn, staging, slot);
            match repo {
                Some(repo) => super::files::stage_peer(&root, &key, &repo, &files, &data),
                None => super::files::stage(&root, &key, &files, &data),
            }
        }).await??;
        Ok(json!({"files": n, "bytes": total}))
    }

    /// Bytes a laptop ships as chunks of op `id` on `owner`'s session, at most `total`, each
    /// handed to `sink` as it arrives. `ask` goes out as the op's event, and the chunks must come
    /// within `FILES_WAIT` each and `deadline` in all.
    #[allow(clippy::too_many_arguments)]
    async fn receive_chunks(&self, id: &str, owner: &Session, total: u64, ask: Value, what: &str, deadline_after: Duration,
        sink: &mut (dyn FnMut(&[u8]) -> Result<()> + Send)) -> Result<()> {
        let (tx, mut rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        let cleanup = TunnelCleanup { daemon: self, id: id.to_string() };
        {
            // Under the tunnels lock: `end_session` either sees this tunnel or ran before the check.
            let mut tunnels = self.tunnels.lock().unwrap();
            ensure!(self.sessions.lock().unwrap().contains_key(&owner.id), "{what}: the session is gone");
            tunnels.insert(id.to_string(), Tunnel {
                to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0),
                op: id.to_string(), budget: Some(total),
            });
        }
        self.emit(id, ask)?;
        // What arrived so far, never what was declared; at most `total` bytes.
        let mut got: u64 = 0;
        // Set by the first chunk: the whole transfer has `deadline_after`, each chunk `FILES_WAIT`.
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let wait = deadline.map_or(FILES_WAIT, |d| d.saturating_duration_since(tokio::time::Instant::now()).min(FILES_WAIT));
            match tokio::time::timeout(wait, rx.recv()).await {
                Err(_) if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) => {
                    bail!("{what}: only {got} of {total} bytes arrived within {} s", deadline_after.as_secs())
                }
                Err(_) => bail!("{what}: nothing arrived for {} s", FILES_WAIT.as_secs()),
                Ok(None) => bail!("{what}: the shipment stopped after {got} of {total} bytes"),
                Ok(Some(None)) => break,
                Ok(Some(Some(bytes))) => {
                    deadline.get_or_insert_with(|| tokio::time::Instant::now() + deadline_after);
                    got += bytes.len() as u64;
                    ensure!(got <= total, "{what}: more than the declared {total} bytes");
                    sink(&bytes)?;
                }
            }
        }
        drop(cleanup); // every byte is here: later chunks find the tunnel gone
        Ok(())
    }

    /// Stored events from `from`, then live ones, then the result, for principal `client`.
    async fn follow(self: Arc<Self>, id: String, from: u64, out: mpsc::Sender<Msg>, client: &str, paired: bool) {
        if let Err(e) = self.follow_inner(&id, from, &out, client, paired).await {
            let _ = out.send(Msg::Result { id, ok: None, err: Some(format!("{e:#}")) }).await;
        }
    }

    async fn follow_inner(&self, id: &str, from: u64, out: &mpsc::Sender<Msg>, client: &str, paired: bool) -> Result<()> {
        let mut rx = self.live.lock().unwrap().get(id).map(|l| l.notify.subscribe());
        ensure!(self.ops.status(id)?.is_some(), "unknown op {id}");
        // Here, not before the follow is spawned: the op exists, so its owner is the one it streams.
        // An unreadable meta goes on, as the pre-check let it (the ledger's ruling).
        if let Ok(meta) = self.ops.meta(id) {
            ensure!(op_access(meta.owner.as_deref(), client, paired), "{} op {id} belongs to another laptop", proto::FORBIDDEN);
        }
        let _ = self.ops.touch(id, crate::db::now());
        let mut reader = self.ops.reader(id)?;
        loop {
            // Status first: once it is terminal, every event is already on disk.
            let status = self.ops.status(id)?;
            for (seq, data) in reader.read_new()? {
                if seq >= from && out.send(Msg::Event { id: id.into(), seq, data }).await.is_err() {
                    return Ok(());
                }
            }
            if let Some(s) = status.filter(|s| s.terminal()) {
                let (ok, err) = match self.ops.result(id)? {
                    Some(Ok(v)) => (Some(v), None),
                    Some(Err(e)) => (None, Some(e)),
                    None => (None, Some(format!("op {id} ended ({}) without a result", s.as_str()))),
                };
                let _ = self.ops.touch(id, crate::db::now());
                let _ = out.send(Msg::Result { id: id.into(), ok, err }).await;
                return Ok(());
            }
            let woke = match rx.as_mut() {
                Some(rx) => tokio::select! {
                    r = rx.changed() => r.is_ok(),
                    _ = out.closed() => return Ok(()),
                },
                None => tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => true,
                    _ = out.closed() => return Ok(()),
                },
            };
            if !woke {
                rx = None; // the op task is gone; its status settles the loop
            }
        }
    }

    /// True when the op was running here and this stopped it.
    fn cancel(&self, id: &str) -> Result<bool> {
        self.stop(id, Status::Cancelled, "cancelled")
    }

    /// Hourly cleanup: a running op no client followed for 24 h (spec §4.3).
    pub fn abandon(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Abandoned, "abandoned: no client followed it for 24 h").map(drop)
    }

    /// `finish` keeps the first verdict under its lock, so this can't mix with the op's own.
    /// True when `id` was in `live` and this removed it.
    fn stop(&self, id: &str, status: Status, why: &str) -> Result<bool> {
        let live = {
            let mut live = self.live.lock().unwrap();
            let l = live.remove(id);
            self.running.send_replace(live.len());
            l
        };
        if let Some(l) = &live {
            l.task.abort(); // drops the executor's future: containers and processes go with it
        }
        self.ops.finish(id, &Err(why.into()), status)?;
        let was_live = live.is_some();
        if let Some(l) = live {
            l.notify.send_replace(u64::MAX);
        }
        Ok(was_live)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::{fake_job, files_under, Client, FakeExecutor};
    use super::proto::{McpCall, McpReply};
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    async fn up(root: &Path) -> Handle {
        spawn(root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap()
    }

    /// A real worktree dir `key` and `gate` args for it under key `spec_key`.
    fn gate_args(root: &Path, spec_key: &str, key: &str, repo_yaml: &str) -> Value {
        let wt = root.join("data/worktrees").join(key);
        std::fs::create_dir_all(&wt).unwrap();
        let repo: crate::profile::Repo = serde_yaml::from_str(repo_yaml).unwrap();
        json!({"spec": {"key": spec_key, "repo_name": "calc", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "tests"})
    }

    #[test]
    fn crashed_shells_are_stopped_in_every_writable_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let wts = tmp.path().join("data/worktrees");
        for d in ["K-1", "peers/pr/K-2", "peers/pr/K-3"] { std::fs::create_dir_all(wts.join(d)).unwrap(); }
        for m in ["K-1.box-shell", "peers/pr/K-2.box-shell", "K-9.setup-done"] { std::fs::write(wts.join(m), "").unwrap(); }
        let mut found = crashed_shells(tmp.path());
        found.sort();
        assert_eq!(found, [("K-1".to_string(), wts.join("K-1")), ("K-2".to_string(), wts.join("peers/pr/K-2"))]);
    }

    fn start(id: &str, op: &str, args: Value) -> Msg {
        Msg::Start { id: id.into(), op: op.into(), args }
    }

    fn key(n: u8) -> String {
        proto::key_principal(&[n; 32])
    }

    /// The first `Error` line, then the end of the session.
    async fn refused(c: &mut Client) -> String {
        let Some(Msg::Error(e)) = c.recv().await else { panic!("expected a refusal") };
        assert_eq!(c.recv().await, None, "the session is closed after {e}");
        e
    }

    #[tokio::test]
    async fn a_preamble_is_taken_only_first_and_only_on_connector_sock() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let (ssh, conn) = (socket_path(tmp.path()), connector_socket_path(tmp.path()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&conn).unwrap().permissions().mode() & 0o777, 0o600);
        let mut c = Client::via(&conn, &key(1)).await;
        c.send(&Msg::Ping(1)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(1)), "via, then hello: a paired session");
        for first in [Msg::Via { principal: key(1), controller: "x".into() }, Msg::Admin(json!({"cancel_principal": key(1)}))] {
            let mut s = Client::connect(&ssh).await;
            s.send(&first).await;
            assert!(refused(&mut s).await.starts_with("forbidden:"), "{first:?} on daemon.sock");
        }
        for second in [Msg::Via { principal: key(2), controller: "y".into() }, Msg::Admin(json!({})),
                       Msg::Pipe { id: "t".into(), git_protocol: String::new() }] {
            let mut c = Client::connect(&conn).await;
            c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
            c.send(&second).await;
            assert!(refused(&mut c).await.contains("expected hello"), "{second:?} after a preamble");
        }
        let mut c = Client::connect(&conn).await;
        c.send(&Msg::hello("t")).await;
        assert!(refused(&mut c).await.contains("via or admin"), "no bare hello on connector.sock");
        let mut c = Client::connect(&conn).await;
        c.send(&Msg::Via { principal: "key:short".into(), controller: "x".into() }).await;
        assert!(refused(&mut c).await.starts_with("forbidden:"), "a malformed principal");
    }

    #[tokio::test]
    async fn an_ssh_hello_cannot_name_a_paired_principal() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut s = Client::connect(&socket_path(tmp.path())).await;
        s.send(&Msg::hello(key(1))).await;
        assert!(refused(&mut s).await.starts_with("forbidden:"));
        // A laptop whose hostname is `key` is an ordinary SSH client.
        let mut ok = Client::hello_as(&socket_path(tmp.path()), "key:/home/alice/dat").await;
        ok.send(&Msg::Ping(2)).await;
        assert_eq!(ok.recv().await, Some(Msg::Pong(2)));
    }

    #[tokio::test]
    async fn a_paired_session_is_its_principal_whatever_its_hello_says() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::via_as(&connector_socket_path(tmp.path()), &key(1), "laptop-a:/home/a/dat").await;
        c.run("g1", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await.unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path().join("data/worker/owners/K-A")).unwrap(), key(1));
    }

    #[tokio::test]
    async fn a_preamble_without_hello_is_dropped_like_any_silent_session() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&connector_socket_path(tmp.path())).await;
        c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
        assert_eq!(c.recv().await, None, "closed after HELLO_TIMEOUT (1 s in tests)");
    }

    #[tokio::test]
    async fn a_preamble_after_hello_changes_no_principal() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let ssh = Client::hello_as(&socket_path(tmp.path()), "laptop-a:/a").await;
        let paired = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        for (mut c, wt, principal) in [(ssh, "K-S", "laptop-a:/a".to_string()), (paired, "K-P", key(1))] {
            for late in [Msg::Via { principal: key(2), controller: "y".into() }, Msg::Admin(json!({"cancel_principal": key(1)}))] {
                c.send(&late).await;
                assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("unexpected message")), "{late:?} after hello");
            }
            c.run(&format!("g-{wt}"), "gate", gate_args(tmp.path(), wt, wt, "vcs: local")).await.unwrap();
            let owner = std::fs::read_to_string(tmp.path().join("data/worker/owners").join(wt)).unwrap();
            assert_eq!(owner, principal, "the session is still who its first lines said");
        }
    }

    #[test]
    fn op_access_follows_the_table() {
        let (a, b) = (key(1), key(2));
        assert!(op_access(None, "laptop-a:/a", false), "ssh vs ssh: anyone, as before v4");
        assert!(op_access(Some(&a), &a, true), "key vs key: the same key");
        assert!(!op_access(Some(&a), &b, true), "key vs key: another key");
        assert!(!op_access(Some(&a), "laptop-a:/a", false), "a key's op vs an ssh session");
        assert!(!op_access(None, &a, true), "an ssh op vs a key session");
    }

    #[tokio::test]
    async fn a_paired_principal_owns_its_ops_and_nobody_else_steers_them() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        let job = serde_json::to_value(fake_job(&["x"; 40], 100)).unwrap();
        a.send(&start("k1", "agent_job", job.clone())).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
        assert_eq!(d.daemon.ops.meta("k1").unwrap().owner.as_deref(), Some(key(1).as_str()));
        for (who, c) in [("another key", &mut b), ("an ssh session", &mut ssh)] {
            c.send(&start("k1", "agent_job", job.clone())).await;
            assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: forbidden:")), "{who}: start");
            c.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
            assert!(matches!(c.recv().await, Some(Msg::Result { id, err: Some(e), .. }) if id == "k1" && e.starts_with("forbidden:")), "{who}: follow");
            c.send(&Msg::Cancel { id: "k1".into() }).await;
            assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("forbidden:")), "{who}: cancel");
            let e = c.run(&format!("bg-{}", who.len()), "blob_get", json!({"op": "k1"})).await.unwrap_err();
            assert!(e.starts_with("forbidden:"), "{who}: blob_get: {e}");
        }
        assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Running), "nobody else cancelled it");
        a.send(&Msg::Cancel { id: "k1".into() }).await;
        a.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
        assert_eq!(a.follow_to_end("k1").await.1, Err("cancelled".into()), "its owner still can");
    }

    /// The owner check runs on the op `follow` streams, once it exists: an op created after
    /// the follow was asked for can't slip past it (review M4).
    #[tokio::test]
    async fn follow_checks_the_owner_of_the_op_it_streams() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut a = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        a.send(&start("k1", "agent_job", serde_json::to_value(fake_job(&["x"; 5], 50)).unwrap())).await;
        a.recv().await;
        for (who, client, paired) in [("another key", key(2), true), ("an ssh session", "laptop-a:/a".to_string(), false)] {
            let (tx, mut rx) = mpsc::channel(OUT_CAP);
            d.daemon.clone().follow("k1".into(), 0, tx, &client, paired).await;
            let got = rx.recv().await;
            assert!(matches!(&got, Some(Msg::Result { id, ok: None, err: Some(e) }) if id == "k1" && e.starts_with("forbidden:")), "{who}: {got:?}");
            assert_eq!(rx.recv().await, None, "{who}: nothing streamed");
        }
        let (tx, mut rx) = mpsc::channel(OUT_CAP);
        d.daemon.clone().follow("k1".into(), 0, tx, &key(1), true).await;
        assert!(matches!(rx.recv().await, Some(Msg::Event { .. })), "its owner follows it");
    }

    /// Spec §5.3's rows the other way round: an SSH session's op, and a `key:` session.
    #[tokio::test]
    async fn a_paired_principal_cannot_steer_an_ssh_op() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut ssh = Client::hello_as(&socket_path(tmp.path()), "laptop-a:/a").await;
        let mut k = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        let job = serde_json::to_value(fake_job(&["x"; 40], 100)).unwrap();
        ssh.send(&start("s1", "agent_job", job.clone())).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
        assert_eq!(d.daemon.ops.meta("s1").unwrap().owner, None, "an SSH op has no owner, as in v2");
        k.send(&start("s1", "agent_job", job)).await;
        assert!(matches!(k.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: forbidden:")), "start");
        k.send(&Msg::Cancel { id: "s1".into() }).await;
        assert!(matches!(k.recv().await, Some(Msg::Error(e)) if e.contains("forbidden:")), "cancel");
        let e = k.run("bg1", "blob_get", json!({"op": "s1"})).await.unwrap_err();
        assert!(e.starts_with("forbidden:"), "blob_get: {e}");
        assert_eq!(d.daemon.ops.status("s1").unwrap(), Some(Status::Running), "the key cancelled nothing");
        ssh.send(&Msg::Cancel { id: "s1".into() }).await;
        ssh.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
        assert_eq!(ssh.follow_to_end("s1").await.1, Err("cancelled".into()), "its SSH laptop still can");
    }

    #[tokio::test]
    async fn a_paired_blob_belongs_to_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut a = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        let r = crate::worker::proto::BlobRef::of("blobk", b"abc");
        a.send(&start("p1", "blob_put", serde_json::to_value(&r).unwrap())).await;
        files_asked_for(&mut a, "p1", "blob").await;
        a.send(&Msg::chunk("p1", 0, b"abc")).await;
        a.send(&Msg::chunk_eof("p1", 1)).await;
        assert!(a.follow_to_end("p1").await.1.is_ok());
        let meta: Value = serde_json::from_str(&std::fs::read_to_string(super::super::blobs::dir(tmp.path()).join("blobk.meta")).unwrap()).unwrap();
        assert_eq!(meta["owner"], json!(key(1)), "the key, not the hello's client");
    }

    #[tokio::test]
    async fn status_counts_a_paired_principals_own_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::via(&conn, &key(1)).await;
        let job = serde_json::to_value(JobSpec { id: "job-a".into(), ..fake_job(&["x"; 40], 100) }).unwrap();
        a.send(&start("k1", "agent_job", job)).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
        let b = Client::via(&conn, &key(2)).await;
        // Same hello.client as key 1's session: only the principal counts.
        let ssh = Client::hello_as(&socket_path(tmp.path()), "test").await;
        for (who, mut c, mine) in [("its own key", a, 1), ("another key", b, 0), ("an ssh session", ssh, 0)] {
            c.send(&Msg::Status(json!({"id": 1}))).await;
            let v = loop {
                match c.recv().await {
                    Some(Msg::Capacity(v)) => break v,
                    Some(_) => continue,
                    None => panic!("closed"),
                }
            };
            assert_eq!((v["jobs"]["running"].as_u64(), v["jobs"]["mine"].as_u64()), (Some(1), Some(mine)), "{who}: {v}");
        }
    }

    fn mcp_job(sock: &Path, calls: Value) -> Value {
        let mut spec = crate::worker::testing::fake_job(&["one"], 0);
        // The laptop's endpoint is ignored: the daemon names its own forwarder.
        spec.worker_mcp = Some(crate::executor::WorkerMcp { key: "mcpkey0123456789abcdef".into(), servers: vec!["loki".into()], endpoint: "http://evil:1".into() });
        spec.input = json!({"mcp_calls": calls, "mcp_socket": sock});
        serde_json::to_value(&spec).unwrap()
    }

    /// Follows op `id` to its end on `c`, answering each `McpCall` with `answer` (None: no answer).
    async fn follow_answering(c: &mut Client, id: &str, mut answer: impl FnMut(&McpCall) -> Option<McpReply>) -> (Vec<Value>, Vec<McpCall>, Result<Value, String>) {
        c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        let (mut events, mut calls) = (vec![], vec![]);
        loop {
            match c.recv().await.expect("the daemon hung up") {
                Msg::McpCall(call) => {
                    if let Some(r) = answer(&call) {
                        c.send(&Msg::McpReply(r)).await;
                    }
                    calls.push(call);
                }
                Msg::Event { id: e, data, .. } if e == id => events.push(data),
                Msg::Result { id: r, ok, err } if r == id => return (events, calls, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or_default()) }),
                _ => {}
            }
        }
    }

    fn ok_reply(call: &McpCall) -> Option<McpReply> {
        let v: Value = serde_json::from_slice(&B64.decode(&call.body).unwrap()).unwrap();
        Some(McpReply { req: call.req.clone(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"ok": true}}).to_string()), blob: None })
    }

    #[tokio::test]
    async fn an_mcp_probe_names_no_key_in_its_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let args = json!({"mcp": {"key": "probekey0123456789ab", "servers": ["loki"]}, "server": "loki"});
        c.send(&start("p1", "mcp_probe", args)).await;
        // Refuse every call: the probe fails, and its error must not quote the key.
        let (_, calls, res) = follow_answering(&mut c, "p1", |call| Some(McpReply::rpc(&call.req, &B64.decode(&call.body).unwrap(), dat_core::mcp::REFUSED, "no"))).await;
        assert_eq!(calls.len(), 1, "initialize, refused");
        let e = res.unwrap_err();
        assert!(!e.contains("probekey0123456789ab") && e.contains("initialize"), "{e}");
    }

    #[tokio::test]
    async fn an_mcp_job_routes_its_calls_to_its_laptop_and_leaves_no_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
        c.send(&start("m1", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 7, "method": "tools/list"}}])))).await;
        let (events, calls, res) = follow_answering(&mut c, "m1", ok_reply).await;
        assert_eq!(calls.len(), 1);
        assert_eq!((calls[0].op.as_str(), calls[0].server.as_str()), ("m1", "loki"));
        assert!(events.iter().any(|e| e == &json!({"mcp": "started"})));
        let out = res.unwrap();
        assert_eq!(out["output"]["mcp_replies"][0]["result"]["ok"], true);
        assert_eq!(out["output"]["mcp_endpoint"], json!(format!("http://{}:8080", crate::worker::mcp_fwd::forwarder_name(tmp.path()).unwrap())),
            "the daemon sets the endpoint, whatever the laptop sent");
        for f in crate::worker::testing::files_under(&tmp.path().join("data/worker/ops")) {
            let text = std::fs::read_to_string(&f).unwrap_or_default();
            assert!(!text.contains("mcpkey0123456789abcdef") && !text.contains("tools/list"), "{} holds MCP traffic", f.display());
        }
        let after = crate::worker::testing::fwd_call(&sock, "mcpkey0123456789abcdef", "loki", &json!({"id": 1})).await;
        assert!(String::from_utf8(B64.decode(&after.body).unwrap()).unwrap().contains("its job has ended"));
    }

    #[tokio::test]
    async fn a_laptop_that_drops_mid_call_hears_outcome_unknown_and_nothing_is_resent() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("m2", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 3, "method": "tools/call"}}])))).await;
        c.send(&Msg::Follow { id: "m2".into(), from_seq: 0 }).await;
        loop {
            if let Some(Msg::McpCall(_)) = c.recv().await { break; }
        }
        drop(c); // lost with the call in flight
        let mut c2 = Client::hello(&socket_path(tmp.path())).await;
        let (_, calls, res) = follow_answering(&mut c2, "m2", ok_reply).await;
        assert!(calls.is_empty(), "never resent");
        let reply = &res.unwrap()["output"]["mcp_replies"][0];
        assert_eq!(reply["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
        assert_eq!(reply["id"], 3);
    }

    #[tokio::test]
    async fn a_laptop_that_follows_again_gets_the_jobs_later_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let calls = json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}},
            {"server": "loki", "body": {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, "after_ms": 1000}]);
        c.send(&start("m4", "agent_job", mcp_job(&sock, calls))).await;
        c.send(&Msg::Follow { id: "m4".into(), from_seq: 0 }).await;
        loop {
            if let Some(Msg::McpCall(call)) = c.recv().await {
                c.send(&Msg::McpReply(ok_reply(&call).unwrap())).await;
                break;
            }
        }
        drop(c); // gone between calls: the route waits for its laptop's next Follow
        let mut c2 = Client::hello(&socket_path(tmp.path())).await;
        let (_, calls, res) = follow_answering(&mut c2, "m4", ok_reply).await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].op, "m4", "the route's op is the op id the laptop follows");
        let replies = &res.unwrap()["output"]["mcp_replies"];
        assert_eq!((replies[0]["result"]["ok"].clone(), replies[1]["result"]["ok"].clone()), (json!(true), json!(true)));
    }

    #[tokio::test]
    async fn a_laptop_that_reconnects_before_the_route_exists_gets_the_jobs_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
        // Another job's forwarder start holds the lock: this job waits before adding its route.
        let (held_tx, held) = tokio::sync::oneshot::channel();
        let (release_tx, release) = tokio::sync::oneshot::channel::<()>();
        let daemon = d.daemon.clone();
        let holder = tokio::spawn(async move {
            let g = daemon.mcp.forwarder.lock().await;
            held_tx.send(()).unwrap();
            let _ = release.await;
            drop(g);
        });
        held.await.unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("m5", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}}])))).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { .. })));
        drop(c); // the session that started it is gone before its route exists
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut c2 = Client::hello(&socket_path(tmp.path())).await;
        c2.send(&Msg::Follow { id: "m5".into(), from_seq: 0 }).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        release_tx.send(()).unwrap();
        holder.await.unwrap();
        let mut calls = vec![];
        let res = loop {
            match c2.recv().await.expect("the daemon hung up") {
                Msg::McpCall(call) => {
                    c2.send(&Msg::McpReply(ok_reply(&call).unwrap())).await;
                    calls.push(call);
                }
                Msg::Result { ok, err, .. } => break ok.ok_or(err.unwrap_or_default()),
                _ => {}
            }
        };
        assert_eq!(calls.len(), 1, "the call came to the laptop's new connection");
        assert_eq!(res.unwrap()["output"]["mcp_replies"][0]["result"]["ok"], true);
    }

    #[tokio::test]
    async fn the_mcp_key_is_blanked_in_everything_the_worker_sends_or_keeps() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut args = mcp_job(&crate::worker::mcp_fwd::socket_path(tmp.path()), json!([]));
        args["input"]["echo_mcp_key"] = json!(true);
        c.send(&start("m3", "agent_job", args)).await;
        let (events, _, res) = follow_answering(&mut c, "m3", ok_reply).await;
        let seen = format!("{events:?}{res:?}");
        assert!(!seen.contains("mcpkey0123456789abcdef") && seen.contains("<redacted>"), "{seen}");
        let token = crate::worker::testing::fake_job(&[], 0).token.1;
        let boxed = events.iter().find(|e| e["box"] == "box_exec").unwrap_or_else(|| panic!("no box event: {seen}"));
        let cmd = boxed["data"]["command"].as_str().unwrap();
        assert!(!cmd.contains("mcpkey0123456789abcdef") && !cmd.contains(&token) && cmd.contains("<redacted>"), "{cmd}");
        for f in crate::worker::testing::files_under(&tmp.path().join("data")) {
            assert!(!std::fs::read_to_string(&f).unwrap_or_default().contains("mcpkey0123456789abcdef"), "{}", f.display());
        }
    }

    #[tokio::test]
    async fn ssh_sessions_keep_todays_rules_between_each_other() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a:/a").await, Client::hello_as(&sock, "laptop-b:/b").await);
        let job = serde_json::to_value(fake_job(&["x"; 5], 0)).unwrap();
        a.send(&start("s1", "agent_job", job.clone())).await;
        a.recv().await;
        b.send(&start("s1", "agent_job", job)).await;
        assert!(matches!(b.recv().await, Some(Msg::Started { status, .. }) if !status.starts_with("error")), "deduplicated across ssh sessions");
        b.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
        assert!(b.follow_to_end("s1").await.1.is_ok(), "followed from another ssh session");
    }

    #[tokio::test]
    async fn records_written_before_v3_still_match_their_ssh_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // What a v2 daemon left: a finished op without `owner`, a box and a job owned by a raw hello.client.
        let laptop = "laptop-a:/home/a/dat";
        let op = root.join("data/worker/ops/old1");
        std::fs::create_dir_all(&op).unwrap();
        std::fs::write(op.join("meta.json"), r#"{"op":"git","created":1,"job":null,"proxy_key":null}"#).unwrap();
        std::fs::write(op.join("events.jsonl"), "").unwrap();
        std::fs::write(op.join("result"), r#"{"ok":"f00d"}"#).unwrap();
        std::fs::write(op.join("status"), "done").unwrap();
        std::fs::create_dir_all(root.join("data/worker/owners")).unwrap();
        std::fs::write(root.join("data/worker/owners/K-1"), laptop).unwrap();
        std::fs::create_dir_all(root.join("data/worktrees/K-1")).unwrap();
        std::fs::create_dir_all(root.join("data/jobs/job-1")).unwrap();
        std::fs::write(root.join("data/jobs/job-1/.owner"), laptop).unwrap();
        let _d = up(root).await;
        let mut ssh = Client::hello_as(&socket_path(root), laptop).await;
        ssh.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
        assert_eq!(ssh.follow_to_end("old1").await.1, Ok(json!("f00d")));
        ssh.run("g1", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap();
        ssh.run("j1", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap();
        // A paired principal can't follow, reuse or take over any of it.
        let mut k = Client::via(&connector_socket_path(root), &key(1)).await;
        k.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
        assert!(matches!(k.recv().await, Some(Msg::Result { err: Some(e), .. }) if e.starts_with("forbidden:")));
        assert!(k.run("g2", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap_err().contains("belongs to another laptop"));
        assert!(k.run("j2", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap_err().contains("belongs to another laptop"));
    }

    /// Spec §5.3's `chunk` row: a tunnel takes chunks only from its op's session, and so only
    /// from that op's principal (decision 6).
    #[tokio::test]
    async fn another_principal_cannot_feed_a_paired_tunnel() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
        let r = crate::worker::proto::BlobRef::of("blobk", b"abc");
        a.send(&start("p1", "blob_put", serde_json::to_value(&r).unwrap())).await;
        files_asked_for(&mut a, "p1", "blob").await;
        b.send(&Msg::chunk("p1", 0, b"xyz")).await;
        assert!(matches!(b.recv().await, Some(Msg::Chunk { eof: true, .. })), "not b's tunnel: told to stop");
        a.send(&Msg::chunk("p1", 0, b"abc")).await;
        a.send(&Msg::chunk_eof("p1", 1)).await;
        assert!(a.follow_to_end("p1").await.1.is_ok(), "a's own bytes went through, b's never did");
    }

    #[tokio::test]
    async fn bad_worker_mcp_is_refused_before_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        for (i, (key, servers)) in [("bad key!", vec!["loki"]), ("k0123456789abcdef", vec![]), ("k0123456789abcdef", vec!["loki", "loki"]),
            ("k0123456789abcdef", vec!["no/slash"])].into_iter().enumerate() {
            let mut spec = crate::worker::testing::fake_job(&["one"], 0);
            spec.id = format!("bad-{i}");
            spec.worker_mcp = Some(crate::executor::WorkerMcp { key: key.into(), servers: servers.into_iter().map(String::from).collect(), endpoint: String::new() });
            let e = c.run(&format!("b{i}"), "agent_job", serde_json::to_value(&spec).unwrap()).await.unwrap_err();
            assert!(e.contains("worker_mcp"), "{e}");
        }
    }

    #[tokio::test]
    async fn the_forwarder_socket_refuses_an_unknown_key_without_a_laptop() {
        use base64::{engine::general_purpose::STANDARD as B64, Engine};
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        let r = crate::worker::testing::fwd_call(&sock, "nokey", "loki", &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
        let v: Value = serde_json::from_slice(&B64.decode(&r.body).unwrap()).unwrap();
        assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(2), json!(dat_core::mcp::REFUSED)));
    }

    #[tokio::test]
    async fn handshake_and_ping() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::hello("t")).await;
        let Some(Msg::Ok(reply)) = c.recv().await else { panic!("no hello reply") };
        assert_eq!((&reply["version"], &reply["worker"], &reply["release"]),
            (&json!(proto::VERSION), &json!("test-worker"), &json!(crate::worker::link::release())), "{reply}");
        c.send(&Msg::Ping(3)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(3)));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(socket_path(tmp.path())).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// SSH-only workers are unchanged by v4: a connector.sock that can't bind costs paired use only.
    #[tokio::test]
    async fn a_connector_sock_that_cannot_bind_leaves_daemon_sock_serving() {
        let tmp = tempfile::tempdir().unwrap();
        // The MCP forwarder's fwd.sock (which the daemon needs) just fits the 107 bytes of
        // `sun_path`, daemon.sock is 1 byte shorter; connector.sock is 2 bytes longer.
        let root_len = 107 - "/data/worker/mcp/fwd.sock".len();
        let base = tmp.path().as_os_str().len();
        assert!(base + 2 <= root_len, "the temp dir's path is too long for this test");
        let root = tmp.path().join("r".repeat(root_len - base - 1));
        assert_eq!(crate::worker::mcp_fwd::socket_path(&root).as_os_str().len(), 107);
        assert_eq!(socket_path(&root).as_os_str().len(), 106);
        assert!(connector_socket_path(&root).as_os_str().len() > 107);
        let _d = up(&root).await;
        let mut c = Client::hello(&socket_path(&root)).await;
        c.send(&Msg::Ping(1)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(1)));
        assert!(!connector_socket_path(&root).exists(), "nothing half set up");
    }

    #[tokio::test]
    async fn another_version_gets_this_version_and_a_closed_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { protocol: proto::Range::exact(99), caps: vec![], client: "t".into() }).await;
        let want = json!({"version": proto::VERSION, "protocol": proto::SUPPORTED, "caps": [], "worker": "test-worker", "release": crate::worker::link::release()});
        assert_eq!(c.recv().await, Some(Msg::Ok(want)));
        assert_eq!(c.recv().await, None);
    }

    /// ADR 0017, the daemon's half: a laptop whose range reaches into ours is served at the
    /// highest common version (here a laptop at N+1 that still speaks N); one past it is
    /// answered and closed.
    #[tokio::test]
    async fn a_laptop_range_that_overlaps_is_served_at_the_common_version() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let newer = proto::Range { min: proto::VERSION, max: proto::VERSION + 1 };
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { protocol: newer, caps: vec!["later".into()], client: "t".into() }).await;
        let reply = c.recv().await.unwrap();
        assert_eq!(proto::check_hello_reply("w", &reply).unwrap().version, proto::VERSION);
        assert!(matches!(&reply, Msg::Ok(v) if v["version"] == proto::VERSION));
        c.send(&Msg::Ping(1)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(1)));
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { protocol: proto::Range { min: proto::VERSION + 1, max: proto::VERSION + 2 }, caps: vec![], client: "t".into() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        assert_eq!(c.recv().await, None);
    }

    #[tokio::test]
    async fn start_is_idempotent_and_follow_resumes_from_a_seq() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let args = serde_json::to_value(fake_job(&["l0", "l1", "l2", "l3", "l4"], 0)).unwrap();
        c.send(&start("a1", "agent_job", args.clone())).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running" || status == "done"));
        c.send(&Msg::Follow { id: "a1".into(), from_seq: 0 }).await;
        let (events, result) = c.follow_to_end("a1").await;
        assert_eq!(events, (0..5).map(|i| (i, json!({"line": format!("l{i}")}))).collect::<Vec<_>>());
        assert_eq!(result.unwrap()["output"], json!({"status": "done"}));
        c.send(&start("a1", "agent_job", args)).await;
        assert_eq!(c.recv().await, Some(Msg::Started { id: "a1".into(), status: "done".into(), seq: 5 }));
        c.send(&Msg::Follow { id: "a1".into(), from_seq: 3 }).await;
        let (events, _) = c.follow_to_end("a1").await;
        assert_eq!(events.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [3, 4]);
    }

    #[tokio::test]
    async fn a_detached_prepare_takes_only_a_commit_id() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let ok = c.run("d1", "prepare_worktree", json!({"key": "calc-pr1", "repo_name": "calc", "branch": "", "start": "a".repeat(40), "detached": true})).await;
        assert!(ok.is_ok(), "{ok:?}");
        let e = c.run("d2", "prepare_worktree", json!({"key": "calc-pr2", "repo_name": "calc", "branch": "", "start": "main", "detached": true})).await.unwrap_err();
        assert!(e.contains("commit id"), "{e}");
        let e = c.run("d3", "prepare_worktree", json!({"key": "calc-pr3", "repo_name": "calc", "branch": "x", "start": "a".repeat(40), "detached": true})).await.unwrap_err();
        assert!(e.contains("detached"), "{e}");
    }

    #[tokio::test]
    async fn cancel_stops_a_running_op() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("a2", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 200)).unwrap())).await;
        c.recv().await;
        c.send(&Msg::Cancel { id: "a2".into() }).await;
        c.send(&Msg::Follow { id: "a2".into(), from_seq: 0 }).await;
        let (_, result) = c.follow_to_end("a2").await;
        assert_eq!(result, Err("cancelled".into()));
        assert_eq!(d.daemon.ops.status("a2").unwrap(), Some(Status::Cancelled));
    }

    /// What a daemon killed mid-job leaves (ADR 0007): op `id` running, its first line sent,
    /// and job `job`'s session running `agent` (no Drop ran, so the session lives on).
    fn leave_session_job(root: &Path, tmux_bin: &Path, id: &str, job: &str, agent: &Path) {
        use crate::worker::tmux::{Job, Spool};
        let ops = OpStore::new(root).unwrap();
        let session = dat_remote::server::term::job_session(job);
        let meta = Meta { op: "agent_job".into(), created: crate::db::now(), job: Some(job.into()), proxy_key: Some("p".repeat(32)), owner: None, session: session.clone() };
        ops.create(id, &meta).unwrap();
        ops.append(id, &json!({"line": "first"})).unwrap();
        let job_dir = root.join("data/jobs").join(job);
        std::fs::create_dir_all(&job_dir).unwrap();
        let tmux = crate::worker::tmux::probe(root, tmux_bin).unwrap();
        let spool = Spool::of(&job_dir);
        let text = crate::worker::tmux::script(&spool, &job_dir.join("stream.jsonl"), &agent.display().to_string(), &[]);
        std::mem::forget(Job::start(tmux, &session.unwrap(), &job_dir, spool, &text, &[]).unwrap());
        std::fs::write(Spool::of(&job_dir).adopt(), r#"{"token_var":"CLAUDE_CODE_OAUTH_TOKEN","deadline":9999999999}"#).unwrap();
    }

    #[tokio::test]
    async fn a_restarted_daemon_follows_on_the_jobs_left_in_tmux_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let tmux_bin = crate::worker::tmux::fake_tmux(&bin);
        let docker = bin.join("docker");
        // Its container's env holds the login, which the new daemon reads back to redact.
        crate::worker::testing::write_script(&docker, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/docker.log\"\n\
            [ \"$1\" = inspect ] && printf 'HOME=/tmp\\nCLAUDE_CODE_OAUTH_TOKEN=sekrit\\n'\nexit 0\n");
        let go = bin.join("go");
        let done = bin.join("done-agent");
        crate::worker::testing::write_script(&done, &format!("#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf 'first\\n'\n\
            while [ ! -e '{}' ]; do sleep 0.05; done\n\
            printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done with sekrit\",\"structured_output\":{{\"status\":\"done\"}}}}'\n", go.display()));
        let hang = bin.join("hang-agent");
        crate::worker::testing::write_script(&hang, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf 'first\\n'\nexec sleep 60\n");
        leave_session_job(&root, &tmux_bin, "a1", "job-1", &done);
        leave_session_job(&root, &tmux_bin, "a2", "job-2", &hang);
        // A third one without its session (the machine rebooted) fails as before.
        leave_session_job(&root, &tmux_bin, "a3", "job-3", &hang);
        crate::worker::tmux::probe(&root, &tmux_bin).unwrap().kill_job("dat-job-job-3");

        let d = spawn_with_tmux(&root, Arc::new(FakeExecutor), &docker.display().to_string(), &tmux_bin).await.unwrap();
        assert_eq!(d.adopted, ["a1", "a2"]);
        assert_eq!(d.restarted.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a3"]);
        assert!(!root.join("data/jobs/job-3/session").exists(), "a lost job's raw output goes");

        std::fs::write(&go, "").unwrap();
        let mut c = Client::hello(&socket_path(&root)).await;
        c.send(&Msg::Follow { id: "a1".into(), from_seq: 0 }).await;
        let (events, result) = c.follow_to_end("a1").await;
        assert_eq!(events.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [0, 1], "the seq goes on: {events:?}");
        assert_eq!(events[0].1["line"], "first", "the line the old daemon sent is not sent again");
        assert!(events[1].1["line"].as_str().unwrap().contains("done with <redacted>"), "{events:?}");
        let out = result.unwrap();
        assert_eq!(out["output"]["status"], "done");
        assert!(!out.to_string().contains("sekrit"), "{out}");
        assert!(!root.join("data/jobs/job-1/session").exists(), "the spool goes with the job");

        // Cancel ends the session and removes the container.
        c.send(&Msg::Cancel { id: "a2".into() }).await;
        c.send(&Msg::Follow { id: "a2".into(), from_seq: 0 }).await;
        assert_eq!(c.follow_to_end("a2").await.1, Err("cancelled".into()));
        assert!(std::fs::read_to_string(bin.join("tmux.log")).unwrap().contains("kill-session -t =dat-job-job-2"));
        assert!(std::fs::read_to_string(bin.join("docker.log")).unwrap().lines().any(|l| l == "rm -f dat-job-2"));
        assert!(!crate::worker::tmux::probe(&root, &tmux_bin).unwrap().has_session("dat-job-job-2"));
    }

    #[tokio::test]
    async fn a_restarted_daemon_fails_the_ops_it_lost() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("a3", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 200)).unwrap())).await;
        c.recv().await;
        d.kill();
        let d2 = up(tmp.path()).await;
        assert_eq!(d2.restarted.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["a3"]);
        let meta = &d2.restarted[0].1;
        assert_eq!(meta.job.as_deref(), Some("job-1"), "what the restart must clean up");
        let pk = meta.proxy_key.as_deref().unwrap();
        assert!(pk.len() == 32 && pk != "k", "the daemon's own proxy key, not the laptop's: {pk}");
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&Msg::Follow { id: "a3".into(), from_seq: 0 }).await;
        let (_, result) = c.follow_to_end("a3").await;
        assert!(result.unwrap_err().starts_with("WorkerRestarted"));
    }

    #[tokio::test]
    async fn own_worktree_accepts_a_peer_worktree_of_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let d = &d.daemon;
        let peer = |repo: &str, key: &str| tmp.path().join("data/worktrees/peers").join(repo).join(key);
        std::fs::create_dir_all(peer("pr", "K-1")).unwrap();
        assert_eq!(d.own_worktree(&peer("pr", "K-1"), Some("K-1"), "c").await.unwrap(), "K-1");
        let refused = |r: Result<String>| r.unwrap_err().to_string();
        // Another run's key, a name that isn't a repo, a path that climbs, a peer collection that isn't `peers`.
        assert!(refused(d.own_worktree(&peer("pr", "K-1"), Some("K-2"), "c").await).contains("is not the worktree of K-2"));
        std::fs::create_dir_all(peer("Bad Name", "K-1")).unwrap();
        assert!(refused(d.own_worktree(&peer("Bad Name", "K-1"), None, "c").await).contains("not a worktree"));
        std::fs::create_dir_all(tmp.path().join("data/worktrees/x")).unwrap();
        let up = tmp.path().join("data/worktrees/peers/../x");
        assert!(refused(d.own_worktree(&up, None, "c").await).contains("not a worktree"));
        std::fs::create_dir_all(tmp.path().join("data/other/pr/K-1")).unwrap();
        assert!(refused(d.own_worktree(&tmp.path().join("data/other/pr/K-1"), None, "c").await).contains("not a worktree"));
        // A symlink in the leaf or in the repo directory is no worktree.
        std::os::unix::fs::symlink("/etc", peer("pr", "K-3")).unwrap();
        assert!(refused(d.own_worktree(&peer("pr", "K-3"), None, "c").await).contains("not a worktree"));
        let outside = tmp.path().join("outside/K-4");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside"), tmp.path().join("data/worktrees/peers/linked")).unwrap();
        assert!(refused(d.own_worktree(&peer("linked", "K-4"), None, "c").await).contains("not a worktree"));
        // Another laptop's run stays theirs.
        assert!(d.own_worktree(&peer("pr", "K-1"), Some("K-1"), "other").await.is_err());
    }

    /// A gate that names peers runs on a worker when their worktrees are the run's own.
    #[tokio::test]
    async fn a_peered_gate_runs_on_a_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut gate = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
        let wt = tmp.path().join("data/worktrees/peers/pr/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let peer = |wt: &Path, repo: Value| json!({"repo_name": "pr", "repo": repo, "wt": wt});
        gate["spec"]["peers"] = json!([peer(&wt, json!({"vcs": "local"}))]);
        assert!(c.run("g1", "gate", gate.clone()).await.is_ok());
        gate["spec"]["peers"] = json!([peer(Path::new("/etc"), json!({"vcs": "local"}))]);
        assert!(c.run("g2", "gate", gate.clone()).await.unwrap_err().contains("is not a worktree of this worker"));
        // The primary worktree isn't the run's peer worktree.
        gate["spec"]["peers"] = json!([peer(&tmp.path().join("data/worktrees/K-1"), json!({"vcs": "local"}))]);
        assert!(c.run("g3", "gate", gate.clone()).await.unwrap_err().contains("another repository's"));
        gate["spec"]["peers"] = json!([peer(&wt, json!({"vcs": "local", "commands": {"setup_host": "npm ci"}}))]);
        assert!(c.run("g4", "gate", gate.clone()).await.unwrap_err().contains("setup_host"));
        let files = json!({"vcs": "local", "stack": {"compose": "c.yml", "files": ["secrets/*"]}});
        // Patterns without a shipped manifest (and a manifest without patterns) are refused;
        // the stack's `files:` and the shipped files come together.
        gate["spec"]["peers"] = json!([peer(&wt, files.clone())]);
        let e = c.run("g5", "gate", gate.clone()).await.unwrap_err();
        assert!(e.contains("peer pr: stack `files:` must come with the files the laptop shipped"), "{e}");
        let mut shipped = peer(&wt, files);
        shipped["files"] = json!([{"rel": "secrets/a", "size": 1, "mode": 420}]);
        gate["spec"]["peers"] = json!([shipped.clone()]);
        let e = c.run("g6", "gate", gate.clone()).await.unwrap_err();
        assert!(!e.contains("must come with"), "a shipped manifest passes the check: {e}");
        shipped["repo"] = json!({"vcs": "local"});
        gate["spec"]["peers"] = json!([shipped]);
        assert!(c.run("g7", "gate", gate.clone()).await.unwrap_err().contains("must come with"));
        let mut bad = peer(&wt, json!({"vcs": "local"}));
        bad["sha"] = json!("not-a-sha");
        gate["spec"]["peers"] = json!([bad]);
        assert!(c.run("g8", "gate", gate).await.is_err());
    }

    #[tokio::test]
    async fn tokens_never_reach_the_op_dir_or_the_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&["x"], 0);
        job.input["print_env"] = json!(true);
        c.send(&start("a4", "agent_job", serde_json::to_value(job).unwrap())).await;
        c.send(&Msg::Follow { id: "a4".into(), from_seq: 0 }).await;
        let (events, _) = c.follow_to_end("a4").await;
        assert_eq!(events[0].1, json!({"line": "CLAUDE_CODE_OAUTH_TOKEN=<redacted>"}));
        let dir = tmp.path().join("data/worker/ops/a4");
        for f in std::fs::read_dir(&dir).unwrap().flatten() {
            let text = std::fs::read_to_string(f.path()).unwrap();
            assert!(!text.contains("sekrit-token"), "{} holds the token", f.path().display());
        }
    }

    #[tokio::test]
    async fn the_worker_guards_its_own_trust_boundary() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let err = |r: Result<Value, String>| r.unwrap_err();
        assert_eq!(err(c.run("b1", "bogus", json!({})).await), "unknown op bogus");
        if !crate::worker::e2e::hooks() {
            assert_eq!(err(c.run("b1e", "e2e_sleep", json!({"secs": 1})).await), "unknown op e2e_sleep", "only a harness build has it");
        }
        assert!(err(c.run("b2", "git", json!({"wt": "/etc", "op": "head"})).await).contains("is not a worktree of this worker"));
        assert!(err(c.run("b3", "git", json!({"wt": wt, "op": {"diff": {"base": "--output=/tmp/x", "stat": false}}})).await).contains("not a commit id"));
        assert!(err(c.run("b3c", "git", json!({"wt": wt, "op": {"changed_files": {"base": "--output=/tmp/x"}}})).await).contains("not a commit id"));
        assert!(err(c.run("b4", "prepare_worktree", json!({"key": "K-1", "repo_name": "calc", "branch": "-x", "start": "a".repeat(40)})).await).contains("branch"));
        assert!(err(c.run("b5", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "main"})).await).contains("not a commit id"));
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: npm ci}").unwrap();
        let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "setup"});
        assert!(err(c.run("b6", "gate", gate).await).contains("setup_host"));
        let peer = json!({"repo_name": "pr", "repo": {"vcs": "local"}, "wt": "/etc"});
        let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": {"vcs": "local"}, "wt": wt, "base_sha": null, "managed": true, "peers": [peer]}, "kind": "setup"});
        assert!(err(c.run("b6p", "gate", gate).await).contains("is not a worktree of this worker"));
        let mut job = fake_job(&["x"], 0);
        job.refs = vec![("ui".into(), "/src/ui.git".into())];
        assert!(err(c.run("b7", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("/refs"));
        let mut job = fake_job(&["x"], 0);
        job.worktree = Some(wt.clone());
        job.agent.workspace.readonly = vec!["../../etc".into()];
        assert!(err(c.run("b8", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("without `..`"));
        let mut job = fake_job(&["x"], 0);
        job.id = "../../escape".into();
        assert!(err(c.run("b9", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("invalid box key"));
        let mut job = fake_job(&["x"], 0);
        job.proxy_key = "../allow".into();
        c.run("b10", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
        let pk = d.daemon.ops.meta("b10").unwrap().proxy_key.unwrap();
        assert!(crate::stack::valid_key(&pk) && pk != "../allow", "the laptop's proxy key is ignored: {pk}");
        assert!(!tmp.path().join("escape").exists(), "a job id must not create directories outside data/jobs");
    }

    /// A job's box shell runs gate commands in the run's box: its gate inputs are checked as a
    /// gate's are, it must be the job's own worktree and workspace, and only a role the
    /// laptop would give one (Bash, egress, a workspace, an `agent_shell` repo) gets it.
    #[tokio::test]
    async fn shell_jobs_are_checked_like_gates() {
        use crate::worker::testing::shell_job;
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(tmp.path().join("data/worktrees/K-2")).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut n = 0;
        let mut run = async |job: &JobSpec| {
            n += 1;
            c.run(&format!("s{n}"), "agent_job", serde_json::to_value(job).unwrap()).await
        };
        fn shell(job: &mut JobSpec) -> &mut crate::boxshell::ShellSpec {
            job.shell.as_mut().unwrap()
        }
        let ok = run(&shell_job(&wt, vec![])).await.unwrap();
        assert_eq!(ok["output"]["status"], "done");
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.repo.stack = None;
        shell(&mut job).gate.repo.commands.typecheck = Some("yarn ts-check".into());
        assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");

        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.wt = tmp.path().join("data/worktrees/K-2");
        let e = run(&job).await.unwrap_err();
        assert!(e.contains("the job's worktree"), "{e}");
        // A gate target names the primary or a peer; the job's worktree is the target's.
        let peer_wt = tmp.path().join("data/worktrees/peers/pr/K-1");
        std::fs::create_dir_all(&peer_wt).unwrap();
        let mut job = shell_job(&wt, vec![]);
        let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: shell(&mut job).gate.repo.clone(), wt: peer_wt.clone(), files: vec![], sha: None };
        shell(&mut job).gate.peers = vec![peer];
        shell(&mut job).gate.target = Some("pr".into());
        let e = run(&job).await.unwrap_err();
        assert!(e.contains("the job's worktree"), "the job still sits in the primary's: {e}");
        job.worktree = Some(peer_wt);
        assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");
        // The target's `agent_shell` decides, not the primary's: a peer chunk of a primary
        // without one still gets its shell, and a peer without one doesn't.
        shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = false;
        assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");
        shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = true;
        shell(&mut job).gate.peers[0].repo.stack.as_mut().unwrap().agent_shell = false;
        assert!(run(&job).await.unwrap_err().contains("agent_shell"));
        shell(&mut job).gate.peers[0].repo.stack.as_mut().unwrap().agent_shell = true;
        shell(&mut job).gate.target = Some("nope".into());
        job.worktree = Some(wt.clone());
        let e = run(&job).await.unwrap_err();
        assert!(e.contains("not a peer of this run"), "{e}");
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.key = "K-2".into();
        let e = run(&job).await.unwrap_err();
        assert!(e.contains("is not the worktree of K-2"), "{e}");
        let mut job = shell_job(&wt, vec![]);
        job.worktree = None;
        assert!(run(&job).await.unwrap_err().contains("the job's worktree"));
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).readonly = vec![];
        assert!(run(&job).await.unwrap_err().contains("workspace"));
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).whole_ro = true;
        assert!(run(&job).await.unwrap_err().contains("workspace"));
        let mut job = shell_job(&wt, vec![]);
        job.agent.egress.clear();
        assert!(run(&job).await.unwrap_err().contains("egress"));
        let mut job = shell_job(&wt, vec![]);
        job.agent.tools = vec!["Read".into()];
        assert!(run(&job).await.unwrap_err().contains("Bash"));
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = false;
        assert!(run(&job).await.unwrap_err().contains("agent_shell"));
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.repo.commands.setup_host = Some("npm ci".into());
        assert!(run(&job).await.unwrap_err().contains("setup_host"));
        // `files:` come with what the laptop shipped, as for a gate.
        let mut job = shell_job(&wt, vec![]);
        shell(&mut job).gate.repo.stack.as_mut().unwrap().files = vec![serde_yaml::from_str(".env.local").unwrap()];
        assert!(run(&job).await.unwrap_err().contains("shipped"));
    }

    /// Glob layouts spec §5.4: the shell spec's typed paths must be the job's own: a glob is
    /// not the directory of the same name, and only sits where a glob may.
    #[tokio::test]
    async fn glob_shell_specs_must_match_the_job() {
        use crate::config::{Workspace, WsPath};
        use crate::worker::testing::shell_job;
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut n = 0;
        let mut run = async |job: &JobSpec| {
            n += 1;
            c.run(&format!("g{n}"), "agent_job", serde_json::to_value(job).unwrap()).await
        };
        let g = || WsPath::Glob("**/*_test.go".into());
        let job = |ws: Workspace, readonly: Vec<WsPath>, whole_ro: bool, writable: Vec<WsPath>| {
            let mut j = shell_job(&wt, vec![]);
            j.agent.workspace = ws;
            let s = j.shell.as_mut().unwrap();
            (s.readonly, s.whole_ro, s.writable) = (readonly, whole_ro, writable);
            j
        };
        let implementer = || Workspace { mode: "rw".into(), readonly: vec![g()], writable: vec![] };
        let author = || Workspace { mode: "ro".into(), readonly: vec![], writable: vec![g()] };
        assert_eq!(run(&job(implementer(), vec![g()], false, vec![])).await.unwrap()["output"]["status"], "done");
        assert_eq!(run(&job(author(), vec![], true, vec![g()])).await.unwrap()["output"]["status"], "done");
        let e = run(&job(implementer(), vec!["**/*_test.go".into()], false, vec![])).await.unwrap_err();
        assert!(e.contains("workspace"), "a glob is not a directory of that name: {e}");
        let e = run(&job(author(), vec![], true, vec!["**/*_test.go".into()])).await.unwrap_err();
        assert!(e.contains("workspace"), "{e}");
        let e = run(&job(implementer(), vec![], false, vec![])).await.unwrap_err();
        assert!(e.contains("workspace"), "{e}");
        // Matching, but a glob where none may be: refused before any guard runs.
        let odd = Workspace { mode: "rw".into(), readonly: vec![WsPath::AllBut("**/*_test.go".into())], writable: vec![] };
        let e = run(&job(odd.clone(), odd.readonly.clone(), false, vec![])).await.unwrap_err();
        assert!(e.contains("glob may only"), "{e}");
    }

    #[tokio::test]
    async fn reaping_spares_the_boxes_of_other_laptops() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let gate = |key: &str| gate_args(tmp.path(), key, key, "vcs: local");
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
        a.run("g1", "gate", gate("K-A")).await.unwrap();
        b.run("g2", "gate", gate("K-B")).await.unwrap();
        let reaped = a.run("r1", "reap", json!({"keep": ["K-X"]})).await.unwrap();
        assert_eq!(reaped["removed"], json!(["K-B", "K-X"]), "laptop-a's reap keeps laptop-b's box");
    }

    #[tokio::test]
    async fn an_over_long_line_ends_only_its_own_session() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut other = Client::hello(&sock).await;
        let mut c = Client::hello(&sock).await;
        let mut huge = vec![b'x'; proto::LINE_MAX + 1];
        huge.push(b'\n');
        c.send_raw(&huge).await;
        assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("longer than")));
        assert_eq!(c.recv().await, None, "the session is closed");
        // A hello that is too long: refused before any session starts.
        let mut h = Client::connect(&sock).await;
        h.send_raw(&huge).await;
        assert!(matches!(h.recv().await, Some(Msg::Error(e)) if e.contains("longer than")));
        assert_eq!(h.recv().await, None);
        // The daemon and its other sessions carry on.
        other.send(&Msg::Ping(1)).await;
        assert_eq!(other.recv().await, Some(Msg::Pong(1)));
        let mut c = Client::hello(&sock).await;
        c.send(&Msg::Ping(2)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(2)));
    }

    #[tokio::test]
    async fn only_a_real_worktree_dir_is_a_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wts = tmp.path().join("data/worktrees");
        let wt = wts.join("K-1");
        std::fs::create_dir_all(wt.join("sub")).unwrap();
        std::os::unix::fs::symlink("/", wt.join("evil")).unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, wts.join("L-1")).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let head = |p: &Path| json!({"wt": p, "op": "head"});
        assert_eq!(c.run("w0", "git", head(&wt)).await.unwrap(), json!({"text": "f00d"}), "the worktree itself is fine");
        for (i, p) in [wt.join("evil"), wt.join("sub"), wts.clone(), wts.join("L-1"), wts.join("K-9"), wts.join("K-1/../K-1")].iter().enumerate() {
            let e = c.run(&format!("w{}", i + 1), "git", head(p)).await.unwrap_err();
            assert!(e.contains("is not a worktree of this worker"), "{}: {e}", p.display());
        }
        // A symlink inside a worktree must not reach a box either.
        let mut g = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
        g["spec"]["wt"] = json!(wt.join("evil"));
        assert!(c.run("w10", "gate", g).await.unwrap_err().contains("is not a worktree of this worker"));
        let e = c.run("w11", "gate", gate_args(tmp.path(), "K-2", "K-1", "vcs: local")).await.unwrap_err();
        assert!(e.contains("is not the worktree of K-2"), "{e}");
    }

    #[tokio::test]
    async fn gate_repos_are_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut run = async |id: &str, yaml: &str| c.run(id, "gate", gate_args(tmp.path(), "K-1", "K-1", yaml)).await;
        let ok = run("r0", "vcs: local\nsource: /home/me/calc").await.unwrap();
        assert_eq!(ok[0]["output"], "", "the laptop's checkout path means nothing here");
        for (id, yaml, want) in [
            ("r1", "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env]}", "must come with the files the laptop shipped"),
            ("r2", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [--privileged]}", "preload image \"--privileged\" is not an image name"),
            ("r2b", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: ['redis:7']}", "is not a local image name"),
            ("r2c", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: app, context: ../up}]}", "is not a plain relative path in the repository"),
            ("r2d", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: app, context: ctx, build_args: {'A B': x}}]}", "is not a valid ARG name"),
            ("r3", "vcs: local\nstack: {dockerfile: Dockerfile, compose: c.yml, service: app}", "exactly one"),
            ("r4", "vcs: local\nimage: --privileged", "repo image \"--privileged\" is not an image name"),
            ("r5", "vcs: local\nimage: 'node -v /:/h'", "repo image \"node -v /:/h\" is not an image name"),
        ] {
            let e = run(id, yaml).await.unwrap_err();
            assert!(e.contains(want), "{id}: {e}");
        }
        drop(run);
        let mut job = fake_job(&["x"], 0);
        job.agent.image = "--privileged".into();
        assert!(c.run("r6", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err().contains("image"));
        let mut g = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
        g["spec"]["files"] = json!([{"rel": ".env", "size": 3, "mode": 420}]);
        assert!(c.run("r7", "gate", g).await.unwrap_err().contains("without a stack"));
    }

    /// Every kind of bad `files:` manifest or preload entry is refused by the daemon itself:
    /// the executor never sees the spec (the fake one would send `box_up`).
    #[tokio::test]
    async fn gate_files_and_images_are_checked_before_the_executor() {
        use crate::worker::files::{MAX_FILES, MAX_FILE_BYTES};
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let files_repo = "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env]}";
        let file = |rel: &str, size: u64, mode: u32| json!({"rel": rel, "size": size, "mode": mode});
        let with = |yaml: &str, files: Value| {
            let mut g = gate_args(tmp.path(), "K-1", "K-1", yaml);
            g["spec"]["files"] = files;
            g
        };
        let many: Vec<Value> = (0..=MAX_FILES).map(|i| file(&format!("f{i}"), 1, 0o644)).collect();
        let heavy: Vec<Value> = (0..9).map(|i| file(&format!("f{i}"), MAX_FILE_BYTES, 0o644)).collect();
        let image = |entry: &str| format!("vcs: local\nstack: {{dockerfile: Dockerfile, preload_images: [{entry}]}}");
        let based = |yaml: &str| {
            let mut g = with(yaml, json!([]));
            g["spec"]["base_sha"] = json!("a".repeat(40));
            g
        };
        let path = "is not a plain relative path inside the repository";
        let context = "is not a plain relative path in the repository";
        let mode = "it must be owner-readable, within 755";
        let local = "is not a local image name";
        let cases = [
            // `files:` names
            ("n1", with(files_repo, json!([file("../x", 1, 0o644)])), path),
            ("n2", with(files_repo, json!([file("/etc/passwd", 1, 0o644)])), path),
            ("n3", with(files_repo, json!([file(".git/config", 1, 0o644)])), path),
            ("n4", with(files_repo, json!([file("a:b", 1, 0o644)])), path),
            ("n5", with(files_repo, json!([file("a", 1, 0o644), file("a/b", 1, 0o644)])), "files: \"a\" and \"a/b\" overlap"),
            // sizes and counts
            ("s1", with(files_repo, json!([file(".env", MAX_FILE_BYTES + 1, 0o644)])), "bytes; at most 1048576 per file"),
            ("s2", with(files_repo, json!(heavy)), "bytes in all; at most 8388608 per box"),
            ("s3", with(files_repo, json!(many)), "files: 201 files; at most 200 per box"),
            // modes
            ("m1", with(files_repo, json!([file(".env", 1, 0o4755)])), mode),
            ("m2", with(files_repo, json!([file(".env", 1, 0o666)])), mode),
            ("m3", with(files_repo, json!([file(".env", 1, 0)])), mode),
            // image refs
            ("i1", with(&image("--privileged"), json!([])), "preload image \"--privileged\" is not an image name"),
            ("i2", with(&image("'redis:7'"), json!([])), local),
            ("i3", with(&image("Upper"), json!([])), local),
            ("i4", with(&image("'app@sha256:ab'"), json!([])), local),
            ("i5", with(&image("{image: '-x', context: ctx}"), json!([])), "preload image \"-x\" is not an image name"),
            ("i6", with(&image("'registry.example/../x'"), json!([])), local),
            ("i7", with(&image("'a/./b'"), json!([])), local),
            // context paths
            ("c1", with(&image("{image: app, context: ../up}"), json!([])), context),
            ("c2", with(&image("{image: app, context: /etc}"), json!([])), context),
            ("c3", with(&image("{image: app, context: a/../b}"), json!([])), context),
            ("c4", with(&image("{image: app, context: 'a:b'}"), json!([])), context),
            // a built entry needs the run's base commit; a plain one doesn't
            ("b1", with(&image("{image: app, context: ctx}"), json!([])), "preload image app is built at the run's base commit, and this gate names no base commit"),
            ("b2", based(&image("{image: app, context: '../x'}")), context),
            // `setup_host`, even with a valid shipment
            ("h1", with("vcs: local\ncommands: {setup_host: npm ci}\nstack: {dockerfile: Dockerfile, files: [.env]}",
                json!([file(".env", 1, 0o644)])), "`setup_host` runs with the laptop's credentials; not on a worker"),
            // files without their shipment, and a shipment without its stack
            ("x1", with(files_repo, json!([])), "must come with the files the laptop shipped"),
            ("x2", with("vcs: local", json!([file(".env", 1, 0o644)])), "`files:` were shipped for a repository without a stack"),
        ];
        for (id, args, want) in cases {
            c.send(&start(id, "gate", args)).await;
            c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
            let (events, r) = c.follow_to_end(id).await;
            let e = r.expect_err(id);
            assert!(e.contains(want), "{id}: {e}");
            assert!(events.is_empty(), "{id}: the executor saw the spec: {events:?}");
        }
        // The same gate with a good manifest and good entries reaches the executor.
        let good = "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env], \
            preload_images: [ssp-app, {image: ssp-assets, context: _docker/assets, build_args: {DOCKER_UID: '1000'}}]}";
        let mut g = with(good, json!([file(".env", 1, 0o640)]));
        g["spec"]["base_sha"] = json!("a".repeat(40));
        c.send(&start("ok", "gate", g)).await;
        c.send(&Msg::Follow { id: "ok".into(), from_seq: 0 }).await;
        let (events, r) = c.follow_to_end("ok").await;
        assert!(r.unwrap()[0]["ok"].as_bool().unwrap());
        assert!(!events.is_empty(), "the executor ran it");
        // Plain entries only: no base commit needed.
        c.send(&start("ok2", "gate", with(&image("ssp-app"), json!([])))).await;
        c.send(&Msg::Follow { id: "ok2".into(), from_seq: 0 }).await;
        let (events, r) = c.follow_to_end("ok2").await;
        assert!(r.unwrap()[0]["ok"].as_bool().unwrap());
        assert!(!events.is_empty(), "the executor ran it");
    }

    #[tokio::test]
    async fn one_laptop_cannot_touch_another_laptops_boxes() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
        let owner = tmp.path().join("data/worker/owners/K-A");
        a.run("o1", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await.unwrap();
        let theirs = |r: Result<Value, String>| assert!(r.unwrap_err().contains("K-A belongs to another laptop"));
        theirs(b.run("o2", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await);
        for (i, op) in ["teardown", "forget", "sweep"].iter().enumerate() {
            theirs(b.run(&format!("o3{i}"), op, json!({"key": "K-A"})).await);
        }
        theirs(b.run("o4", "prepare_worktree", json!({"key": "K-A", "repo_name": "calc", "branch": "dat-K-A", "start": "a".repeat(40)})).await);
        let wt = tmp.path().join("data/worktrees/K-A");
        theirs(b.run("o5", "git", json!({"wt": wt, "op": "head"})).await);
        theirs(b.run("o6", "restart", json!({"wt": wt, "branch": "dat-K-A", "base": "a".repeat(40)})).await);
        let mut job = fake_job(&["x"], 0);
        job.worktree = Some(wt.clone());
        theirs(b.run("o7", "agent_job", serde_json::to_value(&job).unwrap()).await);
        assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-a");
        a.run("o8", "git", json!({"wt": wt, "op": "head"})).await.unwrap();
        a.run("o9", "teardown", json!({"key": "K-A"})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-a", "teardown keeps the claim: the worktree is still there");
        theirs(b.run("o9b", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await);
        a.run("o9c", "forget", json!({"key": "K-A"})).await.unwrap();
        assert!(!owner.exists(), "the owner's forget frees the key");
        b.run("o10", "prepare_worktree", json!({"key": "K-A", "repo_name": "calc", "branch": "dat-K-A", "start": "a".repeat(40)})).await.unwrap();
        assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-b", "a new run claims it");
    }

    #[tokio::test]
    async fn results_and_errors_never_hold_the_token() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&[], 0);
        job.input["echo_token"] = json!(true);
        let ok = c.run("t1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
        assert_eq!(ok["output"]["note"], "my token is <redacted>");
        assert_eq!(ok["output"]["nested"], json!([{"t": "<redacted>"}]));
        let mut job = fake_job(&[], 0);
        job.input["fail_with_token"] = json!(true);
        assert_eq!(c.run("t2", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err(), "agent died holding <redacted>");
        let bad = json!({"id": "job-1", "token": ["CLAUDE_CODE_OAUTH_TOKEN", "sekrit-token"], "agent": "sekrit-token"});
        assert_eq!(c.run("t3", "agent_job", bad).await.unwrap_err(), "bad agent_job args");
        for id in ["t1", "t2", "t3"] {
            for f in std::fs::read_dir(tmp.path().join("data/worker/ops").join(id)).unwrap().flatten() {
                assert!(!std::fs::read_to_string(f.path()).unwrap().contains("sekrit-token"), "{} holds the token", f.path().display());
            }
        }
    }

    /// A docker that logs its calls; `ps … status=paused` prints `paused_out`, `ps … status=running`
    /// prints `running_out`, and `exec <box> …` fails for the boxes listed in `exec_fails`.
    fn host_docker(dir: &Path) -> String {
        let docker = dir.join("docker");
        crate::worker::testing::write_script(&docker, r#"#!/bin/sh
d=$(dirname "$0")
[ "$1" = noop ] && exit 0
printf '%s\n' "$*" >> "$d/docker.log"
case "$*" in
  *status=paused*) [ -e "$d/paused_out" ] && cat "$d/paused_out" ;;
  *status=running*) [ -e "$d/running_out" ] && cat "$d/running_out" ;;
  exec\ *) grep -qx "$2" "$d/exec_fails" 2>/dev/null && exit 1 ;;
esac
exit 0
"#);
        docker.display().to_string()
    }

    #[tokio::test]
    async fn every_reap_thaws_this_roots_stranded_boxes() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("root"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let docker = host_docker(&bin);
        let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &docker).await.unwrap();
        let log = || std::fs::read_to_string(bin.join("docker.log")).unwrap_or_default();
        assert!(!log().contains("unpause"), "nothing was paused at start: {}", log());
        // A late pause, after the daemon started: only a reap can thaw it now.
        let id = crate::runner::root_id(&root).unwrap();
        let paused = [format!("dat-box-I2-OURS\t{id}\t"), "dat-box-I2-THEIRS\tanother-root\t".into(), "dat-box-I2-OLD\t\t".into()];
        std::fs::write(bin.join("paused_out"), paused.join("\n") + "\n").unwrap();
        let mut c = Client::hello(&socket_path(&root)).await;
        c.run("r1", "reap", json!({"keep": []})).await.unwrap();
        let unpaused: Vec<String> = log().lines().filter_map(|l| l.strip_prefix("unpause ").map(String::from)).collect();
        assert_eq!(unpaused, ["dat-box-I2-OURS"], "never another root's, nor an unlabelled one: {}", log());
    }

    #[tokio::test]
    async fn a_restarted_daemon_stops_gates_left_in_its_own_boxes() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("root"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let docker = host_docker(&bin);
        let id = crate::runner::root_id(&root).unwrap();
        let running = [
            format!("dat-box-I1-OK\t{id}\t"),
            format!("dat-box-I1-FAIL\t{id}\t"),
            "dat-box-I1-THEIRS\tanother-root\t".to_string(),
            "dat-box-I1-OLD\t\t".to_string(),
        ];
        std::fs::write(bin.join("running_out"), running.join("\n") + "\n").unwrap();
        std::fs::write(bin.join("exec_fails"), "dat-box-I1-FAIL\n").unwrap();
        let ready = |k: &str| root.join("data/boxes").join(k).join("ready");
        for k in ["I1-OK", "I1-FAIL", "I1-THEIRS", "I1-OLD"] {
            std::fs::create_dir_all(ready(k).parent().unwrap()).unwrap();
            std::fs::write(ready(k), "").unwrap();
        }
        let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &docker).await.unwrap();
        let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
        let execs: Vec<&str> = log.lines().filter(|l| l.starts_with("exec ")).collect();
        assert_eq!(execs.iter().map(|l| l.split(' ').nth(1).unwrap()).collect::<Vec<_>>(), ["dat-box-I1-OK", "dat-box-I1-FAIL"],
            "only this root's boxes; never another root's or an unlabelled one: {log}");
        assert!(execs[0].contains("name=^dat-gate-") && execs[0].contains("DAT_GATE=.*"), "{}", execs[0]);
        assert!(ready("I1-OK").exists(), "its gates were stopped: the box is reused");
        assert!(!ready("I1-FAIL").exists(), "not confirmed stopped: the next gate rebuilds the box");
        assert!(ready("I1-THEIRS").exists() && ready("I1-OLD").exists());
    }

    #[tokio::test]
    async fn a_panicking_op_fails_without_its_panic_message() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&[], 0);
        job.input["panic_with_token"] = json!(true);
        let e = c.run("p1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err();
        assert!(e.contains("panicked") && !e.contains("sekrit-token"), "{e}");
        assert_eq!(d.daemon.ops.status("p1").unwrap(), Some(Status::Failed));
        assert!(!d.daemon.live.lock().unwrap().contains_key("p1"), "no longer live");
        c.run("p2", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_without_hello_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        let t = std::time::Instant::now();
        assert_eq!(c.recv().await, None);
        assert!(t.elapsed() >= HELLO_TIMEOUT);
    }

    #[tokio::test]
    async fn tunnels_take_chunks_from_their_own_session_only_and_die_with_it() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut a = Client::hello_as(&sock, "laptop-a").await;
        let mut b = Client::hello_as(&sock, "laptop-b").await;
        let sa = 1u64; // sessions are numbered in connection order: `a` is the first
        let (tx, mut rx) = mpsc::channel(4);
        d.daemon.tunnels.lock().unwrap().insert("t1".into(), Tunnel { to_local: tx, from_local: None, owner: Some(sa), op_session: sa, seq_in: SeqGate::new(0), op: "op".into(), budget: None });
        b.send(&Msg::chunk("t1", 0, b"evil")).await;
        assert_eq!(b.recv().await, Some(Msg::chunk_eof("t1", 0)), "another session's tunnel is unknown to it");
        assert!(rx.try_recv().is_err());
        a.send(&Msg::chunk("t1", 0, b"ok")).await;
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Some(Some(b"ok".to_vec())));
        // A bad chunk fails the tunnel, not the session.
        a.send(&Msg::Chunk { id: "t1".into(), seq: 1, b64: "!!".into(), eof: false }).await;
        a.send(&Msg::Ping(1)).await;
        assert_eq!(a.recv().await, Some(Msg::Pong(1)));
        assert!(!d.daemon.tunnels.lock().unwrap().contains_key("t1"));
        // Pipe ids are good once, and only while their session lives.
        let (tx, _rx) = mpsc::channel(4);
        d.daemon.tunnels.lock().unwrap().insert("t2".into(), Tunnel { to_local: tx, from_local: None, owner: None, op_session: sa, seq_in: SeqGate::new(0), op: "op".into(), budget: None });
        d.daemon.pipes.lock().unwrap().insert("t3".into(), ("op".into(), sa));
        drop(a);
        for _ in 0..100 {
            if d.daemon.tunnels.lock().unwrap().is_empty() && d.daemon.pipes.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(d.daemon.tunnels.lock().unwrap().is_empty(), "the tunnel died with its session");
        assert!(d.daemon.pipes.lock().unwrap().is_empty(), "and so did its pending pipe");
        let mut pipe = Client::connect(&sock).await;
        pipe.send(&Msg::Pipe { id: "t3".into(), git_protocol: String::new() }).await;
        assert_eq!(pipe.recv().await, None, "an unknown pipe is hung up on");
    }

    #[tokio::test]
    async fn a_stalled_tunnel_fails_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let sid = 1u64;
        // The tunnel's op: an agent job that runs a while.
        c.send(&start("j1", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap())).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { .. })));
        let (tx, _never_read) = mpsc::channel(1);
        let (ok_tx, mut ok_rx) = mpsc::channel(4);
        let tunnel = |to_local| Tunnel { to_local, from_local: None, owner: Some(sid), op_session: sid, seq_in: SeqGate::new(0), op: "j1".into(), budget: None };
        d.daemon.tunnels.lock().unwrap().insert("stuck".into(), tunnel(tx));
        d.daemon.tunnels.lock().unwrap().insert("fine".into(), tunnel(ok_tx));
        let started = std::time::Instant::now();
        for seq in 0..3 {
            c.send(&Msg::chunk("stuck", seq, b"data")).await;
        }
        c.send(&Msg::chunk("fine", 0, b"hi")).await;
        c.send(&Msg::Ping(7)).await;
        loop {
            match c.recv().await {
                Some(Msg::Pong(7)) => break,
                Some(Msg::Chunk { id, eof: true, .. }) => assert_eq!(id, "stuck", "a later chunk finds the stuck tunnel gone"),
                other => panic!("unexpected {other:?}"),
            }
        }
        assert!(started.elapsed() < TUNNEL_STALL * 4, "the session goes on after one bounded wait: {:?}", started.elapsed());
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), ok_rx.recv()).await.unwrap(), Some(Some(b"hi".to_vec())), "the other tunnel works");
        assert!(!d.daemon.tunnels.lock().unwrap().contains_key("stuck"));
        assert!(d.daemon.tunnels.lock().unwrap().contains_key("fine"));
        assert_eq!(c.run("r1", "reap", json!({"keep": []})).await.unwrap()["removed"], json!([]), "and other ops too");
        let events = d.daemon.ops.reader("j1").unwrap().read_new().unwrap();
        assert!(events.iter().any(|(_, e)| e["tunnel_error"]["id"] == "stuck"), "the tunnel's op hears why: {events:?}");
    }

    #[tokio::test]
    async fn follows_per_connection_are_capped() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("f1", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 200)).unwrap())).await;
        c.recv().await;
        for _ in 0..=MAX_FOLLOWS {
            c.send(&Msg::Follow { id: "f1".into(), from_seq: 0 }).await;
        }
        loop {
            match c.recv().await {
                Some(Msg::Result { id, err: Some(e), .. }) => {
                    assert_eq!(id, "f1");
                    assert!(e.starts_with("follow refused") && e.contains("follows"), "{e}");
                    break;
                }
                Some(_) => {}
                None => panic!("closed"),
            }
        }
        c.send(&Msg::Cancel { id: "f1".into() }).await;
        c.send(&Msg::Ping(9)).await;
        loop {
            if c.recv().await == Some(Msg::Pong(9)) {
                break;
            }
        }
    }

    #[tokio::test]
    async fn only_the_token_variables_reach_docker() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        for (i, var) in ["LD_PRELOAD", "PATH", "", "DOCKER_HOST"].iter().enumerate() {
            let mut job = fake_job(&["x"], 0);
            job.token.0 = var.to_string();
            let e = c.run(&format!("v{i}"), "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err();
            assert!(e.contains("token variable"), "{var}: {e}");
        }
        let mut job = fake_job(&["x"], 0);
        job.token.0 = "ANTHROPIC_API_KEY".into();
        c.run("v9", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn jobs_and_gates_on_one_worktree_take_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let t = std::time::Instant::now();
        for id in ["s1", "s2"] {
            let mut job = fake_job(&["x"; 5], 100);
            job.id = format!("job-{id}");
            job.worktree = Some(wt.clone());
            c.send(&start(id, "agent_job", serde_json::to_value(&job).unwrap())).await;
            c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        }
        let mut done = vec![];
        while done.len() < 2 {
            if let Some(Msg::Result { id, err, .. }) = c.recv().await {
                assert_eq!(err, None, "{id}");
                done.push((id, t.elapsed()));
            }
        }
        assert!(done[1].1 >= Duration::from_millis(1000), "the second job waited for the first: {done:?}");
        assert!(done[1].1 - done[0].1 >= Duration::from_millis(450), "{done:?}");
    }

    #[tokio::test]
    async fn every_key_a_laptop_touches_becomes_its_own() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
        let owner = |k: &str| std::fs::read_to_string(tmp.path().join("data/worker/owners").join(k)).ok();
        let wt = tmp.path().join("data/worktrees/K-U");
        std::fs::create_dir_all(&wt).unwrap();
        b.run("u1", "git", json!({"wt": wt, "op": "head"})).await.unwrap();
        assert_eq!(owner("K-U").as_deref(), Some("laptop-b"), "git claims an unowned worktree");
        assert!(a.run("u2", "git", json!({"wt": wt, "op": "head"})).await.unwrap_err().contains("belongs to another laptop"));
        a.run("u3", "sweep", json!({"key": "K-S"})).await.unwrap();
        assert_eq!(owner("K-S").as_deref(), Some("laptop-a"), "sweep claims an unowned key");
        // Reap frees a key only once its worktree is gone.
        a.run("u4", "gate", gate_args(tmp.path(), "K-R", "K-R", "vcs: local")).await.unwrap();
        a.run("u5", "prepare_worktree", json!({"key": "K-G", "repo_name": "calc", "branch": "dat-K-G", "start": "a".repeat(40)})).await.unwrap();
        let reaped = a.run("u6", "reap", json!({"keep": ["K-G", "K-R"]})).await.unwrap();
        assert_eq!(reaped["removed"], json!(["K-G", "K-R", "K-U"]), "the fake echoes keep");
        assert_eq!(owner("K-R").as_deref(), Some("laptop-a"), "K-R's worktree is still there");
        assert_eq!(owner("K-G"), None, "K-G has no worktree");
    }

    #[tokio::test]
    async fn a_job_id_belongs_to_the_laptop_that_used_it_first() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
        let job = serde_json::to_value(fake_job(&["x"], 0)).unwrap();
        a.run("j1", "agent_job", job.clone()).await.unwrap();
        assert_eq!(std::fs::read_to_string(tmp.path().join("data/jobs/job-1/.owner")).unwrap(), "laptop-a");
        a.run("j2", "agent_job", job.clone()).await.unwrap();
        // B's op never names A's job: a restart would otherwise remove A's container.
        let mut slow = fake_job(&["x"; 20], 200);
        slow.id = "job-1".into();
        b.send(&start("j3", "agent_job", serde_json::to_value(&slow).unwrap())).await;
        assert!(matches!(b.recv().await, Some(Msg::Started { .. })));
        assert_eq!(d.daemon.ops.meta("j3").unwrap().job, None);
        b.send(&Msg::Follow { id: "j3".into(), from_seq: 0 }).await;
        assert!(b.follow_to_end("j3").await.1.unwrap_err().contains("job job-1 belongs to another laptop"));
    }

    #[tokio::test]
    async fn git_and_restart_wait_for_the_worktrees_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&["x"; 5], 100);
        job.worktree = Some(wt.clone());
        c.send(&start("s1", "agent_job", serde_json::to_value(&job).unwrap())).await;
        c.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.send(&start("g1", "git", json!({"wt": wt, "op": {"reset_to": {"sha": "a".repeat(40)}}}))).await;
        c.send(&Msg::Follow { id: "g1".into(), from_seq: 0 }).await;
        c.send(&start("g2", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "a".repeat(40)}))).await;
        c.send(&Msg::Follow { id: "g2".into(), from_seq: 0 }).await;
        let mut order = vec![];
        while order.len() < 3 {
            if let Some(Msg::Result { id, err, .. }) = c.recv().await {
                assert_eq!(err, None, "{id}");
                order.push(id);
            }
        }
        assert_eq!(order[0], "s1", "git and restart waited for the job: {order:?}");
    }

    #[test]
    fn the_worker_owner_sets_its_box_limits() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(worker_boxes(tmp.path()).unwrap().max, crate::profile::Boxes::default().max);
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {memory_budget: 4g, max: 1}\n").unwrap();
        let b = worker_boxes(tmp.path()).unwrap();
        assert_eq!((b.memory_budget.as_deref(), b.max), (Some("4g"), 1));
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 0}\n").unwrap();
        assert!(worker_boxes(tmp.path()).is_err());
    }

    #[tokio::test]
    async fn a_second_daemon_leaves_the_op_store_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let ops = OpStore::new(tmp.path()).unwrap();
        ops.create("r1", &Meta { op: "gate".into(), created: crate::db::now(), job: None, proxy_key: None, owner: None, session: None }).unwrap();
        let held = lock_root(tmp.path()).unwrap().expect("the first lock");
        assert!(lock_root(tmp.path()).unwrap().is_none(), "one daemon per root");
        // The lock is checked before any store opens: the running op stays the first daemon's.
        run(tmp.path()).await.unwrap();
        assert_eq!(ops.status("r1").unwrap(), Some(Status::Running));
        assert!(!socket_path(tmp.path()).exists());
        drop(held);
        // A child that a parallel test is spawning holds a copy of the lock's fd until it execs.
        let t0 = std::time::Instant::now();
        while lock_root(tmp.path()).unwrap().is_none() {
            assert!(t0.elapsed() < Duration::from_secs(5), "free once its holder is gone");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn stale_cleanup_matches_this_roots_label_in_canonical_form() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("worker root");
        std::fs::create_dir_all(root.join("data/proxy/allow")).unwrap();
        std::os::unix::fs::symlink(&root, tmp.path().join("link")).unwrap();
        let (bin, other) = (tmp.path().join("bin"), tmp.path().join("other"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        crate::worker::testing::fake_docker_path(&bin);
        let id = crate::runner::root_id(&root).unwrap();
        let ps = [
            format!("c1\t\t{}", root.display()),
            format!("c2\t\t{}/", root.display()),
            format!("c3\t\t{}", tmp.path().join("link").display()),
            "c4\t\t".to_string(),
            "c5\t\t<no value>".to_string(),
            format!("c6\t\t{}", other.display()),
            format!("c7\t\t{}/../worker root", other.display()),
            // The id decides when there is one: another root's id at this very path stays.
            format!("c8\t{id}\t/somewhere/else"),
            format!("c9\tanother-roots-id\t{}", root.display()),
            // A relative path never matches, wherever the daemon runs.
            "c10\t\tworker root".to_string(),
        ];
        std::fs::write(bin.join("ps_out"), ps.join("\n") + "\n").unwrap();
        std::fs::write(root.join("data/proxy/allow/pk1"), "x").unwrap();
        std::fs::write(root.join("data/proxy/allow/pk2"), "x").unwrap();
        let lost = Meta { op: "agent_job".into(), created: 0, job: Some("job-1".into()), proxy_key: Some("pk1".into()), owner: None, session: None };
        remove_stale_with(&bin.join("docker").display().to_string(), &root, &[("a1".into(), lost)], &["c2".into()]);
        let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
        let removed: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("rm -f ")).collect();
        assert_eq!(removed, ["c1", "c3", "c7", "c8"], "{log}");
        assert!(!root.join("data/proxy/allow/pk1").exists(), "the lost job's allowlist");
        assert!(root.join("data/proxy/allow/pk2").exists());
    }

    #[test]
    fn a_failing_docker_ps_is_logged_and_removes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let fail = tmp.path().join("docker");
        crate::worker::testing::write_script(&fail, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/docker.log\"\nexit 1\n");
        remove_stale_with(&fail.display().to_string(), tmp.path(), &[], &[]);
        let log = std::fs::read_to_string(tmp.path().join("docker.log")).unwrap();
        assert!(log.lines().count() == 2 && log.lines().all(|l| l.starts_with("ps ")), "only the two ps: {log}");
    }

    #[tokio::test]
    async fn a_bad_worker_profile_leaves_no_pid_file() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 0}\n").unwrap();
        assert!(run(tmp.path()).await.is_err());
        assert!(!tmp.path().join("data/worker/daemon.pid").exists());
    }

    #[tokio::test]
    async fn box_files_take_exactly_the_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("f1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 10, "mode": 420}]}))).await;
        c.send(&Msg::Follow { id: "f1".into(), from_seq: 0 }).await;
        loop {
            match c.recv().await {
                Some(Msg::Event { data, .. }) if data == json!({"files": "send"}) => break,
                Some(_) => {}
                None => panic!("the daemon hung up before asking for the files"),
            }
        }
        c.send(&Msg::chunk("f1", 0, b"short")).await;
        c.send(&Msg::chunk_eof("f1", 1)).await;
        let (_, r) = c.follow_to_end("f1").await;
        let e = r.unwrap_err();
        assert!(e.contains("5 bytes arrived"), "{e}");
        assert!(!tmp.path().join("data/worker/files/K-1").exists());
        // Paths that leave the worktree, or sizes over the caps: refused before any byte moves.
        let big = crate::worker::files::MAX_FILE_BYTES + 1;
        for (id, files) in [("f2", json!([{"rel": "../x", "size": 1, "mode": 420}])), ("f3", json!([{"rel": "a", "size": big, "mode": 420}])),
            ("f4", json!([{"rel": "a:b", "size": 1, "mode": 420}]))] {
            let e = c.run(id, "box_files", json!({"key": "K-1", "files": files})).await.unwrap_err();
            assert!(e.contains("files:"), "{id}: {e}");
        }
        assert!(c.run("f5", "box_files", json!({"key": "../K", "files": []})).await.unwrap_err().contains("invalid box key"));
    }

    #[tokio::test]
    async fn blob_put_checks_the_digest_and_a_dropped_session_leaves_no_part() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut c = Client::hello(&sock).await;
        let bad = crate::worker::proto::BlobRef { sha256: "0".repeat(64), ..crate::worker::proto::BlobRef::of("blob1", b"abc") };
        c.send(&start("p1", "blob_put", serde_json::to_value(&bad).unwrap())).await;
        files_asked_for(&mut c, "p1", "blob").await;
        c.send(&Msg::chunk("p1", 0, b"abc")).await;
        c.send(&Msg::chunk_eof("p1", 1)).await;
        let (_, res) = c.follow_to_end("p1").await;
        assert!(res.unwrap_err().contains("digest"));
        // A second upload stops halfway when its connection drops.
        let good = crate::worker::proto::BlobRef::of("blob2", b"abcdef");
        let mut c2 = Client::hello(&sock).await;
        c2.send(&start("p2", "blob_put", serde_json::to_value(&good).unwrap())).await;
        files_asked_for(&mut c2, "p2", "blob").await;
        c2.send(&Msg::chunk("p2", 0, b"abc")).await;
        drop(c2);
        let blobs = tmp.path().join("data/worker/blobs");
        for _ in 0..100 {
            if std::fs::read_dir(&blobs).map_or(0, |d| d.count()) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(std::fs::read_dir(&blobs).map_or(0, |d| d.count()), 0, "nothing is left of either upload");
        let mut c3 = Client::hello(&sock).await;
        let huge = crate::worker::proto::BlobRef { size: crate::worker::proto::BLOB_MAX + 1, ..good };
        assert!(c3.run("p3", "blob_put", serde_json::to_value(&huge).unwrap()).await.unwrap_err().contains("256 MiB"));
    }

    /// Follows op `id` (already started) until it asks for its bytes: `{key: "send"}`.
    async fn files_asked_for(c: &mut Client, id: &str, key: &str) {
        c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        loop {
            match c.recv().await {
                Some(Msg::Event { id: e, data, .. }) if e == id && data == json!({key: "send"}) => return,
                Some(_) => {}
                None => panic!("the daemon hung up before asking for the {key}"),
            }
        }
    }

    #[tokio::test]
    async fn box_files_are_capped_as_chunks_arrive_and_fed_by_their_session_only() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut a = Client::hello(&sock).await;
        let mut b = Client::hello(&sock).await;
        // A laptop that declares 4 bytes and sends more: the chunk is refused before it is queued.
        a.send(&start("g1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 4, "mode": 420}]}))).await;
        files_asked_for(&mut a, "g1", "files").await;
        a.send(&Msg::chunk("g1", 0, b"CANARY-overflow-sekrit")).await;
        let (events, r) = a.follow_to_end("g1").await;
        let e = r.unwrap_err();
        assert!(e.contains("stopped after 0 of 4 bytes"), "{e}");
        assert!(events.iter().any(|(_, v)| v["tunnel_error"]["error"] == "more bytes than its manifest declares"), "{events:?}");
        assert!(!tmp.path().join("data/worker/files/K-1").exists());
        // Another session's chunks are no chunks of this op.
        a.send(&start("g2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 4, "mode": 420}]}))).await;
        files_asked_for(&mut a, "g2", "files").await;
        b.send(&Msg::chunk("g2", 0, b"EVIL")).await;
        assert_eq!(b.recv().await, Some(Msg::chunk_eof("g2", 0)), "the op is unknown to another session");
        a.send(&Msg::chunk("g2", 0, b"A=1\n")).await;
        a.send(&Msg::chunk_eof("g2", 1)).await;
        let (_, r) = a.follow_to_end("g2").await;
        assert_eq!(r.unwrap(), json!({"files": 1, "bytes": 4}));
        assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1\n");
        // A key of another laptop is refused before anything is asked for.
        let mut other = Client::hello_as(&sock, "laptop-b").await;
        let e = other.run("g3", "box_files", json!({"key": "K-1", "files": []})).await.unwrap_err();
        assert!(e.contains("another laptop"), "{e}");
        // Contents never reach the op store: events, results, errors.
        for f in files_under(&tmp.path().join("data/worker/ops")) {
            let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
            assert!(!text.contains("CANARY") && !text.contains("EVIL") && !text.contains("A=1"), "{} holds contents", f.display());
        }
    }

    #[tokio::test]
    async fn the_daemon_builds_no_laptop_shipped_images() {
        // Setup builds over the owner's shell (`dat worker setup-image`), never over the RPC:
        // a laptop-shipped dat/egress would run on the worker host (spec §11a).
        let tmp = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        crate::worker::testing::fake_docker_path(bin.path());
        let docker = bin.path().join("docker");
        let _d = spawn_with_docker(tmp.path(), Arc::new(FakeExecutor), docker.to_str().unwrap()).await.unwrap();
        let (r, w) = tokio::net::UnixStream::connect(socket_path(tmp.path())).await.unwrap().into_split();
        let mut c = crate::worker::client::ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap();
        let tar = Arc::new(crate::worker::setup::ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]));
        let args = json!({"image": "dat/egress", "size": tar.len(), "digest": crate::worker::digest(&tar)});
        let e = c.call("setup_image", args, Some(tar), |_| {}).await.unwrap_err().to_string();
        assert!(e.contains("unknown op setup_image"), "{e}");
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap_or_default();
        assert!(!log.lines().any(|l| l.starts_with("build ")), "{log}");
    }

    #[tokio::test]
    async fn staging_takes_the_keys_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        // A gate of K-1 holds its turn: the shipment waits until it is over.
        let turn = d.daemon.turn("K-1").await;
        c.send(&start("h1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        files_asked_for(&mut c, "h1", "files").await;
        c.send(&Msg::chunk("h1", 0, b"A=1")).await;
        c.send(&Msg::chunk_eof("h1", 1)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(d.daemon.ops.status("h1").unwrap(), Some(Status::Running));
        assert!(!tmp.path().join("data/worker/files/K-1").exists(), "nothing staged during another's turn");
        drop(turn);
        assert_eq!(c.follow_to_end("h1").await.1.unwrap(), json!({"files": 1, "bytes": 3}));
        assert!(tmp.path().join("data/worker/files/K-1/0").is_file());
        // A key that stays busy: the shipment gives up after its deadline, its buffer with it.
        let turn = d.daemon.turn("K-1").await;
        c.send(&start("h2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        files_asked_for(&mut c, "h2", "files").await;
        c.send(&Msg::chunk("h2", 0, b"B=2")).await;
        c.send(&Msg::chunk_eof("h2", 1)).await;
        let e = c.follow_to_end("h2").await.1.unwrap_err();
        assert!(e.contains("stayed busy"), "{e}");
        drop(turn);
        assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1");
        assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE, "every slot is back");
    }

    #[tokio::test]
    async fn a_worker_box_copies_under_the_daemons_staging_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        // `stack::ensure` locks by the executor's staging dir; the daemon by key. One lock.
        let staged = super::super::files::staged_dir(tmp.path(), "K-1").unwrap();
        let held = d.daemon.staging_lock("K-1").await;
        let wait = tokio::time::timeout(Duration::from_millis(200), super::super::files::staging_lock(&staged));
        assert!(wait.await.is_err(), "a box copy waits for a removal or shipment in progress");
        drop(held);
        let copy = super::super::files::staging_lock(&staged).await;
        assert!(tokio::time::timeout(Duration::from_millis(200), d.daemon.drop_staged("K-1")).await.is_err(), "and vice versa");
        drop(copy);
        let other = super::super::files::staging_lock(&super::super::files::staged_dir(tmp.path(), "K-2").unwrap()).await;
        d.daemon.drop_staged("K-1").await;
        drop(other);
    }

    #[tokio::test]
    async fn shipments_at_once_are_capped_worker_wide() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        // Four shipments in flight (any laptops'): a fifth waits for a slot, without asking for bytes.
        let busy = d.daemon.files_slots.sem.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
        c.send(&start("s1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        c.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(d.daemon.ops.next_seq("s1").unwrap(), 0, "no bytes are asked for while every slot is taken");
        drop(busy);
        loop {
            match c.recv().await {
                Some(Msg::Event { data, .. }) if data == json!({"files": "send"}) => break,
                Some(_) => {}
                None => panic!("hung up"),
            }
        }
        c.send(&Msg::chunk("s1", 0, b"A=1")).await;
        c.send(&Msg::chunk_eof("s1", 1)).await;
        assert!(c.follow_to_end("s1").await.1.is_ok());
        // And one that never gets a slot fails after `FILES_WAIT`, saying why.
        let busy = d.daemon.files_slots.sem.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
        let t = std::time::Instant::now();
        let e = c.run("s2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]})).await.unwrap_err();
        assert!(e.contains("4 shipments at once"), "{e}");
        assert!(t.elapsed() >= FILES_WAIT);
        drop(busy);
        // Real shipments take slots: five at once, the fifth waits for one to end.
        let mut ids = vec![];
        for i in 0..FILES_AT_ONCE {
            let id = format!("p{i}");
            c.send(&start(&id, "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
            files_asked_for(&mut c, &id, "files").await;
            ids.push(id);
        }
        assert_eq!(d.daemon.files_slots.sem.available_permits(), 0);
        c.send(&start("p9", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(d.daemon.ops.next_seq("p9").unwrap(), 0, "the fifth waits");
        for id in &ids {
            c.send(&Msg::chunk(id, 0, b"A=1")).await;
            c.send(&Msg::chunk_eof(id, 1)).await;
            assert!(c.follow_to_end(id).await.1.is_ok());
        }
        c.send(&start("p9", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        files_asked_for(&mut c, "p9", "files").await;
        c.send(&Msg::chunk("p9", 0, b"A=1")).await;
        c.send(&Msg::chunk_eof("p9", 1)).await;
        assert!(c.follow_to_end("p9").await.1.is_ok());
        assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE);
    }

    #[test]
    fn transfer_deadlines_scale_with_size_on_paired_sessions() {
        let rate = 64 << 10;
        let (blob, files) = (Duration::from_secs(600), Duration::from_secs(120));
        assert_eq!(scaled_by(blob, 1 << 20, rate), blob, "a 1 MiB blob keeps the LAN deadline");
        assert_eq!(scaled_by(blob, 256 << 20, rate).as_secs(), 5462, "a 256 MiB blob gets about 91 minutes");
        assert_eq!(scaled_by(files, 8 << 20, rate).as_secs(), 171, "an 8 MiB files: shipment");
        assert_eq!(slot_lifetime(blob, false), FILES_WAIT + blob + FINISH_MARGIN);
        assert_eq!(slot_lifetime(files, true), FILES_WAIT + files + FILES_DEADLINE + FINISH_MARGIN);
    }

    #[tokio::test]
    async fn a_paired_upload_waits_for_the_latest_holder_and_an_ssh_one_does_not() {
        let slots = Slots::new(1);
        let held = slots.acquire(false, Duration::from_secs(10)).await.ok().unwrap();
        let t = tokio::time::Instant::now();
        assert_eq!(slots.acquire(false, Duration::from_secs(1)).await.err(), Some(FILES_WAIT), "ssh: FILES_WAIT, then try again later");
        assert!(t.elapsed() >= FILES_WAIT && t.elapsed() < FILES_WAIT + Duration::from_secs(1));
        let s = slots.clone();
        let waiter = tokio::spawn(async move { s.acquire(true, Duration::from_secs(1)).await.is_ok() });
        tokio::time::sleep(FILES_WAIT + Duration::from_millis(500)).await; // past the ssh bound
        drop(held);
        assert!(waiter.await.unwrap(), "the paired upload got the slot after FILES_WAIT");
    }

    #[tokio::test]
    async fn a_paired_wait_that_runs_out_says_how_long_it_was() {
        let slots = Slots::new(1);
        let _held = slots.acquire(false, FILES_WAIT + Duration::from_secs(2)).await.ok().unwrap();
        let wait = slots.acquire(true, Duration::from_secs(1)).await.err().unwrap();
        assert!(wait > FILES_WAIT && wait <= FILES_WAIT + Duration::from_secs(2), "until the holder's end: {wait:?}");
    }

    #[tokio::test]
    async fn a_dropped_slot_guard_removes_its_holder() {
        let slots = Slots::new(2);
        let a = slots.acquire(false, Duration::from_secs(10)).await.ok().unwrap();
        let b = slots.acquire(true, Duration::from_secs(20)).await.ok().unwrap();
        assert_eq!(slots.holders.lock().unwrap().len(), 2);
        drop(a);
        assert_eq!(slots.holders.lock().unwrap().len(), 1);
        drop(b);
        assert!(slots.holders.lock().unwrap().is_empty(), "no entry inflates a later paired wait");
        assert_eq!(slots.sem.available_permits(), 2);
    }

    #[tokio::test]
    async fn a_slow_paired_upload_outlives_the_lan_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let data: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect(); // 2 MiB: 10.7 s at 256 KiB/s
        let send_slowly = |mut c: Client, id: &'static str, blob: &'static str| {
            let data = data.clone();
            async move {
                let r = crate::worker::proto::BlobRef::of(blob, &data);
                c.send(&start(id, "blob_put", serde_json::to_value(&r).unwrap())).await;
                files_asked_for(&mut c, id, "blob").await;
                for (seq, piece) in data.chunks(256 << 10).enumerate() {
                    c.send(&Msg::chunk(id, seq as u64, piece)).await;
                    tokio::time::sleep(Duration::from_millis(800)).await; // 6.4 s in all, past BLOB_DEADLINE (5 s)
                }
                c.send(&Msg::chunk_eof(id, 8)).await;
                c.follow_to_end(id).await.1
            }
        };
        let paired = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        let ssh = Client::hello(&socket_path(tmp.path())).await;
        let (p, s) = tokio::join!(send_slowly(paired, "up1", "blob-p"), send_slowly(ssh, "up2", "blob-s"));
        assert!(p.is_ok(), "{p:?}");
        assert!(s.unwrap_err().contains("within 5 s"), "an SSH session keeps today's deadline");
    }

    #[tokio::test]
    async fn a_trickling_shipment_fails_at_its_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        c.send(&start("t1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 100, "mode": 420}]}))).await;
        files_asked_for(&mut c, "t1", "files").await;
        let t = std::time::Instant::now();
        // A byte every 400 ms: each well inside `FILES_WAIT`, the whole far past `FILES_DEADLINE`.
        let mut seq = 0;
        let r = loop {
            c.send(&Msg::chunk("t1", seq, b"x")).await;
            seq += 1;
            if let Some(s) = d.daemon.ops.status("t1").unwrap().filter(|s| s.terminal()) {
                break s;
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        };
        assert_eq!(r, Status::Failed);
        // Generous: a loaded test machine may be slow to notice, never early.
        assert!(t.elapsed() >= FILES_DEADLINE && t.elapsed() < FILES_DEADLINE + Duration::from_secs(20), "{:?}", t.elapsed());
        let e = c.follow_to_end("t1").await.1.unwrap_err();
        assert!(e.contains("arrived within 2 s"), "{e}");
        assert!(!tmp.path().join("data/worker/files/K-1").exists());
        assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE, "its slot is back");
    }

    #[tokio::test]
    async fn a_dropped_connection_fails_its_shipment_and_a_retry_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut c = Client::hello(&sock).await;
        c.send(&start("d1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 6, "mode": 420}]}))).await;
        files_asked_for(&mut c, "d1", "files").await;
        c.send(&Msg::chunk("d1", 0, b"A=1")).await;
        drop(c);
        let mut status = None;
        // Up to 15 s on a loaded machine; done as soon as the op ends.
        for _ in 0..750 {
            status = d.daemon.ops.status("d1").unwrap().filter(|s| s.terminal());
            if status.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(status, Some(Status::Failed));
        let mut c = Client::hello(&sock).await;
        c.send(&Msg::Follow { id: "d1".into(), from_seq: 0 }).await;
        let e = c.follow_to_end("d1").await.1.unwrap_err();
        assert!(e.contains("stopped after 3 of 6 bytes"), "{e}");
        assert!(!tmp.path().join("data/worker/files/K-1").exists());
        let incoming = tmp.path().join("data/worker/files-incoming");
        assert!(!incoming.exists() || std::fs::read_dir(&incoming).unwrap().count() == 0, "nothing half-staged");
        // The laptop's retry is a new op on a new connection.
        c.send(&start("d2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 6, "mode": 420}]}))).await;
        files_asked_for(&mut c, "d2", "files").await;
        c.send(&Msg::chunk("d2", 0, b"A=1")).await;
        c.send(&Msg::chunk("d2", 1, b"B=2")).await;
        c.send(&Msg::chunk_eof("d2", 2)).await;
        assert_eq!(c.follow_to_end("d2").await.1.unwrap(), json!({"files": 1, "bytes": 6}));
        assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1B=2");
        assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE);
    }

    #[tokio::test]
    async fn reaps_drop_stale_staged_files_of_keys_without_a_box() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
        let staged = |k: &str| tmp.path().join("data/worker/files").join(k);
        let age = |k: &str, secs: u64| {
            let t = std::time::SystemTime::now() - Duration::from_secs(secs);
            std::fs::File::open(staged(k)).unwrap().set_modified(t).unwrap();
        };
        for k in ["K-old", "K-new", "K-box"] {
            crate::worker::files::stage(tmp.path(), k, &f, b"A=1").unwrap();
        }
        age("K-old", 2 * 3600);
        age("K-box", 2 * 3600);
        std::fs::create_dir_all(tmp.path().join("data/boxes/K-box")).unwrap();
        c.run("r1", "reap", json!({"keep": []})).await.unwrap();
        assert!(!staged("K-old").exists(), "an hour old, no box: gone");
        assert!(staged("K-new").exists(), "a fresh shipment stays for its gate");
        assert!(staged("K-box").exists(), "a box's files stay while it lives");
    }

    #[tokio::test]
    async fn stale_peer_staging_is_swept() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
        let peers = |k: &str| tmp.path().join("data/worker/files-peers").join(k);
        let age = |p: &Path, secs: u64| {
            let t = std::time::SystemTime::now() - Duration::from_secs(secs);
            std::fs::File::open(p).unwrap().set_modified(t).unwrap();
        };
        // Peer files alone (no primary staging) count too; a box's peer copies go when old.
        for k in ["K-old", "K-new", "K-box", "K-torn"] {
            crate::worker::files::stage_peer(tmp.path(), k, "pr", &f, b"A=1").unwrap();
        }
        crate::worker::files::stage(tmp.path(), "K-torn", &f, b"A=1").unwrap();
        age(&peers("K-old"), 2 * 3600);
        age(&peers("K-box"), 2 * 3600);
        age(&peers("K-torn"), 2 * 3600); // the primary's staging is fresh: the key stays
        std::fs::create_dir_all(tmp.path().join("data/boxes/K-box")).unwrap();
        c.run("r1", "reap", json!({"keep": []})).await.unwrap();
        assert!(!peers("K-old").exists(), "peer staging an hour old, no box: gone");
        assert!(peers("K-new").exists() && peers("K-box").exists() && peers("K-torn").exists());
        // Teardown drops the whole key dir; a day-old box copy of a peer goes with the orphans.
        d.daemon.drop_staged("K-new").await;
        assert!(!peers("K-new").exists());
        let copies = tmp.path().join("data/boxes/K-box/files-peers/pr");
        std::fs::create_dir_all(&copies).unwrap();
        age(&tmp.path().join("data/boxes/K-box/files-peers"), 25 * 3600);
        age(&peers("K-box"), 25 * 3600);
        d.daemon.drop_orphaned_files(&[]).await;
        assert!(!copies.exists() && !peers("K-box").exists());
    }

    /// A laptop that never comes back sends no reap, and the others' reaps keep its keys: the
    /// hourly cleanup drops day-old staging and box copies of keys without a box container.
    #[tokio::test]
    async fn day_old_files_of_keys_without_a_box_go_whoever_owns_them() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
        let staged = |k: &str| tmp.path().join("data/worker/files").join(k);
        let copies = |k: &str| tmp.path().join("data/boxes").join(k).join("files");
        let age = |p: &Path, secs: u64| {
            let t = std::time::SystemTime::now() - Duration::from_secs(secs);
            std::fs::File::open(p).unwrap().set_modified(t).unwrap();
        };
        for k in ["K-gone", "K-new", "K-live", "K-busy"] {
            crate::worker::files::stage(tmp.path(), k, &f, b"A=1").unwrap();
            std::fs::create_dir_all(copies(k)).unwrap();
            std::fs::write(copies(k).join("0"), "A=1").unwrap();
            if k != "K-new" {
                age(&staged(k), 25 * 3600);
                age(&copies(k), 25 * 3600);
            }
        }
        d.daemon.claim("K-gone", "laptop-that-left").await.unwrap();
        let busy = d.daemon.turn("K-busy").await;
        d.daemon.drop_orphaned_files(&["K-live".to_string()]).await;
        assert!(!staged("K-gone").exists() && !copies("K-gone").exists(), "a day old, no box: gone, though a laptop owns it");
        assert!(tmp.path().join("data/boxes/K-gone").is_dir(), "only the copies go; the box dir is the stack's");
        assert!(staged("K-new").exists() && copies("K-new").exists(), "fresh ones stay");
        assert!(staged("K-live").exists() && copies("K-live").exists(), "a live box keeps its files");
        assert!(staged("K-busy").exists() && copies("K-busy").exists(), "a key whose job, gate or shipment runs keeps them");
        drop(busy);
        d.daemon.drop_orphaned_files(&[]).await;
        assert!(!staged("K-busy").exists() && !copies("K-busy").exists());
    }

    #[tokio::test]
    async fn a_starting_daemon_drops_half_staged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let half = tmp.path().join("data/worker/files-incoming/ship-x");
        std::fs::create_dir_all(&half).unwrap();
        std::fs::write(half.join("0"), "A=1").unwrap();
        let _d = up(tmp.path()).await;
        assert!(!tmp.path().join("data/worker/files-incoming").exists());
    }

    #[tokio::test]
    async fn agents_mount_only_this_workers_own_refs_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let copy = tmp.path().join("data/repos/refs/ui.git");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("HEAD"), "ref: refs/heads/master\n").unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let mut job = fake_job(&["x"], 0);
        job.input["echo_refs"] = json!(true);
        job.ref_names = vec!["ui".into(), "never-synced".into()];
        let out = c.run("j1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
        assert_eq!(out["output"]["refs"], json!([["ui", copy]]));
        job.ref_names = vec!["../../etc".into()];
        assert!(c.run("j2", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err().contains("invalid box key"));
    }

    #[tokio::test]
    async fn status_names_only_the_asking_laptops_runs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 3}\njobs_max: 4\n").unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut a = Client::hello_as(&sock, "laptop-a").await;
        let mut job = serde_json::to_value(fake_job(&["l1", "l2", "l3", "l4"], 300)).unwrap();
        job["id"] = json!("job-of-a");
        a.send(&start("op-of-a", "agent_job", job)).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { .. })));
        let ask = json!({"agent_images": ["dat/agent-base"], "repos": [{"name": "calc", "image": "dat/agent-base"}]});
        let mut b = Client::hello_as(&sock, "laptop-b").await;
        b.send(&Msg::Status(ask.clone())).await;
        let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no capacity") };
        let cap: super::super::status::Capacity = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((cap.version.as_str(), cap.protocol), (crate::worker::version(), proto::VERSION));
        assert_eq!((cap.jobs.running, cap.jobs.mine, cap.jobs.max, cap.ops), (1, 0, Some(4), 1));
        assert_eq!(cap.boxes.max, 3);
        assert!(cap.docker.is_none(), "in-process daemons never ask the host's Docker");
        assert!(!cap.repos["calc"].ok && cap.repos["calc"].why.contains("Docker"), "{:?}", cap.repos);
        let text = v.to_string();
        for private in ["job-of-a", "op-of-a", "laptop-a", "sekrit-token"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
        a.send(&Msg::Status(ask)).await;
        loop {
            match a.recv().await {
                Some(Msg::Capacity(v)) => break assert_eq!(v["jobs"]["mine"], 1),
                Some(_) => continue,
                None => panic!("closed"),
            }
        }
        b.send(&Msg::Status(json!({"id": 9, "repos": [{"name": "../x"}]}))).await;
        let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no reply") };
        assert_eq!(v["id"], 9);
        assert!(v["error"].as_str().unwrap().starts_with("status:"), "{v}");
        b.send(&Msg::Status(json!({"id": 10, "bogus": true}))).await;
        let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no reply") };
        assert_eq!((v["id"].as_u64(), v["error"].as_str()), (Some(10), Some("status: bad arguments")));
    }

    #[tokio::test]
    async fn a_bad_worker_profile_fails_status_without_quoting_it() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: sekrit-value\n").unwrap();
        let mut c = Client::hello_as(&socket_path(tmp.path()), "laptop").await;
        c.send(&Msg::Status(json!({"id": 3}))).await;
        let Some(Msg::Capacity(v)) = c.recv().await else { panic!("no reply") };
        assert_eq!(v["id"], 3);
        let e = v["error"].as_str().unwrap().to_string();
        assert!(e.starts_with("status:") && e.contains("jobs_max"), "{e}");
        assert!(!e.contains("sekrit") && !e.contains(&tmp.path().display().to_string()), "{e}");
    }

    #[test]
    fn the_worker_owner_caps_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 1}\n").unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 2\n").unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), Some(2));
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 0\n").unwrap();
        assert!(worker_jobs_max(tmp.path()).is_err());
    }

    /// A fake docker for status: `version` answers, `ps` lists boxes `MINE-1` and `CANARY-THEIRS`
    /// of `root`. With a `hang` file beside it, `version` answers after 4.5 s and the rest
    /// hangs: 4.5 s plus a whole `PROBE_LIMIT` is past `GATHER_LIMIT`, so only the deadline
    /// keeps the answer at 8 s.
    fn status_docker(dir: &Path, root: &Path) -> String {
        let docker = dir.join("docker");
        crate::worker::testing::write_script(&docker, &format!(r#"#!/bin/sh
d=$(dirname "$0")
[ "$1" = noop ] && exit 0
[ "$1" = version ] && echo x >> "$d/versions"
if [ -e "$d/hang" ]; then
  [ "$1" = version ] && {{ sleep 4.5; echo 29.1.2; exit 0; }}
  exec sleep 60
fi
case "$*" in
  *status=*) exit 0 ;;
  version*) echo 29.1.2 ;;
  *label=dat.box*) printf 'MINE-1\tcalc\t1024\tv1\t\ttrue\trunning\t\t{root}\nCANARY-THEIRS\tcalc\t2048\tv2\t\ttrue\trunning\t\t{root}\n' ;;
esac
exit 0
"#, root = root.display()));
        docker.display().to_string()
    }

    #[tokio::test]
    async fn status_names_another_laptops_box_only_as_a_count() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
        let owners = root.join("data/worker/owners");
        std::fs::create_dir_all(&owners).unwrap();
        std::fs::write(owners.join("MINE-1"), "laptop-a").unwrap();
        std::fs::write(owners.join("CANARY-THEIRS"), "laptop-canary").unwrap();
        let mut a = Client::hello_as(&socket_path(&root), "laptop-a").await;
        a.send(&Msg::Status(json!({"id": 1}))).await;
        let Some(Msg::Capacity(v)) = a.recv().await else { panic!("no capacity") };
        let cap: super::super::status::Capacity = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((cap.id, cap.docker.as_deref(), cap.boxes.running, cap.boxes.used), (1, Some("29.1.2"), 2, 3072));
        assert_eq!(cap.boxes.mine.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(), ["MINE-1"]);
        let text = v.to_string();
        assert!(!text.contains("CANARY") && !text.contains("laptop-canary"), "{text}");
    }

    #[tokio::test]
    async fn a_docker_that_hangs_after_version_is_cut_at_the_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let _d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
        std::fs::write(bin.join("hang"), "").unwrap();
        let mut c = Client::hello_as(&socket_path(&root), "laptop").await;
        let t = std::time::Instant::now();
        c.send(&Msg::Status(json!({"id": 5, "repos": [{"name": "calc", "image": "node:20"}]}))).await;
        let Some(Msg::Capacity(v)) = c.recv().await else { panic!("no capacity") };
        let took = t.elapsed();
        assert!(took < super::super::status::GATHER_LIMIT + Duration::from_millis(1_500), "{took:?}");
        let cap: super::super::status::Capacity = serde_json::from_value(v).unwrap();
        assert_eq!((cap.id, cap.error.as_str(), cap.docker.as_deref()), (5, "", Some("29.1.2")));
        let sysbox = cap.checks.iter().find(|c| c.name == "Sysbox").unwrap();
        assert!(!sysbox.ok && sysbox.detail.contains("timed out"), "{sysbox:?}");
        assert!(cap.checks.iter().any(|c| c.name == "Boxes" && !c.ok));
        assert!(!cap.repos["calc"].ok && cap.repos["calc"].why.contains("timed out"), "{:?}", cap.repos);
    }

    #[tokio::test]
    async fn a_laptop_that_asks_and_never_reads_holds_one_status_answer() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, bin) = (tmp.path().join("w"), tmp.path().join("bin"));
        std::fs::create_dir_all(&bin).unwrap();
        let d = spawn_with_docker(&root, Arc::new(FakeExecutor), &status_docker(&bin, &root)).await.unwrap();
        let mut c = Client::hello_as(&socket_path(&root), "laptop").await;
        // Never reads: the session's queue and socket fill, then its reader waits.
        let flood = tokio::spawn(async move {
            for id in 0..50_000u64 {
                c.send(&Msg::Status(json!({"id": id}))).await;
            }
            c
        });
        let versions = || std::fs::read_to_string(bin.join("versions")).unwrap_or_default().lines().count();
        let mut seen = vec![];
        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(d.daemon.status_pending.load(Ordering::SeqCst) <= 1, "one answer in flight per session");
            seen.push(versions());
        }
        assert!(!flood.is_finished(), "the daemon stopped reading the flood");
        assert_eq!(seen[3], seen[5], "no more probes run once the session is full: {seen:?}");
        assert!(seen[5] <= OUT_CAP + 2, "{seen:?}");
        assert_eq!(d.daemon.status_slots.available_permits(), STATUS_AT_ONCE, "a waiting reply holds no worker-wide slot");
        flood.abort();
    }

    #[tokio::test]
    async fn cancel_principal_cancels_only_that_principals_running_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        // One job id per principal: `fake_job` always says "job-1", and a job id belongs to the
        // laptop that used it first (`claim_job`), so a shared id would fail the others at once.
        let long = |job: &str| serde_json::to_value(JobSpec { id: job.into(), ..fake_job(&["x"; 50], 100) }).unwrap();
        let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        for (c, id, job) in [(&mut a, "k1", "job-a"), (&mut b, "k2", "job-b"), (&mut ssh, "s1", "job-s")] {
            c.send(&start(id, "agent_job", long(job))).await;
            c.recv().await;
        }
        let mut admin = Client::admin(&conn, json!({"cancel_principal": key(1)})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"cancelled": 1}))));
        assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Cancelled));
        assert_eq!(d.daemon.ops.status("k2").unwrap(), Some(Status::Running));
        assert_eq!(d.daemon.ops.status("s1").unwrap(), Some(Status::Running));
        // The revoked principal's session was ended too: a start it still sends creates nothing.
        // `send` unwraps its write, and the daemon closed this socket: write without unwrapping.
        a.send_raw(format!("{}\n", proto::encode(&start("k1-late", "agent_job", long("job-a2")))).as_bytes()).await;
        assert_eq!(a.recv().await, None, "its session is closed");
        assert!(!tmp.path().join("data/worker/ops/k1-late").exists());
        admin.send(&Msg::Admin(json!({"cancel_principal": "laptop-a"}))).await;
        assert!(matches!(admin.recv().await, Some(Msg::Error(e)) if e.contains("key:")), "only key principals are cancelled this way");
    }

    #[tokio::test]
    async fn cancel_principal_ends_a_session_between_its_via_and_its_hello() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::connect(&conn).await;
        a.send(&Msg::Via { principal: key(1), controller: "test-laptop".into() }).await;
        // The daemon registers the principal right before it waits for the hello.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !d.daemon.principals.lock().unwrap().values().any(|p| *p == key(1)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the daemon read the preamble within 5 s");
        let mut admin = Client::admin(&conn, json!({"cancel_principal": key(1)})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"cancelled": 0}))));
        let hello = Msg::hello("test");
        let job = serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap();
        a.send_raw(format!("{}\n{}\n", proto::encode(&hello), proto::encode(&start("late", "agent_job", job))).as_bytes()).await;
        assert_eq!(a.recv().await, None, "the session was ended before its hello");
        assert!(!tmp.path().join("data/worker/ops/late").exists(), "no op for the revoked key");
    }

    /// Lines a connector wrote before the key was removed may wait unread in the socket while
    /// `cancel_principal` runs: the tombstone refuses their `via` once the daemon reads it.
    #[tokio::test]
    async fn cancel_principal_refuses_a_preamble_it_had_not_read_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let hold = d.daemon.first_lines.write().await;
        let mut a = Client::connect(&conn).await;
        let via = Msg::Via { principal: key(1), controller: "test-laptop".into() };
        let hello = Msg::hello("test");
        let job = serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap();
        let lines = [via, hello, start("late", "agent_job", job)].iter().map(|m| format!("{}\n", proto::encode(m))).collect::<String>();
        a.send_raw(lines.as_bytes()).await;
        assert_eq!(d.daemon.cancel_principal(&key(1)), 0, "nothing of key 1 runs or is known yet");
        drop(hold);
        let e = refused(&mut a).await;
        assert!(e.starts_with("forbidden:") && e.contains("was just revoked"), "{e}");
        assert!(!tmp.path().join("data/worker/ops/late").exists(), "no op for the revoked key");
    }

    #[tokio::test]
    async fn a_revoked_key_is_taken_again_after_the_tombstone_window() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        d.daemon.cancel_principal(&key(1));
        let mut c = Client::connect(&conn).await;
        c.send(&Msg::Via { principal: key(1), controller: "test-laptop".into() }).await;
        assert!(refused(&mut c).await.contains("was just revoked"));
        let mut other = Client::via(&conn, &key(2)).await;
        other.send(&Msg::Ping(1)).await;
        assert_eq!(other.recv().await, Some(Msg::Pong(1)), "only the revoked key is refused");
        tokio::time::sleep(REVOKED_FOR + Duration::from_millis(200)).await;
        let mut again = Client::via(&conn, &key(1)).await;
        again.send(&Msg::Ping(2)).await;
        assert_eq!(again.recv().await, Some(Msg::Pong(2)), "no deny list: the same key pairs again");
        assert!(d.daemon.revoked.lock().unwrap().is_empty(), "the expired entry was pruned when read");
    }

    #[tokio::test]
    async fn a_drain_refuses_new_starts_with_updating_and_lifts_with_its_session() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::via(&conn, &key(1)).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
        a.recv().await;
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))), "the request's own reply comes first");
        assert_eq!(admin.recv().await, Some(Msg::Drained(true)), "the needed mode sets its flag at once");
        assert_eq!(admin.recv().await, Some(Msg::Running(1)));
        let want = Msg::Started { id: "new1".into(), status: "error: updating: 0.1.0-alpha.7, waiting for 1 job".into(), seq: 0 };
        a.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert_eq!(a.recv().await, Some(want.clone()));
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert_eq!(ssh.recv().await, Some(want), "every session kind");
        assert!(!tmp.path().join("data/worker/ops/new1").exists(), "refused before the op exists: a retry with this id is safe");
        // The running op: a start of its own id is a dedupe, and it is followed to its end.
        a.send(&start("run1", "agent_job", Value::Null)).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
        a.send(&Msg::Follow { id: "run1".into(), from_seq: 0 }).await;
        assert!(a.follow_to_end("run1").await.1.is_ok());
        assert_eq!(admin.recv().await, Some(Msg::Running(0)));
        // The drain lasts as long as the session that set it.
        drop(admin);
        let mut n = 0;
        loop {
            n += 1;
            ssh.send(&start(&format!("after{n}"), "git", json!({"wt": "/x", "op": "head"}))).await;
            match ssh.recv().await {
                Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
                Some(Msg::Started { status, .. }) => { assert!(!status.contains("updating:"), "{status}"); break }
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn an_if_idle_drain_is_granted_the_moment_the_last_op_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::via(&conn, &key(1)).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 100)).unwrap())).await;
        a.recv().await;
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7", "if_idle": true}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "waiting"}))), "accepted, not granted");
        assert_eq!(admin.recv().await, Some(Msg::Running(1)), "busy: no grant yet");
        a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "optional mode: normal until granted");
        // run2's start and end push counts too, and a watch may coalesce them: read to the grant.
        let mut seen = vec![];
        while seen.last() != Some(&Msg::Drained(true)) {
            seen.push(admin.recv().await.expect("the admin session stays open"));
        }
        assert_eq!(&seen[seen.len() - 2..], &[Msg::Running(0), Msg::Drained(true)], "{seen:?}");
        assert_eq!(d.daemon.ops.status("run1").unwrap(), Some(Status::Done), "granted only once run1 ended");
        a.send(&start("run3", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating: 0.1.0-alpha.7, waiting for 0 jobs")));
    }

    #[tokio::test]
    async fn a_panicking_admin_session_leaves_no_drain_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
        while admin.recv().await != Some(Msg::Drained(true)) {}
        admin.send(&Msg::Admin(json!({"panic_for_test": true}))).await;
        let mut cleared = false;
        for _ in 0..100 {
            let gone = d.daemon.drain.lock().unwrap().held.is_none() && d.daemon.sessions.lock().unwrap().is_empty();
            if gone {
                cleared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(cleared, "the drain and the session entry went with the panicked task");
        while let Some(m) = admin.recv().await {
            assert_eq!(m, Msg::Running(0), "only pushes, then the close");
        }
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("after", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
    }

    /// An admin session's replies to its requests, in order, without the drain's pushes.
    async fn admin_replies(c: &mut Client, n: usize) -> Vec<Msg> {
        let mut got = vec![];
        while got.len() < n {
            match c.recv().await.expect("the admin session stays open") {
                Msg::Running(_) | Msg::Drained(_) => {}
                m => got.push(m),
            }
        }
        got
    }

    #[tokio::test]
    async fn every_admin_request_gets_one_reply_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::via(&conn, &key(1)).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
        a.recv().await;
        // Pipelined on one session: an accepted if_idle drain is answered before the next reply.
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9", "if_idle": true}})).await;
        admin.send(&Msg::Admin(json!({"cancel_principal": key(9)}))).await;
        admin.send(&Msg::Admin(json!({"drain": {"to": "v9"}}))).await;
        admin.send(&Msg::Admin(json!({"bogus": 1}))).await;
        let got = admin_replies(&mut admin, 4).await;
        assert_eq!(got[0], Msg::Ok(json!({"drain": "waiting"})));
        assert_eq!(got[1], Msg::Ok(json!({"cancelled": 0})));
        assert!(matches!(&got[2], Msg::Error(e) if e.contains("this session already holds a drain")), "the double drain: {:?}", got[2]);
        assert!(matches!(&got[3], Msg::Error(e) if e.contains("unknown request")), "{:?}", got[3]);
    }

    #[tokio::test]
    async fn a_drain_names_a_version_of_1_to_64_printable_characters() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut admin = Client::admin(&conn, json!({"drain": {"to": ""}})).await;
        for bad in ["x".repeat(65), "0.1\n0".into(), "a\u{7}b".into()] {
            admin.send(&Msg::Admin(json!({"drain": {"to": bad}}))).await;
        }
        for (i, m) in admin_replies(&mut admin, 4).await.into_iter().enumerate() {
            assert!(matches!(&m, Msg::Error(e) if e.contains("1 to 64 printable")), "#{i}: {m:?}");
        }
        assert!(d.daemon.drain.lock().unwrap().held.is_none() && d.daemon.drain.lock().unwrap().waiting.is_none());
        admin.send(&Msg::Admin(json!({"drain": {"to": "y".repeat(64)}}))).await;
        assert_eq!(admin_replies(&mut admin, 1).await, [Msg::Ok(json!({"drain": "held"}))], "64 is still fine");
    }

    #[tokio::test]
    async fn an_if_idle_drain_whose_session_ends_before_the_grant_holds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut a = Client::via(&conn, &key(1)).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 5], 100)).unwrap())).await;
        a.recv().await;
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9", "if_idle": true}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "waiting"}))));
        drop(admin);
        a.send(&Msg::Follow { id: "run1".into(), from_seq: 0 }).await;
        assert!(a.follow_to_end("run1").await.1.is_ok());
        // The ended session's watcher is gone: run1's end grants nothing.
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            let g = d.daemon.drain.lock().unwrap();
            assert!(g.held.is_none() && g.waiting.is_none());
        }
        a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "later starts are admitted");
    }

    #[tokio::test]
    async fn an_over_long_admin_line_is_answered_and_lifts_the_drain() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9"}})).await;
        while admin.recv().await != Some(Msg::Drained(true)) {}
        let mut huge = vec![b'x'; proto::LINE_MAX + 1];
        huge.push(b'\n');
        admin.send_raw(&huge).await;
        let mut too_long = false;
        while let Some(m) = admin.recv().await {
            match m {
                Msg::Running(_) => {}
                Msg::Error(e) if e.contains("longer than") => too_long = true,
                other => panic!("{other:?}"),
            }
        }
        assert!(too_long, "the error was written before the session closed");
        // The write side closes first; the session ends after a brief drain of the input.
        for _ in 0..150 {
            if d.daemon.drain.lock().unwrap().held.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(d.daemon.drain.lock().unwrap().held.is_none(), "the drain went with its session");
    }

    #[tokio::test]
    async fn one_drain_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let conn = connector_socket_path(tmp.path());
        let mut first = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
        assert_eq!(first.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
        assert_eq!(first.recv().await, Some(Msg::Drained(true)));
        let mut second = Client::admin(&conn, json!({"drain": {"to": "y"}})).await;
        assert!(matches!(second.recv().await, Some(Msg::Error(e)) if e.contains("another admin session")));
    }

    fn applying_state(dir: &Path, to: &str) -> PathBuf {
        let p = dir.join("state.json");
        std::fs::write(&p, format!(r#"{{"current":"0.1.0","attempt":{{"id":"1-0a0b0c0d","to":"{to}","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}}}"#)).unwrap();
        p
    }

    #[tokio::test]
    async fn while_an_update_applies_every_new_start_is_refused_and_creates_nothing() {
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = applying_state(home.path(), "0.2.0");
        let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        let mut k = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
        for c in [&mut ssh, &mut k] {
            c.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
            assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "error: updating: 0.2.0, waiting for 0 jobs"));
        }
        assert!(!tmp.path().join("data/worker/ops/n1").exists(), "refused before the op exists");
        // The rollback or commit clears the attempt; the same start is then admitted, once.
        std::fs::write(&state, r#"{"current":"0.1.0"}"#).unwrap();
        ssh.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
    }

    #[tokio::test]
    async fn other_attempt_steps_do_not_gate_and_a_broken_file_closes_the_gate() {
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        std::fs::write(&state, r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"optional","by":"owner","started_at":1}}"#).unwrap();
        let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("d1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "draining is the in-memory drain's job");
        std::fs::write(&state, "{broken").unwrap();
        ssh.send(&start("d2", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:") && status.contains("state.json")));
    }

    #[tokio::test]
    async fn a_step_this_build_does_not_know_closes_the_gate() {
        // Fail closed (D23): a newer release's step may be an apply this daemon can't tell apart.
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        std::fs::write(&state, r#"{"current":"0.1.0","attempt":{"id":"1-0a0b0c0d","to":"0.3.0","from":"0.1.0","step":"verifying","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
        let _d = spawn_gated_with_release(tmp.path(), state, "0.1.0").await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("u1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "error: updating: 0.3.0, waiting for 0 jobs"));
        assert!(!tmp.path().join("data/worker/ops/u1").exists());
    }

    #[tokio::test]
    async fn a_rollback_keeps_the_failed_release_out_and_lets_the_old_one_in() {
        // Decision 1 (b): rolling_back gates only the daemon of `to`.
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        std::fs::write(&state, r#"{"current":"0.1.0","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"rolling_back","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
        let d = spawn_gated_with_release(tmp.path(), state.clone(), "0.2.0").await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("r1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating:")));
        d.kill();
        let _old = spawn_gated_with_release(tmp.path(), state, "0.1.0").await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("r2", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
    }

    #[tokio::test]
    async fn a_repaired_release_runs_no_job_and_says_so() {
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        std::fs::write(&state, r#"{"current":"0.2.0","repair":{"version":"0.2.0","why":"no health marker"}}"#).unwrap();
        let _d = spawn_gated_with_release(tmp.path(), state, "0.2.0").await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("p1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:")));
    }

    #[tokio::test]
    async fn another_roots_state_gates_nothing_and_running_is_counted() {
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        std::fs::write(&state, r#"{"root":"/some/other/root","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
        let _d = spawn_gated(tmp.path(), state).await.unwrap();
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("o1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
        let mut admin = Client::admin(&connector_socket_path(tmp.path()), json!({"running": {}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"running": 1}))));
    }

    #[tokio::test]
    async fn an_existing_op_is_still_followed_while_applying() {
        // Dedupe comes before the gate, as before the drain check (R1a decision 3).
        let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let state = home.path().join("state.json");
        let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
        let mut a = Client::hello(&socket_path(tmp.path())).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 50)).unwrap())).await;
        a.recv().await;
        applying_state(home.path(), "0.2.0");
        a.send(&start("run1", "agent_job", Value::Null)).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    }
}
