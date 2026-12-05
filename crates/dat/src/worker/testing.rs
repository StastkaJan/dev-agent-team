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
        mcp: None, peers: None,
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
    let gate = GateSpec { target: None, key: "K-1".into(), repo_name: "aym".into(), repo, wt: wt.into(), base_sha: None, managed: true, files, peers: vec![] };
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
            if let Some(why) = spec.input["fail_with"].as_str() {
                bail!("{why}");
            }
            // `hold`: runs until that path exists (a test ends the job when it wants).
            if let Some(p) = spec.input["hold"].as_str() {
                while !Path::new(p).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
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
                GitOp::IsClean => GitOut::Bool(true),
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

impl ScriptedExecutor {
    fn log_call(&self, line: &str) {
        use std::io::Write;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.0.root.join("calls.log"));
        let _ = log.and_then(|mut f| writeln!(f, "{line}"));
    }
}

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
        let peers: Vec<_> = spec.peers.iter().map(|p| p.repo_name.as_str()).collect();
        self.log_call(&format!("gate {kind:?} peers={}", peers.join(",")));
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

    fn prepare_peer_worktrees<'a>(&'a self, spec: &'a crate::executor::PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        self.0.prepare_peer_worktrees(spec)
    }

    /// No box runs here: the call is only recorded (`calls`).
    fn refresh_peer<'a>(&'a self, _spec: &'a GateSpec, repo: &'a str, sha: &'a str, _sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        self.log_call(&format!("refresh_peer {repo} {sha}"));
        Box::pin(async { Ok(()) })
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

    /// connector.sock: `via` (controller "test-laptop"), then `hello` as `client`.
    pub async fn via_as(sock: &Path, principal: &str, client: &str) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Via { principal: principal.into(), controller: "test-laptop".into() }).await;
        c.send(&Msg::Hello { version: proto::VERSION, client: client.into() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    pub async fn via(sock: &Path, principal: &str) -> Client {
        Self::via_as(sock, principal, "test").await
    }

    /// connector.sock: an `admin` first line; no reply is read.
    pub async fn admin(sock: &Path, req: Value) -> Client {
        let mut c = Self::connect(sock).await;
        c.send(&Msg::Admin(req)).await;
        c
    }

    pub async fn send(&mut self, m: &Msg) {
        proto::write_msg(&mut self.w, m).await.unwrap();
    }

    /// Raw bytes, for malformed input; the daemon may hang up before taking them all.
    pub async fn send_raw(&mut self, bytes: &[u8]) {
        let _ = self.w.write_all(bytes).await;
        let _ = self.w.flush().await;
    }

    /// The next message, or `None` once the daemon closed the connection. A reset is a close
    /// with our input unread; any other read error panics.
    pub async fn recv(&mut self) -> Option<Msg> {
        let line = match tokio::time::timeout(Duration::from_secs(20), self.lines.next_line()).await.expect("no message within 20 s") {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => None,
            r => r.unwrap(),
        };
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

/// target/debug/dat. Unit tests run from target/debug/deps/dat-<hash> (or deeper, in newer
/// cargo's build-dir layout); cargo builds the binary in target/debug because the package has
/// integration tests (crates/dat/tests/). The nearest ancestor holding a `dat` file.
pub(crate) fn test_dat_exe() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.ancestors().skip(1).map(|a| a.join("dat")).find(|d| d.is_file())
        .unwrap_or_else(|| panic!("no dat binary above {}: run `cargo test -p dat`, which builds it for crates/dat/tests", exe.display()))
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
printf '%s\n' "$*" >> "$d/docker.log"
if [ "$1" = ps ] && [ -e "$d/ps_out" ]; then cat "$d/ps_out"; fi
exit 0
"#;

/// A laptop root with this checkout's image contexts and stand-in dat-proxy and dat-mcp binaries.
pub fn laptop_with_images(root: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
    for f in ["box/Dockerfile", "egress/Dockerfile", "agent-base/Dockerfile", "agent-base/dat-box",
        "agent-playwright/Dockerfile", "agent-playwright/browser.mjs", "agent-playwright/browser.test.mjs", "proxy/prebuilt.Dockerfile", "mcp/prebuilt.Dockerfile"] {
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

/// The connector's tuning in tests: a 2 s handshake, a 50 ms daemon poll and relay backoff.
pub(crate) const FAST: crate::worker::connector::Tuning = crate::worker::connector::Tuning {
    handshake: Duration::from_secs(2),
    daemon_poll: Duration::from_millis(50),
    relay_ping: Duration::from_secs(30),
    relay_idle: Duration::from_secs(90),
    backoff_first: Duration::from_millis(50),
    backoff_max: Duration::from_millis(200),
    token_retry: Duration::from_millis(400),
    admission_retry: Duration::from_millis(300),
    token_fresh_retry: Duration::from_millis(100),
};

/// A worker with a daemon, a connector on 127.0.0.1:0 and, maybe, a relay of its own.
pub(crate) struct PairedWorker {
    pub root: tempfile::TempDir,
    pub daemon: crate::worker::daemon::Handle,
    /// The worker's (connector) key.
    pub key: dat_remote::noise::Keypair,
    pub direct: String,
    /// The relay's URL and the worker's room on it.
    pub relay: Option<(String, String)>,
    relay_task: Option<(std::net::SocketAddr, tokio::task::JoinHandle<()>)>,
    connector: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    ctx: Option<std::sync::Arc<crate::worker::connector::Ctx>>,
    /// The connector's updater (`None`: R1's connector, as a checkout's).
    update: Option<std::sync::Arc<crate::update::engine::Updater>>,
    /// The connector's hello judge (`None`: R1's answer).
    judge: Option<std::sync::Arc<crate::update::judge::Judge>>,
    /// A hosted relay's snapshot fetch from a `TestOrg` (`start_hosted`).
    hosted: Option<tokio::task::JoinHandle<()>>,
}

impl PairedWorker {
    /// Daemon, relay (when `relay`), connector on 127.0.0.1:0.
    pub async fn start(relay: bool) -> PairedWorker {
        PairedWorker::start_with(relay, |_| std::sync::Arc::new(FakeExecutor), "/nonexistent/dat".into()).await
    }

    /// `start`, with the daemon's executor made from the worker root by `exec` and `dat` as its
    /// `dat` binary (a real `LocalExecutor` for git: code sync, fetch-back).
    pub async fn start_with(relay: bool, exec: impl FnOnce(&Path) -> std::sync::Arc<dyn crate::executor::Executor>, dat: PathBuf) -> PairedWorker {
        let root = tempfile::tempdir().unwrap();
        let daemon = crate::worker::daemon::spawn(root.path(), "w", exec(root.path()), dat).await.unwrap();
        PairedWorker::assemble(root, daemon, relay, None, None).await
    }

    /// A connector on 127.0.0.1:0 with `update` and its hello judge, in `root` beside `daemon` (a test's gated
    /// daemon, up or halted), without a relay: the test set up `root`'s asset home and state.json first. Returns once
    /// the connector's loops are up, which with an updater is before the daemon answers.
    pub async fn start_updating(root: tempfile::TempDir, daemon: crate::worker::daemon::Handle,
                                update: std::sync::Arc<crate::update::engine::Updater>) -> PairedWorker {
        let judge = std::sync::Arc::new(crate::update::judge::Judge::of(&update));
        PairedWorker::assemble(root, daemon, false, Some(update), Some(judge)).await
    }

    /// A connector with `judge` and no updater (a checkout's), in `root` beside `daemon`, without a relay.
    pub async fn start_judged(root: tempfile::TempDir, daemon: crate::worker::daemon::Handle,
                              judge: std::sync::Arc<crate::update::judge::Judge>) -> PairedWorker {
        PairedWorker::assemble(root, daemon, false, None, Some(judge)).await
    }

    /// The connector stopped and started again on the same address with `update` (a new release's updater) and a
    /// judge of it, as the apply unit's restart of the connector unit does.
    pub async fn restart_updating(&mut self, update: std::sync::Arc<crate::update::engine::Updater>) {
        self.stop_connector().await;
        self.judge = Some(std::sync::Arc::new(crate::update::judge::Judge::of(&update)));
        self.update = Some(update);
        self.start_connector().await;
    }

    async fn assemble(root: tempfile::TempDir, daemon: crate::worker::daemon::Handle, relay: bool,
                      update: Option<std::sync::Arc<crate::update::engine::Updater>>,
                      judge: Option<std::sync::Arc<crate::update::judge::Judge>>) -> PairedWorker {
        use crate::worker::connector::{cli, files};
        let relay_task = if relay {
            let (addr, h) = run_relay(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
            cli::relay_init(root.path(), &format!("ws://{addr}"), false, None).unwrap();
            Some((addr, h))
        } else {
            None
        };
        let relay = files::relay(root.path()).unwrap().map(|c| (c.url.clone(), c.room().unwrap()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct = l.local_addr().unwrap().to_string();
        let profile = root.path().join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(&profile, format!("connector:\n  listen: [\"{direct}\"]\n")).unwrap();
        let key = dat_remote::noise::Keypair::load_or_create(&files::key_path(root.path())).unwrap();
        let mut w = PairedWorker { root, daemon, key, direct, relay, relay_task, connector: None, ctx: None, update, judge, hosted: None };
        w.spawn_connector(l, true).await;
        w
    }

    /// Daemon, a Tokens-mode relay fed by `org` every 100 ms (fail-open 600 s by `org.clock`, sweep 20 ms), a machine
    /// token for `machine-w` stored by `relay_init(…, Some(&token))`, and the connector; returns once the room is
    /// registered.
    pub async fn start_hosted(org: &dat_org::testing::TestOrg) -> (PairedWorker, dat_org::wire::Minted) {
        let root = tempfile::tempdir().unwrap();
        let state_dir = root.path().join("relay-state");
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&state_dir).unwrap();
        }
        let t = dat_relay::Tokens::with_timing(org.clock.clock(), Duration::from_secs(600), Duration::from_millis(20));
        let state_file = state_dir.join("admission.json");
        dat_relay::hosted::load_state(&t, &state_file).unwrap();
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let limits = dat_relay::Limits { admission: dat_relay::Admission::Tokens(t.clone()), ..Default::default() };
        let relay = tokio::spawn(async move {
            let _ = dat_relay::run(vec![l], limits).await;
        });
        let cfg = dat_relay::TokensConfig {
            admission_url: format!("{}{}", org.url, dat_org::wire::ADMISSION_PATH),
            key: org.relay_key.clone(),
            state_file,
            every: Duration::from_millis(100),
        };
        let hosted = tokio::spawn(dat_relay::run_tokens(t, cfg));
        let (mut w, minted) = PairedWorker::hosted_on(org, root, &format!("ws://{addr}"), true).await;
        w.relay_task = Some((addr, relay));
        w.hosted = Some(hosted);
        (w, minted)
    }

    /// A second hosted worker on `beside`'s relay, with its own machine token, without waiting for its room to
    /// register (a quota may refuse it).
    pub async fn start_hosted_beside(org: &dat_org::testing::TestOrg, beside: &PairedWorker) -> (PairedWorker, dat_org::wire::Minted) {
        let url = beside.relay.as_ref().expect("a hosted worker").0.clone();
        PairedWorker::hosted_on(org, tempfile::tempdir().unwrap(), &url, false).await
    }

    /// A daemon, relay.json for `url` with a new machine token of `org`, and the connector.
    async fn hosted_on(org: &dat_org::testing::TestOrg, root: tempfile::TempDir, url: &str, wait: bool) -> (PairedWorker, dat_org::wire::Minted) {
        use crate::worker::connector::{cli, files};
        let daemon = crate::worker::daemon::spawn(root.path(), "w", std::sync::Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let minted = org.mint_machine("w", None);
        cli::relay_init(root.path(), url, false, Some(&dat_org::wire::TokenFile::from(&minted))).unwrap();
        let relay = files::relay(root.path()).unwrap().map(|c| (c.url.clone(), c.room().unwrap()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct = l.local_addr().unwrap().to_string();
        let key = dat_remote::noise::Keypair::load_or_create(&files::key_path(root.path())).unwrap();
        let mut w = PairedWorker { root, daemon, key, direct, relay, relay_task: None, connector: None, ctx: None, update: None, judge: None,
                                   hosted: None };
        w.spawn_connector(l, wait).await;
        (w, minted)
    }

    /// `start_connector` without waiting for "connected".
    pub async fn spawn_without_waiting(&mut self) {
        let l = tokio::net::TcpListener::bind(&self.direct).await.unwrap();
        self.spawn_connector(l, false).await;
    }

    /// The connector's connector-state.json `relay` object, as last written.
    pub fn relay_state(&self) -> Option<Value> {
        let v: Value = serde_json::from_slice(&std::fs::read(self.state_file()).ok()?).ok()?;
        v.get("relay").cloned()
    }

    /// Admits `laptop` as a controller named `name` (writes controllers.json as pairing
    /// does) and has the running connector reload its controllers (`controllers_changed`).
    pub async fn admit(&self, laptop: &dat_remote::noise::Keypair, name: &str) {
        use crate::worker::connector::{ctl, files};
        files::controllers(&files::dir(self.root.path())).add(name, &laptop.public, crate::db::now()).unwrap();
        let told = tokio::time::timeout(Duration::from_secs(10), ctl::notify_changed(self.root.path())).await.expect("controllers_changed answered in 10 s");
        assert!(told.unwrap(), "the connector runs");
    }

    pub fn endpoints(&self, direct: bool, relay: bool) -> dat_remote::endpoint::Endpoints {
        dat_remote::endpoint::Endpoints {
            direct: direct.then(|| self.direct.clone()),
            relay: if relay { self.relay.clone() } else { None },
        }
    }

    /// `link::open_client` as `laptop`, pinning this worker's key, within 30 s.
    pub async fn open(&self, laptop: &dat_remote::noise::Keypair, eps: &dat_remote::endpoint::Endpoints) -> anyhow::Result<crate::worker::link::Opened> {
        self.open_with(laptop, eps, &crate::worker::link::Hello { proto: proto::VERSION, ..Default::default() }).await
    }

    /// `open` with this connector hello.
    pub async fn open_with(&self, laptop: &dat_remote::noise::Keypair, eps: &dat_remote::endpoint::Endpoints,
                           hello: &crate::worker::link::Hello) -> anyhow::Result<crate::worker::link::Opened> {
        let key: [u8; 32] = self.key.public.clone().try_into().unwrap();
        tokio::time::timeout(Duration::from_secs(30), crate::worker::link::open_client(eps, &key, laptop, hello))
            .await
            .map_err(|_| anyhow::anyhow!("open: no connection within 30 s"))?
    }

    /// The running connector's shared state.
    pub(crate) fn ctx(&self) -> &crate::worker::connector::Ctx {
        self.ctx.as_ref().expect("the connector runs")
    }

    /// The running connector's shared state, as its tasks hold it.
    pub(crate) fn ctx_arc(&self) -> std::sync::Arc<crate::worker::connector::Ctx> {
        self.ctx.clone().expect("the connector runs")
    }

    pub async fn stop_connector(&mut self) {
        self.ctx = None;
        if let Some(h) = self.connector.take() {
            h.abort();
            let _ = tokio::time::timeout(Duration::from_secs(5), h).await.expect("the connector stops");
            // Its tasks are aborted with it, but each goes only when next polled: until then
            // connector-ctl.sock still takes a connection, and resets it.
            let ctl = crate::worker::connector::files::ctl_path(self.root.path());
            tokio::time::timeout(Duration::from_secs(5), async {
                while tokio::net::UnixStream::connect(&ctl).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("connector-ctl.sock is closed within 5 s");
        }
    }

    /// A connector on the same address again, with the key file as it is now.
    pub async fn start_connector(&mut self) {
        use crate::worker::connector::files;
        self.key = dat_remote::noise::Keypair::load_or_create(&files::key_path(self.root.path())).unwrap();
        let l = tokio::net::TcpListener::bind(&self.direct).await.unwrap();
        self.spawn_connector(l, true).await;
    }

    /// A connector whose direct listener is on a new 127.0.0.1 port: the old direct address
    /// refuses connections from now on (`direct` keeps naming it).
    pub async fn start_connector_elsewhere(&mut self) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        self.spawn_connector(l, true).await;
    }

    /// The relay's address (none for a worker without one).
    pub fn relay_addr(&self) -> Option<std::net::SocketAddr> {
        self.relay_task.as_ref().map(|(a, _)| *a)
    }

    /// Aborts the relay and runs a new one on the same address; returns once the room is registered again.
    pub async fn restart_relay(&mut self) {
        let (addr, h) = self.relay_task.take().expect("a worker with a relay");
        h.abort();
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await.expect("the relay stops");
        let _ = std::fs::remove_file(self.state_file());
        self.relay_task = Some(run_relay(tokio::net::TcpListener::bind(addr).await.unwrap()));
        self.registered().await;
    }

    fn state_file(&self) -> PathBuf {
        crate::worker::connector::files::dir(self.root.path()).join("connector-state.json")
    }

    /// Starts the connector on `l`; with `wait` and a relay, returns once the room is registered.
    async fn spawn_connector(&mut self, l: tokio::net::TcpListener, wait: bool) {
        use crate::worker::connector::{serve_with, Listen};
        let _ = std::fs::remove_file(self.state_file());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (root, update, judge) = (self.root.path().to_path_buf(), self.update.clone(), self.judge.clone());
        self.connector = Some(tokio::spawn(async move { serve_with(&root, Listen::Bound(vec![l]), FAST, Some(tx), update, judge).await }));
        let ctx = tokio::time::timeout(Duration::from_secs(5), rx).await.expect("the connector starts within 5 s");
        self.ctx = Some(ctx.expect("the connector started"));
        if wait && self.relay.is_some() {
            self.registered().await;
        }
    }

    /// Waits (5 s) for the connector to write that the relay registered its room.
    async fn registered(&self) {
        let file = self.state_file();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| v["relay"]["event"].clone());
                if event == Some(json!("connected")) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the relay registers the room within 5 s");
    }
}

impl Drop for PairedWorker {
    fn drop(&mut self) {
        if let Some(h) = self.connector.take() {
            h.abort();
        }
        if let Some((_, h)) = self.relay_task.take() {
            h.abort();
        }
        if let Some(h) = self.hosted.take() {
            h.abort();
        }
    }
}

/// The owner's `dat worker pair` without a terminal: a `pair_wait` session and a fresh code;
/// the task answers each attempt with the next of `answers` (then no) and ends at the commit,
/// or after 30 s without a message.
pub(crate) async fn owner_confirms(root: &Path, replace: bool, answers: Vec<bool>)
    -> (crate::worker::paircode::WorkerCode, tokio::task::JoinHandle<Vec<crate::worker::connector::ctl::CtlMsg>>) {
    use crate::worker::connector::{cli, ctl::{self, CtlMsg}};
    let mut s = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(root, replace)).await.unwrap().unwrap();
    let opts = cli::PairOpts { replace, endpoints_only: false, direct: None, json: true };
    let code = cli::make_code(root, &opts, crate::db::now()).unwrap();
    let h = tokio::spawn(async move {
        let (mut seen, mut answers) = (vec![], answers.into_iter());
        while let Ok(Ok(Some(m))) = tokio::time::timeout(Duration::from_secs(30), s.next()).await {
            seen.push(m.clone());
            match m {
                CtlMsg::PairPending { attempt, .. } => s.confirm(attempt, answers.next().unwrap_or(false)).await.unwrap(),
                CtlMsg::Paired { .. } => break,
                _ => {}
            }
        }
        seen
    });
    (code, h)
}

/// A dat-relay on `l`, open to any room.
fn run_relay(l: tokio::net::TcpListener) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let addr = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = dat_relay::run(vec![l], dat_relay::Limits::default()).await;
    });
    (addr, h)
}

/// A daemon.sock in `root` that answers every hello `{"ok":{"version":<version>}}`, as a
/// running older (or newer) daemon does.
pub(crate) fn old_daemon(root: &Path, version: u32) -> tokio::task::JoinHandle<()> {
    let p = crate::worker::daemon::socket_path(root);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let l = tokio::net::UnixListener::bind(&p).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            let _ = proto::read_line_capped(&mut r, proto::LINE_MAX).await;
            let _ = proto::write_msg(&mut w, &Msg::Ok(json!({"version": version, "worker": "w"}))).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon that closes with the client's bytes unread resets the connection: that reads
    /// as the close it is, not a panic.
    #[tokio::test]
    async fn a_reset_reads_as_closed() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.sock");
        let l = tokio::net::UnixListener::bind(&p).unwrap();
        let mut c = Client::connect(&p).await;
        let (s, _) = l.accept().await.unwrap();
        c.send_raw(b"unread\n").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(s);
        assert_eq!(c.recv().await, None);
    }
}
