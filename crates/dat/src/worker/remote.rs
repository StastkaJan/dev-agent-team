//! The laptop's end of a worker (spec §4): `RemoteExecutor` sends each `Executor` call as an
//! op over one connection per worker, resumes ops across reconnects from the last applied seq,
//! and writes agent stream lines into this machine's `data/jobs/<id>/stream.jsonl`, so the
//! app's live transcript and quota tracking work unchanged. Each connection has a reader task
//! and a writer task; queues are bounded, so a stuck peer slows its senders instead of growing.

use super::proto::{self, Line, Msg, SeqGate, LINE_MAX};
use super::{VersionMismatch, WorkerLost, WorkerRestarted};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::{self, Outcome};
use anyhow::{bail, Context, Result};
use dat_core::stream::parse_line;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};

const PING_EVERY: Duration = Duration::from_secs(10);
/// No line from the worker for this long (two missed pongs): the connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_secs(25);
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);
/// Chunks queued for one tunnel's local end.
pub const TUNNEL_CAP: usize = 64;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

#[derive(Debug, Clone)]
pub enum Transport {
    /// A process speaking the RPC on its stdio: `ssh … dat worker rpc --root …`, or
    /// `dat worker rpc --root <dir>` itself for loopback.
    Command(Vec<String>),
    /// The daemon socket directly (in-process tests).
    Unix(PathBuf),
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

/// One connection to a worker daemon; dead for good once either of its tasks ends.
pub struct Conn {
    tx: mpsc::Sender<Msg>,
    subs: Mutex<HashMap<String, mpsc::UnboundedSender<Msg>>>,
    starts: Mutex<HashMap<String, oneshot::Sender<Msg>>>,
    /// Tunnel id → the local end's input (`None` closes it).
    pub(crate) tunnels: Mutex<HashMap<String, mpsc::Sender<Option<Vec<u8>>>>>,
    dead: AtomicBool,
    heard_ms: AtomicU64,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    child: Mutex<Option<tokio::process::Child>>,
}

impl Conn {
    fn spawn(r: BufReader<BoxRead>, w: BoxWrite, child: Option<tokio::process::Child>) -> Arc<Conn> {
        let (tx, rx) = mpsc::channel(super::daemon::OUT_CAP);
        let conn = Arc::new(Conn {
            tx, subs: Mutex::new(HashMap::new()), starts: Mutex::new(HashMap::new()), tunnels: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false), heard_ms: AtomicU64::new(now_ms()), tasks: Mutex::new(vec![]), child: Mutex::new(child),
        });
        let (c1, c2) = (conn.clone(), conn.clone());
        let reader = tokio::spawn(async move {
            c1.read(r).await;
            c1.kill();
        });
        let writer = tokio::spawn(async move {
            c2.write(w, rx).await;
            c2.kill();
        });
        conn.tasks.lock().unwrap().extend([reader.abort_handle(), writer.abort_handle()]);
        conn
    }

    /// Every line is capped at `LINE_MAX`: an over-long one ends this connection (only).
    async fn read(&self, mut r: BufReader<BoxRead>) {
        loop {
            match proto::read_line_capped(&mut r, LINE_MAX).await {
                Ok(Line::Text(line)) => {
                    self.heard_ms.store(now_ms(), Ordering::SeqCst);
                    match proto::decode(&line) {
                        Ok(m) => self.route(m).await,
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
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await; // the first tick fires at once
        let mut n = 0u64;
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => if proto::write_msg(&mut w, &m).await.is_err() { return },
                    None => return,
                },
                _ = ping.tick() => {
                    let silent = now_ms().saturating_sub(self.heard_ms.load(Ordering::SeqCst));
                    if silent > SILENCE_LIMIT.as_millis() as u64 {
                        eprintln!("worker connection: silent for {} s, reconnecting", silent / 1000);
                        return;
                    }
                    n += 1;
                    if proto::write_msg(&mut w, &Msg::Ping(n)).await.is_err() { return }
                }
            }
        }
    }

    async fn route(&self, m: Msg) {
        match m {
            Msg::Started { ref id, .. } => {
                let waiting = self.starts.lock().unwrap().remove(id);
                if let Some(tx) = waiting {
                    let _ = tx.send(m);
                }
            }
            Msg::Event { ref id, .. } | Msg::Result { ref id, .. } => {
                let sub = self.subs.lock().unwrap().get(id).cloned();
                if let Some(tx) = sub {
                    let _ = tx.send(m);
                }
            }
            Msg::Chunk { id, b64, eof, .. } => {
                let local = if eof { self.tunnels.lock().unwrap().remove(&id) } else { self.tunnels.lock().unwrap().get(&id).cloned() };
                let Some(tx) = local else { return };
                if eof {
                    let _ = tx.send(None).await;
                    return;
                }
                match proto::unb64(&b64) {
                    // Waits while the local end is behind: backpressure, through the socket, to the worker.
                    Ok(bytes) => {
                        let _ = tx.send(Some(bytes)).await;
                    }
                    Err(e) => {
                        eprintln!("worker tunnel {id}: {e:#}");
                        self.tunnels.lock().unwrap().remove(&id); // only this tunnel fails
                    }
                }
            }
            Msg::Error(e) => eprintln!("worker: {e}"),
            _ => {}
        }
    }

    fn is_dead(&self) -> bool {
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
        }
        self.subs.lock().unwrap().clear();
        self.starts.lock().unwrap().clear();
        self.tunnels.lock().unwrap().clear();
    }

    pub(crate) fn subscribe(&self, id: &str) -> mpsc::UnboundedReceiver<Msg> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.subs.lock().unwrap().insert(id.into(), tx);
        rx
    }

    pub(crate) fn unsubscribe(&self, id: &str) {
        self.subs.lock().unwrap().remove(id);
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
}

/// A worker's failure text as an error; a daemon restart becomes `WorkerRestarted`.
pub fn remote_error(worker: &str, err: &str) -> anyhow::Error {
    if err.starts_with("WorkerRestarted") {
        anyhow::Error::new(WorkerRestarted)
    } else {
        anyhow::anyhow!("worker {worker}: {err}")
    }
}

/// Cancels the op when its caller goes away mid-call (a stopped run), not when the process dies:
/// then the op keeps running and a restarted `dat serve` follows it again.
struct CancelGuard<'a> {
    exec: &'a RemoteExecutor,
    id: &'a str,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Some(c) = self.exec.live_conn() {
                let _ = c.tx.try_send(Msg::Cancel { id: self.id.into() });
            }
            self.exec.clear_seq(self.id);
        }
    }
}

pub struct RemoteExecutor {
    name: String,
    /// The laptop's root: transcripts, op seq files, the transport's pid file.
    root: PathBuf,
    transport: Transport,
    timing: Timing,
    pub(crate) relay_exe: PathBuf,
    /// Agent jobs at once on this worker (its `jobs:`); `--max-jobs` doesn't count them.
    jobs: tokio::sync::Semaphore,
    current: Mutex<Option<Arc<Conn>>>,
    connecting: tokio::sync::Mutex<()>,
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
            relay_exe: std::env::current_exe()?, jobs: tokio::sync::Semaphore::new(jobs.max(1)),
            current: Mutex::new(None), connecting: tokio::sync::Mutex::new(()),
        })
    }

    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    pub fn with_relay_exe(mut self, exe: PathBuf) -> Self {
        self.relay_exe = exe;
        self
    }

    /// Who this laptop is to the worker: boxes it starts there are reaped only by it.
    pub fn client_id(&self) -> String {
        format!("{}:{}", super::hostname(), self.root.display())
    }

    fn live_conn(&self) -> Option<Arc<Conn>> {
        self.current.lock().unwrap().clone().filter(|c| !c.is_dead())
    }

    /// Drops the connection the way a network failure would.
    pub fn drop_connection(&self) {
        if let Some(c) = self.current.lock().unwrap().take() {
            c.kill();
        }
    }

    async fn open(&self) -> Result<Arc<Conn>> {
        let (r, mut w, child): (BoxRead, BoxWrite, Option<tokio::process::Child>) = match &self.transport {
            Transport::Command(argv) => {
                let (prog, rest) = argv.split_first().context("empty worker command")?;
                let mut child = tokio::process::Command::new(prog).args(rest)
                    .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::inherit())
                    .kill_on_drop(true).spawn().with_context(|| format!("start {prog}"))?;
                let dir = self.root.join("data/workers").join(&self.name);
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join("rpc.pid"), child.id().unwrap_or(0).to_string())?;
                let r = child.stdout.take().context("transport stdout")?;
                let w = child.stdin.take().context("transport stdin")?;
                (Box::new(r), Box::new(w), Some(child))
            }
            Transport::Unix(p) => {
                let (r, w) = tokio::net::UnixStream::connect(p).await.with_context(|| p.display().to_string())?.into_split();
                (Box::new(r), Box::new(w), None)
            }
        };
        let mut r = BufReader::new(r);
        proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: self.client_id() }).await?;
        let reply = match tokio::time::timeout(HELLO_TIMEOUT, proto::read_line_capped(&mut r, LINE_MAX)).await.context("no handshake reply")?? {
            Line::Text(l) => l,
            Line::TooLong => bail!("the worker's handshake reply is longer than {LINE_MAX} bytes"),
            Line::Eof => bail!("the worker closed the connection during the handshake"),
        };
        proto::check_hello_reply(&self.name, &proto::decode(&reply)?)?;
        Ok(Conn::spawn(r, w, child))
    }

    /// The live connection, or a new one, retried with backoff for `timing.give_up`.
    pub(crate) async fn conn(&self) -> Result<Arc<Conn>> {
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let _one = self.connecting.lock().await;
        if let Some(c) = self.live_conn() {
            return Ok(c);
        }
        let since = Instant::now();
        let mut delay = self.timing.base;
        loop {
            match self.open().await {
                Ok(c) => {
                    *self.current.lock().unwrap() = Some(c.clone());
                    return Ok(c);
                }
                Err(e) if e.downcast_ref::<VersionMismatch>().is_some() => return Err(e),
                Err(e) => {
                    if since.elapsed() >= self.timing.give_up {
                        return Err(WorkerLost { worker: self.name.clone(), secs: since.elapsed().as_secs(), last: format!("{e:#}") }.into());
                    }
                    eprintln!("worker {}: {e:#}; retrying in {:.1} s", self.name, delay.as_secs_f32());
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(self.timing.max);
                }
            }
        }
    }

    fn seq_file(&self, id: &str) -> PathBuf {
        self.root.join("data/workers/ops").join(format!("{id}.seq"))
    }

    fn load_seq(&self, id: &str) -> u64 {
        std::fs::read_to_string(self.seq_file(id)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    }

    fn save_seq(&self, id: &str, next: u64) {
        let p = self.seq_file(id);
        let _ = std::fs::create_dir_all(p.parent().unwrap_or(&self.root));
        let _ = std::fs::write(p, next.to_string());
    }

    fn clear_seq(&self, id: &str) {
        let _ = std::fs::remove_file(self.seq_file(id));
    }

    /// One attempt on `conn`; `Ok(None)` when the connection died before the result.
    async fn call_on(&self, conn: &Arc<Conn>, id: &str, op: &str, args: &Value, gate: &mut SeqGate,
        on_event: &mut (dyn FnMut(&Arc<Conn>, &Value) -> Result<()> + Send)) -> Result<Option<Value>> {
        let mut rx = conn.subscribe(id);
        let result = async {
            let Some(started) = conn.start_op(id, op, args).await else { return Ok(None) };
            if let Msg::Started { status, .. } = &started {
                if let Some(e) = status.strip_prefix("error: ") {
                    bail!("worker {}: {op}: {e}", self.name);
                }
            }
            if !conn.send(Msg::Follow { id: id.into(), from_seq: gate.next }).await {
                return Ok(None);
            }
            while let Some(m) = rx.recv().await {
                match m {
                    Msg::Event { seq, data, .. } => {
                        if gate.accept(seq)? {
                            on_event(conn, &data)?;
                            self.save_seq(id, gate.next);
                        }
                    }
                    Msg::Result { ok, err, .. } => {
                        return match err {
                            Some(e) => Err(remote_error(&self.name, &e)),
                            None => Ok(Some(ok.unwrap_or(Value::Null))),
                        };
                    }
                    _ => {}
                }
            }
            Ok(None)
        }.await;
        conn.unsubscribe(id);
        result
    }

    /// Starts op `op` as `id` (a no-op if the worker knows it) and follows it to its result,
    /// across reconnects. `on_event` sees each event once, in seq order (spec §4.3).
    pub async fn call(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let mut gate = SeqGate::new(self.load_seq(id));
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
            match self.call_on(&conn, id, op, args, &mut gate, &mut on_event).await {
                Ok(Some(v)) => {
                    guard.armed = false;
                    self.clear_seq(id);
                    return Ok(v);
                }
                Ok(None) => {
                    conn.kill();
                    tokio::time::sleep(self.timing.base).await; // then resume on a new connection
                }
                Err(e) => {
                    guard.armed = false;
                    self.clear_seq(id);
                    return Err(e);
                }
            }
        }
    }

    /// Like `call`, on one connection only: ops whose tunnels die with their connection are
    /// never resumed; the caller cancels and starts a new one.
    pub async fn call_once(&self, id: &str, op: &str, args: &Value,
        mut on_event: impl FnMut(&Arc<Conn>, &Value) -> Result<()> + Send) -> Result<Value> {
        let conn = self.conn().await?;
        let mut gate = SeqGate::new(0);
        match self.call_on(&conn, id, op, args, &mut gate, &mut on_event).await? {
            Some(v) => Ok(v),
            None => {
                conn.kill();
                bail!("worker {}: the connection dropped during {op}", self.name)
            }
        }
    }

    async fn simple<T: DeserializeOwned>(&self, op: &str, args: Value) -> Result<T> {
        let id = runner::random_key()?;
        let v = self.call(&id, op, &args, |_, _| Ok(())).await?;
        serde_json::from_value(v).with_context(|| format!("worker {}: {op} reply", self.name))
    }

    /// Follows agent op `op` (new or known) into job `job`'s transcript on this machine.
    async fn follow_job(&self, op: &str, job: &str, args: &Value, on_line: LineSink<'_>) -> Result<Outcome> {
        let _slot = self.jobs.acquire().await?;
        let dir = self.root.join("data/jobs").join(job);
        std::fs::create_dir_all(&dir)?;
        let mut transcript = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("stream.jsonl"))?;
        let out = self.call(op, "agent_job", args, |_, data| {
            use std::io::Write;
            let line = data["line"].as_str().unwrap_or_default();
            writeln!(transcript, "{line}")?;
            on_line(line, &parse_line(line));
            Ok(())
        }).await?;
        Ok(serde_json::from_value(out)?)
    }
}

fn forward_box(sink: &crate::stack::Sink, data: &Value) {
    if let Some(kind) = data["box"].as_str() {
        sink(kind, data["data"].clone());
    }
}

impl Executor for RemoteExecutor {
    fn worker(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async move { bail!("worker {}: code sync is not available yet", self.name) })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async move { bail!("worker {}: fetch-back is not available yet", self.name) })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { self.simple("prepare_worktree", serde_json::to_value(spec)?).await })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("restart", json!({"wt": wt, "branch": branch, "base": base})).await.map(drop) })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("forget", json!({"key": key})).await.map(drop) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            runner::job_dir(&self.root, &spec.id, &spec.input)?;
            let args = serde_json::to_value(&spec)?;
            self.follow_job(op, &spec.id, &args, on_line).await
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>) -> BoxFut<'a, Outcome> {
        // A known id is never started twice, so no arguments (and no token) are needed.
        Box::pin(async move { self.follow_job(op, job, &Value::Null, on_line).await })
    }

    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.conn().await?.send(Msg::Cancel { id: op.into() }).await;
            self.clear_seq(op);
            Ok(())
        })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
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
    use crate::worker::testing::{fake_job, FakeExecutor};
    use dat_core::stream::Signal;
    use tokio::io::AsyncBufReadExt;

    fn fast() -> Timing {
        Timing { base: Duration::from_millis(50), max: Duration::from_millis(200), give_up: Duration::from_secs(10) }
    }

    async fn pair() -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor) {
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
        (laptop, worker, d, r)
    }

    #[tokio::test]
    async fn stream_lines_arrive_once_across_a_dropped_connection() {
        let (laptop, _worker, _d, r) = pair().await;
        let lines: Vec<String> = (0..10).map(|i| format!("l{i}")).collect();
        let spec = fake_job(&lines.iter().map(String::as_str).collect::<Vec<_>>(), 100);
        let mut seen = vec![];
        let exec: &dyn Executor = &r;
        let mut on_line = |line: &str, _: &Signal| {
            seen.push(line.to_string());
            if seen.len() == 3 {
                r.drop_connection(); // the pipe dies mid-job
            }
        };
        let out = exec.agent_job(spec, "op-drop", &mut on_line).await.unwrap();
        assert_eq!(seen, lines, "every line once, in order");
        let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
        assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
        assert_eq!(out.output, Some(json!({"status": "done"})));
        assert!(!laptop.path().join("data/workers/ops/op-drop.seq").exists());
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
        let job = exec.agent_job(fake_job(&["a"; 30], 200), "op-restart", &mut on_line);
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
        assert!(e.downcast_ref::<VersionMismatch>().is_some(), "{e:#}");
        assert!(e.to_string().starts_with("update dat on old"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(!crate::worker::settled_err(&e));
    }

    #[tokio::test]
    async fn an_unreachable_worker_is_lost_after_the_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let r = RemoteExecutor::new("gone", tmp.path(), Transport::Unix(tmp.path().join("none.sock")), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(20), max: Duration::from_millis(50), give_up: Duration::from_millis(300) });
        let exec: &dyn Executor = &r;
        let e = exec.head(Path::new("/w")).await.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        assert!(!crate::worker::settled_err(&e), "the op may still run: keep it");
    }

    #[tokio::test]
    async fn a_lost_worker_keeps_the_ops_seq_for_a_later_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let r = RemoteExecutor::new("gone", tmp.path(), Transport::Unix(tmp.path().join("none.sock")), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(20), max: Duration::from_millis(50), give_up: Duration::from_millis(200) });
        r.save_seq("op-keep", 7);
        let e = r.call("op-keep", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
        assert_eq!(r.load_seq("op-keep"), 7, "the op may still run: its seq stays");
    }

    #[tokio::test]
    async fn gates_git_and_reap_go_through_the_worker() {
        let (_laptop, worker, _d, r) = pair().await;
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
        let wt = worker.path().join("data/worktrees/K-1");
        std::fs::create_dir_all(&wt).unwrap(); // the daemon only touches a real worktree dir
        let spec = GateSpec { key: "K-1".into(), repo_name: "calc".into(), repo: serde_yaml::from_str("vcs: local").unwrap(),
            wt: wt.clone(), base_sha: None, managed: true };
        let exec: &dyn Executor = &r;
        let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
        assert_eq!(results, vec![GateResult { name: "tests".into(), ok: true, output: String::new() }]);
        assert_eq!(*events.lock().unwrap(), vec![("box_up".to_string(), json!({"waited_secs": 0}))]);
        assert_eq!(exec.head(&wt).await.unwrap(), "f00d");
        assert_eq!(exec.commit_all(&wt, "m").await.unwrap().as_deref(), Some("c0ffee"));
        assert_eq!(exec.reap(vec!["K-1".into()]).await.unwrap().removed, ["K-1"]);
        assert_eq!(exec.worker(), Some("w"));
    }
}
