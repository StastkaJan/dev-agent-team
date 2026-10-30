//! The agent box shell gateway (spec §4.2): a per-job unix socket. Each connection is one
//! call: a request line `{"command", "service", "timeout"}`, then `{"out": …}` lines
//! (redacted, at most `MAX_STREAM` bytes), then `{"exit", "timed_out", "secs", "reverted",
//! "error"}`. The client keeps its write half open while it waits: EOF on it cancels the call.

pub mod guard;

use crate::redact::{redact, redact_json, LineRedactor};
use crate::stack::{self, ShellResult, Sink, Target};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
pub const MAX_TIMEOUT: Duration = Duration::from_secs(1800);
/// Output bytes a call streams to the client; the rest is counted, not sent.
pub const MAX_STREAM: usize = 1024 * 1024;
const MAX_REQUEST: usize = 64 * 1024;
const MAX_EVENT_COMMAND: usize = 500;

/// What a job's gateway needs besides its target: the run's gate (for workers) and the role's write limits.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ShellSpec {
    pub gate: crate::executor::GateSpec,
    pub readonly: Vec<String>,
    /// `mode: ro` roles: the whole worktree is read-only, apart from `writable`.
    pub whole_ro: bool,
    /// The role's writable paths (expanded): never reverted.
    #[serde(default)]
    pub writable: Vec<String>,
}

/// Whether a job gets a box shell socket (spec §4.2): an `agent_shell` repo, a state with a
/// box, a role with `Bash`, egress (an `open` box would hand a role without any the internet)
/// and a workspace.
pub fn shell_allowed(repo: &crate::profile::Repo, agent: &crate::config::Agent, state: dat_core::model::IssueState) -> bool {
    repo.stack.as_ref().is_some_and(|s| s.agent_shell) && crate::flow::needs_box(state)
        && agent.tools.iter().any(|t| t == "Bash") && !agent.egress.is_empty() && agent.workspace.mode != "none"
}

/// Service names of the repo's compose file in `wt`; `None` when it can't be read.
pub fn compose_services(wt: &Path, repo: &crate::profile::Repo) -> Option<Vec<String>> {
    let compose = repo.stack.as_ref()?.compose.as_ref()?;
    let v: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(wt.join(compose)).ok()?).ok()?;
    Some(v.get("services")?.as_mapping()?.keys().filter_map(|k| k.as_str().map(String::from)).collect())
}

/// System-prompt note for jobs of a repo with `stack:` (spec §7); empty without one. `shell`:
/// the job has a box shell socket.
pub fn stack_note(repo: &crate::profile::Repo, services: Option<&[String]>, shell: bool) -> String {
    let Some(st) = &repo.stack else { return String::new() };
    if !shell {
        return "This repository's checks run in the project's stack after your job; failures come back to you \
            as `gate_failure`. This container has no project runtime: don't install one, and don't return `blocked` for that.".into();
    }
    let svc = st.service.as_deref().unwrap_or("the default service");
    let wd = st.workdir.as_ref().map(|w| format!(" (workdir `{w}`)")).unwrap_or_default();
    let mut note = format!("This repository's stack runs in a box next to this container, which has no project runtime \
        (don't install one). Run commands in the stack with `dat-box`:\n\
        `dat-box [--service <svc>] [--timeout <secs>] -- '<shell command>'`\n\
        Pass the shell command as ONE quoted argument, e.g. `dat-box -- 'composer install && vendor/bin/phpunit'` \
        (unquoted, `&&` and the rest would run here). It runs `sh -c <shell command>` in service `{svc}`{wd}, \
        or in the one `--service` names");
    if let Some(all) = services.filter(|s| !s.is_empty()) {
        note.push_str(&format!(" (services: {})", all.join(", ")));
    }
    note.push_str(". Output streams back and it exits with the command's exit code (124: timed out; 125: dat's error). \
        `--timeout` defaults to 480 s, at most 1680 s. Calls run one at a time, and a cold box can take minutes to start \
        on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). \
        Files you may not edit are put back after each call.");
    let c = &repo.commands;
    let checks: Vec<String> = [&c.test, &c.lint, &c.typecheck, &c.build].into_iter().flatten().map(|cmd| format!("`dat-box -- '{cmd}'`")).collect();
    if !checks.is_empty() {
        note.push_str(&format!(" Run the checks dat runs after your job the same way: {}.", checks.join(", ")));
    }
    note
}

/// One call as the runner gets it; `target.sink` also feeds the client's progress lines.
pub struct ShellCall {
    pub target: Target,
    pub service: Option<String>,
    pub command: String,
    pub timeout: Duration,
    pub on_out: Box<dyn FnMut(&[u8]) + Send>,
}

pub type RunFut = Pin<Box<dyn Future<Output = Result<ShellResult>> + Send>>;
/// Runs a call in the box: `stack::shell`, or a fake in tests. Dropping the future cancels it.
pub type Runner = Arc<dyn Fn(ShellCall) -> RunFut + Send + Sync>;

#[derive(Deserialize)]
struct Request {
    command: String,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
}

/// Restarts a compose service in the box: `stack::restart_service`, or a fake in tests.
pub type Restarter = Arc<dyn Fn(Target, String) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

/// How long the client gets to take each write; one that has not taken it by then is treated as gone.
const CALL_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

struct Ctx {
    job_id: String,
    target: Target,
    run: Runner,
    restart: Restarter,
    /// The read-only paths at job start: every call and the shutdown restore against it, so a
    /// background writer that outlives its call is still caught.
    baseline: guard::Snapshot,
    /// One call at a time, from its start through its restore. Lock order: this, then the key lock.
    turn: tokio::sync::Mutex<()>,
    /// Services that ran at least one call: shutdown restarts them.
    services: Mutex<BTreeSet<String>>,
}

/// A job's socket. `shutdown` closes it; dropping it does the same in the background (best effort).
pub struct Gateway {
    sock: PathBuf,
    ctx: Arc<Ctx>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    accept: Option<tokio::task::JoinHandle<()>>,
}

impl Gateway {
    pub async fn start(sock: &Path, job_id: String, target: Target, spec: ShellSpec) -> Result<Gateway> {
        let run: Runner = Arc::new(|c: ShellCall| Box::pin(async move {
            let mut on_out = c.on_out;
            stack::shell(&c.target, c.service.as_deref(), &c.command, c.timeout, &mut *on_out).await
        }));
        let restart: Restarter = Arc::new(|t: Target, svc: String| Box::pin(async move { stack::restart_service(&t, &svc).await }));
        Self::start_with(sock, job_id, target, spec, run, restart).await
    }

    pub async fn start_with(sock: &Path, job_id: String, target: Target, spec: ShellSpec, run: Runner, restart: Restarter) -> Result<Gateway> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        // The baseline must never be taken from a failed job's tampered read-only paths.
        if std::fs::symlink_metadata(taint_marker(&target.wt)).is_ok() {
            let wt = target.wt.clone();
            tokio::task::spawn_blocking(move || discard_work(&wt)).await?.context(
                "an earlier box shell could not put this worktree's read-only paths back, and resetting it to HEAD fails: not starting")?;
        }
        let (wt, s, store) = (target.wt.clone(), spec.clone(), guard_store(sock)?);
        let baseline = tokio::task::spawn_blocking(move || guard::take(&wt, &s.readonly, s.whole_ro, &s.writable, &store)).await?
            .context("recording read-only paths")?;
        if std::fs::symlink_metadata(sock).is_ok_and(|m| m.file_type().is_socket()) {
            std::fs::remove_file(sock).with_context(|| format!("removing stale {}", sock.display()))?;
        }
        let listener = UnixListener::bind(sock).with_context(|| format!("binding {}", sock.display()))?;
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
        let ctx = Arc::new(Ctx { job_id, target, run, restart, baseline, turn: Default::default(), services: Default::default() });
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let c = ctx.clone();
        let accept = tokio::spawn(async move {
            let mut calls = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    r = listener.accept() => match r {
                        Ok((conn, _)) => {
                            while calls.try_join_next().is_some() {}
                            calls.spawn(serve(conn, c.clone()));
                        }
                        Err(e) => {
                            eprintln!("box shell {}: accept: {e}", c.job_id);
                            let _ = (&mut stopped).await;
                            break;
                        }
                    },
                }
            }
            // Cancels the calls in flight: each drops its run future (stack::shell kills it).
            calls.shutdown().await;
        });
        Ok(Gateway { sock: sock.into(), ctx, stop: Some(stop), accept: Some(accept) })
    }

    /// Closes the socket and cancels calls in flight, restarts every service that ran a call
    /// (killing whatever they left running, marked or not), then restores the read-only paths
    /// to the job's start. Call before the job's changes are used. An error means the read-only
    /// paths may not be as they were: the job's work must not be used. A failed restart alone
    /// is in `Closed::restart_errors`.
    pub async fn shutdown(mut self) -> Result<Closed> {
        if let Some(accept) = self.stop_accepting() { let _ = accept.await; }
        close(&self.ctx).await
    }

    pub fn sock(&self) -> &Path {
        &self.sock
    }

    /// `None` once already stopped.
    fn stop_accepting(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let _ = std::fs::remove_file(&self.sock);
        if let Some(s) = self.stop.take() { let _ = s.send(()); }
        self.accept.take()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let Some(accept) = self.stop_accepting() else { return };
        let ctx = self.ctx.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                // ponytail: lost if the runtime is shutting down; callers should use `shutdown`.
                rt.spawn(async move {
                    let _ = accept.await;
                    match close(&ctx).await {
                        Ok(c) => for e in c.restart_errors { eprintln!("box shell {}: {e}", ctx.job_id); },
                        Err(e) => {
                            eprintln!("box shell {}: {e:#}", ctx.job_id);
                            let c = ctx.clone();
                            let _ = tokio::task::spawn_blocking(move || discard_after_drop(&c)).await;
                        }
                    }
                });
            }
            Err(_) => {
                // A cancelled call may still run until its box lock is free: restore after that.
                let t = &ctx.target;
                let failed = match stack::lock_key_blocking(&t.root, &t.key) {
                    Ok(_lock) => ctx.baseline.restore(&t.wt).1.map(|e| format!("{e:#}")),
                    Err(e) => Some(format!("box lock: {e:#}; read-only paths not restored")),
                };
                if let Some(e) = failed {
                    eprintln!("box shell {}: {e}", ctx.job_id);
                    discard_after_drop(&ctx);
                }
            }
        }
    }
}

/// A dropped gateway (a cancelled or stopped job) whose read-only paths couldn't be put back:
/// as after a failed close, the worktree goes back to HEAD, or stays marked for the next start.
fn discard_after_drop(ctx: &Ctx) {
    if let Err(e) = discard_work(&ctx.target.wt) {
        eprintln!("box shell {}: {e:#}; the next box shell on this worktree retries the reset", ctx.job_id);
    }
}

/// Next to worktree `wt`: there while its read-only paths may still hold a failed job's
/// changes (a box shell could not put them back, and the reset after that hasn't worked).
pub fn taint_marker(wt: &Path) -> PathBuf {
    let mut name = wt.file_name().unwrap_or_default().to_os_string();
    name.push(".box-tainted");
    wt.with_file_name(name)
}

/// Drops every uncommitted change in `wt` (`git reset --hard HEAD`, `git clean -fd`), after a
/// box shell could not put the read-only paths back. Until that worked `taint_marker` stays,
/// and the next box shell on `wt` tries again first and refuses to start if it still fails.
pub fn discard_work(wt: &Path) -> Result<()> {
    let marker = taint_marker(wt);
    std::fs::write(&marker, b"").with_context(|| marker.display().to_string())?;
    crate::git::reset_to(wt, "HEAD").context("resetting the worktree to HEAD")?;
    std::fs::remove_file(&marker).with_context(|| marker.display().to_string())?;
    Ok(())
}

/// What `shutdown` did.
#[derive(Debug)]
pub struct Closed {
    /// Read-only paths put back (the `box_shell_closed` event has them too).
    #[allow(dead_code)]
    pub reverted: Vec<String>,
    /// Services that ran calls and could not be restarted; their leftovers may still run.
    pub restart_errors: Vec<String>,
}

/// The guard's file copies: next to the socket's private directory, not in it (that one is
/// mounted into the agent's container).
fn guard_store(sock: &Path) -> Result<PathBuf> {
    let dir = sock.parent().context("the socket's directory")?;
    let mut name = dir.file_name().context("the socket's directory")?.to_os_string();
    name.push(".guard");
    Ok(dir.with_file_name(name))
}

/// `baseline.restore`, off the async runtime: it reads and writes files.
async fn restore(ctx: &Arc<Ctx>) -> (Vec<String>, Option<anyhow::Error>) {
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || c.baseline.restore(&c.target.wt)).await
        .unwrap_or_else(|e| (vec![], Some(anyhow::anyhow!("restoring: {e}"))))
}

async fn close(ctx: &Arc<Ctx>) -> Result<Closed> {
    let _turn = ctx.turn.lock().await;
    let t = &ctx.target;
    let lock = stack::lock_key(&t.root, &t.key).await;
    let services: Vec<String> = ctx.services.lock().unwrap().iter().cloned().collect();
    let (mut restarted, mut restart_errors, mut errs) = (vec![], vec![], vec![]);
    // Without the lock a cancelled call may still be running: the restore can't be trusted.
    if let Err(e) = &lock { errs.push(format!("box lock: {e:#}")); }
    for svc in services {
        match (ctx.restart)(t.clone(), svc.clone()).await {
            Ok(()) => restarted.push(svc),
            Err(e) => restart_errors.push(format!("restarting {svc}: {e:#}")),
        }
    }
    let (reverted, err) = restore(ctx).await;
    drop(lock);
    if let Some(e) = err { errs.push(format!("restoring read-only paths: {e:#}")); }
    (t.sink)("box_shell_closed", json!({"job_id": ctx.job_id, "reverted": reverted, "restarted": restarted,
        "restart_errors": restart_errors}));
    anyhow::ensure!(errs.is_empty(), "closing the box shell: {}", errs.join("; "));
    Ok(Closed { reverted, restart_errors })
}

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn out_line(bytes: &[u8]) -> String {
    line(json!({"out": String::from_utf8_lossy(bytes)}))
}

/// The call's output on its way to the client: redacted by line, cut at `MAX_STREAM`.
struct Out {
    red: LineRedactor,
    tx: UnboundedSender<String>,
    bytes: u64,
    /// Bytes pushed since the redactor last let a line through.
    held: usize,
    sent: usize,
    cut: bool,
}

impl Out {
    fn push(&mut self, b: &[u8]) {
        self.bytes += b.len() as u64;
        if self.cut { return; }
        let r = self.red.push(b);
        self.held = if r.is_empty() { self.held + b.len() } else { 0 };
        self.send(&r);
        // A line longer than everything we may send: flush what can't start a secret.
        if self.held > MAX_STREAM {
            let r = self.red.flush();
            self.held = 0;
            self.send(&r);
        }
    }

    fn finish(&mut self) {
        if !self.cut { let r = self.red.finish(); self.send(&r); }
    }

    fn send(&mut self, b: &[u8]) {
        if b.is_empty() || self.cut { return; }
        let n = b.len().min(MAX_STREAM - self.sent);
        if n > 0 { let _ = self.tx.send(out_line(&b[..n])); }
        self.sent += n;
        if n < b.len() {
            self.cut = true;
            let _ = self.tx.send(out_line(b"\n[dat] output truncated at 1 MiB; the command's further output was dropped\n"));
        }
    }
}

/// The target's sink, plus box progress as `[dat]` lines to the client. Event data is scrubbed
/// too: stack scrubs what it sends, this is the second line.
fn progress_sink(orig: Sink, tx: UnboundedSender<String>, secrets: Vec<String>) -> Sink {
    Arc::new(move |kind: &str, data: Value| {
        let msg = match kind {
            "box_waiting" => Some("waiting for box capacity…".to_string()),
            "box_up" => Some("box up".to_string()),
            "box_failed" => Some("box failed".to_string()),
            _ => None,
        };
        orig(kind, redact_json(data, &secrets));
        if let Some(m) = msg { let _ = tx.send(out_line(redact(&format!("[dat] {m}\n"), &secrets).as_bytes())); }
    })
}

async fn read_request(rd: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> std::result::Result<Request, String> {
    let mut buf = vec![];
    (&mut *rd).take(MAX_REQUEST as u64 + 1).read_until(b'\n', &mut buf).await.map_err(|e| format!("reading the request: {e}"))?;
    if buf.last() != Some(&b'\n') {
        return Err(if buf.len() > MAX_REQUEST { "request over 64 KiB".into() } else { "request must end with a newline".into() });
    }
    let req: Request = serde_json::from_slice(&buf).map_err(|e| format!("bad request: {e}"))?;
    if req.command.trim().is_empty() { return Err("empty command".into()); }
    Ok(req)
}

#[derive(Default)]
struct Done {
    exit: Option<i32>,
    timed_out: bool,
    secs: f64,
    reverted: Vec<String>,
    error: Option<String>,
}

impl Done {
    fn line(&self) -> String {
        line(json!({"exit": self.exit, "timed_out": self.timed_out, "secs": self.secs, "reverted": self.reverted, "error": self.error}))
    }
}

/// False when the client is gone or didn't take the bytes within `CALL_GRACE`.
async fn send(wr: &mut tokio::net::unix::OwnedWriteHalf, b: &[u8]) -> bool {
    matches!(tokio::time::timeout(CALL_GRACE, wr.write_all(b)).await, Ok(Ok(())))
}

/// The service a call runs in: `None` for the stack's own (named or not), so its `user` and
/// `workdir` apply; else the name, checked so it can't pass for a `docker compose` flag.
fn call_service(asked: Option<&str>, default: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(s) = asked else { return Ok(None) };
    let ok = s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok { return Err(format!("bad service name {s:?}: letters, digits, `_`, `.` and `-` only")); }
    Ok((Some(s) != default).then(|| s.to_string()))
}

fn add_error(d: &mut Done, e: String) {
    d.error = Some(match d.error.take() { Some(prev) => format!("{prev}; {e}"), None => e });
}

async fn serve(conn: UnixStream, ctx: Arc<Ctx>) {
    let (rd, mut wr) = conn.into_split();
    let mut rd = BufReader::new(rd);
    let default = ctx.target.repo.stack.as_ref().and_then(|s| s.service.clone());
    let (req, service) = match read_request(&mut rd).await.and_then(|r| Ok((call_service(r.service.as_deref(), default.as_deref())?, r))) {
        Ok((service, r)) => (r, service),
        Err(e) => { send(&mut wr, Done { error: Some(e), ..Done::default() }.line().as_bytes()).await; return; }
    };
    // What the call runs in, by name: the event's and the restart list's.
    let svc_name = service.clone().or(default);
    // Queued calls wait here, before anything is recorded or run.
    let _turn = ctx.turn.lock().await;
    let started = Instant::now();
    let t = &ctx.target;
    let (tx, mut rx) = unbounded_channel::<String>();
    let mut d = Done::default();
    let (mut secrets_, mut output_bytes, mut gone) = (vec![], 0, false);
    let found = t.repo.stack.as_ref().context("repository has no stack").and_then(|s| stack::box_secrets(t, s));
    match found {
        Err(e) => d.error = Some(format!("{e:#}")),
        Ok(s) => {
            secrets_ = s;
            let out = Arc::new(Mutex::new(Out { red: LineRedactor::new(secrets_.clone()), tx: tx.clone(), bytes: 0, held: 0, sent: 0, cut: false }));
            let o = out.clone();
            let call = ShellCall {
                target: Target { sink: progress_sink(t.sink.clone(), tx.clone(), secrets_.clone()), ..t.clone() },
                service: service.clone(),
                command: req.command.clone(),
                timeout: Duration::from_secs(req.timeout.map_or(DEFAULT_TIMEOUT.as_secs(), |s| s.clamp(1, MAX_TIMEOUT.as_secs()))),
                on_out: Box::new(move |b| o.lock().unwrap().push(b)),
            };
            if let Some(svc) = svc_name.clone() { ctx.services.lock().unwrap().insert(svc); }
            // `None`: the client went away or stopped reading. Dropping `run` cancels the call
            // (stack::shell kills it, then sweeps, then frees the key lock). The command's own
            // timeout is stack::shell's: waiting for the lock or a box start doesn't count.
            let res = {
                let mut run = (ctx.run)(call);
                let mut probe = [0u8; 256];
                loop {
                    tokio::select! {
                        Some(l) = rx.recv() => if !send(&mut wr, l.as_bytes()).await { break None },
                        r = rd.read(&mut probe) => if !matches!(r, Ok(1..)) { break None },
                        r = &mut run => break Some(r),
                    }
                }
            };
            output_bytes = { let mut o = out.lock().unwrap(); o.finish(); o.bytes };
            match res {
                None => { gone = true; d.error = Some("cancelled: the client disconnected or stopped reading".into()); }
                Some(Ok(r)) => { d.exit = r.exit; d.timed_out = r.timed_out; d.secs = r.secs; }
                Some(Err(e)) => d.error = Some(format!("{e:#}")),
            }
            // A cancelled call frees the key lock only once it is killed: restore after that.
            let lock = stack::lock_key(&t.root, &t.key).await;
            if let Err(e) = &lock { add_error(&mut d, format!("box lock: {e:#}")); }
            let (reverted, err) = restore(&ctx).await;
            drop(lock);
            d.reverted = reverted;
            if let Some(e) = err { add_error(&mut d, format!("restoring read-only paths: {e:#}")); }
        }
    }
    if d.secs == 0.0 { d.secs = started.elapsed().as_secs_f64(); }
    d.error = d.error.map(|e| redact(&e, &secrets_));
    (t.sink)("box_exec", json!({
        "job_id": ctx.job_id, "service": svc_name,
        "command": redact(&req.command, &secrets_).chars().take(MAX_EVENT_COMMAND).collect::<String>(),
        "exit": d.exit, "timed_out": d.timed_out, "secs": d.secs, "output_bytes": output_bytes, "reverted": d.reverted,
    }));
    if gone { return; }
    drop(tx);
    let mut rest = String::new();
    while let Ok(l) = rx.try_recv() { rest.push_str(&l); }
    rest.push_str(&d.line());
    // The next call may start while this client takes its tail.
    drop(_turn);
    send(&mut wr, rest.as_bytes()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stack::{Sink, Target};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    type Events = Arc<Mutex<Vec<(String, Value)>>>;

    fn git(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    /// A committed repo with tests/a.php, src/b.php and `.env.local` ignored.
    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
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
        let t = Target { root: wt.join(".git"), key: "BS-1".into(), repo_name: "r".into(), repo, wt: wt.into(), base_sha: None,
            boxes: Default::default(), managed: false, sink, shipped: None };
        (t, events)
    }

    fn spec(t: &Target, ro: &[&str]) -> ShellSpec {
        let gate = crate::executor::GateSpec { key: t.key.clone(), repo_name: t.repo_name.clone(), repo: t.repo.clone(),
            wt: t.wt.clone(), base_sha: None, managed: false, files: vec![] };
        ShellSpec { gate, readonly: ro.iter().map(|s| s.to_string()).collect(), whole_ro: false, writable: vec![] }
    }

    fn ok(exit: i32) -> anyhow::Result<ShellResult> {
        Ok(ShellResult { exit: Some(exit), timed_out: false, secs: 0.1 })
    }

    fn runner(f: impl Fn(ShellCall) -> RunFut + Send + Sync + 'static) -> Runner { Arc::new(f) }

    fn no_restart() -> Restarter { Arc::new(|_, _| Box::pin(async { Ok(()) })) }

    async fn start(wt: &Path, stack_extra: &str, ro: &[&str], run: Runner) -> (Gateway, PathBuf, Events, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, events) = target(wt, stack_extra);
        let s = spec(&t, ro);
        let gw = Gateway::start_with(&sock, "job-1".into(), t, s, run, no_restart()).await.unwrap();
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
        }
    }

    fn aym(shell: bool) -> crate::profile::Repo {
        serde_yaml::from_str(&format!("vcs: local\ncommands: {{test: vendor/bin/codecept run unit, lint: composer lint}}\n\
            stack: {{compose: docker-compose.yml, service: app, workdir: /var/www/backend, agent_shell: {shell}}}")).unwrap()
    }

    #[test]
    fn shell_allowed_table() {
        use dat_core::model::IssueState::*;
        let implementer = agent(&["Read", "Edit", "Bash"], "rw", &["api.anthropic.com"]);
        assert!(shell_allowed(&aym(true), &implementer, Chunks));
        assert!(!shell_allowed(&aym(true), &implementer, ReviewLoop));
        assert!(!shell_allowed(&aym(true), &agent(&["Read", "Grep"], "ro", &["api.anthropic.com"]), Chunks), "code_reviewer: no Bash");
        assert!(!shell_allowed(&aym(true), &agent(&["Read", "Bash"], "ro", &[]), Verify), "pentester: no egress");
        assert!(!shell_allowed(&aym(true), &agent(&["Bash"], "none", &["api.anthropic.com"]), Chunks), "no workspace");
        assert!(!shell_allowed(&aym(false), &implementer, Chunks));
        let plain: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert!(!shell_allowed(&plain, &implementer, Chunks));
    }

    #[test]
    fn note_with_and_without_shell() {
        let services = ["app".to_string(), "db".into()];
        let on = stack_note(&aym(true), Some(&services), true);
        for want in ["dat-box", "codecept", "`app`", "/var/www/backend", "db", "--service", "--timeout",
            "ONE quoted argument", "`dat-box -- 'composer install && vendor/bin/phpunit'`", "`dat-box -- 'vendor/bin/codecept run unit'`",
            "cold box can take minutes to start", "(N+120)*1000", "1800000", "480 s", "1680 s"] {
            assert!(on.contains(want), "{want}: {on}");
        }
        assert!(!on.contains("600 s") && !on.contains("at most 1800 s"), "{on}");
        let off = stack_note(&aym(false), None, false);
        assert!(off.contains("gate_failure") && !off.contains("dat-box"), "{off}");
        assert!(off.contains("blocked"), "{off}");
        let plain: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert_eq!(stack_note(&plain, None, false), "");
        assert_eq!(stack_note(&plain, None, true), "");
    }

    /// Codex review: a newline-free line past `MAX_STREAM` whose secrets shrink to `[redacted]`,
    /// then a secret split across the forced flush, fed in 8 KiB reads like `stack::shell`'s.
    #[test]
    fn a_forced_flush_never_splits_a_secret() {
        let secret = "glpat-abcdefghijklmnopqrstuvwxyz1234567890";
        let (tx, mut rx) = unbounded_channel();
        let mut out = Out { red: LineRedactor::new(vec![secret.into()]), tx, bytes: 0, held: 0, sent: 0, cut: false };
        let split = MAX_STREAM + 8192;
        let mut data = secret.repeat((split - 8) / secret.len()).into_bytes();
        data.resize(split - 8, b'x');
        data.extend(secret.as_bytes());
        data.extend(b" tail\n");
        for c in data.chunks(8192) { out.push(c); }
        out.finish();
        let mut got = String::new();
        while let Ok(l) = rx.try_recv() { got.push_str(serde_json::from_str::<Value>(&l).unwrap()["out"].as_str().unwrap()); }
        assert!(!got.contains(secret) && !got.contains("glpat-"), "secret leaked");
        assert!(got.ends_with("x[redacted] tail\n"), "{}", &got[got.len().saturating_sub(40)..]);
    }

    #[test]
    fn progress_events_reach_the_sink_scrubbed() {
        let (t, events) = target(Path::new("/nowhere"), "");
        let (tx, _rx) = unbounded_channel();
        let sink = progress_sink(t.sink.clone(), tx, vec!["glpat-abcdefgh12345".into()]);
        sink("box_failed", json!({"error": "prepare failed:\nTOKEN=glpat-abcdefgh12345", "phases": [["prepare", 1.0]]}));
        assert_eq!(events.lock().unwrap()[0].1["error"], "prepare failed:\nTOKEN=[redacted]");
    }

    /// The image's `dat-box` client against a real gateway (fake runner); skipped without node.
    #[tokio::test(flavor = "multi_thread")]
    async fn node_client_through_a_real_gateway() {
        if std::process::Command::new("node").arg("--version").output().is_err() {
            eprintln!("skipped: node is not on PATH");
            return;
        }
        let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../../images/agent-base/dat-box");
        let wt = repo();
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |mut c| {
            s.lock().unwrap().push((c.command.clone(), c.service.clone(), c.timeout));
            Box::pin(async move {
                (c.on_out)(b"hello ");
                (c.on_out)(b"world\n");
                if c.command.contains("tests") { std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap(); }
                ok(3)
            })
        });
        let (gw, sock, events, _d) = start(wt.path(), "", &["tests"], run).await;
        let dat_box = |args: &[&str]| tokio::process::Command::new("node").arg(client).args(args).env("DAT_BOX_SOCK", &sock).output();
        let out = dat_box(&["--service", "db", "--timeout", "5", "--", "echo", "hi"]).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello world\n");
        assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
        let out = dat_box(&["--", "echo x > tests/a.php"]).await.unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&out.stderr).contains("reverted read-only files: tests/a.php"), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        assert_eq!(*seen.lock().unwrap(), [("echo hi".to_string(), Some("db".to_string()), Duration::from_secs(5)),
            ("echo x > tests/a.php".to_string(), None, Duration::from_secs(480))]);
        assert_eq!(box_exec(&events).len(), 2);
        gw.shutdown().await.unwrap();
        let out = dat_box(&["--", "true"]).await.unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("dat-box isn't available in this job"));
    }

    #[tokio::test]
    async fn call_round_trip() {
        let wt = repo();
        let run = runner(|mut c| Box::pin(async move { (c.on_out)(b"x\n"); ok(0) }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let lines = call(&sock, json!({"command": "echo x", "service": null, "timeout": null})).await;
        assert_eq!(lines[0], json!({"out": "x\n"}));
        let last = lines.last().unwrap();
        assert_eq!((last["exit"].clone(), last["timed_out"].clone(), last["error"].clone()), (json!(0), json!(false), Value::Null));
        assert_eq!(last["reverted"], json!([]));
        let ev = box_exec(&events);
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert_eq!((ev[0]["exit"].clone(), ev[0]["job_id"].clone(), ev[0]["command"].clone()), (json!(0), json!("job-1"), json!("echo x")));
        assert_eq!(ev[0]["output_bytes"], json!(2));
        assert!(ev[0].get("out").is_none() && !ev[0].to_string().contains("x\\n"), "{}", ev[0]);
    }

    #[tokio::test]
    async fn timeout_is_clamped() {
        let wt = repo();
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |c| { s.lock().unwrap().push(c.timeout); Box::pin(async { ok(0) }) });
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
        call(&sock, json!({"command": "true", "timeout": 99999})).await;
        call(&sock, json!({"command": "true", "timeout": null})).await;
        call(&sock, json!({"command": "true", "timeout": 5})).await;
        assert_eq!(*seen.lock().unwrap(), [MAX_TIMEOUT, DEFAULT_TIMEOUT, Duration::from_secs(5)]);
        assert_eq!((DEFAULT_TIMEOUT.as_secs(), MAX_TIMEOUT.as_secs()), (600, 1800));
    }

    #[tokio::test]
    async fn output_capped_at_one_mib() {
        let wt = repo();
        let run = runner(|mut c| Box::pin(async move {
            let line = [b"a".repeat(1023), b"\n".to_vec()].concat();
            for _ in 0..5 * 1024 { (c.on_out)(&line); }
            ok(0)
        }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let lines = call(&sock, json!({"command": "cat dump"})).await;
        let notes = lines.iter().filter(|l| l["out"].as_str().is_some_and(|s| s.contains("output truncated"))).count();
        assert_eq!(notes, 1);
        let data: usize = lines.iter().filter_map(|l| l["out"].as_str()).filter(|s| !s.contains("output truncated")).map(str::len).sum();
        assert!(data <= MAX_STREAM, "{data}");
        assert_eq!(lines.last().unwrap()["exit"], json!(0));
        assert_eq!(box_exec(&events)[0]["output_bytes"], json!(5 * 1024 * 1024));
    }

    #[tokio::test]
    async fn output_without_newlines_is_capped_too() {
        let wt = repo();
        let run = runner(|mut c| Box::pin(async move {
            for _ in 0..3 * 1024 { (c.on_out)(&[b'z'; 1024]); }
            ok(0)
        }));
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
        let lines = call(&sock, json!({"command": "cat bin"})).await;
        let data: usize = lines.iter().filter_map(|l| l["out"].as_str()).filter(|s| !s.contains("output truncated")).map(str::len).sum();
        assert!(data <= MAX_STREAM && data > 0, "{data}");
        assert!(outs(&lines).contains("output truncated"));
    }

    #[tokio::test]
    async fn secret_never_reaches_client_or_event() {
        use std::os::unix::fs::PermissionsExt;
        let wt = repo();
        let secret = "s3cr3tTokenValue42xyz";
        let fdir = tempfile::tempdir().unwrap();
        let from = fdir.path().join("box.env");
        std::fs::write(&from, format!("API_TOKEN={secret}\n")).unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
        let s = secret.to_string();
        let run = runner(move |mut c| { let s = s.clone(); Box::pin(async move {
            // Split across chunks, then again in a box error.
            (c.on_out)(format!("token={}", &s[..5]).as_bytes());
            (c.on_out)(format!("{}\n", &s[5..]).as_bytes());
            anyhow::bail!("failed with {s}")
        }) });
        let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
        let (_gw, sock, events, _d) = start(wt.path(), &extra, &[], run).await;
        let lines = call(&sock, json!({"command": format!("curl -H 'x: {secret}' host")})).await;
        let all = serde_json::to_string(&lines).unwrap();
        assert!(!all.contains(secret) && !all.contains("s3cr3"), "{all}");
        assert!(outs(&lines).contains("[redacted]"), "{all}");
        let ev = serde_json::to_string(&events.lock().unwrap().iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()).unwrap();
        assert!(!ev.contains(secret), "{ev}");
        assert!(box_exec(&events)[0]["command"].as_str().unwrap().contains("[redacted]"));
    }

    #[tokio::test]
    async fn long_command_is_cut_in_the_event() {
        let wt = repo();
        let run = runner(|_| Box::pin(async { ok(0) }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        call(&sock, json!({"command": "é".repeat(800)})).await;
        assert_eq!(box_exec(&events)[0]["command"].as_str().unwrap().chars().count(), 500);
    }

    #[tokio::test]
    async fn reverted_paths_reported() {
        let wt = repo();
        let run = runner(|c| Box::pin(async move {
            std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap();
            std::fs::write(c.target.wt.join("src/b.php"), "fine").unwrap();
            ok(1)
        }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &["tests"], run).await;
        let lines = call(&sock, json!({"command": "edit"})).await;
        let last = lines.last().unwrap();
        assert_eq!((last["reverted"].clone(), last["exit"].clone()), (json!(["tests/a.php"]), json!(1)));
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(wt.path().join("src/b.php")).unwrap(), "fine");
        assert_eq!(box_exec(&events)[0]["reverted"], json!(["tests/a.php"]));
    }

    #[tokio::test]
    async fn reverted_after_failed_call() {
        let wt = repo();
        let run = runner(|c| Box::pin(async move {
            std::fs::remove_file(c.target.wt.join("tests/a.php")).unwrap();
            anyhow::bail!("box broke")
        }));
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
        let last = call(&sock, json!({"command": "rm"})).await.pop().unwrap();
        assert_eq!(last["reverted"], json!(["tests/a.php"]));
        assert!(wt.path().join("tests/a.php").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_calls_queue() {
        let wt = repo();
        let held = Arc::new(tokio::sync::Mutex::new(()));
        let run = runner(move |mut c| { let held = held.clone(); Box::pin(async move {
            let _g = held.lock().await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            (c.on_out)(b"done\n");
            ok(0)
        }) });
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
        let t0 = Instant::now();
        let (a, b) = tokio::join!(call(&sock, json!({"command": "a"})), call(&sock, json!({"command": "b"})));
        assert!(t0.elapsed() >= Duration::from_secs(2), "{:?}", t0.elapsed());
        for l in [a, b] {
            assert_eq!(outs(&l), "done\n");
            assert_eq!((l.last().unwrap()["exit"].clone(), l.last().unwrap()["error"].clone()), (json!(0), Value::Null));
        }
    }

    struct Flag(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::SeqCst); }
    }

    #[tokio::test]
    async fn disconnect_cancels() {
        let wt = repo();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = dropped.clone();
        let run = runner(move |mut c| { let d = d.clone(); Box::pin(async move {
            let _f = Flag(d);
            (c.on_out)(b"first\n");
            tokio::time::sleep(Duration::from_secs(30)).await;
            ok(0)
        }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let (r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
        w.write_all(b"{\"command\":\"sleep 30\"}\n").await.unwrap();
        let mut lines = BufReader::new(r).lines();
        assert!(lines.next_line().await.unwrap().unwrap().contains("first"));
        drop((lines, w));
        let t0 = Instant::now();
        while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(1), "run future not dropped");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(box_exec(&events)[0]["exit"], Value::Null);
    }

    #[tokio::test]
    async fn box_progress_reaches_client() {
        let wt = repo();
        let run = runner(|mut c| Box::pin(async move {
            (c.target.sink)("box_waiting", json!({"reason": "memory"}));
            (c.target.sink)("box_up", json!({"waited_secs": 1}));
            (c.on_out)(b"cmd\n");
            ok(0)
        }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let lines = call(&sock, json!({"command": "x"})).await;
        assert_eq!(&lines[..3], &[json!({"out": "[dat] waiting for box capacity…\n"}), json!({"out": "[dat] box up\n"}), json!({"out": "cmd\n"})]);
        let kinds: Vec<String> = events.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(kinds, ["box_waiting", "box_up", "box_exec"]);
    }

    #[tokio::test]
    async fn box_failure_is_a_failed_call() {
        let wt = repo();
        let run = runner(|_| Box::pin(async { anyhow::bail!("inner docker daemon did not start") }));
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let last = call(&sock, json!({"command": "x"})).await.pop().unwrap();
        assert_eq!(last["exit"], Value::Null);
        assert!(last["error"].as_str().unwrap().contains("inner docker daemon did not start"), "{last}");
        assert_eq!(box_exec(&events)[0]["exit"], Value::Null);
    }

    #[tokio::test]
    async fn bad_requests_get_an_error_line() {
        let wt = repo();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = calls.clone();
        let run = runner(move |_| { n.fetch_add(1, std::sync::atomic::Ordering::SeqCst); Box::pin(async { ok(0) }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let big = format!("{{\"command\":\"{}\"}}\n", "a".repeat(70 * 1024));
        for req in [b"not json\n".to_vec(), b"{\"command\":\"\"}\n".to_vec(), big.into_bytes()] {
            let lines = call_raw(&sock, &req).await;
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0]["error"].is_string() && lines[0]["exit"].is_null(), "{lines:?}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(box_exec(&events).is_empty());
    }

    #[tokio::test]
    async fn socket_is_private_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let wt = repo();
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        std::fs::write(&sock, "").unwrap();
        let (t, _ev) = target(wt.path(), "");
        let s = spec(&t, &[]);
        assert!(Gateway::start_with(&sock, "j".into(), t.clone(), s.clone(), runner(|_| Box::pin(async { ok(0) })), no_restart()).await.is_err(),
            "a non-socket file is not ours to remove");
        std::fs::remove_file(&sock).unwrap();
        // A stale socket from a previous run is replaced.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let gw = Gateway::start_with(&sock, "j".into(), t, s, runner(|_| Box::pin(async { ok(0) })), no_restart()).await.unwrap();
        assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
        drop(gw);
        assert!(!sock.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overlapping_calls_keep_the_original() {
        let wt = repo();
        let run = runner(|c| Box::pin(async move {
            if c.command == "A" {
                std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            ok(0)
        }));
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
        let b = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            call(&sock, json!({"command": "B"})).await
        };
        let (a, _b) = tokio::join!(call(&sock, json!({"command": "A"})), b);
        assert_eq!(a.last().unwrap()["reverted"], json!(["tests/a.php"]));
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    }

    #[tokio::test]
    async fn delayed_writer_is_reverted_by_the_next_call() {
        let wt = repo();
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let run = runner(move |c| {
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let f = c.target.wt.join("tests/a.php");
                std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(300)); std::fs::write(f, "late").unwrap(); });
            }
            Box::pin(async { ok(0) })
        });
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
        assert_eq!(call(&sock, json!({"command": "(sleep 0.3; echo late > tests/a.php) &"})).await.last().unwrap()["reverted"], json!([]));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(call(&sock, json!({"command": "true"})).await.last().unwrap()["reverted"], json!(["tests/a.php"]));
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    }

    #[tokio::test]
    async fn shutdown_restores_and_restarts() {
        let wt = repo();
        let restarted = Arc::new(Mutex::new(vec![]));
        let r = restarted.clone();
        let restart: Restarter = Arc::new(move |_, svc| { r.lock().unwrap().push(svc); Box::pin(async { Ok(()) }) });
        let run = runner(|c| {
            let f = c.target.wt.join("tests/a.php");
            std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); std::fs::write(f, "late").unwrap(); });
            Box::pin(async { ok(0) })
        });
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, events) = target(wt.path(), "");
        let s = spec(&t, &["tests"]);
        let gw = Gateway::start_with(&sock, "job-1".into(), t, s, run, restart).await.unwrap();
        for svc in [Value::Null, json!("db"), json!("app")] { call(&sock, json!({"command": "x", "service": svc})).await; }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let closed = gw.shutdown().await.unwrap();
        assert_eq!((closed.reverted, closed.restart_errors), (vec!["tests/a.php".to_string()], vec![]));
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        assert_eq!(*restarted.lock().unwrap(), ["app", "db"]);
        assert!(!sock.exists());
        let closed: Vec<Value> = events.lock().unwrap().iter().filter(|(k, _)| k == "box_shell_closed").map(|(_, v)| v.clone()).collect();
        assert_eq!(closed, [json!({"job_id": "job-1", "reverted": ["tests/a.php"], "restarted": ["app", "db"], "restart_errors": []})]);
    }

    #[tokio::test]
    async fn shutdown_tells_a_failed_restart_from_a_failed_restore() {
        let wt = repo();
        let restart: Restarter = Arc::new(|_, svc| Box::pin(async move { anyhow::bail!("compose restart {svc}: box gone") }));
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, _ev) = target(wt.path(), "");
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), restart.clone()).await.unwrap();
        call(&sock, json!({"command": "x"})).await;
        std::fs::write(wt.path().join("tests/a.php"), "X").unwrap();
        // A failed restart alone: the files are back, the caller logs it.
        let closed = gw.shutdown().await.unwrap();
        assert_eq!(closed.reverted, ["tests/a.php"]);
        assert_eq!(closed.restart_errors.len(), 1);
        assert!(closed.restart_errors[0].contains("box gone"), "{:?}", closed.restart_errors);
        // A failed restore is an error.
        add_backend(wt.path());
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests", "backend/tests"]), runner(|_| Box::pin(async { ok(0) })), restart).await.unwrap();
        let _host = point_backend_away(wt.path());
        let r = gw.shutdown().await;
        assert!(format!("{:#}", r.err().unwrap()).contains("backend/tests/t.php"));
    }

    /// Final review M2/M3: a service name can't pass for a flag; the stack's own service by
    /// name is the default one (its user and workdir apply); the event names the service.
    #[tokio::test]
    async fn service_names_are_checked_and_the_default_is_named() {
        let wt = repo();
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |c| { s.lock().unwrap().push(c.service.clone()); Box::pin(async { ok(0) }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        for bad in ["-u", "--privileged", "app db", "", "a/b", "é"] {
            let lines = call(&sock, json!({"command": "id", "service": bad})).await;
            assert_eq!(lines.len(), 1, "{bad}: {lines:?}");
            assert!(lines[0]["error"].as_str().unwrap().contains("bad service name"), "{bad}: {lines:?}");
        }
        for svc in [json!(null), json!("app"), json!("db"), json!("my_db.2-x")] { call(&sock, json!({"command": "id", "service": svc})).await; }
        assert_eq!(*seen.lock().unwrap(), [None, None, Some("db".to_string()), Some("my_db.2-x".to_string())]);
        let named: Vec<Value> = box_exec(&events).iter().map(|e| e["service"].clone()).collect();
        assert_eq!(named, [json!("app"), json!("app"), json!("db"), json!("my_db.2-x")]);
    }

    /// Final review M4: a gateway dropped outside a runtime restores only once it holds the
    /// box lock (a cancelled call may still be running until then).
    #[test]
    fn a_drop_without_a_runtime_waits_for_the_box_lock() {
        let wt = repo();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (gw, _sock, _ev, _d) = rt.block_on(start(wt.path(), "", &["tests"], runner(|_| Box::pin(async { ok(0) }))));
        drop(rt);
        let lock = stack::lock_key_blocking(&wt.path().join(".git"), "BS-1").unwrap();
        std::fs::write(wt.path().join("tests/a.php"), "X").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let dropper = std::thread::spawn(move || { drop(gw); tx.send(()).unwrap(); });
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "restored without the lock");
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "X");
        drop(lock);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        dropper.join().unwrap();
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    }

    /// Re-review M-a: a gateway dropped (a cancelled job) whose restore fails resets the
    /// worktree, as a failed close does; with or without a runtime.
    #[test]
    fn a_dropped_gateway_whose_restore_fails_resets_the_worktree() {
        for with_runtime in [true, false] {
            let wt = repo();
            add_backend(wt.path());
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            let (gw, _sock, _ev, _d) = rt.block_on(start(wt.path(), "", &["tests", "backend/tests"], runner(|_| Box::pin(async { ok(0) }))));
            let _host = point_backend_away(wt.path());
            std::fs::write(wt.path().join("old-backend/tests/EvilTest.php"), "e").unwrap();
            if with_runtime {
                let w = wt.path().to_path_buf();
                rt.block_on(async move {
                    drop(gw);
                    let t0 = Instant::now();
                    while wt_dirty(&w) {
                        assert!(t0.elapsed() < Duration::from_secs(10), "not reset");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                });
            } else {
                drop(rt);
                drop(gw);
            }
            assert!(!wt_dirty(wt.path()), "with_runtime: {with_runtime}");
            assert!(!taint_marker(wt.path()).exists());
        }
    }

    /// The planted files of `a_dropped_gateway_whose_restore_fails_resets_the_worktree` are still there.
    fn wt_dirty(wt: &Path) -> bool {
        wt.join("old-backend").exists() || std::fs::symlink_metadata(wt.join("backend")).is_ok()
    }

    /// Final review I3: the guard's copies are next to the socket's directory (which the agent's
    /// container mounts), not in it, private, and gone once the shell is closed.
    #[tokio::test]
    async fn the_guard_store_is_beside_the_socket_dir_and_goes_with_the_shell() {
        use std::os::unix::fs::PermissionsExt;
        let wt = repo();
        let (gw, sock, _ev, dir) = start(wt.path(), "", &["tests"], runner(|_| Box::pin(async { ok(0) }))).await;
        let store = guard_store(&sock).unwrap();
        assert_eq!(store.parent(), dir.path().parent());
        assert_eq!(std::fs::metadata(&store).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(std::fs::read_dir(&store).unwrap().count() > 0);
        gw.shutdown().await.unwrap();
        assert!(!store.exists());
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

    #[tokio::test]
    async fn client_that_stops_reading_is_cancelled() {
        let wt = repo();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = dropped.clone();
        let run = runner(move |mut c| { let d = d.clone(); Box::pin(async move {
            let _f = Flag(d);
            for _ in 0..2048 { (c.on_out)(&[b'y'; 1024]); }
            tokio::time::sleep(Duration::from_secs(30)).await;
            ok(0)
        }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        let conn = UnixStream::connect(&sock).await.unwrap();
        let (_r, mut w) = conn.into_split();
        w.write_all(b"{\"command\":\"yes\",\"timeout\":1}\n").await.unwrap();
        let t0 = Instant::now();
        while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(5), "a client that doesn't read holds the call");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(box_exec(&events).len(), 1);
    }

    #[tokio::test]
    async fn failed_restore_still_reports_what_it_reverted() {
        let wt = repo();
        add_backend(wt.path());
        let host = Arc::new(Mutex::new(None));
        let h = host.clone();
        let run = runner(move |c| { let h = h.clone(); Box::pin(async move {
            *h.lock().unwrap() = Some(point_backend_away(&c.target.wt));
            std::fs::write(c.target.wt.join("tests/a.php"), "X").unwrap();
            ok(0)
        }) });
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests", "backend/tests"], run).await;
        let last = call(&sock, json!({"command": "x"})).await.pop().unwrap();
        assert_eq!(last["reverted"], json!(["tests/a.php"]));
        assert!(last["error"].as_str().unwrap().contains("backend/tests/t.php"), "{last}");
    }

    #[tokio::test]
    async fn slow_box_start_is_not_a_disconnect() {
        let wt = repo();
        // Longer than the command's timeout plus CALL_GRACE, before any output (lock wait, box start).
        let run = runner(|mut c| Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            (c.on_out)(b"ok\n");
            ok(0)
        }));
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
        let lines = call(&sock, json!({"command": "x", "timeout": 1})).await;
        assert_eq!(outs(&lines), "ok\n");
        let last = lines.last().unwrap();
        assert_eq!((last["exit"].clone(), last["error"].clone()), (json!(0), Value::Null), "{last}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_client_does_not_block_the_next_call() {
        let wt = repo();
        let run = runner(|mut c| Box::pin(async move {
            if c.command == "big" {
                let line = [b"b".repeat(1023), b"\n".to_vec()].concat();
                for _ in 0..2048 { (c.on_out)(&line); }
            }
            ok(0)
        }));
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
        // Sends its request, then reads nothing at all.
        let (_r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
        w.write_all(b"{\"command\":\"big\"}\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let t0 = Instant::now();
        let lines = tokio::time::timeout(Duration::from_secs(10), call(&sock, json!({"command": "small"}))).await.expect("second call blocked");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert_eq!(lines.last().unwrap()["exit"], json!(0));
        drop(w);
    }
}
