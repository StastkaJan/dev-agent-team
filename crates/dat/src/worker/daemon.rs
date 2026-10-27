//! `dat worker daemon` (spec §4.1): owns the work on a worker. Listens on
//! `data/worker/daemon.sock` (0600, in a 0700 dir); each connection is a laptop session with a
//! reader task and a writer task. Ops run in their own tasks, so a dropped connection costs
//! nothing: the laptop follows them again after reconnecting. One daemon serves every laptop;
//! op ids are random, so laptops don't see each other's ops, and each reaps only its own boxes.
//! Everything an op gets from a laptop is checked here before the executor sees it.

use super::ops::{Meta, OpResult, OpStore, Status};
use super::proto::{self, Line, Msg, LINE_MAX};
use crate::executor::{Executor, GateKind, GateSpec, GitOp, JobSpec, WorktreeSpec};
use anyhow::{bail, ensure, Context, Result};
use dat_core::stream::Signal;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

/// Messages queued for one connection; producers (followers, tunnel pumps) wait when it's full.
pub const OUT_CAP: usize = 256;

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
}

impl Session {
    async fn send(&self, m: Msg) {
        let _ = self.tx.send(m).await;
    }
}

/// An op running in this process: followers wait on `notify` (the next seq, or `u64::MAX` once
/// it ended).
struct Live {
    notify: watch::Sender<u64>,
    task: AbortHandle,
}

pub struct Daemon {
    pub root: PathBuf,
    name: String,
    exec: Arc<dyn Executor>,
    pub(crate) ops: OpStore,
    /// `dat` binary git runs as the tunnel relay (code sync).
    relay_exe: PathBuf,
    live: Mutex<HashMap<String, Live>>,
    /// Session id → its reader and writer tasks.
    sessions: Mutex<HashMap<u64, Vec<AbortHandle>>>,
    next_session: AtomicU64,
}

pub struct Handle {
    pub daemon: Arc<Daemon>,
    accept: JoinHandle<()>,
    /// Ops the previous daemon left running, now failed with `WorkerRestarted`.
    pub restarted: Vec<(String, Meta)>,
}

impl Handle {
    /// Stops like SIGKILL would: no more connections, sessions dropped, op tasks aborted,
    /// nothing written. A daemon spawned on the same root afterwards fails those ops.
    pub fn kill(self) {
        self.accept.abort();
        for (_, tasks) in self.daemon.sessions.lock().unwrap().drain() {
            tasks.iter().for_each(AbortHandle::abort);
        }
        for (_, l) in self.daemon.live.lock().unwrap().drain() {
            l.task.abort();
        }
    }
}

/// Starts serving `root` in this process. Ops the previous daemon left running are failed.
pub async fn spawn(root: &Path, name: &str, exec: Arc<dyn Executor>, relay_exe: PathBuf) -> Result<Handle> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let ops = OpStore::new(root)?;
    let restarted = ops.fail_running()?;
    let sock = socket_path(root);
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).with_context(|| format!("listen on {}", sock.display()))?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let daemon = Arc::new(Daemon {
        root: root.to_path_buf(), name: name.into(), exec, ops, relay_exe,
        live: Mutex::new(HashMap::new()), sessions: Mutex::new(HashMap::new()), next_session: AtomicU64::new(1),
    });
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
    Ok(Handle { daemon, accept, restarted })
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

fn commit_id(rev: &str) -> Result<()> {
    ensure!(crate::git::valid_sha(rev), "{rev:?} is not a commit id");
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
    }

    async fn session(self: Arc<Self>, sid: u64, stream: UnixStream) -> Result<()> {
        let (r, mut w) = stream.into_split();
        let mut r = BufReader::new(r);
        let first = match proto::read_line_capped(&mut r, LINE_MAX).await? {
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
        let me = Session { id: sid, client, tx };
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
                tokio::spawn(self.clone().follow(id, from_seq, me.tx.clone()));
            }
            Msg::Cancel { id } => {
                if let Err(e) = self.cancel(&id) {
                    me.send(Msg::Error(format!("cancel {id}: {e:#}"))).await;
                }
            }
            Msg::Ping(n) => me.send(Msg::Pong(n)).await,
            other => me.send(Msg::Error(format!("unexpected message {other:?}"))).await,
        }
    }

    /// Starts `op` unless `id` is known; either way answers with the op's state.
    fn start(self: &Arc<Self>, me: &Session, id: String, op: String, args: Value) -> Msg {
        // Recorded for a restarted daemon's cleanup, so only names it may use; `run_op` refuses
        // the job when they aren't valid.
        let (job, proxy_key) = match op.as_str() {
            "agent_job" => (
                args["id"].as_str().filter(|j| super::ops::valid_id(j)).map(String::from),
                args["proxy_key"].as_str().filter(|k| crate::stack::valid_key(k)).map(String::from),
            ),
            _ => (None, None),
        };
        let meta = Meta { op: op.clone(), created: crate::db::now(), job, proxy_key };
        match self.ops.create(&id, &meta) {
            Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
            Ok(false) => return self.started(&id),
            Ok(true) => {}
        }
        let (notify, _) = watch::channel(0u64);
        let mut live = self.live.lock().unwrap();
        let (this, owner, task_id) = (self.clone(), me.clone(), id.clone());
        let task = tokio::spawn(async move {
            let result: OpResult = this.clone().run_op(task_id.clone(), op, args, owner).await.map_err(|e| format!("{e:#}"));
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

    /// The laptop names worktrees by path; only this worker's own may be touched.
    fn own_worktree(&self, wt: &Path) -> Result<()> {
        let plain = wt.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        ensure!(plain && wt.starts_with(self.root.join("data/worktrees")), "{} is not a worktree of this worker", wt.display());
        Ok(())
    }

    fn owners_dir(&self) -> PathBuf {
        self.root.join("data/worker/owners")
    }

    /// Box key → the client that started it.
    fn owners(&self) -> Vec<(String, String)> {
        std::fs::read_dir(self.owners_dir()).into_iter().flatten().flatten()
            .filter_map(|e| Some((e.file_name().to_str()?.to_string(), std::fs::read_to_string(e.path()).ok()?)))
            .collect()
    }

    async fn run_op(self: Arc<Self>, id: String, op: String, a: Value, owner: Session) -> Result<Value> {
        let exec = self.exec.clone();
        Ok(match op.as_str() {
            "agent_job" => {
                let spec: JobSpec = args(&op, a)?;
                // Both name files on this host (data/jobs/<id>, the proxy allowlist) and a container.
                crate::stack::check_key(&spec.id)?;
                // The op store records it to clean up after a restart: no dots there.
                ensure!(super::ops::valid_id(&spec.id), "invalid job id {:?}: use ASCII letters, digits, `-` and `_`", spec.id);
                crate::stack::check_key(&spec.proxy_key)?;
                ensure!(spec.refs.is_empty(), "/refs mounts can't come from the laptop: its paths mean nothing here");
                if let Some(wt) = &spec.worktree {
                    self.own_worktree(wt)?;
                    crate::runner::check_workspace(&spec.agent, wt)?;
                }
                let emit = self.emitter(&id);
                let secret = spec.token.1.clone();
                let mut sink = |line: &str, _: &Signal| emit(json!({"line": crate::runner::redact(line, &secret)}));
                serde_json::to_value(exec.agent_job(spec, &id, &mut sink).await?)?
            }
            "gate" => {
                let g: GateArgs = args(&op, a)?;
                crate::stack::check_key(&g.spec.key)?;
                self.own_worktree(&g.spec.wt)?;
                ensure!(g.spec.repo.commands.setup_host.is_none(), "`setup_host` runs with the laptop's credentials; not on a worker");
                if let Some(base) = &g.spec.base_sha {
                    commit_id(base)?;
                }
                std::fs::create_dir_all(self.owners_dir())?;
                std::fs::write(self.owners_dir().join(&g.spec.key), &owner.client)?;
                serde_json::to_value(exec.gate(&g.spec, g.kind, self.box_sink(&id)).await?)?
            }
            "git" => {
                let g: GitArgs = args(&op, a)?;
                self.own_worktree(&g.wt)?;
                match &g.op {
                    GitOp::Diff { base, .. } | GitOp::ChangedFiles { base } | GitOp::Squash { base, .. } => commit_id(base)?,
                    GitOp::ResetTo { sha } => commit_id(sha)?,
                    GitOp::Head | GitOp::CommitAll { .. } => {}
                }
                serde_json::to_value(exec.git(&g.wt, g.op).await?)?
            }
            "prepare_worktree" => {
                let mut spec: WorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                crate::git::check_branch(&spec.branch)?;
                commit_id(&spec.start)?;
                spec.source = None; // a worker only has the bare repo the tunnel filled
                serde_json::to_value(exec.prepare_worktree(&spec).await?)?
            }
            "restart" => {
                let r: RestartArgs = args(&op, a)?;
                self.own_worktree(&r.wt)?;
                crate::git::check_branch(&r.branch)?;
                commit_id(&r.base)?;
                exec.restart(&r.wt, &r.branch, &r.base).await?;
                Value::Null
            }
            "forget" | "sweep" | "teardown" => {
                let k: KeyArgs = args(&op, a)?;
                crate::stack::check_key(&k.key)?;
                match op.as_str() {
                    "forget" => exec.forget(&k.key).await?,
                    "sweep" => exec.sweep(&k.key, self.box_sink(&id)).await?,
                    _ => exec.teardown(&k.key).await?,
                }
                if op != "sweep" {
                    let _ = std::fs::remove_file(self.owners_dir().join(&k.key));
                }
                Value::Null
            }
            "reap" => {
                let r: ReapArgs = args(&op, a)?;
                // Only this laptop's boxes go: every box another client started stays.
                let mut keep = r.keep;
                keep.extend(self.owners().into_iter().filter(|(_, c)| c != &owner.client).map(|(k, _)| k));
                keep.sort();
                keep.dedup();
                let reaped = exec.reap(keep).await?;
                for k in &reaped.removed {
                    if crate::stack::valid_key(k) && std::fs::read_to_string(self.owners_dir().join(k)).is_ok_and(|c| c == owner.client) {
                        let _ = std::fs::remove_file(self.owners_dir().join(k));
                    }
                }
                serde_json::to_value(reaped)?
            }
            other => bail!("unknown op {other}"),
        })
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
    use crate::worker::testing::{fake_job, Client, FakeExecutor};

    async fn up(root: &Path) -> Handle {
        spawn(root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap()
    }

    fn start(id: &str, op: &str, args: Value) -> Msg {
        Msg::Start { id: id.into(), op: op.into(), args }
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
        assert_eq!((meta.job.as_deref(), meta.proxy_key.as_deref()), (Some("job-1"), Some("k")), "what the restart must clean up");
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
        let _d = up(tmp.path()).await;
        let wt = tmp.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap();
        let mut c = Client::hello(&socket_path(tmp.path())).await;
        let err = |r: Result<Value, String>| r.unwrap_err();
        assert_eq!(err(c.run("b1", "bogus", json!({})).await), "unknown op bogus");
        assert!(err(c.run("b2", "git", json!({"wt": "/etc", "op": "head"})).await).contains("is not a worktree of this worker"));
        assert!(err(c.run("b3", "git", json!({"wt": wt, "op": {"diff": {"base": "--output=/tmp/x", "stat": false}}})).await).contains("not a commit id"));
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
        assert!(err(c.run("b10", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("invalid box key"));
        assert!(!tmp.path().join("escape").exists(), "a job id must not create directories outside data/jobs");
    }

    #[tokio::test]
    async fn reaping_spares_the_boxes_of_other_laptops() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let gate = |key: &str| {
            let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
            json!({"spec": {"key": key, "repo_name": "calc", "repo": repo, "wt": tmp.path().join("data/worktrees").join(key),
                "base_sha": null, "managed": true}, "kind": "tests"})
        };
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
}
