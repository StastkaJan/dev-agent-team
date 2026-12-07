//! Short-lived connections for `dat worker status | check | setup` (spec §7.3, §9): one
//! transport process, a handshake, then questions in turn. Unlike `RemoteExecutor`, a
//! `ToolConn` keeps nothing on this machine (no pid file, seq files or pending cancels) and never
//! reconnects. Its caller bounds it with a timeout. Dropping it, or the future opening it,
//! kills the transport's whole process group, so a `command:` wrapper leaves no child behind.
//!
//! The transport's stderr tail goes into errors: ssh says there why it failed. A `command:`
//! transport may print its own arguments, so for those the tail is redacted first
//! (`transport_secrets`).

use super::proto::{self, Line, Msg, LINE_MAX};
use super::status::{Capacity, StatusArgs};
use crate::profile::Worker;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

/// Bytes of the transport's stderr kept for an error (ssh says why it failed there).
const STDERR_TAIL: usize = 2048;
/// `command:` arguments shorter than this aren't redacted (`-p`, `rpc` would mangle the text).
const SECRET_MIN: usize = 6;
/// Bytes per shipped chunk, as `RemoteExecutor` ships `files:`.
#[allow(dead_code)] // used by `call`
const CHUNK: usize = 256 * 1024;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

/// What a `command:` transport's stderr is redacted of: each argument after the program of
/// at least `SECRET_MIN` characters (and the value of a `--flag=value` one), and the job
/// token variables' values when set here. Nothing for ssh: its argv holds no secret.
pub fn transport_secrets(w: &Worker) -> Vec<String> {
    let Some(c) = &w.command else { return vec![] };
    let mut s = Vec::new();
    for a in c.iter().skip(1) {
        s.push(a.clone());
        if let Some((_, v)) = a.split_once('=') {
            s.push(v.to_string());
        }
    }
    s.extend(crate::runner::TOKEN_VARS.iter().filter_map(|v| std::env::var(v).ok()));
    s.retain(|x| x.chars().count() >= SECRET_MIN);
    s.sort();
    s.dedup();
    // Longest first: a secret holding another is redacted whole.
    s.sort_by_key(|x| std::cmp::Reverse(x.len()));
    s
}

/// The raw stderr bytes kept: the tail plus room to cut a secret the cut split.
fn tail_cap(secrets: &[String]) -> usize {
    // A partial secret may decode to up to 3 bytes per raw byte (U+FFFD).
    STDERR_TAIL + 3 * secrets.iter().map(String::len).max().unwrap_or(0)
}

/// The stderr tail as text, every secret redacted. A full buffer was cut at its start, maybe
/// inside a secret: that start goes too, after the whole secrets are redacted.
fn render(raw: &[u8], cap: usize, secrets: &[String]) -> String {
    let mut s = String::from_utf8_lossy(raw).into_owned();
    for x in secrets {
        s = crate::runner::redact(&s, x);
    }
    if raw.len() >= cap && !secrets.is_empty() {
        let mut i = (cap - STDERR_TAIL).min(s.len());
        while !s.is_char_boundary(i) {
            i += 1;
        }
        s = s[i..].to_string();
    }
    s.trim().to_string()
}

/// The transport, killed with its process group when dropped (it leads its own group).
pub(crate) struct Group(pub(crate) tokio::process::Child);

impl Drop for Group {
    fn drop(&mut self) {
        // The child is never waited on, so its pid (the group id) can't be reused yet.
        if let Some(pid) = self.0.id() {
            let _ = std::process::Command::new("kill").args(["-KILL", "--", &format!("-{pid}")])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
        // `kill_on_drop` still kills the child itself, should it lead no group.
    }
}

/// Aborts its task when dropped, unless disarmed.
struct AbortOnDrop(Option<AbortHandle>);

impl AbortOnDrop {
    fn disarm(mut self) -> AbortHandle {
        self.0.take().expect("armed")
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

pub struct ToolConn {
    /// The worker's own name, from the handshake.
    pub worker: String,
    /// One ping's round trip, right after the handshake.
    pub rtt: Duration,
    /// The protocol version the hello agreed (ADR 0017).
    #[allow(dead_code)] // one version is supported today
    pub version: u32,
    /// A paired worker's path for this connection; `None` for ssh and `command:`.
    pub via: Option<dat_remote::endpoint::Via>,
    /// A paired worker's release and update state from its welcome; `None` for ssh and `command:`.
    pub release: Option<String>,
    pub update: Option<serde_json::Value>,
    /// A paired worker's relay token about to expire (decision 7): `{"id", "expires_at"}`.
    pub relay_token: Option<serde_json::Value>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// What `stderr` is redacted of, and its size limit.
    secrets: Vec<String>,
    tail_cap: usize,
    /// The last status ask's id; replies are matched by it.
    asked: u64,
    _child: Option<Group>,
    tasks: Vec<AbortHandle>,
}

impl Drop for ToolConn {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl ToolConn {
    /// Opens worker `w`'s transport (`Worker::transport_argv`), its stderr redacted of
    /// `transport_secrets`; a paired worker through `paired::open` (no child process, never
    /// `link.json`), with `via` set. Every caller that has a `Worker` uses this.
    pub async fn connect(root: &std::path::Path, name: &str, w: &Worker, client: &str) -> Result<ToolConn> {
        if let Some(p) = &w.paired {
            let o = super::paired::open(root, name, p).await?;
            let mut c = Self::over_group(name, o.r, o.w, client, None, Default::default()).await?;
            c.via = Some(o.via);
            c.release = o.welcome.release;
            c.update = o.welcome.update;
            c.relay_token = o.welcome.relay_token;
            return Ok(c);
        }
        Self::open_redacting(name, &w.transport_argv(), client, transport_secrets(w)).await
    }

    /// Starts `argv`, the worker's transport, and shakes hands as `client`. Errors never quote
    /// `argv`. Its stderr is not redacted: use `connect` for a `command:` worker.
    #[allow(dead_code)] // the plan's interface; tests and `connect` share its body
    pub async fn open(name: &str, argv: &[String], client: &str) -> Result<ToolConn> {
        Self::open_redacting(name, argv, client, vec![]).await
    }

    async fn open_redacting(name: &str, argv: &[String], client: &str, secrets: Vec<String>) -> Result<ToolConn> {
        let (prog, rest) = argv.split_first().context("empty worker command")?;
        let mut child = tokio::process::Command::new(prog).args(rest)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .process_group(0).kill_on_drop(true).spawn().with_context(|| format!("worker {name}: can't start its transport"))?;
        let r = child.stdout.take().context("transport stdout")?;
        let w = child.stdin.take().context("transport stdin")?;
        let mut err = child.stderr.take().context("transport stderr")?;
        let child = Group(child);
        let cap = tail_cap(&secrets);
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut tail = {
            let s = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = s.lock().unwrap();
                    t.extend_from_slice(&buf[..n]);
                    let over = t.len().saturating_sub(cap);
                    t.drain(..over);
                }
            })
        };
        // Cancelled (the caller's timeout) or failed: the tail task goes too.
        let guard = AbortOnDrop(Some(tail.abort_handle()));
        let opened = Self::over_group(name, Box::new(r), Box::new(w), client, Some(child), stderr.clone()).await;
        match opened {
            Ok(mut c) => {
                c.secrets = secrets;
                c.tail_cap = cap;
                c.tasks.push(guard.disarm());
                Ok(c)
            }
            Err(e) if e.downcast_ref::<super::VersionMismatch>().is_some() => Err(e),
            Err(e) => {
                // The transport is dead (its group killed): its last words are in stderr.
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut tail).await;
                let said = render(&stderr.lock().unwrap(), cap, &secrets);
                Err(if said.is_empty() { e } else { anyhow!("{e:#}: {said}") })
            }
        }
    }

    /// The handshake and a ping over any byte stream (in-process tests use the daemon socket).
    #[allow(dead_code)] // the plan's interface; tests use it
    pub async fn over(name: &str, r: BoxRead, w: BoxWrite, client: &str, child: Option<tokio::process::Child>,
        stderr: Arc<Mutex<Vec<u8>>>) -> Result<ToolConn> {
        Self::over_group(name, r, w, client, child.map(Group), stderr).await
    }

    async fn over_group(name: &str, r: BoxRead, mut w: BoxWrite, client: &str, child: Option<Group>,
        stderr: Arc<Mutex<Vec<u8>>>) -> Result<ToolConn> {
        let mut r = BufReader::new(r);
        let closed = || format!("worker {name}: the connection closed during the handshake");
        proto::write_msg(&mut w, &Msg::hello(client)).await.with_context(closed)?;
        let reply = match proto::read_line_capped(&mut r, LINE_MAX).await.with_context(closed)? {
            Line::Text(l) => l,
            Line::TooLong => bail!("worker {name}: its handshake reply is longer than {LINE_MAX} bytes"),
            Line::Eof => bail!(closed()),
        };
        let proto::Agreed { worker, version, .. } = proto::check_hello_reply(name, &proto::decode(&reply)?)?;
        let (tx, mut out) = mpsc::channel::<Msg>(64);
        let (inbox, rx) = mpsc::channel::<Msg>(256);
        let writer = tokio::spawn(async move {
            while let Some(m) = out.recv().await {
                if proto::write_msg(&mut w, &m).await.is_err() {
                    return;
                }
            }
        });
        let reader = tokio::spawn(async move {
            while let Ok(Line::Text(l)) = proto::read_line_capped(&mut r, LINE_MAX).await {
                if let Ok(m) = proto::decode(&l) {
                    if inbox.send(m).await.is_err() {
                        return;
                    }
                }
            }
        });
        let mut c = ToolConn { worker, rtt: Duration::ZERO, version, via: None, release: None, update: None, relay_token: None, tx, rx, stderr, secrets: vec![], tail_cap: STDERR_TAIL, asked: 0,
            _child: child, tasks: vec![writer.abort_handle(), reader.abort_handle()] };
        let sent = Instant::now();
        c.send(Msg::Ping(1)).await?;
        while !matches!(c.recv().await?, Msg::Pong(1)) {}
        c.rtt = sent.elapsed();
        Ok(c)
    }

    async fn send(&self, m: Msg) -> Result<()> {
        self.tx.send(m).await.map_err(|_| self.closed())
    }

    async fn recv(&mut self) -> Result<Msg> {
        match self.rx.recv().await {
            Some(m) => Ok(m),
            None => Err(self.closed()),
        }
    }

    fn closed(&self) -> anyhow::Error {
        let said = render(&self.stderr.lock().unwrap(), self.tail_cap, &self.secrets);
        if said.is_empty() { anyhow!("worker {}: the connection closed", self.worker) }
        else { anyhow!("worker {}: the connection closed: {said}", self.worker) }
    }

    /// The worker's status for `args` (spec §7.3). The ask gets this connection's next id and
    /// the reply is the `capacity` echoing it; anything else meanwhile (an earlier ask's late
    /// answer, a stray error) is skipped. Ask one at a time: a worker refuses a second ask on
    /// a connection while it prepares the first ("status already in progress").
    pub async fn status(&mut self, args: &StatusArgs) -> Result<Capacity> {
        self.asked += 1;
        let id = self.asked;
        self.send(Msg::Status(serde_json::to_value(StatusArgs { id, ..args.clone() })?)).await?;
        loop {
            match self.recv().await? {
                Msg::Capacity(v) if v.get("id").and_then(Value::as_u64) == Some(id) => {
                    let c: Capacity = serde_json::from_value(v).map_err(|_| anyhow!("worker {}: a status reply it can't read", self.worker))?;
                    if !c.error.is_empty() {
                        bail!("worker {}: {}", self.worker, c.error);
                    }
                    return Ok(c);
                }
                // A daemon that predates `status` can't decode the ask; its error has no id.
                Msg::Error(e) if e.starts_with("rpc: unknown message") => {
                    bail!("update dat on {}: its daemon doesn't answer status (an older dat)", self.worker)
                }
                _ => {}
            }
        }
    }

    /// Op `op` on this connection, to its result; `on_event` sees each event. When an event
    /// is `{"context": "send"}`, `data` goes as chunks of the op.
    #[allow(dead_code)] // only tests call ops: setup builds over the owner's shell, not an op
    pub async fn call(&mut self, op: &str, args: Value, data: Option<Arc<Vec<u8>>>, on_event: impl FnMut(&Value)) -> Result<Value> {
        let id = crate::runner::random_key()?;
        self.call_as(&id, op, args, data, on_event).await
    }

    /// `call` under the caller's op `id` (`dat worker e2e-op`): an id the worker knows is followed, not started again.
    pub async fn call_as(&mut self, id: &str, op: &str, args: Value, data: Option<Arc<Vec<u8>>>, mut on_event: impl FnMut(&Value)) -> Result<Value> {
        let id = id.to_string();
        self.send(Msg::Start { id: id.clone(), op: op.into(), args }).await?;
        self.send(Msg::Follow { id: id.clone(), from_seq: 0 }).await?;
        let mut sender: Option<tokio::task::JoinHandle<()>> = None;
        let out = loop {
            match self.recv().await? {
                Msg::Started { id: i, status, .. } if i == id => {
                    if let Some(e) = status.strip_prefix("error: ") {
                        break Err(anyhow!("worker {}: {op}: {e}", self.worker));
                    }
                }
                Msg::Event { id: i, data: ev, .. } if i == id => {
                    if ev == json!({"context": "send"}) && sender.is_none() {
                        if let Some(d) = data.clone() {
                            let (tx, id) = (self.tx.clone(), id.clone());
                            sender = Some(tokio::spawn(async move {
                                let mut seq = 0;
                                for piece in d.chunks(CHUNK) {
                                    if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                                        return;
                                    }
                                    seq += 1;
                                }
                                let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                            }));
                        }
                    }
                    on_event(&ev);
                }
                Msg::Result { id: i, ok, err } if i == id => {
                    break match err {
                        Some(e) => Err(super::remote::remote_error(&self.worker, &e)),
                        None => Ok(ok.unwrap_or(Value::Null)),
                    };
                }
                _ => {}
            }
        };
        if let Some(s) = sender {
            s.abort();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::{self, socket_path};
    use crate::worker::testing::FakeExecutor;

    pub(crate) async fn unix(sock: &std::path::Path) -> ToolConn {
        let (r, w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
        ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap()
    }

    #[tokio::test]
    async fn a_tool_connection_measures_its_round_trip_and_asks() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = daemon::spawn(tmp.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let mut c = unix(&socket_path(tmp.path())).await;
        assert_eq!(c.worker, "w");
        assert!(c.rtt < Duration::from_secs(5));
        let cap = c.status(&StatusArgs::default()).await.unwrap();
        assert_eq!(cap.version, crate::worker::version());
        let reaped = c.call("reap", json!({"keep": ["K-1"]}), None, |_| {}).await.unwrap();
        assert!(reaped.to_string().contains("K-1"), "{reaped}");
        let e = c.call("nope", json!({}), None, |_| {}).await.unwrap_err().to_string();
        assert!(e.contains("unknown op nope"), "{e}");
    }

    /// A connection to a scripted worker: after the handshake and ping, it answers each
    /// `status` line with `answer(id)`'s lines.
    async fn scripted(answer: fn(u64) -> Vec<Msg>) -> ToolConn {
        use tokio::io::AsyncBufReadExt;
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (r, mut w) = tokio::io::split(theirs);
        tokio::spawn(async move {
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let replies = match proto::decode(&l).unwrap() {
                    Msg::Hello { .. } => vec![Msg::Ok(json!({"version": proto::VERSION, "worker": "w", "release": null}))],
                    Msg::Ping(n) => vec![Msg::Pong(n)],
                    Msg::Status(a) => answer(a["id"].as_u64().unwrap()),
                    _ => vec![],
                };
                for m in replies {
                    proto::write_msg(&mut w, &m).await.unwrap();
                }
            }
        });
        let (r, w) = tokio::io::split(ours);
        ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap()
    }

    #[tokio::test]
    async fn status_replies_are_matched_by_id() {
        // A stray error and an earlier ask's late answer come first: both are skipped.
        let mut c = scripted(|id| vec![Msg::Error("rpc: sequence gap".into()), Msg::Capacity(json!({"id": id + 100, "version": "old"})),
            Msg::Capacity(json!({"id": id, "version": "9.9.9"}))]).await;
        assert_eq!(c.status(&StatusArgs::default()).await.unwrap().version, "9.9.9");
        assert_eq!(c.status(&StatusArgs::default()).await.unwrap().version, "9.9.9", "the second ask has its own id");
        let mut c = scripted(|id| vec![Msg::Capacity(json!({"id": id, "error": "status: status already in progress on this connection"}))]).await;
        let e = c.status(&StatusArgs::default()).await.unwrap_err().to_string();
        assert_eq!(e, "worker w: status: status already in progress on this connection");
        let mut c = scripted(|_| vec![Msg::Error("rpc: unknown message: unknown variant `status`".into())]).await;
        let e = c.status(&StatusArgs::default()).await.unwrap_err().to_string();
        assert!(e.starts_with("update dat on w"), "{e}");
    }

    #[tokio::test]
    async fn a_timed_out_transport_leaves_no_process_behind() {
        let marker = format!("sleep 60.{}", std::process::id());
        let argv = ["sh".to_string(), "-c".into(), format!("{marker}; echo done")];
        let alive = || std::process::Command::new("pgrep").args(["-f", &marker]).output().unwrap().status.success();
        let hang = tokio::time::timeout(Duration::from_secs(1), ToolConn::open("w", &argv, "laptop")).await;
        assert!(hang.is_err());
        let until = Instant::now() + Duration::from_secs(3);
        while alive() && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(), "the transport's children die with it");
    }

    #[test]
    fn a_cut_tail_never_shows_part_of_a_secret() {
        let secrets = vec!["s3cret-token-value".to_string()];
        let cap = tail_cap(&secrets);
        // The buffer kept only the end: it starts inside a copy of the secret.
        let rest = "tail says s3cret-token-value";
        let full = format!("{}{}{rest}", &secrets[0][3..], "y".repeat(cap - (secrets[0].len() - 3) - rest.len()));
        let said = render(full.as_bytes(), cap, &secrets);
        assert!(!said.contains("token-value") && said.ends_with("tail says <redacted>"), "{said}");
        assert_eq!(render(b"plain ssh text\n", STDERR_TAIL, &[]), "plain ssh text");
    }

    #[tokio::test]
    async fn a_worker_that_never_answers_or_dies_is_an_error_not_a_hang() {
        let started = Instant::now();
        let hang = tokio::time::timeout(Duration::from_secs(1), ToolConn::open("w", &["sleep".into(), "30".into()], "laptop")).await;
        assert!(hang.is_err(), "the caller's timeout bounds it");
        let denied = ["sh", "-c", "echo 'Permission denied (publickey).' >&2; exit 255"].map(String::from);
        let e = ToolConn::open("w", &denied, "laptop").await.err().unwrap().to_string();
        assert!(e.contains("Permission denied (publickey)"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
