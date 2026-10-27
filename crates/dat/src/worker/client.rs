//! Short-lived connections for `dat worker status | check | setup` (spec §7.3, §9): one
//! transport process, a handshake, then questions in turn. Unlike `RemoteExecutor`, a
//! `ToolConn` keeps nothing on this machine (no pid file, seq files or pending cancels) and never
//! reconnects. Its caller bounds it with a timeout, and dropping it kills its transport.

use super::proto::{self, Line, Msg, LINE_MAX};
use super::status::{Capacity, StatusArgs};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::mpsc;

/// Bytes of the transport's stderr kept for an error (ssh says why it failed there).
const STDERR_TAIL: usize = 2048;
/// Bytes per shipped chunk, as `RemoteExecutor` ships `files:`.
#[allow(dead_code)] // used by `call`
const CHUNK: usize = 256 * 1024;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

pub struct ToolConn {
    /// The worker's own name, from the handshake.
    pub worker: String,
    /// One ping's round trip, right after the handshake.
    pub rtt: Duration,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    stderr: Arc<Mutex<Vec<u8>>>,
    /// The last status ask's id; replies are matched by it.
    asked: u64,
    _child: Option<tokio::process::Child>,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for ToolConn {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl ToolConn {
    /// Starts `argv`, the worker's transport, and shakes hands as `client`. Errors never quote
    /// `argv`: a `command:` may carry a token.
    pub async fn open(name: &str, argv: &[String], client: &str) -> Result<ToolConn> {
        let (prog, rest) = argv.split_first().context("empty worker command")?;
        let mut child = tokio::process::Command::new(prog).args(rest)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .kill_on_drop(true).spawn().with_context(|| format!("worker {name}: can't start its transport"))?;
        let r = child.stdout.take().context("transport stdout")?;
        let w = child.stdin.take().context("transport stdin")?;
        let mut err = child.stderr.take().context("transport stderr")?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let tail = {
            let s = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = s.lock().unwrap();
                    t.extend_from_slice(&buf[..n]);
                    let over = t.len().saturating_sub(STDERR_TAIL);
                    t.drain(..over);
                }
            })
        };
        match Self::over(name, Box::new(r), Box::new(w), client, Some(child), stderr.clone()).await {
            Ok(mut c) => {
                c.tasks.push(tail.abort_handle());
                Ok(c)
            }
            Err(e) => {
                // The transport is dead (its child dropped): its last words are in stderr.
                let _ = tokio::time::timeout(Duration::from_millis(500), tail).await;
                let said = String::from_utf8_lossy(&stderr.lock().unwrap()).trim().to_string();
                Err(if said.is_empty() { e } else { anyhow!("{e:#}: {said}") })
            }
        }
    }

    /// The handshake and a ping over any byte stream (in-process tests use the daemon socket).
    pub async fn over(name: &str, r: BoxRead, mut w: BoxWrite, client: &str, child: Option<tokio::process::Child>,
        stderr: Arc<Mutex<Vec<u8>>>) -> Result<ToolConn> {
        let mut r = BufReader::new(r);
        let closed = || format!("worker {name}: the connection closed during the handshake");
        proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: client.into() }).await.with_context(closed)?;
        let reply = match proto::read_line_capped(&mut r, LINE_MAX).await.with_context(closed)? {
            Line::Text(l) => l,
            Line::TooLong => bail!("worker {name}: its handshake reply is longer than {LINE_MAX} bytes"),
            Line::Eof => bail!(closed()),
        };
        let worker = proto::check_hello_reply(name, &proto::decode(&reply)?)?;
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
        let mut c = ToolConn { worker, rtt: Duration::ZERO, tx, rx, stderr, asked: 0, _child: child,
            tasks: vec![writer.abort_handle(), reader.abort_handle()] };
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
        let said = String::from_utf8_lossy(&self.stderr.lock().unwrap()).trim().to_string();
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
    #[allow(dead_code)] // `dat worker setup` (Task 5) ships its build contexts with it
    pub async fn call(&mut self, op: &str, args: Value, data: Option<Arc<Vec<u8>>>, mut on_event: impl FnMut(&Value)) -> Result<Value> {
        let id = crate::runner::random_key()?;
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
        assert_eq!(cap.version, env!("CARGO_PKG_VERSION"));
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
                    Msg::Hello { .. } => vec![Msg::Ok(json!({"version": proto::VERSION, "worker": "w"}))],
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
