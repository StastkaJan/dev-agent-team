//! `dat worker daemon` (spec §4.1): owns the work on a worker. Listens on
//! `data/worker/daemon.sock` (0600, in a 0700 dir); each connection is a laptop session with a
//! reader task and a writer task. Ops run in their own tasks, so a dropped connection costs
//! nothing: the laptop follows them again after reconnecting. One daemon serves every laptop;
//! op ids are random, so laptops don't see each other's ops, and each reaps only its own boxes.
//! Everything an op gets from a laptop is checked here before the executor sees it.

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
/// Follows one connection may run at once.
pub const MAX_FOLLOWS: usize = 64;

pub fn socket_path(root: &Path) -> PathBuf {
    root.join("data/worker/daemon.sock")
}

/// One laptop connection: who it is and where its messages go.
#[derive(Clone)]
pub(crate) struct Session {
    pub id: u64,
    /// The laptop's id from `hello`: boxes it starts are its own.
    pub client: String,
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
        Session { id, client: client.into(), tx, follows: Arc::new(Semaphore::new(MAX_FOLLOWS)), status: Arc::new(Semaphore::new(1)) }
    }
}

/// An op running in this process: followers wait on `notify` (the next seq, or `u64::MAX` once
/// it ended).
struct Live {
    notify: watch::Sender<u64>,
    task: AbortHandle,
}

/// One git tunnel end on this worker: a relay socket (the worker's fetch) or upload-pack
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
/// takes seconds on a LAN, so a laptop that trickles can't hold its buffer for long.
const FILES_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 120 });
/// `box_files` shipments buffered at once on this worker, all laptops together: each holds at
/// most `files::MAX_TOTAL_BYTES` (8 MiB), so 32 MiB in all.
const FILES_AT_ONCE: usize = 4;
/// A `blob_put` upload's whole transfer: up to 256 MiB, streamed to disk.
const BLOB_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 600 });
/// `blob_put` uploads at once on this worker, all laptops together.
const BLOBS_AT_ONCE: usize = 4;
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

/// Removes a tunnel (and its pending relay) when its op ends, however it ends.
struct TunnelCleanup<'a> {
    daemon: &'a Daemon,
    id: String,
}

impl Drop for TunnelCleanup<'_> {
    fn drop(&mut self) {
        self.daemon.relays.lock().unwrap().remove(&self.id);
        self.daemon.tunnels.lock().unwrap().remove(&self.id);
    }
}

pub struct Daemon {
    pub root: PathBuf,
    name: String,
    exec: Arc<dyn Executor>,
    pub(crate) ops: OpStore,
    /// `dat` binary git runs as the tunnel relay (code sync).
    relay_exe: PathBuf,
    live: Mutex<HashMap<String, Live>>,
    pub(crate) tunnels: Mutex<HashMap<String, Tunnel>>,
    /// Tunnel id → (the `sync_code` op whose git fetch will run the relay, its session).
    pub(crate) relays: Mutex<HashMap<String, (String, u64)>>,
    /// Session id → its reader and writer tasks.
    sessions: Mutex<HashMap<u64, Vec<AbortHandle>>>,
    next_session: AtomicU64,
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
    files_slots: Arc<Semaphore>,
    /// `BLOBS_AT_ONCE` permits: one per `blob_put` upload. Blobs stream to disk, so they don't
    /// take the in-RAM `files_slots`.
    blob_slots: Arc<Semaphore>,
    /// Status answers being prepared at once: each runs a few bounded docker calls.
    status_slots: Arc<Semaphore>,
    /// Status answers spawned and not yet queued, every session's.
    pub(crate) status_pending: AtomicUsize,
    /// The `docker` this daemon cleans up and thaws this root's boxes with. `None` in
    /// in-process tests: they must not touch the host's real containers.
    host_docker: Option<String>,
    /// Live MCP calls' routes (`mcp_fwd`): bearer key → its job's laptop connection.
    pub(crate) mcp: Arc<super::mcp_fwd::Routes>,
    /// The forwarder socket's accept task.
    mcp_listener: Mutex<Option<AbortHandle>>,
}

pub struct Handle {
    pub daemon: Arc<Daemon>,
    #[cfg(test)]
    accept: JoinHandle<()>,
    /// Ops the previous daemon left running, now failed with `WorkerRestarted`.
    pub restarted: Vec<(String, Meta)>,
}

#[cfg(test)]
impl Handle {
    /// Stops like SIGKILL would: no more connections, sessions dropped, op tasks aborted,
    /// nothing written. A daemon spawned on the same root afterwards fails those ops.
    pub fn kill(self) {
        self.accept.abort();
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
pub async fn spawn(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf) -> Result<Handle> {
    serve(root, name, exec, relay_exe, None).await
}

/// `spawn` whose status reports `docker`'s (a `testing::labelled_docker`) images.
#[cfg(test)]
pub async fn spawn_reporting(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf, docker: &Path) -> Result<Handle> {
    serve(root, name, exec, relay_exe, Some(docker.display().to_string())).await
}

/// `spawn` with a (fake) host docker: stale cleanup, thaws.
#[cfg(test)]
async fn spawn_with_docker(root: &Path, exec: Arc<dyn Executor>, docker: &str) -> Result<Handle> {
    serve(root, "test-worker", exec, PathBuf::from("/nonexistent/dat"), Some(docker.into())).await
}

/// `spawn`; with `host_docker`, what the previous daemon left behind goes too (`remove_stale`),
/// before the socket binds, so no new op can race those leftovers.
async fn serve(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf, host_docker: Option<String>) -> Result<Handle> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ops = OpStore::new(root)?;
    let given = root.join("data/worktrees");
    std::fs::create_dir_all(&given)?;
    let worktrees = vec![given.clone(), std::fs::canonicalize(&given)?];
    let restarted = ops.fail_running()?;
    if let Some(docker) = host_docker.clone() {
        // A box the old daemon froze when it died; first, so the cleanup sees it running.
        thaw(&host_docker, root).await;
        let (r, lost) = (root.to_path_buf(), restarted.clone());
        tokio::task::spawn_blocking(move || remove_stale_with(&docker, &r, &lost)).await?;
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
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let daemon = Arc::new(Daemon {
        root: root.to_path_buf(), name: name.into(), exec, ops, relay_exe,
        live: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()), relays: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()), next_session: AtomicU64::new(1),
        worktrees, owners_lock: tokio::sync::Mutex::new(()), turns: Mutex::new(HashMap::new()),
        jobs_lock: Mutex::new(()), host_docker,
        files_slots: Arc::new(Semaphore::new(FILES_AT_ONCE)),
        blob_slots: Arc::new(Semaphore::new(BLOBS_AT_ONCE)),
        status_slots: Arc::new(Semaphore::new(STATUS_AT_ONCE)), status_pending: AtomicUsize::new(0),
        mcp: Default::default(), mcp_listener: Mutex::new(None),
    });
    *daemon.mcp_listener.lock().unwrap() = Some(super::mcp_fwd::listen(daemon.clone())?);
    let d = daemon.clone();
    let accept = tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => d.clone().open_session(stream),
                Err(e) => {
                    eprintln!("worker daemon: accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
    #[cfg(not(test))]
    drop(accept); // the task runs on, detached
    Ok(Handle { daemon, #[cfg(test)] accept, restarted })
}

/// `data/worker/daemon.lock`, held: `None` when another daemon of `root` holds it.
fn lock_root(root: &Path) -> Result<Option<std::fs::File>> {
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
    let relay_exe = std::env::current_exe()?;
    let pid_file = root.join("data/worker/daemon.pid");
    std::fs::write(&pid_file, std::process::id().to_string())?;
    let handle = match serve(root, &crate::worker::hostname(), exec, relay_exe, Some("docker".into())).await {
        Ok(h) => h,
        Err(e) => {
            let _ = std::fs::remove_file(&pid_file);
            return Err(e);
        }
    };
    for (id, meta) in &handle.restarted {
        eprintln!("op {id} ({}) failed: the daemon restarted", meta.op);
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

/// What a killed daemon leaves behind (its `ContainerCleanup`s never ran): this root's agent and
/// gate containers, all stale since no op runs yet, and the allowlists of the agent jobs it lost.
/// Only this root's: a loopback laptop shares the Docker and the allowlist dir.
fn remove_stale_with(docker: &str, root: &Path, restarted: &[(String, Meta)]) {
    let limit = crate::runner::FREEZE.call;
    // By root id, else by the canonical absolute path (`runner::root_match`). A container
    // without either label is never this cleanup's to remove.
    let format = format!("{{{{.ID}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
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
            if id.is_empty() || crate::runner::root_match_columns(root, cols) != crate::runner::RootMatch::Ours {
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
    let dir = root.join("data/worktrees");
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(key) = name.strip_suffix(".box-shell") else { continue };
        if let Err(err) = crate::boxshell::stop_after_crash(root, key, &dir.join(key)).await {
            eprintln!("worker daemon: stopping the box a crashed box shell of {key} left: {err:#}");
        }
    }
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
}

fn args<T: serde::de::DeserializeOwned>(op: &str, v: Value) -> Result<T> {
    serde_json::from_value(v).with_context(|| format!("{op}: bad arguments"))
}

fn too_long() -> Msg {
    Msg::Error(format!("rpc: line longer than {LINE_MAX} bytes; closing the session"))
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

/// A `/refs` sync names at most `MAX_REF_BRANCHES` valid branches, and wants exactly their tips.
fn check_ref_branches(branches: &BTreeMap<String, String>, wants: &[String]) -> Result<()> {
    ensure!(branches.len() <= crate::executor::MAX_REF_BRANCHES, "refs: {} branches; at most {}", branches.len(), crate::executor::MAX_REF_BRANCHES);
    for (b, sha) in branches {
        crate::git::check_branch(b)?;
        commit_id(sha)?;
    }
    let mut want: Vec<&String> = wants.iter().collect();
    want.sort();
    want.dedup();
    let mut named: Vec<&String> = branches.values().collect();
    named.sort();
    named.dedup();
    ensure!(want == named, "refs: the wanted commits are not the branches' tips");
    Ok(())
}

impl Daemon {
    fn open_session(self: Arc<Self>, stream: UnixStream) {
        let id = self.next_session.fetch_add(1, Ordering::SeqCst);
        let this = self.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = this.clone().session(id, stream).await {
                eprintln!("worker daemon: session {id}: {e:#}");
            }
            this.end_session(id);
        });
        self.sessions.lock().unwrap().entry(id).or_default().push(task.abort_handle());
    }

    fn end_session(&self, id: u64) {
        if let Some(tasks) = self.sessions.lock().unwrap().remove(&id) {
            tasks.iter().for_each(AbortHandle::abort); // the writer goes with the reader
        }
        // Tunnels never outlive their connection: both gits fail, the laptop starts a new op.
        self.relays.lock().unwrap().retain(|_, (_, s)| *s != id);
        self.tunnels.lock().unwrap().retain(|_, t| t.owner != Some(id) && t.op_session != id);
        // Its MCP calls in flight hear "outcome unknown"; its routes wait for their laptop.
        self.mcp.session_ended(id);
    }

    async fn session(self: Arc<Self>, sid: u64, stream: UnixStream) -> Result<()> {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        let first = tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(&mut r, LINE_MAX))
            .await
            .map_err(|_| anyhow!("no hello within {} s", HELLO_TIMEOUT.as_secs()))?;
        let first = match first? {
            Line::Eof => return Ok(()),
            Line::Text(l) => l,
            Line::TooLong => {
                proto::write_msg(&mut w, &too_long()).await?;
                let _ = w.shutdown().await;
                drain(r).await;
                bail!("hello longer than {LINE_MAX} bytes");
            }
        };
        match proto::decode(&first)? {
            Msg::Hello { version, client } => {
                proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": self.name}))).await?;
                if version != proto::VERSION {
                    return Ok(()); // the laptop reports "update dat on <worker>"
                }
                self.rpc_loop(sid, client, r, w).await
            }
            Msg::Relay { id, git_protocol } => self.relay_session(id, git_protocol, r, w),
            other => bail!("expected hello, got {other:?}"),
        }
    }

    /// Reads and dispatches; a separate writer task drains the session's queue, so a slow
    /// socket never blocks the reader and the reader never blocks the writer.
    /// Every line is capped at `LINE_MAX`: an over-long one ends this session (after an error
    /// the writer delivers), never the daemon.
    async fn rpc_loop(self: Arc<Self>, sid: u64, client: String, mut r: BufReader<OwnedReadHalf>, mut w: OwnedWriteHalf) -> Result<()> {
        let (tx, mut rx) = mpsc::channel::<Msg>(OUT_CAP);
        // `close`: write what is queued already, then shut the socket's write side.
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
        self.sessions.lock().unwrap().entry(sid).or_default().push(writer.abort_handle());
        let me = Session { id: sid, client, tx, follows: Arc::new(Semaphore::new(MAX_FOLLOWS)), status: Arc::new(Semaphore::new(1)) };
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
            Msg::Follow { id, from_seq } => {
                // A laptop that reconnected follows its op again: its MCP calls go here now.
                self.mcp.rebind(&id, me);
                match me.follows.clone().try_acquire_owned() {
                    Ok(permit) => {
                        let (this, tx) = (self.clone(), me.tx.clone());
                        tokio::spawn(async move {
                            this.follow(id, from_seq, tx).await;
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
        let meta = Meta { op: op.clone(), created: crate::db::now(), job, proxy_key };
        match self.ops.create(&id, &meta) {
            Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
            Ok(false) => return self.started(&id),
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
            let run = CatchPanic(Box::pin(this.clone().run_op(task_id.clone(), op, args, owner)));
            let result: OpResult = match run.await {
                Ok(r) => r.map_err(|e| format!("{e:#}")),
                // Without the payload: it could quote anything, the job's token among it.
                Err(()) => Err("the op panicked on the worker; its daemon log says where".into()),
            };
            let result = match result {
                Ok(v) => this.spill(&task_id, v).await,
                e => e,
            };
            let status = if result.is_ok() { Status::Done } else { Status::Failed };
            if let Err(e) = this.ops.finish(&task_id, &result, status) {
                eprintln!("worker daemon: op {task_id}: {e:#}");
            }
            if let Some(l) = this.live.lock().unwrap().remove(&task_id) {
                l.notify.send_replace(u64::MAX);
            }
        });
        live.insert(id.clone(), Live { notify, task: task.abort_handle() });
        drop(live);
        self.started(&id)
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
        ensure!(plain && wt.parent().is_some_and(|p| self.worktrees.iter().any(|d| d == p)), not());
        let name = wt.file_name().and_then(|n| n.to_str()).filter(|n| crate::stack::valid_key(n) && *n != "chat").ok_or_else(|| anyhow!(not()))?;
        ensure!(std::fs::symlink_metadata(wt).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()), not());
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
        let stale = |key: &str| {
            let dir = self.root.join("data/worker/files").join(key);
            let old = std::fs::symlink_metadata(&dir).and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age >= STAGED_STALE));
            old && !self.root.join("data/boxes").join(key).exists()
        };
        let keys: Vec<String> = std::fs::read_dir(self.root.join("data/worker/files")).into_iter().flatten().flatten()
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|k| crate::stack::valid_key(k) && !keep.contains(k))
            .collect();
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
        keys.extend(names("data/boxes"));
        keys.sort();
        keys.dedup();
        for key in keys.into_iter().filter(|k| crate::stack::valid_key(k) && !live.contains(k)) {
            let lock = self.turns.lock().unwrap().entry(key.clone()).or_default().clone();
            let Ok(_turn) = lock.try_lock_owned() else { continue };
            let _staging = self.staging_lock(&key).await;
            if old(&self.root.join("data/worker/files").join(&key)) {
                super::files::remove_staged(&self.root, &key);
            }
            let copies = self.root.join("data/boxes").join(&key).join("files");
            if old(&copies) {
                let _ = std::fs::remove_dir_all(&copies);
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
    fn job_counts(&self, client: &str) -> (usize, usize) {
        let ids: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let (mut all, mut mine) = (0, 0);
        for id in ids {
            let Ok(meta) = self.ops.meta(&id) else { continue };
            if meta.op != "agent_job" {
                continue;
            }
            all += 1;
            let owner = |j: &String| std::fs::read_to_string(self.root.join("data/jobs").join(j).join(".owner")).ok();
            if meta.job.as_ref().and_then(owner).is_some_and(|o| o == client) {
                mine += 1;
            }
        }
        (all, mine)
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
        let (running, mine) = self.job_counts(client);
        let jobs = super::status::Jobs { running, mine, max };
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
                    GitOp::Head | GitOp::CommitAll { .. } | GitOp::SnapshotTree => {}
                }
                let _turn = self.turn(&key).await;
                serde_json::to_value(exec.git(&g.wt, g.op).await?)?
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
                let _slot = tokio::time::timeout(FILES_WAIT, self.blob_slots.clone().acquire_owned()).await
                    .map_err(|_| anyhow!("blob: {BLOBS_AT_ONCE} uploads at once already on this worker; try again later"))??;
                let mut inc = super::blobs::Incoming::create(&self.root, &r, &owner.client)?;
                self.receive_chunks(&id, &owner, r.size, json!({"blob": "send"}), "blob", BLOB_DEADLINE, &mut |b| inc.write(b)).await?;
                tokio::task::spawn_blocking(move || inc.finish()).await??;
                json!({"blob": r.id})
            }
            // Like `follow`, any session of this worker's user may read an op's result by its
            // (random) id: `client` is self-declared, an ownership hint, not authentication.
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
            other => bail!("unknown op {other}"),
        })
    }

    /// A laptop's gate inputs (a gate's, or a box shell's), made fit to run here: its own
    /// worktree, no laptop checkout or `setup_host`, and only what this worker builds.
    async fn check_gate(&self, spec: &mut GateSpec, client: &str) -> Result<()> {
        crate::stack::check_key(&spec.key)?;
        super::files::check_manifest(&spec.files)?;
        self.own_worktree(&spec.wt, Some(&spec.key), client).await?;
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
        ensure!(job.worktree.as_ref() == Some(&shell.gate.wt), "a box shell runs on the job's worktree");
        self.check_gate(&mut shell.gate, client).await?;
        let a = &job.agent;
        ensure!(crate::boxshell::enabled(&shell.gate.repo), "a box shell needs `agent_shell` or configured plain-repository checks");
        ensure!(a.tools.iter().any(|t| t == "Bash"), "a box shell is for roles with Bash");
        ensure!(!a.egress.is_empty(), "a box shell is for roles with egress");
        let ws = &a.workspace;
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

    /// A relay process git started for a `sync_code` fetch: register its tunnel and tell the
    /// laptop, which starts upload-pack and sends the first chunk. Each relay id is good once.
    fn relay_session(&self, id: String, git_protocol: String, r: BufReader<OwnedReadHalf>, w: OwnedWriteHalf) -> Result<()> {
        let (op, op_session) = self.relays.lock().unwrap().remove(&id).with_context(|| format!("relay for unknown tunnel {id:?}"))?;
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
                check_ref_branches(b, &spec.wants)?;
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
            self.relays.lock().unwrap().insert(tid.clone(), (op.to_string(), session));
            let url = tunnel::ext_url(&tunnel::relay_argv(&self.relay_exe, &socket_path(&self.root), &tid));
            let refspecs: Vec<String> = missing.iter().map(|w| format!("+refs/dat-export/{}/{w}:refs/dat-sync/{w}", spec.export)).collect();
            tunnel::fetch(&bare, &url, &refspecs, Some(spec.depth)).await?;
            for w in &missing {
                ensure!(tunnel::has_commit(&bare, w), "sync: {w} still missing after the fetch");
            }
        }
        if let Some(b) = &spec.branches {
            tunnel::set_origin_branches(&bare, b)?;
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
        ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
        self.claim(&a.key, &owner.client).await?;
        let total: u64 = a.files.iter().map(|f| f.size).sum();
        // A worker buffers at most `FILES_AT_ONCE` shipments; the slot is held until they are staged.
        let slot = tokio::time::timeout(FILES_WAIT, self.files_slots.clone().acquire_owned()).await
            .map_err(|_| anyhow!("box files: {FILES_AT_ONCE} shipments at once already on this worker for {} s; try again later", FILES_WAIT.as_secs()))??;
        let mut data = Vec::new();
        self.receive_chunks(id, &owner, total, json!({"files": "send"}), "box files", FILES_DEADLINE, &mut |b| {
            data.extend_from_slice(b);
            Ok(())
        }).await?;
        let turn = tokio::time::timeout(FILES_DEADLINE, self.turn(&a.key)).await
            .map_err(|_| anyhow!("box files: {} stayed busy with a gate or job for {} s", a.key, FILES_DEADLINE.as_secs()))?;
        let staging = self.staging_lock(&a.key).await;
        let (root, key, n) = (self.root.clone(), a.key.clone(), a.files.len());
        let files = a.files;
        // Disk work off the runtime. The locks and the slot go with it: they are held until it
        // is done, even if this op is cancelled meanwhile.
        tokio::task::spawn_blocking(move || {
            let _held = (turn, staging, slot);
            super::files::stage(&root, &key, &files, &data)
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

    /// Stored events from `from`, then live ones, then the result.
    async fn follow(self: Arc<Self>, id: String, from: u64, out: mpsc::Sender<Msg>) {
        if let Err(e) = self.follow_inner(&id, from, &out).await {
            let _ = out.send(Msg::Result { id, ok: None, err: Some(format!("{e:#}")) }).await;
        }
    }

    async fn follow_inner(&self, id: &str, from: u64, out: &mpsc::Sender<Msg>) -> Result<()> {
        let mut rx = self.live.lock().unwrap().get(id).map(|l| l.notify.subscribe());
        ensure!(self.ops.status(id)?.is_some(), "unknown op {id}");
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

    fn cancel(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Cancelled, "cancelled")
    }

    /// Hourly cleanup: a running op no client followed for 24 h (spec §4.3).
    pub fn abandon(&self, id: &str) -> Result<()> {
        self.stop(id, Status::Abandoned, "abandoned: no client followed it for 24 h")
    }

    /// `finish` keeps the first verdict under its lock, so this can't mix with the op's own.
    fn stop(&self, id: &str, status: Status, why: &str) -> Result<()> {
        let live = self.live.lock().unwrap().remove(id);
        if let Some(l) = &live {
            l.task.abort(); // drops the executor's future: containers and processes go with it
        }
        self.ops.finish(id, &Err(why.into()), status)?;
        if let Some(l) = live {
            l.notify.send_replace(u64::MAX);
        }
        Ok(())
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

    fn start(id: &str, op: &str, args: Value) -> Msg {
        Msg::Start { id: id.into(), op: op.into(), args }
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
        c.send(&Msg::Hello { version: proto::VERSION, client: "t".into() }).await;
        assert_eq!(c.recv().await, Some(Msg::Ok(json!({"version": proto::VERSION, "worker": "test-worker"}))));
        c.send(&Msg::Ping(3)).await;
        assert_eq!(c.recv().await, Some(Msg::Pong(3)));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(socket_path(tmp.path())).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn another_version_gets_this_version_and_a_closed_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let mut c = Client::connect(&socket_path(tmp.path())).await;
        c.send(&Msg::Hello { version: 99, client: "t".into() }).await;
        assert_eq!(c.recv().await, Some(Msg::Ok(json!({"version": proto::VERSION, "worker": "test-worker"}))));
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
        assert!(err(c.run("b2", "git", json!({"wt": "/etc", "op": "head"})).await).contains("is not a worktree of this worker"));
        assert!(err(c.run("b3", "git", json!({"wt": wt, "op": {"diff": {"base": "--output=/tmp/x", "stat": false}}})).await).contains("not a commit id"));
        assert!(err(c.run("b3c", "git", json!({"wt": wt, "op": {"changed_files": {"base": "--output=/tmp/x"}}})).await).contains("not a commit id"));
        assert!(err(c.run("b4", "prepare_worktree", json!({"key": "K-1", "repo_name": "calc", "branch": "-x", "start": "a".repeat(40)})).await).contains("branch"));
        assert!(err(c.run("b5", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "main"})).await).contains("not a commit id"));
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: npm ci}").unwrap();
        let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "setup"});
        assert!(err(c.run("b6", "gate", gate).await).contains("setup_host"));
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
echo "$*" >> "$d/docker.log"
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
        // Relay ids are good once, and only while their session lives.
        let (tx, _rx) = mpsc::channel(4);
        d.daemon.tunnels.lock().unwrap().insert("t2".into(), Tunnel { to_local: tx, from_local: None, owner: None, op_session: sa, seq_in: SeqGate::new(0), op: "op".into(), budget: None });
        d.daemon.relays.lock().unwrap().insert("t3".into(), ("op".into(), sa));
        drop(a);
        for _ in 0..100 {
            if d.daemon.tunnels.lock().unwrap().is_empty() && d.daemon.relays.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(d.daemon.tunnels.lock().unwrap().is_empty(), "the tunnel died with its session");
        assert!(d.daemon.relays.lock().unwrap().is_empty(), "and so did its pending relay");
        let mut relay = Client::connect(&sock).await;
        relay.send(&Msg::Relay { id: "t3".into(), git_protocol: String::new() }).await;
        assert_eq!(relay.recv().await, None, "an unknown relay is hung up on");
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
        ops.create("r1", &Meta { op: "gate".into(), created: crate::db::now(), job: None, proxy_key: None }).unwrap();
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
        let lost = Meta { op: "agent_job".into(), created: 0, job: Some("job-1".into()), proxy_key: Some("pk1".into()) };
        remove_stale_with(&bin.join("docker").display().to_string(), &root, &[("a1".into(), lost)]);
        let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
        let removed: Vec<&str> = log.lines().filter_map(|l| l.strip_prefix("rm -f ")).collect();
        assert_eq!(removed, ["c1", "c2", "c3", "c7", "c8"], "{log}");
        assert!(!root.join("data/proxy/allow/pk1").exists(), "the lost job's allowlist");
        assert!(root.join("data/proxy/allow/pk2").exists());
    }

    #[test]
    fn a_failing_docker_ps_is_logged_and_removes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let fail = tmp.path().join("docker");
        crate::worker::testing::write_script(&fail, "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\necho \"$*\" >> \"$(dirname \"$0\")/docker.log\"\nexit 1\n");
        remove_stale_with(&fail.display().to_string(), tmp.path(), &[]);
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
        assert_eq!(d.daemon.files_slots.available_permits(), FILES_AT_ONCE, "every slot is back");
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
        let busy = d.daemon.files_slots.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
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
        let busy = d.daemon.files_slots.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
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
        assert_eq!(d.daemon.files_slots.available_permits(), 0);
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
        assert_eq!(d.daemon.files_slots.available_permits(), FILES_AT_ONCE);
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
        assert_eq!(d.daemon.files_slots.available_permits(), FILES_AT_ONCE, "its slot is back");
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
        assert_eq!(d.daemon.files_slots.available_permits(), FILES_AT_ONCE);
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
}
