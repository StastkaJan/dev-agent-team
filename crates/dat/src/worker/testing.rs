//! Test doubles for the worker code: an executor that needs no Docker or Claude, and a raw
//! protocol client.

use crate::config::{Agent, Workspace};
use crate::executor::{BoxFut, Executor, FetchSpec, GateKind, GateSpec, GitOp, GitOut, JobSpec, LineSink, Reaped, ShippedFile, SyncSpec, WorktreeSpec};
use crate::gates::GateResult;
use crate::runner::Outcome;
use crate::worker::proto::{self, Msg};
use anyhow::bail;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

/// `FakeExecutor`'s `Diff` from this base returns 5 MiB, over the RPC line cap.
pub(crate) const BIG_DIFF_BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub(crate) fn agent() -> Agent {
    Agent {
        subagents: false, role: "lead".into(), image: "dat/agent-base".into(), model: "haiku".into(),
        prompt: "p.md".into(), tools: vec![], workspace: Workspace { mode: "none".into(), ..Default::default() },
        egress: vec![], timeout_secs: 60, max_turns: 5, output_schema: "s.json".into(),
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    }
}

/// A job for `FakeExecutor`: prints `lines`, `gap_ms` apart, then returns `{"status":"done"}`.
/// With `input.print_env = true` it first prints its token, as a careless agent would.
pub(crate) fn fake_job(lines: &[&str], gap_ms: u64) -> JobSpec {
    JobSpec {
        id: "job-1".into(), agent: agent(), prompt: "p".into(), schema: "{}".into(),
        input: json!({"lines": lines, "gap_ms": gap_ms, "output": {"status": "done"}}), input_blob: None, worktree: None,
        token: ("CLAUDE_CODE_OAUTH_TOKEN".into(), "sekrit-token".into()), proxy_key: "k".into(), refs: vec![], ref_names: vec![], shell: None, worker_mcp: None,
        mcp: None,
    }
}

/// A `fake_job` with a box shell on worktree `wt` (key K-1) of an `agent_shell` repo, whose
/// `files:` the laptop resolved to `files`: a role the shell is for (Bash, egress, a workspace).
pub(crate) fn shell_job(wt: &Path, files: Vec<ShippedFile>) -> JobSpec {
    let mut job = fake_job(&["x"], 0);
    job.agent.tools = vec!["Bash".into()];
    job.agent.egress = vec!["registry.npmjs.org".into()];
    job.agent.workspace = Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] };
    job.worktree = Some(wt.into());
    let stack = if files.is_empty() { "{compose: c.yml, service: app, agent_shell: true}" }
        else { "{compose: c.yml, service: app, agent_shell: true, files: [.env.local]}" };
    let repo: crate::profile::Repo = serde_yaml::from_str(&format!("vcs: local\nstack: {stack}")).unwrap();
    let gate = GateSpec { key: "K-1".into(), repo_name: "aym".into(), repo, wt: wt.into(), base_sha: None, managed: true, files };
    job.shell = Some(crate::boxshell::ShellSpec { gate, readonly: vec!["tests".into()], whole_ro: false, writable: vec![] });
    job
}

/// Agent jobs from `fake_job` inputs (a job with a shell reports one `box_exec`; with
/// `input.staged_probe` its output's `staged` says whether that path existed when it started), a gate that reports one box event, canned git, and a
/// reap that echoes its `keep`.
pub(crate) struct FakeExecutor;

impl Executor for FakeExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { bail!("fake executor: no code sync") })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { bail!("fake executor: no fetch-back") })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { Ok(PathBuf::from("/fake/worktrees").join(&spec.key)) })
    }

    fn restart<'a>(&'a self, _wt: &'a Path, _branch: &'a str, _base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn forget<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            let staged = spec.input["staged_probe"].as_str().map(|p| Path::new(p).exists());
            if spec.shell.is_some() {
                sink("box_exec", json!({"job": spec.id, "command": "echo ok", "exit": 0}));
            }
            if spec.input["print_env"] == true {
                let env = format!("{}={}", spec.token.0, spec.token.1);
                on_line(&env, &dat_core::stream::parse_line(&env));
            }
            if spec.input["panic_with_token"] == true {
                panic!("agent panicked holding {}", spec.token.1);
            }
            if spec.input["fail_with_token"] == true {
                bail!("agent died holding {}", spec.token.1);
            }
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for line in spec.input["lines"].as_array().cloned().unwrap_or_default() {
                let line = line.as_str().unwrap_or_default().to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            let replies = match spec.input["mcp_socket"].as_str() {
                Some(s) => mcp_calls(Path::new(s), &spec).await,
                None => vec![],
            };
            let key = spec.mcp.as_ref().map(|m| m.key.clone()).unwrap_or_default();
            if spec.input["echo_mcp_key"] == true {
                let line = format!("my key is {key}");
                on_line(&line, &dat_core::stream::parse_line(&line));
                sink("box_exec", json!({"job": spec.id, "command": format!("curl -H 'Bearer {key}' -u {}", spec.token.1), "exit": 0}));
            }
            let mut output = spec.input["output"].clone();
            if spec.mcp.is_some() {
                output["mcp_replies"] = json!(replies);
                output["mcp_endpoint"] = json!(spec.mcp.as_ref().and_then(|m| m.endpoint.clone()));
            }
            if spec.input["echo_mcp_key"] == true {
                output["key"] = json!(key);
            }
            if let Some(p) = spec.input["pad"].as_str() {
                output["pad_len"] = json!(p.len());
            }
            if spec.input["echo_token"] == true {
                output["note"] = json!(format!("my token is {}", spec.token.1));
                output["nested"] = json!([{"t": spec.token.1.clone()}]);
            }
            if spec.input["echo_refs"] == true {
                output["refs"] = json!(spec.refs);
            }
            if let Some(s) = staged {
                output["staged"] = json!(s);
            }
            Ok(Outcome { output: Some(output), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, _op: &'a str, _job: &'a str, _on_line: LineSink<'a>, _sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async { bail!("fake executor: nothing to resume") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Its result's `output` is the repo `source` it was given.
    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            sink("box_up", json!({"waited_secs": 0}));
            let output = spec.repo.source.clone().unwrap_or_default();
            Ok(vec![GateResult { name: format!("{kind:?}").to_lowercase(), ok: true, output }])
        })
    }

    fn git<'a>(&'a self, _wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            Ok(match op {
                GitOp::Head => GitOut::Text("f00d".into()),
                GitOp::Diff { base, .. } if base == BIG_DIFF_BASE => GitOut::Text("x".repeat(5 << 20)),
                GitOp::Diff { .. } => GitOut::Text("diff".into()),
                GitOp::Rebase { .. } | GitOp::PutBack { .. } => GitOut::Text(String::new()),
                GitOp::SnapshotTree => GitOut::Text("7ree".into()),
                GitOp::ChangedFiles { .. } => GitOut::Files(vec!["a.txt".into()]),
                GitOp::CommitAll { .. } => GitOut::Commit(Some("c0ffee".into())),
                GitOp::ResetTo { .. } | GitOp::Squash { .. } => GitOut::Done,
            })
        })
    }

    fn sweep<'a>(&'a self, _key: &'a str, _sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn teardown<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { Ok(Reaped { removed: keep, failed: vec![] }) })
    }
}

/// `mcp::Gateway` without Docker: every server healthy, one fixed prefetch result.
pub(crate) struct FakeGateway {
    prefetch: Value,
    seen: Mutex<Vec<(String, String, String)>>,
}

impl FakeGateway {
    pub fn new(prefetch: Value) -> FakeGateway {
        FakeGateway { prefetch, seen: Mutex::new(vec![]) }
    }

    pub fn prefetches(&self) -> Vec<(String, String, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl crate::mcp::Gateway for FakeGateway {
    fn ready<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, need: &'a [&'a String])
        -> BoxFut<'a, std::collections::BTreeMap<String, String>> {
        Box::pin(async move { Ok(need.iter().map(|s| ((*s).clone(), "ok".to_string())).collect()) })
    }

    fn prefetch<'a>(&'a self, _: &'a Path, _: &'a dat_core::mcp::GatewayConfig, set: &'a str, job: &'a str, role: &'a str)
        -> BoxFut<'a, Value> {
        self.seen.lock().unwrap().push((set.into(), job.into(), role.into()));
        Box::pin(async move { Ok(self.prefetch.clone()) })
    }
}

/// The real `LocalExecutor` for git and gates, but agent jobs that write `agent.txt` (holding
/// the job id) and print `input.script_lines` lines `input.gap_ms` apart instead of starting
/// Claude: the issue track can run on an in-process worker.
pub(crate) struct ScriptedExecutor(pub crate::executor::LocalExecutor);

/// A file in the worker root that makes `ScriptedExecutor`'s next prepare lose the worker.
pub(crate) const LOSE_PREPARE: &str = "lose-prepare";

/// A file in the worker root that makes `ScriptedExecutor`'s reviewers report one `major`
/// finding and its verifier keep it.
pub(crate) const SCRIPTED_FINDINGS: &str = "scripted-findings";

impl Executor for ScriptedExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        self.0.sync_code(spec)
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        self.0.fetch_commits(spec)
    }

    /// With `LOSE_PREPARE` in the worker root, the worker is lost mid-prepare: its socket is
    /// moved to `hidden.sock` and the call never answers.
    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move {
            let gate = self.0.root.join(LOSE_PREPARE);
            if gate.exists() {
                std::fs::remove_file(&gate)?;
                std::fs::rename(super::daemon::socket_path(&self.0.root), self.0.root.join("hidden.sock"))?;
                std::future::pending::<()>().await;
            }
            self.0.prepare_worktree(spec).await
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        self.0.restart(wt, branch, base)
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.forget(key)
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, _sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            crate::runner::job_dir(&self.0.root, &spec.id, &spec.input)?;
            // Only a role that writes leaves agent.txt: a reviewer's checkout stays clean.
            if let (Some(wt), true) = (&spec.worktree, spec.agent.workspace.mode == "rw") {
                std::fs::write(wt.join("agent.txt"), &spec.id)?;
            }
            let role = spec.agent.role.as_str();
            if matches!(role, "code_reviewer" | "gap_hunter") {
                // Opens every changed file, as `files_read` counts them, so rounds stop at `min_rounds`.
                for f in spec.input["changed_files"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    let line = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read",
                        "input": {"file_path": format!("/work/{f}")}}]}}).to_string();
                    on_line(&line, &dat_core::stream::parse_line(&line));
                }
            }
            let finds = self.0.root.join(SCRIPTED_FINDINGS).exists();
            let mut output = match role {
                "code_reviewer" | "gap_hunter" if finds => json!({"status": "done", "summary": "scripted", "payload": {"findings": [
                    {"claim": "f can overflow", "file": "f", "line": 1, "severity": "major", "evidence": "e", "suggestion": "s"}]}}),
                "verifier" if finds => json!({"status": "done", "summary": "scripted", "payload": {
                    "real": true, "relevant": true, "severity": "major", "comment": "f can overflow", "reason": "checked"}}),
                _ => json!({"status": "done", "summary": "scripted"}),
            };
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for i in 0..spec.input["script_lines"].as_u64().unwrap_or(1) {
                let line = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": format!("step {i}")}]}}).to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            let replies = mcp_calls(&super::mcp_fwd::socket_path(&self.0.root), &spec).await;
            if !replies.is_empty() {
                output["mcp_replies"] = json!(replies);
            }
            Ok(Outcome { output: Some(output), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        self.0.resume_job(op, job, on_line, sink)
    }

    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        self.0.cancel(op)
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        self.0.gate(spec, kind, sink)
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        self.0.git(wt, op)
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        self.0.sweep(key, sink)
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.teardown(key)
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        self.0.reap(keep)
    }
}

/// Speaks the protocol line by line, for daemon tests.
pub(crate) struct Client {
    lines: Lines<BufReader<OwnedReadHalf>>,
    w: OwnedWriteHalf,
}

impl Client {
    pub async fn connect(sock: &Path) -> Client {
        let (r, w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
        Client { lines: BufReader::new(r).lines(), w }
    }

    pub async fn hello_as(sock: &Path, client: &str) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Hello { version: proto::VERSION, client: client.into() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    pub async fn hello(sock: &Path) -> Client {
        Self::hello_as(sock, "test").await
    }

    pub async fn send(&mut self, m: &Msg) {
        proto::write_msg(&mut self.w, m).await.unwrap();
    }

    /// Raw bytes, for malformed input; the daemon may hang up before taking them all.
    pub async fn send_raw(&mut self, bytes: &[u8]) {
        let _ = self.w.write_all(bytes).await;
        let _ = self.w.flush().await;
    }

    /// The next message, or `None` once the daemon closed the connection.
    pub async fn recv(&mut self) -> Option<Msg> {
        let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line()).await.expect("no message within 20 s").unwrap();
        line.map(|l| proto::decode(&l).unwrap())
    }

    /// Events of `id` until its result.
    pub async fn follow_to_end(&mut self, id: &str) -> (Vec<(u64, Value)>, Result<Value, String>) {
        let mut events = vec![];
        loop {
            match self.recv().await {
                Some(Msg::Event { id: e, seq, data }) if e == id => events.push((seq, data)),
                Some(Msg::Result { id: r, ok, err }) if r == id => {
                    return (events, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or(Value::Null)) });
                }
                Some(_) => {}
                None => panic!("connection closed before the result of {id}"),
            }
        }
    }

    /// Starts `op` as `id` and follows it to its result.
    pub async fn run(&mut self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.send(&Msg::Start { id: id.into(), op: op.into(), args }).await;
        self.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        self.follow_to_end(id).await.1
    }
}

/// One forwarder request on `sock`, as `dat-mcp forward` makes it.
pub(crate) async fn fwd_call(sock: &Path, key: &str, server: &str, body: &Value) -> dat_core::mcp::FwdReply {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let req = dat_core::mcp::FwdRequest { server: server.into(),
        headers: vec![("authorization".into(), format!("Bearer {key}")), ("content-type".into(), "application/json".into())],
        body: B64.encode(body.to_string()) };
    crate::worker::mcp_fwd::ask(sock, &req).await.unwrap()
}

/// What `FakeHttp` answers each request with.
#[derive(Clone, Copy)]
pub(crate) enum HttpMode {
    /// `{"jsonrpc":"2.0","id":<the request's>,"result":{"echo":<request body length>}}`
    Echo,
    /// A result padded to this many bytes.
    Big(usize),
    /// Reads the request, never answers.
    Hang,
    /// An MCP server with this many tools: answers `initialize` and `tools/list`.
    Tools(usize),
}

/// One request `FakeHttp` read.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// A fake gateway agent listener: a tiny HTTP/1.1 server on `127.0.0.1:0`.
pub(crate) struct FakeHttp {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeHttp {
    pub async fn start(mode: HttpMode) -> FakeHttp {
        use tokio::io::AsyncReadExt;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = l.accept().await else { return };
                let s = s.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut r = tokio::io::BufReader::new(r);
                    let mut first = String::new();
                    r.read_line(&mut first).await.unwrap();
                    let path = first.split(' ').nth(1).unwrap_or_default().to_string();
                    let mut headers = vec![];
                    loop {
                        let mut h = String::new();
                        r.read_line(&mut h).await.unwrap();
                        let h = h.trim_end();
                        if h.is_empty() {
                            break;
                        }
                        let (n, v) = h.split_once(':').unwrap();
                        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                    let len: usize = headers.iter().find(|(n, _)| n == "content-length").map_or(0, |(_, v)| v.parse().unwrap());
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).await.unwrap();
                    let id = serde_json::from_slice::<Value>(&body).map(|v| v["id"].clone()).unwrap_or(Value::Null);
                    s.lock().unwrap().push(Seen { path, headers, body: body.clone() });
                    let out = match mode {
                        HttpMode::Hang => return std::future::pending::<()>().await,
                        HttpMode::Echo => json!({"jsonrpc": "2.0", "id": id, "result": {"echo": body.len()}}).to_string(),
                        HttpMode::Big(n) => json!({"jsonrpc": "2.0", "id": id, "result": {"pad": "y".repeat(n)}}).to_string(),
                        HttpMode::Tools(n) => {
                            let method = serde_json::from_slice::<Value>(&body).map(|v| v["method"].clone()).unwrap_or(Value::Null);
                            let result = match method.as_str() {
                                Some("initialize") => json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fake", "version": "0"}}),
                                Some("tools/list") => json!({"tools": (0..n).map(|i| json!({"name": format!("t{i}"), "inputSchema": {"type": "object"}}))
                                    .collect::<Vec<_>>()}),
                                _ => json!({}),
                            };
                            json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
                        }
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: no\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len());
                    let _ = w.write_all(head.as_bytes()).await;
                    let _ = w.write_all(out.as_bytes()).await;
                });
            }
        });
        FakeHttp { url, seen }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

/// Runs the MCP calls a test job's input asks for (`mcp_calls`: `{server, body, after_ms?}`;
/// `mcp_parallel` for all at once) through the forwarder socket `sock` with the job's key, and
/// returns each reply body.
pub(crate) async fn mcp_calls(sock: &Path, spec: &JobSpec) -> Vec<Value> {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let Some(m) = spec.mcp.as_ref() else { return vec![] };
    let calls: Vec<Value> = spec.input["mcp_calls"].as_array().cloned().unwrap_or_default();
    let one = |c: Value| {
        let (sock, key) = (sock.to_path_buf(), m.key.clone());
        async move {
            if let Some(ms) = c["after_ms"].as_u64() {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let r = fwd_call(&sock, &key, c["server"].as_str().unwrap_or("loki"), &c["body"]).await;
            serde_json::from_slice(&B64.decode(&r.body).unwrap_or_default()).unwrap_or(Value::Null)
        }
    };
    if spec.input["mcp_parallel"] == true {
        // All in flight together; results in input order.
        let handles: Vec<_> = calls.into_iter().map(|c| tokio::spawn(one(c))).collect();
        let mut out = vec![];
        for h in handles {
            out.push(h.await.unwrap_or(Value::Null));
        }
        out
    } else {
        let mut out = vec![];
        for c in calls {
            out.push(one(c).await);
        }
        out
    }
}

/// Every file below `dir`, for tests that grep what a root holds.
pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() { out.extend(files_under(&p)); } else { out.push(p); }
    }
    out
}

/// target/debug/dat. Unit tests run from target/debug/deps/dat-<hash>; cargo builds the binary
/// beside it because the package has integration tests (crates/dat/tests/).
pub(crate) fn test_dat_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dat = exe.parent().and_then(Path::parent).unwrap().join("dat");
    assert!(dat.is_file(), "{} is missing: run `cargo test -p dat`, which builds it for crates/dat/tests", dat.display());
    dat
}

/// Kills the `dat worker daemon` of a root when dropped.
pub(crate) struct StopDaemon(pub PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("data/worker/daemon.pid")) {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
    }
}

/// A `docker` in `dir` that logs its arguments to `dir/docker.log`, prints `dir/ps_out` for
/// `ps` and does nothing else. Returns a `PATH` with it first, for the `dat` processes a test
/// starts: they must never touch the host's Docker.
pub(crate) fn fake_docker_path(dir: &Path) -> String {
    write_script(&dir.join("docker"), FAKE_DOCKER);
    let _ = std::fs::remove_file(dir.join("docker.log"));
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())
}

/// An executable shell script at `path`, run once (with `noop`) so it is known to exec: a
/// parallel test forking right now holds it open for writing until it execs (ETXTBSY).
pub(crate) fn write_script(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        // Null stdio: a script that doesn't know `noop` must not wait on the test's stdin.
        let probe = std::process::Command::new(path).arg("noop")
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
        match probe {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            r => {
                r.unwrap();
                break;
            }
        }
    }
}

/// `git -C dir args…`; panics on failure.
pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository on `master` with `n` commits; returns HEAD.
pub(crate) fn repo_with_commits(dir: &Path, n: usize) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["config", "user.email", "t@example.invalid"]);
    git(dir, &["config", "user.name", "t"]);
    for i in 0..n {
        std::fs::write(dir.join("f"), i.to_string()).unwrap();
        git(dir, &["add", "f"]);
        git(dir, &["commit", "-qm", &format!("c{i}")]);
    }
    git(dir, &["rev-parse", "HEAD"])
}

const FAKE_DOCKER: &str = r#"#!/bin/sh
[ "$1" = noop ] && exit 0
d=$(dirname "$0")
echo "$*" >> "$d/docker.log"
if [ "$1" = ps ] && [ -e "$d/ps_out" ]; then cat "$d/ps_out"; fi
exit 0
"#;

/// A laptop root with this checkout's image contexts and stand-in dat-proxy and dat-mcp binaries.
pub fn laptop_with_images(root: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
    for f in ["box/Dockerfile", "egress/Dockerfile", "agent-base/Dockerfile", "agent-base/dat-box",
        "agent-playwright/Dockerfile", "proxy/prebuilt.Dockerfile", "mcp/prebuilt.Dockerfile"] {
        let to = root.join("images").join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(src.join(f), &to).unwrap();
    }
    std::fs::write(root.join("images/proxy/dat-proxy"), b"proxy").unwrap();
    std::fs::write(root.join("images/mcp/dat-mcp"), b"mcp").unwrap();
}

/// A fake `docker` in `dir` for a daemon's status: Docker 28 whose images are the lines
/// `<image> <label>` of `dir/labels` (`set_labels`); every other call answers nothing.
pub fn labelled_docker(dir: &Path) -> std::path::PathBuf {
    let docker = dir.join("docker");
    write_script(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\ntouch \"$d/labels\"\ncase \"$1\" in\n\
        version) echo 28.0.0;;\n\
        images) cut -d' ' -f1 \"$d/labels\" | sed 's/$/:latest/';;\n\
        image) shift 4; for i in \"$@\"; do grep \"^$i \" \"$d/labels\" | cut -d' ' -f2; done;;\n\
        esac\nexit 0\n");
    docker
}

/// The images `labelled_docker` in `dir` reports, with their `dat.setup` labels.
pub fn set_labels(dir: &Path, labels: &std::collections::BTreeMap<String, String>) {
    let lines: String = labels.iter().map(|(i, l)| format!("{i} {l}\n")).collect();
    std::fs::write(dir.join("labels"), lines).unwrap();
}
