//! A LAN worker's side of live MCP calls (run host spec §6.2). An agent posts to the forwarder
//! container, which hands each request, as one line, to this daemon over `data/worker/mcp/fwd.sock`.
//! The daemon resolves the bearer key to exactly one route and sends `McpCall` on that route's
//! laptop connection only.
//!
//! - **A route** belongs to an agent op. It is added before the job's container starts and
//!   removed when the job ends.
//! - **Its connection** is the session that started the op, or the last one of the same laptop
//!   that followed it.
//! - **Without one**, calls fail at once ("not made"). A connection lost after the call left
//!   gives "outcome unknown". Nothing is resent. Nothing is kept beyond a large body's blob:
//!   a body over 1 MiB is stored as a blob in `data/worker/blobs`, taken once by the laptop, and
//!   an unmatched reply's blob is deleted at once. Any other leftover goes with the hourly sweep.

use super::daemon::{Daemon, Session};
use super::proto::{self, BlobRef, McpCall, McpReply, Msg};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use dat_core::mcp::{self as m, FwdReply, FwdRequest};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::AbortHandle;

/// Requests in flight per job (spec §6.2); the laptop holds the same limit per op.
pub const IN_FLIGHT: usize = 4;
/// The longest wait for the laptop's answer: above its own deadline (a server's
/// `timeout_secs` < 60, plus 30 s).
pub const REPLY_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 10 } else { 95 });
/// A forwarder connection must send its request within this long.
const REQUEST_WAIT: Duration = Duration::from_secs(10);

pub fn dir(root: &Path) -> PathBuf {
    root.join("data/worker/mcp")
}

pub fn socket_path(root: &Path) -> PathBuf {
    dir(root).join(m::FWD_SOCKET)
}

/// The laptop's `WorkerMcp`, made fit to use here: a real key and at most 32 distinct server
/// names. `endpoint` is ignored; the daemon sets it.
pub fn check_worker_mcp(w: &crate::executor::WorkerMcp) -> Result<()> {
    ensure!(m::valid_key(&w.key) && w.key.len() >= 16, "worker_mcp: bad key");
    ensure!(!w.servers.is_empty() && w.servers.len() <= 32, "worker_mcp: 1 to 32 servers");
    let mut seen = std::collections::BTreeSet::new();
    for s in &w.servers {
        ensure!(m::valid_key(s) && seen.insert(s), "worker_mcp: bad or repeated server name");
    }
    Ok(())
}

/// This root's forwarder container, `dat-mcp-fwd-<root id>`: never the gateway's `dat-mcp`,
/// since a loopback worker and the laptop share one Docker.
pub fn forwarder_name(root: &Path) -> Result<String> {
    Ok(format!("dat-mcp-fwd-{}", crate::runner::root_id(root)?))
}

/// `docker run` arguments of the forwarder. It runs as the daemon's `uid_gid`, so it may use the
/// daemon's socket (0600, in a 0700 dir) with no permission opened to anyone else.
pub fn forwarder_args(root: &Path, name: &str, uid_gid: &str, image_id: &str) -> Vec<String> {
    let mut a: Vec<String> = ["run", "-d", "--name", name, "--restart", "unless-stopped", "--read-only", "--cap-drop", "ALL",
        "--security-opt", "no-new-privileges", "--memory", "128m", "--cpus", "0.5", "--user", uid_gid,
        "--network", crate::runner::NETWORK, "--network-alias", name,
        "--label", "dat.mcp.mode=forward"].map(String::from).to_vec();
    a.extend(["--label".to_string(), format!("dat.mcp.image={image_id}")]);
    a.extend(crate::runner::root_labels(root));
    a.extend(["-v".to_string(), format!("{}:/mcp:ro", dir(root).display())]);
    a.extend(["dat/mcp", "forward", "--socket", "/mcp/fwd.sock", "--listen", "0.0.0.0:8080"].map(String::from));
    a
}

/// The worker's forwarder runs `dat/mcp` as built here; its endpoint. A forwarder of an older
/// image is replaced only while no route is `live`: replacing it would break those jobs' calls
/// (spec §6.2). Blocking: run it off the runtime.
pub fn ensure_forwarder(docker: &str, root: &Path, live: bool) -> Result<String> {
    crate::runner::ensure_network(root)?;
    ensure_forwarder_with(docker, root, live)
}

fn ensure_forwarder_with(docker: &str, root: &Path, live: bool) -> Result<String> {
    let run = |args: &[&str]| std::process::Command::new(docker).args(args).output();
    let name = forwarder_name(root)?;
    let image = String::from_utf8(run(&["image", "inspect", "-f", "{{.Id}}", "dat/mcp"])?.stdout)?.trim().to_string();
    ensure!(!image.is_empty(), "image dat/mcp missing on this worker: `dat worker setup` builds it");
    let seen = run(&["inspect", "-f", "{{index .Config.Labels \"dat.mcp.image\"}}|{{.State.Running}}", &name])?;
    let text = String::from_utf8_lossy(&seen.stdout).trim().to_string();
    let (have, running) = text.split_once('|').unwrap_or(("", "false"));
    let mut exists = seen.status.success();
    if exists && have != image && !live {
        run(&["rm", "-f", &name])?;
        exists = false;
    }
    if !exists {
        let uid_gid = format!("{}:{}", crate::runner::id("-u")?, crate::runner::id("-g")?);
        let out = std::process::Command::new(docker).args(forwarder_args(root, &name, &uid_gid, &image)).output()?;
        let err = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success() || err.contains("is already in use"), "starting {name}: {err}");
    } else if running != "true" {
        ensure!(run(&["start", &name])?.status.success(), "starting {name}");
    }
    // A recreated dat-agents network drops it; `already exists` is the usual answer.
    let out = run(&["network", "connect", "--alias", &name, crate::runner::NETWORK, &name])?;
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success() || err.contains("already exists"), "connecting {name} to {}: {err}", crate::runner::NETWORK);
    Ok(format!("http://{name}:8080"))
}

struct Route {
    op: String,
    client: String,
    servers: Vec<String>,
    /// (session id, its queue): `None` while its laptop is away.
    session: Mutex<Option<(u64, mpsc::Sender<Msg>)>>,
    slots: Arc<Semaphore>,
}

struct Pending {
    session: u64,
    tx: oneshot::Sender<McpReply>,
}

/// An MCP op's laptop connection, from its Start until it ends, whether or not its route
/// exists yet: a reconnect while the job waits (for its worktree's turn, the forwarder) is
/// what its route starts with.
struct Follower {
    client: String,
    session: Option<(u64, mpsc::Sender<Msg>)>,
}

#[derive(Default)]
pub struct Routes {
    /// Op id → its laptop connection. Taken before `by_key`, never after.
    followers: Mutex<HashMap<String, Follower>>,
    by_key: Mutex<HashMap<String, Arc<Route>>>,
    /// Request id → the waiting call. A session's end drops its entries: their calls hear at once.
    pending: Mutex<HashMap<String, Pending>>,
    /// One `ensure_forwarder` at a time, held until its route is added: two MCP jobs starting
    /// together don't race `docker run`, and neither replaces the forwarder under the other.
    pub forwarder: tokio::sync::Mutex<()>,
}

/// Removes its route when the job ends, however it ends.
pub struct RouteGuard<'a> {
    routes: &'a Routes,
    key: String,
}

impl Drop for RouteGuard<'_> {
    fn drop(&mut self) {
        self.routes.by_key.lock().unwrap().remove(&self.key);
    }
}

/// Forgets its op's laptop connection when the op ends, however it ends.
pub struct FollowerGuard {
    routes: Arc<Routes>,
    op: String,
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        self.routes.followers.lock().unwrap().remove(&self.op);
    }
}

fn reply(request: &[u8], code: i64, text: &str) -> FwdReply {
    FwdReply { status: 200, headers: vec![("content-type".into(), "application/json".into())], body: B64.encode(m::rpc_error(request, code, text)) }
}

/// `answer` (base64), a JSON-RPC error with a null id, given `request`'s id; anything else as is.
fn with_request_id(answer: String, request: &[u8]) -> String {
    let Some(mut v) = B64.decode(&answer).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return answer };
    if v.get("error").is_none() || !v.get("id").is_some_and(|i| i.is_null()) {
        return answer;
    }
    let Some(id) = serde_json::from_slice::<serde_json::Value>(request).ok().and_then(|r| r.get("id").cloned()) else { return answer };
    v["id"] = id;
    B64.encode(v.to_string())
}

impl Routes {
    /// MCP op `op` was started by `owner`: until the guard goes, a Follow or a session's end
    /// counts for it even before its route exists. Called as the op's Start is handled.
    pub fn follow(self: &Arc<Self>, op: &str, owner: &Session) -> FollowerGuard {
        self.followers.lock().unwrap().insert(op.into(), Follower { client: owner.client.clone(), session: Some((owner.id, owner.tx.clone())) });
        FollowerGuard { routes: self.clone(), op: op.into() }
    }

    /// Routes `key` to op `op`, over its laptop's latest connection (`follow`), else `owner`'s.
    pub fn add<'a>(&'a self, key: &str, op: &str, job: &str, servers: &[String], owner: &Session) -> Result<RouteGuard<'a>> {
        // Held while the route goes in: a Follow or a session's end is seen before or after, whole.
        let followers = self.followers.lock().unwrap();
        let (client, session) = match followers.get(op) {
            Some(f) => (f.client.clone(), f.session.clone()),
            None => (owner.client.clone(), Some((owner.id, owner.tx.clone()))),
        };
        let mut by_key = self.by_key.lock().unwrap();
        ensure!(!by_key.contains_key(key), "job {job}: its MCP key is routed already");
        by_key.insert(key.into(), Arc::new(Route { op: op.into(), client, servers: servers.to_vec(),
            session: Mutex::new(session), slots: Arc::new(Semaphore::new(IN_FLIGHT)) }));
        Ok(RouteGuard { routes: self, key: key.into() })
    }

    pub fn live(&self) -> bool {
        !self.by_key.lock().unwrap().is_empty()
    }

    /// `s` follows op `op`: its routes answer over `s` from now on, if `s` is their own laptop.
    pub fn rebind(&self, op: &str, s: &Session) {
        let mut followers = self.followers.lock().unwrap();
        if let Some(f) = followers.get_mut(op).filter(|f| f.client == s.client) {
            f.session = Some((s.id, s.tx.clone()));
        }
        for r in self.by_key.lock().unwrap().values().filter(|r| r.op == op && r.client == s.client) {
            *r.session.lock().unwrap() = Some((s.id, s.tx.clone()));
        }
    }

    pub fn session_ended(&self, sid: u64) {
        let mut followers = self.followers.lock().unwrap();
        for f in followers.values_mut().filter(|f| f.session.as_ref().is_some_and(|(id, _)| *id == sid)) {
            f.session = None;
        }
        for r in self.by_key.lock().unwrap().values() {
            let mut s = r.session.lock().unwrap();
            if s.as_ref().is_some_and(|(id, _)| *id == sid) {
                *s = None;
            }
        }
        self.pending.lock().unwrap().retain(|_, p| p.session != sid);
    }

    /// The laptop's answer to request `r.req`: taken only from the session it went to. An
    /// answer that matches no waiting call gives back its blob, if it names one.
    pub fn reply(&self, sid: u64, r: McpReply) -> Option<BlobRef> {
        let mut pending = self.pending.lock().unwrap();
        match pending.get(&r.req) {
            Some(p) if p.session == sid => {
                let p = pending.remove(&r.req).expect("just seen");
                // Its call gave up just now: nobody takes the blob.
                p.tx.send(r).err().and_then(|r| r.blob)
            }
            _ => {
                eprintln!("worker daemon: an MCP reply for request {} from session {sid} matches no call of it", r.req);
                r.blob
            }
        }
    }

    pub async fn handle(&self, root: &Path, req: FwdRequest) -> FwdReply {
        // Everything below counts against `REPLY_DEADLINE`, so the forwarder (100 s) hears first.
        let started = tokio::time::Instant::now();
        let Ok(body) = B64.decode(&req.body) else { return reply(b"", m::REFUSED, "dat: a malformed MCP request") };
        let refuse = |text: &str| reply(&body, m::REFUSED, text);
        let Some(key) = m::bearer(&req.headers) else { return refuse("dat: no MCP key") };
        let Some(route) = self.by_key.lock().unwrap().get(key).cloned() else {
            return refuse("dat: this MCP key is not valid on this worker (its job has ended)");
        };
        if !route.servers.contains(&req.server) {
            return refuse("dat: this job has no MCP server of that name");
        }
        let Ok(_slot) = route.slots.clone().try_acquire_owned() else {
            return refuse("dat: at most 4 MCP calls at once per job; wait for one to finish");
        };
        let Some((sid, tx)) = route.session.lock().unwrap().clone() else { return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT) };
        let Ok(id) = crate::runner::random_key() else { return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT) };
        let (text, blob) = if body.len() > proto::BLOB_INLINE_MAX {
            let r = BlobRef::of(&id, &body);
            let (root, owner, bytes) = (root.to_path_buf(), route.client.clone(), body.clone());
            match tokio::task::spawn_blocking(move || super::blobs::store(&root, &r, &owner, &bytes).map(|()| r)).await {
                Ok(Ok(r)) => (String::new(), Some(r)),
                _ => return reply(&body, m::NOT_MADE, "dat: the worker couldn't store this MCP request; it was not made"),
            }
        } else {
            (req.body.clone(), None)
        };
        let (rtx, rrx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), Pending { session: sid, tx: rtx });
        // Its session may have ended since it was looked up: `session_ended` clears the route
        // before `pending`, so either this sees that or the entry goes and the call hears at once.
        let still = route.session.lock().unwrap().as_ref().is_some_and(|(s, _)| *s == sid);
        let sent_blob = blob.clone();
        let call = McpCall { req: id.clone(), op: route.op.clone(), server: req.server, headers: req.headers, body: text, blob };
        // A full queue that stays full: the call never left.
        if !still || !matches!(tokio::time::timeout(Duration::from_secs(5), tx.send(Msg::McpCall(call))).await, Ok(Ok(()))) {
            self.pending.lock().unwrap().remove(&id);
            if let Some(b) = sent_blob {
                let (root, owner) = (root.to_path_buf(), route.client.clone());
                let _ = tokio::task::spawn_blocking(move || super::blobs::take(&root, &b, &owner)).await;
            }
            return reply(&body, m::NOT_MADE, m::NOT_MADE_TEXT);
        }
        let got = tokio::time::timeout(REPLY_DEADLINE.saturating_sub(started.elapsed()), rrx).await;
        self.pending.lock().unwrap().remove(&id);
        let Ok(Ok(r)) = got else { return reply(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT) };
        let answer = match &r.blob {
            None => Some(r.body.clone()),
            Some(b) => {
                let (root, b, owner) = (root.to_path_buf(), b.clone(), route.client.clone());
                tokio::task::spawn_blocking(move || super::blobs::take(&root, &b, &owner)).await.ok()
                    .and_then(Result::ok).filter(|x| x.len() <= m::FWD_BODY_MAX).map(|x| B64.encode(x))
            }
        };
        // A laptop that couldn't fetch the request blob answers without its id; it is here.
        let answer = answer.map(|a| if sent_blob.is_some() { with_request_id(a, &body) } else { a });
        match answer {
            Some(body) => FwdReply { status: r.status, headers: r.headers.into_iter().filter(|(n, _)| m::fwd_reply_header(n)).collect(), body },
            None => reply(&body, m::OUTCOME_UNKNOWN, m::OUTCOME_UNKNOWN_TEXT),
        }
    }
}

/// Serves `data/worker/mcp/fwd.sock` (dir 0700, socket 0600): one request per connection,
/// each in its own task.
pub fn listen(daemon: Arc<Daemon>) -> Result<AbortHandle> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let d = dir(&daemon.root);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&d)?;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    let sock = socket_path(&daemon.root);
    let _ = std::fs::remove_file(&sock);
    let l = tokio::net::UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    let task = tokio::spawn(async move {
        loop {
            let stream = match l.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    eprintln!("worker daemon: MCP forwarder socket accept: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let d = daemon.clone();
            tokio::spawn(async move { serve_one(&d, stream).await });
        }
    });
    Ok(task.abort_handle())
}

async fn serve_one(d: &Daemon, stream: tokio::net::UnixStream) {
    use tokio::io::AsyncWriteExt;
    let (r, mut w) = stream.into_split();
    let mut r = tokio::io::BufReader::new(r);
    let line = match tokio::time::timeout(REQUEST_WAIT, proto::read_line_capped(&mut r, m::FWD_LINE_MAX)).await {
        Ok(Ok(proto::Line::Text(l))) => l,
        _ => return,
    };
    let answer = match serde_json::from_str::<FwdRequest>(&line) {
        Ok(req) if m::valid_key(&req.server) && req.headers.len() <= 64 => d.mcp.handle(&d.root, req).await,
        _ => reply(b"", m::REFUSED, "dat: a malformed MCP request"),
    };
    let mut out = serde_json::to_string(&answer).expect("serializes");
    out.push('\n');
    let _ = w.write_all(out.as_bytes()).await;
}

/// One request on the forwarder socket `sock`, as `dat-mcp forward` makes it.
pub async fn ask(sock: &Path, req: &FwdRequest) -> Result<FwdReply> {
    use tokio::io::AsyncWriteExt;
    let (r, mut w) = tokio::net::UnixStream::connect(sock).await?.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(req)?).as_bytes()).await?;
    let mut r = tokio::io::BufReader::new(r);
    match tokio::time::timeout(REPLY_DEADLINE + Duration::from_secs(5), proto::read_line_capped(&mut r, m::FWD_LINE_MAX)).await {
        Ok(Ok(proto::Line::Text(l))) => Ok(serde_json::from_str(&l)?),
        _ => anyhow::bail!("no answer on the forwarder socket"),
    }
}

/// `initialize` then `tools/list` through this daemon's own socket: the probe where no host
/// docker runs a probe container (in-process daemons).
pub async fn probe_in_process(root: &Path, key: &str, server: &str) -> Result<usize> {
    let mut n = 0;
    for (id, method) in [(1, "initialize"), (2, "tools/list")] {
        let body = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": {}});
        let req = FwdRequest { server: server.into(), headers: vec![("authorization".into(), format!("Bearer {key}")),
            ("content-type".into(), "application/json".into()), ("accept".into(), "application/json, text/event-stream".into())],
            body: B64.encode(body.to_string()) };
        let r = ask(&socket_path(root), &req).await?;
        let v: serde_json::Value = serde_json::from_slice(&B64.decode(&r.body)?)?;
        ensure!(v.get("result").is_some(), "{method}: {}", v["error"]["message"].as_str().unwrap_or("no result"));
        n = v["result"]["tools"].as_array().map_or(0, Vec::len);
    }
    Ok(n)
}

/// The probe as an agent makes it: a `dat/mcp probe` container on the job network, its key in
/// its environment only.
pub async fn probe_container(docker: &str, endpoint: &str, server: &str, key: &str) -> Result<usize> {
    let run = tokio::process::Command::new(docker)
        .args(["run", "--rm", "--read-only", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--network", crate::runner::NETWORK, "-e", "DAT_MCP_KEY", "dat/mcp", "probe", &format!("{endpoint}/{server}")])
        .env("DAT_MCP_KEY", key).kill_on_drop(true).output();
    let out = tokio::time::timeout(Duration::from_secs(90), run).await.map_err(|_| anyhow::anyhow!("the probe took over 90 s"))??;
    // Its stderr could quote anything: only its exit and stdout's JSON are used.
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(_) if !out.status.success() => anyhow::bail!("the probe container failed ({}) without an answer: \
            is dat/mcp built on this worker? `dat worker setup` builds it", out.status),
        Err(_) => anyhow::bail!("the probe container printed no answer"),
    };
    match v["ok"].as_bool() {
        Some(true) => Ok(v["tools"].as_u64().unwrap_or(0) as usize),
        _ => anyhow::bail!("{}", v["error"].as_str().unwrap_or("the probe failed")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::Session;
    use dat_core::mcp::{FwdRequest, NOT_MADE, OUTCOME_UNKNOWN, REFUSED};
    use serde_json::{json, Value};

    fn req(key: &str, server: &str, id: u64) -> FwdRequest {
        FwdRequest { server: server.into(), headers: vec![("authorization".into(), format!("Bearer {key}"))],
            body: B64.encode(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call"}).to_string()) }
    }

    fn rpc_code(r: &FwdReply) -> Value {
        serde_json::from_slice::<Value>(&B64.decode(&r.body).unwrap()).unwrap()["error"]["code"].clone()
    }

    fn session(id: u64, client: &str) -> (Session, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel(16);
        (Session::for_test(id, client, tx), rx)
    }

    #[test]
    fn the_forwarder_is_named_by_its_root_and_hardened() {
        let tmp = tempfile::tempdir().unwrap();
        let name = forwarder_name(tmp.path()).unwrap();
        assert!(name.starts_with("dat-mcp-fwd-") && name.len() == "dat-mcp-fwd-".len() + 32);
        let a = forwarder_args(tmp.path(), &name, "1000:1000", "sha256:abc").join(" ");
        let mount = format!("-v {}:/mcp:ro", dir(tmp.path()).display());
        for want in ["--read-only", "--cap-drop ALL", "--security-opt no-new-privileges", "--user 1000:1000", "--network dat-agents",
            &format!("--name {name}"), &format!("--network-alias {name}"), "--label dat.mcp.mode=forward", "--label dat.mcp.image=sha256:abc",
            &mount, "dat/mcp forward --socket /mcp/fwd.sock --listen 0.0.0.0:8080", "--label dat.root="] {
            assert!(a.contains(want), "{want} in {a}");
        }
        assert!(!a.contains(" -p ") && !a.contains("--network-alias dat-mcp ") && !a.contains("--name dat-mcp "),
            "no port, never the gateway's name: local dat and a worker share one Docker");
    }

    #[test]
    fn a_new_image_replaces_the_forwarder_only_when_no_route_is_live() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = tmp.path().join("docker.log");
        crate::worker::testing::write_script(&bin.join("docker"), &format!(r#"#!/bin/sh
printf '%s\n' "$*" >> {log}
case "$1 $2" in
  "image inspect") echo sha256:new ;;
  "inspect -f") echo "sha256:old|true" ;;
esac
exit 0
"#, log = log.display()));
        let docker = bin.join("docker").display().to_string();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("data")).unwrap();
        ensure_forwarder_with(&docker, &root, true).unwrap();
        assert!(!std::fs::read_to_string(&log).unwrap().contains("rm -f"), "a live job's calls keep their forwarder");
        ensure_forwarder_with(&docker, &root, false).unwrap();
        let l = std::fs::read_to_string(&log).unwrap();
        assert!(l.contains("rm -f dat-mcp-fwd-") && l.contains("run -d --name dat-mcp-fwd-"), "{l}");
    }

    #[tokio::test]
    async fn a_call_goes_to_its_routes_laptop_and_back() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (s, mut rx) = session(1, "laptop-a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &s).unwrap();
        assert!(routes.add("k1", "op2", "job2", &["loki".into()], &s).is_err(), "one route per key");
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        let call = tokio::spawn(async move { r.handle(&root, req("k1", "loki", 4)).await });
        let Some(Msg::McpCall(c)) = rx.recv().await else { panic!("no call") };
        assert_eq!((c.op.as_str(), c.server.as_str()), ("op1", "loki"));
        assert_eq!(dat_core::mcp::bearer(&c.headers), Some("k1"));
        // Another session's answer is no answer.
        routes.reply(2, McpReply::rpc(&c.req, b"{}", REFUSED, "forged"));
        routes.reply(1, McpReply { req: c.req.clone(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
            body: B64.encode(br#"{"jsonrpc":"2.0","id":4,"result":{}}"#), blob: None });
        let got = call.await.unwrap();
        assert_eq!(got.status, 200);
        assert_eq!(B64.decode(&got.body).unwrap(), br#"{"jsonrpc":"2.0","id":4,"result":{}}"#);
    }

    #[test]
    fn a_reply_that_matches_no_call_hands_back_its_blob() {
        let routes = Routes::default();
        let r = BlobRef::of("b1", b"late");
        let back = routes.reply(1, McpReply { req: "nobody".into(), status: 200, headers: vec![], body: String::new(), blob: Some(r) });
        assert_eq!(back.map(|b| b.id), Some("b1".to_string()));
    }

    #[tokio::test]
    async fn unknown_keys_other_servers_and_a_fifth_call_are_refused_here() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (s, mut rx) = session(1, "a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &s).unwrap();
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("nope", "loki", 1)).await), json!(REFUSED));
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "other", 1)).await), json!(REFUSED));
        let mut calls = vec![];
        for i in 0..IN_FLIGHT {
            let (r, root) = (routes.clone(), tmp.path().to_path_buf());
            calls.push(tokio::spawn(async move { r.handle(&root, req("k1", "loki", i as u64)).await }));
        }
        for _ in 0..IN_FLIGHT {
            assert!(matches!(rx.recv().await, Some(Msg::McpCall(_))));
        }
        let fifth = routes.handle(tmp.path(), req("k1", "loki", 9)).await;
        assert_eq!(rpc_code(&fifth), json!(REFUSED));
        assert!(String::from_utf8(B64.decode(&fifth.body).unwrap()).unwrap().contains("at most 4"));
        assert!(rx.try_recv().is_err(), "the fifth never reached the laptop");
        drop(calls);
    }

    #[tokio::test]
    async fn a_lost_laptop_means_outcome_unknown_and_its_route_waits_for_its_own_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (a, mut rx) = session(1, "a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        let call = tokio::spawn(async move { r.handle(&root, req("k1", "loki", 1)).await });
        assert!(matches!(rx.recv().await, Some(Msg::McpCall(_))));
        routes.session_ended(1);
        assert_eq!(rpc_code(&call.await.unwrap()), json!(OUTCOME_UNKNOWN), "sent, then lost: never resent");
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 2)).await), json!(NOT_MADE), "fails at once, no wait");
        let (b, mut rx_b) = session(2, "b");
        routes.rebind("op1", &b);
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 3)).await), json!(NOT_MADE), "another laptop's follow takes nothing");
        assert!(rx_b.try_recv().is_err());
        let (a2, mut rx_a2) = session(3, "a");
        routes.rebind("op1", &a2);
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        tokio::spawn(async move { r.handle(&root, req("k1", "loki", 4)).await });
        assert!(matches!(rx_a2.recv().await, Some(Msg::McpCall(_))), "its own laptop again, on its new connection");
    }

    #[tokio::test(start_paused = true)]
    async fn a_route_goes_with_its_guard_and_a_silent_laptop_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Routes::default();
        let (a, _rx) = session(1, "a");
        let g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        assert!(routes.live());
        let started = tokio::time::Instant::now();
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 1)).await), json!(OUTCOME_UNKNOWN));
        assert!(started.elapsed() >= REPLY_DEADLINE);
        drop(g);
        assert!(!routes.live());
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 1)).await), json!(REFUSED));
    }

    #[tokio::test]
    async fn a_body_over_one_mib_goes_as_a_blob_its_laptop_may_take() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (a, mut rx) = session(1, "laptop-a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let mut big = req("k1", "loki", 1);
        big.body = B64.encode(json!({"jsonrpc": "2.0", "id": 1, "params": {"pad": "x".repeat(3 << 20)}}).to_string());
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        tokio::spawn(async move { r.handle(&root, big).await });
        let Some(Msg::McpCall(c)) = rx.recv().await else { panic!() };
        let blob = c.blob.clone().expect("a blob");
        assert!(c.body.is_empty());
        assert!(crate::worker::blobs::take(tmp.path(), &blob, "laptop-b").is_err(), "not another laptop's");
        assert!(crate::worker::blobs::take(tmp.path(), &blob, "laptop-a").unwrap().len() > 3 << 20);
    }

    #[tokio::test]
    async fn an_id_less_error_for_a_blob_request_gets_the_request_id() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Arc::new(Routes::default());
        let (a, mut rx) = session(1, "a");
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let mut big = req("k1", "loki", 1);
        big.body = B64.encode(json!({"jsonrpc": "2.0", "id": 7, "params": {"pad": "x".repeat(2 << 20)}}).to_string());
        let (r, root) = (routes.clone(), tmp.path().to_path_buf());
        let call = tokio::spawn(async move { r.handle(&root, big).await });
        let Some(Msg::McpCall(c)) = rx.recv().await else { panic!() };
        // The laptop couldn't fetch the request blob, so its error names no id.
        assert!(routes.reply(1, McpReply::rpc(&c.req, b"", NOT_MADE, m::NOT_MADE_TEXT)).is_none());
        let v: Value = serde_json::from_slice(&B64.decode(&call.await.unwrap().body).unwrap()).unwrap();
        assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(7), json!(NOT_MADE)));
    }

    #[test]
    fn a_reply_whose_call_just_gave_up_hands_back_its_blob() {
        let routes = Routes::default();
        let (tx, rx) = oneshot::channel();
        drop(rx);
        routes.pending.lock().unwrap().insert("r1".into(), Pending { session: 1, tx });
        let r = BlobRef::of("b1", b"late");
        let back = routes.reply(1, McpReply { req: "r1".into(), status: 200, headers: vec![], body: String::new(), blob: Some(r) });
        assert_eq!(back.map(|b| b.id), Some("b1".to_string()));
    }

    #[tokio::test]
    async fn a_large_request_that_never_left_leaves_no_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Routes::default();
        let (a, rx) = session(1, "a");
        drop(rx);
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &a).unwrap();
        let mut big = req("k1", "loki", 1);
        big.body = B64.encode(json!({"jsonrpc": "2.0", "id": 1, "params": {"pad": "x".repeat(2 << 20)}}).to_string());
        assert_eq!(rpc_code(&routes.handle(tmp.path(), big).await), json!(NOT_MADE));
        assert_eq!(crate::worker::testing::files_under(&crate::worker::blobs::dir(tmp.path())), Vec::<PathBuf>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn the_whole_wait_stays_within_the_reply_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let routes = Routes::default();
        let (tx, mut rx) = mpsc::channel(1);
        tx.send(Msg::Ping(0)).await.unwrap();
        let _g = routes.add("k1", "op1", "job1", &["loki".into()], &Session::for_test(1, "a", tx)).unwrap();
        // The queue stays full for 3 s, then drains; the laptop never answers.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            while rx.recv().await.is_some() {}
        });
        let started = tokio::time::Instant::now();
        assert_eq!(rpc_code(&routes.handle(tmp.path(), req("k1", "loki", 1)).await), json!(OUTCOME_UNKNOWN));
        assert_eq!(started.elapsed().as_secs(), REPLY_DEADLINE.as_secs(), "the queue wait counts against the deadline");
    }
}
