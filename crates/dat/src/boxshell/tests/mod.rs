use super::*;
use crate::stack::{Sink, Target};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

mod call;
mod close;
mod note;
mod peers;

type Events = Arc<Mutex<Vec<(String, Value)>>>;

fn git(dir: &Path, args: &[&str]) {
    assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
}

/// A committed repo with tests/a.php, src/b.php and `.env.local` ignored.
/// A worktree in a directory of its own: the markers next to it go with it.
struct Wt { _dir: tempfile::TempDir, path: PathBuf }

impl Wt {
    fn path(&self) -> &Path { &self.path }
}

fn repo() -> Wt {
    let dir = tempfile::tempdir().unwrap();
    let d = Wt { path: dir.path().join("wt"), _dir: dir };
    for (f, c) in [("tests/a.php", "A"), ("src/b.php", "B"), (".gitignore", ".env.local\n")] {
        std::fs::create_dir_all(d.path().join(f).parent().unwrap()).unwrap();
        std::fs::write(d.path().join(f), c).unwrap();
    }
    git(d.path(), &["init", "-q"]);
    git(d.path(), &["add", "."]);
    git(d.path(), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
    d
}

fn target(wt: &Path, stack_extra: &str) -> (Target, Events) {
    let events: Events = Arc::default();
    let ev = events.clone();
    let sink: Sink = Arc::new(move |k: &str, v: Value| ev.lock().unwrap().push((k.into(), v)));
    let repo: crate::profile::Repo = serde_yaml::from_str(&format!(
        "vcs: local\nsource: {}\nstack: {{compose: c.yml, service: app{stack_extra}}}", wt.display())).unwrap();
    // Key lock files go under .git, out of the worktree's listings.
    let t = Target { target: None, root: wt.join(".git"), key: "BS-1".into(), repo_name: "r".into(), repo, wt: wt.into(), base_sha: None,
        boxes: Default::default(), managed: false, sink, shipped: None, peers: vec![] };
    (t, events)
}

fn spec(t: &Target, ro: &[&str]) -> ShellSpec {
    let gate = crate::executor::GateSpec { target: None, key: t.key.clone(), repo_name: t.repo_name.clone(), repo: t.repo.clone(),
        wt: t.wt.clone(), base_sha: None, managed: false, files: vec![], peers: vec![] };
    ShellSpec { gate, readonly: ro.iter().map(|s| s.to_string().into()).collect(), whole_ro: false, writable: vec![] }
}

fn ok(exit: i32) -> anyhow::Result<ShellResult> {
    Ok(ShellResult { exit: Some(exit), timed_out: false, secs: 0.1 })
}

fn runner(f: impl Fn(ShellCall) -> RunFut + Send + Sync + 'static) -> Runner { Arc::new(f) }

fn no_stop() -> Stopper { Arc::new(|_| Box::pin(async { Ok(()) })) }

async fn start(wt: &Path, stack_extra: &str, ro: &[&str], run: Runner) -> (Gateway, PathBuf, Events, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, events) = target(wt, stack_extra);
    let s = spec(&t, ro);
    let gw = Gateway::start_with(&sock, "job-1".into(), t, s, run, no_stop()).await.unwrap();
    (gw, sock, events, dir)
}

/// Sends `req`, returns every response line; the write half stays open until the server closes.
async fn call_raw(sock: &Path, req: &[u8]) -> Vec<Value> {
    let (r, mut w) = UnixStream::connect(sock).await.unwrap().into_split();
    w.write_all(req).await.unwrap();
    let mut lines = BufReader::new(r).lines();
    let mut out = vec![];
    while let Some(l) = lines.next_line().await.unwrap() { out.push(serde_json::from_str(&l).unwrap()); }
    drop(w);
    out
}

async fn call(sock: &Path, req: Value) -> Vec<Value> { call_raw(sock, format!("{req}\n").as_bytes()).await }

fn outs(lines: &[Value]) -> String {
    lines.iter().filter_map(|l| l["out"].as_str()).collect()
}

fn box_exec(events: &Events) -> Vec<Value> {
    events.lock().unwrap().iter().filter(|(k, _)| k == "box_exec").map(|(_, v)| v.clone()).collect()
}

fn agent(tools: &[&str], mode: &str, egress: &[&str]) -> crate::config::Agent {
    crate::config::Agent {
        subagents: false, role: "r".into(), image: "i".into(), model: "sonnet".into(), prompt: "p.md".into(),
        tools: tools.iter().map(|s| s.to_string()).collect(),
        workspace: crate::config::Workspace { mode: mode.into(), ..Default::default() },
        egress: egress.iter().map(|s| s.to_string()).collect(), timeout_secs: 60, max_turns: 10, output_schema: "s.json".into(),
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    }
}

fn atlas(shell: bool) -> crate::profile::Repo {
    serde_yaml::from_str(&format!("vcs: local\ncommands: {{test: vendor/bin/codecept run unit, lint: composer lint}}\n\
        stack: {{compose: docker-compose.yml, service: app, workdir: /var/www/backend, agent_shell: {shell}}}")).unwrap()
}

/// `backend/tests/t.php`, for a read-only `backend/tests`.
fn add_backend(wt: &Path) {
    std::fs::create_dir_all(wt.join("backend/tests")).unwrap();
    std::fs::write(wt.join("backend/tests/t.php"), "T").unwrap();
}

/// Makes `backend` (writable) a symlink out of the worktree: the guard can't restore
/// `backend/tests` through it, so the restore fails.
fn point_backend_away(wt: &Path) -> tempfile::TempDir {
    let host = tempfile::tempdir().unwrap();
    std::fs::rename(wt.join("backend"), wt.join("old-backend")).unwrap();
    std::os::unix::fs::symlink(host.path(), wt.join("backend")).unwrap();
    host
}
