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
    pub readonly: Vec<crate::config::WsPath>,
    /// `mode: ro` roles: the whole worktree is read-only, apart from `writable`.
    pub whole_ro: bool,
    /// The role's writable paths (expanded): never reverted.
    #[serde(default)]
    pub writable: Vec<crate::config::WsPath>,
}

/// Whether a job gets a shell/check socket: an enabled repo, a state with a
/// box, a role with `Bash`, egress (an `open` box would hand a role without any the internet)
/// and a workspace.
pub fn shell_allowed(repo: &crate::profile::Repo, agent: &crate::config::Agent, state: dat_core::model::IssueState) -> bool {
    enabled(repo) && crate::flow::needs_box(state)
        && agent.tools.iter().any(|t| t == "Bash") && !agent.egress.is_empty() && agent.workspace.mode != "none"
}

pub fn enabled(repo: &crate::profile::Repo) -> bool {
    repo.stack.as_ref().map_or_else(|| crate::gates::check_commands(repo).next().is_some(), |s| s.agent_shell)
}

/// Largest compose file `compose_services` reads.
const MAX_COMPOSE: u64 = 1024 * 1024;

/// Service names of the repo's compose file in `wt`; `None` when it can't be read. The file is
/// the agent's to change: one that isn't a regular file (a fifo would block the read), is
/// reached through a symlink or is over 1 MiB is skipped.
pub fn compose_services(c: &crate::stack::Checkout) -> Option<Vec<String>> {
    let compose = c.stack.compose.as_ref()?;
    let text = guard::read_regular(&c.wt, Path::new(compose), MAX_COMPOSE).ok()??;
    let v: serde_yaml::Value = serde_yaml::from_str(&text).ok()?;
    Some(v.get("services")?.as_mapping()?.keys().filter_map(|k| k.as_str().map(String::from)).collect())
}

/// System-prompt instructions for a stack shell or plain repository check gateway. `shell`:
/// the job has a box shell socket. `codex`: a Codex agent, whose commands are cut at 600 s
/// (`DAT_BOX_CAP`), so `dat-box` calls are too, and which has no Bash tool timeout to set.
pub fn stack_note(repo: &crate::profile::Repo, services: Option<&[String]>, shell: bool, codex: bool, peers: &[String]) -> String {
    let Some(st) = &repo.stack else {
        if !shell || crate::gates::check_commands(repo).next().is_none() { return String::new(); }
        let checks: Vec<String> = crate::gates::check_commands(repo)
            .map(|(name, cmd)| format!("`dat-box -- '{name}'` runs `{cmd}`")).collect();
        return format!("Run configured checks directly in the repository's `{}` image through dat-box: {}. \
            Each call starts in /work and returns the real check output and exit status (0 pass, 1 fail, 124 timeout). \
            Only configured check names are accepted, not shell commands, setup, or --service. \
            Dependencies are already prepared in this worktree. They may include local overrides: passing here does not \
            prove CI installs the same packages. Diagnose failures from actual output; inspect manifest/lockfile and \
            installed APIs before attributing a CI failure to your source changes. Do not hide type errors to make a check pass.",
            repo.image, checks.join("; "));
    };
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
    note.push_str(". Output streams back and it exits with the command's exit code (124: timed out; 125: dat's error). ");
    note.push_str(if codex {
        "`--timeout` defaults to 480 s, which is also the most a call can take in this job. Calls run one at a time, and a \
        cold box can take minutes to start on the first call. "
    } else {
        "`--timeout` defaults to 480 s, at most 1680 s. Calls run one at a time, and a cold box can take minutes to start \
        on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). "
    });
    if !peers.is_empty() {
        note.push_str(&format!("`dat-box --repo <peer> …` runs in a peer's stack (its default service unless `--service`): {}. \
            Only this job's repository may change: whatever a call changes in another repository's checkout is put back after it. ", peers.join(", ")));
    }
    note.push_str("Files you may not edit are put back after each call.");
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
    /// A peer repo (or the primary by name); `None`: the target's (`Target::target_checkout`).
    pub repo: Option<String>,
    pub service: Option<String>,
    /// The box folder the call runs from (`work_dir`); `None`: its checkout's mount.
    pub workdir: Option<String>,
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
    repo: Option<String>,
    #[serde(default)]
    service: Option<String>,
    #[serde(default)]
    timeout: Option<u64>,
    /// The client's folder (`/work…`); missing from an old `dat-box`.
    #[serde(default)]
    cwd: Option<String>,
}

/// The box folder for a call from `cwd` (P11): `/work` or `/work/<rel>` is `<mount>/<rel>` of
/// the call's checkout. Anything else, or no `cwd` (an old `dat-box`): the mount, as before.
fn work_dir(cwd: Option<&str>, mount: &str) -> String {
    let rel = cwd.and_then(|c| Path::new(c).strip_prefix("/work").ok())
        .filter(|r| r.components().all(|c| matches!(c, std::path::Component::Normal(_))))
        .and_then(Path::to_str).filter(|r| !r.is_empty());
    rel.map_or_else(|| mount.into(), |r| format!("{mount}/{r}"))
}

/// Stops everything in the box that can write the worktree, then sweeps the worktree
/// (`stack::stop_box`), or a fake in tests. The caller holds the key lock.
pub type Stopper = Arc<dyn Fn(Target) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send + Sync>;

/// How long the client gets to take each write; one that has not taken it by then is treated as gone.
const CALL_GRACE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// How long a connection may take to send its request line.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// Connections a gateway serves at once (calls run one at a time anyway); more are refused.
const MAX_CONNECTIONS: usize = 8;

/// Gateways of this process not yet dropped (their stores and sockets are in use).
static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Ctx {
    job_id: String,
    /// The target checkout's worktree (`Target::job_wt`), checked when the gateway starts.
    job_wt: PathBuf,
    target: Target,
    run: Runner,
    stop: Stopper,
    /// The read-only paths at job start: every call and the shutdown restore against it, so a
    /// background writer that outlives its call is still caught.
    baseline: guard::Snapshot,
    /// Every other checkout of the run's box (`others`), whole, at job start: restored with
    /// `baseline`, so a job changes only its target's repo.
    others: Vec<Other>,
    /// One call at a time, from its start through its restore. Lock order: this, then the key lock.
    turn: tokio::sync::Mutex<()>,
    /// The secrets the last call redacted with: the close's fallback.
    secrets: Mutex<Vec<String>>,
    /// A request got through: something may have run in the box (the close stops it).
    called: std::sync::atomic::AtomicBool,
    /// Every path a restore put back in this job, as it is: the close counts them (S2S-102).
    put_back: Mutex<std::collections::BTreeSet<String>>,
    /// Every call's secrets: the close redacts the job's names with these too (Round 6, M1).
    call_secrets: Mutex<std::collections::BTreeSet<String>>,
    /// The worktrees' (`worktree_lock`), the target's and the others': held until this gateway
    /// is gone, closed or not.
    _worktrees: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

/// A checkout of the box that isn't the job's target: the primary's in a peer chunk, every
/// other peer's. The box mounts it read-write and a call can reach it (`--repo`, or its path),
/// but a chunk changes one repo (writable peers spec D3; a read-only peer, a frozen or
/// requester-read-only repo never): its whole tree, tracked and untracked files, goes back to
/// the job's start after each call and at the close, like the target's read-only paths.
struct Other {
    repo: String,
    wt: PathBuf,
    snap: guard::Snapshot,
}

/// The checkouts of `t`'s box besides `job_wt`, as (repo, worktree): those there on disk.
fn other_checkouts(t: &Target, job_wt: &Path) -> Vec<(String, PathBuf)> {
    std::iter::once((t.repo_name.clone(), t.wt.clone()))
        .chain(t.peers.iter().map(|p| (p.repo_name.clone(), p.wt.clone())))
        .filter(|(_, wt)| wt != job_wt && std::fs::symlink_metadata(wt).is_ok_and(|m| m.is_dir()))
        .collect()
}

impl Drop for Ctx {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// One lock per worktree in this process: a gateway holds it from its start until it is gone,
/// its close (or a dropped one's background close) done. Another gateway on the worktree, and
/// the executor's git and gate work there, wait for it (`wait_closed`).
pub(crate) fn worktree_lock(wt: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::LazyLock::new(Default::default);
    LOCKS.lock().unwrap().entry(wt.to_path_buf()).or_default().clone()
}

/// Waits until no box shell gateway of this process is open on `wt` or closing it: a
/// cancelled job's gateway restores the read-only paths in the background after its job is
/// gone, and nothing may use the worktree before that is done.
pub async fn wait_closed(wt: &Path) {
    drop(worktree_lock(wt).lock_owned().await);
}

/// Next to worktree `wt`: there while a box shell on it is open, and after one that never
/// closed (dat died): its box may still run what the agent started there.
pub fn shell_marker(wt: &Path) -> PathBuf {
    let mut name = wt.file_name().unwrap_or_default().to_os_string();
    name.push(".box-shell");
    wt.with_file_name(name)
}

/// Run `key`'s worktree `wt` before git, gate or agent work on it: once no gateway of this
/// process is open or closing on it (`wait_closed`), a worktree a box shell never closed
/// cleanly (dat died, its stop or reset failed; its markers say so) has its box stopped and is
/// reset to HEAD. An error while that fails: the worktree must not be used.
pub async fn settle_worktree(root: &Path, key: &str, wt: &Path) -> Result<()> {
    let marked = |wt: &Path| [shell_marker(wt), taint_marker(wt)].iter().any(|m| std::fs::symlink_metadata(m).is_ok());
    if !marked(wt) {
        return Ok(wait_closed(wt).await);
    }
    let _worktree = worktree_lock(wt).lock_owned().await;
    if !marked(wt) { return Ok(()); }
    anyhow::ensure!(stack::valid_key(key), "worktree {} has a box shell that never closed and no box key to stop it with", wt.display());
    {
        let _lock = stack::lock_key(root, key).await?;
        crate::gates::stop_checks(root, key).await?;
        let quiet: Sink = Arc::new(|_: &str, _: Value| {});
        stack::stop_box(root, key, &quiet).await
            .context("a box shell on this worktree never closed, and its box can't be stopped: not using the worktree")?;
    }
    let w = wt.to_path_buf();
    tokio::task::spawn_blocking(move || discard_work(&w)).await?
        .context("a box shell on this worktree never closed, and resetting it to HEAD fails: not using the worktree")?;
    let _ = std::fs::remove_file(shell_marker(wt));
    Ok(())
}

/// After a restart of dat (or the worker daemon): a box shell on run `key`'s worktree `wt` that
/// never closed may have left writers in the box. They are stopped (`stack::stop_box`) before
/// anything uses the worktree again; the marker stays, so the next box shell on it also
/// resets the worktree to HEAD before it takes its baseline.
pub async fn stop_after_crash(root: &Path, key: &str, wt: &Path) -> Result<()> {
    if std::fs::symlink_metadata(shell_marker(wt)).is_err() || !stack::valid_key(key) { return Ok(()); }
    let _lock = stack::lock_key(root, key).await?;
    crate::gates::stop_checks(root, key).await?;
    let quiet: Sink = Arc::new(|_: &str, _: Value| {});
    stack::stop_box(root, key, &quiet).await
}

/// The socket dirs (`data/jobs/<id>.box`, `data/b/<random>`) and guard stores (`….guard`) of
/// box shells a dead dat left behind. Only while no gateway of this process is open.
pub fn reap_leftovers(root: &Path) {
    if LIVE.load(std::sync::atomic::Ordering::SeqCst) == 0 { reap_leftovers_in(root); }
}

fn reap_leftovers_in(root: &Path) {
    let entries = |d: &str| std::fs::read_dir(root.join(d)).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let ours = |p: &Path| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".box") || n.ends_with(".box.guard"));
    for p in entries("data/jobs").into_iter().filter(|p| ours(p)).chain(entries("data/b")) {
        let gone = match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p),
            Ok(_) => std::fs::remove_file(&p),
            Err(_) => continue,
        };
        if let Err(e) = gone { eprintln!("removing the leftover box shell dir {}: {e}", p.display()); }
    }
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
            if c.target.repo.stack.is_some() {
                stack::shell(&c.target, c.repo.as_deref(), c.service.as_deref(), c.workdir.as_deref(), &c.command, c.timeout, &mut *on_out).await
            } else {
                anyhow::ensure!(c.service.is_none() && c.repo.is_none(), "plain repository checks do not accept --service or --repo");
                crate::gates::check(&c.target, &c.command, c.timeout, &mut *on_out).await
            }
        }));
        let stop: Stopper = Arc::new(|t: Target| Box::pin(async move {
            if t.repo.stack.is_some() { stack::stop_box(&t.root, &t.key, &t.sink).await }
            else { crate::gates::stop_checks(&t.root, &t.key).await }
        }));
        Self::start_with(sock, job_id, target, spec, run, stop).await
    }

    pub async fn start_with(sock: &Path, job_id: String, target: Target, spec: ShellSpec, run: Runner, stop: Stopper) -> Result<Gateway> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        // An earlier gateway on these worktrees (a cancelled job's) may still be closing. Locked
        // in path order: two gateways never wait on each other.
        let job_wt = target.job_wt()?;
        let others = other_checkouts(&target, &job_wt);
        let mut all: Vec<&Path> = std::iter::once(job_wt.as_path()).chain(others.iter().map(|(_, w)| w.as_path())).collect();
        all.sort();
        let mut worktrees = vec![];
        for wt in &all {
            worktrees.push(worktree_lock(wt).lock_owned().await);
        }
        // The baseline must never be taken from a failed job's tampered read-only paths, nor
        // from a tree that a crashed box shell's leftovers may still be writing: that goes for
        // every checkout a box shell guarded.
        let marked: Vec<PathBuf> = all.iter().filter(|wt| [shell_marker(wt), taint_marker(wt)].iter().any(|m| std::fs::symlink_metadata(m).is_ok()))
            .map(|wt| wt.to_path_buf()).collect();
        if !marked.is_empty() {
            {
                let _lock = stack::lock_key(&target.root, &target.key).await?;
                stop(target.clone()).await.context("an earlier box shell on this worktree did not close, and its box can't be stopped: not starting")?;
            }
            for wt in marked {
                tokio::task::spawn_blocking(move || discard_work(&wt)).await?.context(
                    "an earlier box shell could not put this worktree's read-only paths back, and resetting it to HEAD fails: not starting")?;
            }
        }
        let (wt, s, store) = (job_wt.clone(), spec.clone(), guard_store(sock)?);
        let baseline = tokio::task::spawn_blocking(move || guard::take(&wt, &s.readonly, s.whole_ro, &s.writable, &store)).await?
            .context("recording read-only paths")?;
        // After the baseline: its `take` makes the store afresh.
        let store = guard_store(sock)?;
        let others = tokio::task::spawn_blocking(move || others.into_iter().enumerate().map(|(i, (repo, wt))| {
            let snap = guard::take(&wt, &[], true, &[], &store.join(format!("o{i}"))).with_context(|| format!("recording {repo}'s checkout"))?;
            Ok(Other { repo, wt, snap })
        }).collect::<Result<Vec<_>>>()).await??;
        if std::fs::symlink_metadata(sock).is_ok_and(|m| m.file_type().is_socket()) {
            std::fs::remove_file(sock).with_context(|| format!("removing stale {}", sock.display()))?;
        }
        // Each guarded checkout: a crash before the close leaves it to be reset.
        let markers: Vec<PathBuf> = std::iter::once(&job_wt).chain(others.iter().map(|o| &o.wt)).map(|w| shell_marker(w)).collect();
        let unmark = || for m in &markers { let _ = std::fs::remove_file(m); };
        for m in &markers {
            if let Err(e) = std::fs::write(m, b"") {
                unmark();
                return Err(e).with_context(|| m.display().to_string());
            }
        }
        let listener = match UnixListener::bind(sock) {
            Ok(l) => l,
            Err(e) => {
                unmark();
                return Err(e).with_context(|| format!("binding {}", sock.display()));
            }
        };
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
        LIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ctx = Arc::new(Ctx { job_id, job_wt, target, run, stop, baseline, others, turn: Default::default(), secrets: Default::default(), called: Default::default(), put_back: Default::default(), call_secrets: Default::default(), _worktrees: worktrees });
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let c = ctx.clone();
        let accept = tokio::spawn(async move {
            let mut calls = tokio::task::JoinSet::new();
            let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    r = listener.accept() => match r {
                        Ok((conn, _)) => {
                            while calls.try_join_next().is_some() {}
                            match slots.clone().try_acquire_owned() {
                                Ok(slot) => { calls.spawn(serve(conn, c.clone(), slot)); }
                                // Refused without a task: one line into the socket's buffer
                                // (a non-blocking write), then closed.
                                Err(_) => if let Ok(mut s) = conn.into_std() {
                                    let _ = std::io::Write::write(&mut s, Done { error: Some(format!("too many dat-box connections at once \
                                        (at most {MAX_CONNECTIONS}); calls run one at a time")), ..Done::default() }.line().as_bytes());
                                },
                            }
                        }
                        // Out of descriptors, say: the gateway stays, and tries again shortly.
                        Err(e) => {
                            eprintln!("box shell {}: accept: {e}", c.job_id);
                            tokio::select! {
                                _ = &mut stopped => break,
                                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                            }
                        }
                    },
                }
            }
            // Cancels the calls in flight: each drops its run future (stack::shell kills it).
            calls.shutdown().await;
        });
        Ok(Gateway { sock: sock.into(), ctx, stop: Some(stop), accept: Some(accept) })
    }

    /// Closes the socket and cancels calls in flight, stops everything in the box that can
    /// write the worktree (every service, called or not, and what ran in them) and sweeps it,
    /// then restores the read-only paths to the job's start. Call before the job's changes are
    /// used. An error means the read-only paths may not be as they were, or something may
    /// still write them: the job's work must not be used.
    ///
    /// The close runs as a task of its own, which holds the worktree until it is done: dropping
    /// this future (a job cancelled while it closes) doesn't stop it halfway. A failed close
    /// resets the worktree to HEAD (`discard_work`) before the task ends.
    pub async fn shutdown(mut self) -> Result<Closed> {
        let accept = self.stop_accepting();
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            if let Some(accept) = accept { let _ = accept.await; }
            finish(&ctx).await
        }).await.unwrap_or_else(|e| Err(anyhow::anyhow!("closing the box shell: {e}")))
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
                // The task holds `ctx`, so the worktree stays locked until it is done.
                rt.spawn(async move {
                    let _ = accept.await;
                    if let Err(e) = finish(&ctx).await { eprintln!("box shell {}: {e:#}", ctx.job_id); }
                });
            }
            Err(_) => {
                // A cancelled call may still run until its box lock is free: restore after that.
                // Without a runtime the box isn't stopped: the shell marker stays, so the next
                // box shell on this worktree stops it and resets the worktree first.
                let t = &ctx.target;
                let failed = match stack::lock_key_blocking(&t.root, &t.key) {
                    Ok(_lock) => restore_now(&ctx).2.map(|e| format!("{e:#}")),
                    Err(e) => Some(format!("box lock: {e:#}; read-only paths not restored")),
                };
                if let Some(e) = failed {
                    eprintln!("box shell {}: {}", ctx.job_id, redact(&e, &ctx.secrets.lock().unwrap()));
                    discard_after_drop(&ctx);
                }
            }
        }
    }
}

/// `close`; when it fails, none of the job's work may stay: the worktree goes back to HEAD
/// (`discard_work`), or stays marked for the next use of it to retry.
/// The other checkouts too: none of them holds work of its own between jobs (each job's is
/// committed in its own worktree).
async fn finish(ctx: &Arc<Ctx>) -> Result<Closed> {
    let e = match close(ctx).await {
        Ok(c) => return Ok(c),
        Err(e) => e,
    };
    let c = ctx.clone();
    Err(match tokio::task::spawn_blocking(move || discard_all(&c)).await {
        Ok(Ok(())) => e.context("the worktree was reset to HEAD"),
        Ok(Err(r)) => e.context(format!("resetting the worktree failed too: {r:#}")),
        Err(r) => e.context(format!("resetting the worktree failed too: {r}")),
    })
}

/// `discard_work` on the target's worktree and every other checkout; each one tried, the
/// first failure returned.
fn discard_all(ctx: &Ctx) -> Result<()> {
    let mut first = None;
    for wt in std::iter::once(&ctx.job_wt).chain(ctx.others.iter().map(|o| &o.wt)) {
        if let Err(e) = discard_work(wt) {
            first.get_or_insert(e.context(wt.display().to_string()));
        }
    }
    first.map_or(Ok(()), Err)
}

/// A dropped gateway (a cancelled or stopped job) whose read-only paths couldn't be put back:
/// as after a failed close, the worktrees go back to HEAD, or stay marked for the next start.
fn discard_after_drop(ctx: &Ctx) {
    if let Err(e) = discard_all(ctx) {
        eprintln!("box shell {}: {e:#}", ctx.job_id);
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
/// Rule files git would block on go first: git reads them for `clean`.
///
/// A marker that can't be written doesn't stop the reset, and a failed reset's error says
/// whether the next use retries it (Grill round 4, R4-M2).
pub fn discard_work(wt: &Path) -> Result<()> {
    let marker = taint_marker(wt);
    let marking = std::fs::write(&marker, b"").with_context(|| marker.display().to_string());
    let reset = guard::remove_special_rule_files(wt, &[], true, &Default::default()).context("removing special rule files")
        .and_then(|_| crate::git::reset_to(wt, "HEAD").context("resetting the worktree to HEAD"));
    match reset {
        Ok(()) => match std::fs::remove_file(&marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::new(e).context(marker.display().to_string())),
            _ => Ok(()),
        },
        Err(e) if std::fs::symlink_metadata(&marker).is_ok() => Err(e.context("the worktree stays marked: its next use retries the reset")),
        Err(e) => {
            let why = marking.err().unwrap_or_else(|| anyhow::anyhow!("the marker is gone"));
            // A box shell's own marker (dat died, or this is its close) makes the next use
            // reset too (`settle_worktree`), so only without it is there no retry.
            Err(e.context(if std::fs::symlink_metadata(shell_marker(wt)).is_ok() {
                format!("the worktree could not be marked ({why:#}), but its box shell marker stays: its next use retries the reset")
            } else {
                format!("the worktree could not be marked ({why:#}): its next use does not retry the reset")
            }))
        }
    }
}

/// What `shutdown` did.
#[derive(Debug)]
pub struct Closed {
    /// Read-only paths put back, as they are (the `box_shell_closed` event has them redacted),
    /// then other checkouts' paths as `<repo>:<path>`.
    #[allow(dead_code)]
    pub reverted: Vec<String>,
    /// Every read-only path of the target put back during the job (each call's and the
    /// close's), counted once.
    pub put_back: usize,
    /// Those paths as the events show them (redacted); empty when the names are withheld.
    pub put_back_names: Vec<String>,
}

/// The guard's file copies: next to the socket's private directory, not in it (that one is
/// mounted into the agent's container).
fn guard_store(sock: &Path) -> Result<PathBuf> {
    let dir = sock.parent().context("the socket's directory")?;
    let mut name = dir.file_name().context("the socket's directory")?.to_os_string();
    name.push(".guard");
    Ok(dir.with_file_name(name))
}

/// `restore_now`, off the async runtime: it reads and writes files.
async fn restore(ctx: &Arc<Ctx>) -> (Vec<String>, Vec<String>, Option<anyhow::Error>) {
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || restore_now(&c)).await
        .unwrap_or_else(|e| (vec![], vec![], Some(anyhow::anyhow!("restoring: {e}"))))
}

/// The target's read-only paths (`baseline`), then every other checkout whole. Returns the
/// target's paths put back, the others' as `<repo>:<path>`, and the errors.
fn restore_now(ctx: &Ctx) -> (Vec<String>, Vec<String>, Option<anyhow::Error>) {
    let (own, err) = ctx.baseline.restore(&ctx.job_wt);
    let mut errs: Vec<String> = err.into_iter().map(|e| format!("{e:#}")).collect();
    let mut others = vec![];
    for o in &ctx.others {
        let (paths, err) = o.snap.restore(&o.wt);
        others.extend(paths.into_iter().map(|p| format!("{}:{p}", o.repo)));
        if let Some(e) = err { errs.push(format!("{}: {e:#}", o.repo)); }
    }
    (own, others, (!errs.is_empty()).then(|| anyhow::anyhow!("{}", errs.join("; "))))
}

/// `stack::box_secrets` for `t`, off the async runtime: it runs git.
async fn secrets_off_runtime(t: &Target) -> Result<Vec<String>> {
    if t.repo.stack.is_none() { return Ok(vec![]); }
    let t = t.clone();
    tokio::task::spawn_blocking(move || stack::box_secrets(&t)).await?
}

/// Paths as the agent and the events see them: a file name may hold a mounted value.
fn shown_paths(paths: &[String], secrets: &[String]) -> Vec<String> {
    paths.iter().map(|p| redact(p, secrets)).collect()
}

/// Every call's secrets and the close's, for the job's names: once each, longest first, as
/// `redact` needs (one may be a prefix of another; Round 7, M-2).
fn every_secret(calls: &std::collections::BTreeSet<String>, close: &[String]) -> Vec<String> {
    let mut all: Vec<String> = calls.iter().chain(close).cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    all
}

async fn close(ctx: &Arc<Ctx>) -> Result<Closed> {
    let _turn = ctx.turn.lock().await;
    let t = &ctx.target;
    // What the box mounted, or what the last call redacted with.
    let secrets = match secrets_off_runtime(t).await {
        Ok(s) => Some(s),
        Err(_) => Some(ctx.secrets.lock().unwrap().clone()).filter(|s| !s.is_empty()),
    };
    let lock = stack::lock_key(&t.root, &t.key).await;
    let mut errs = vec![];
    // Without the lock a cancelled call may still be running: the restore can't be trusted.
    let stopped = match (&lock, ctx.called.load(std::sync::atomic::Ordering::SeqCst)) {
        // No call ever reached the box: nothing of this job runs there.
        (Ok(_), false) => None,
        // Nothing that can write the worktree may run past this point, so stop it all: every
        // service (also one only reached through another), what ran in them, and what they
        // started. Then the sweep: a root-owned directory would keep the restore from working.
        (Ok(_), true) => Some((ctx.stop)(t.clone()).await),
        (Err(e), _) => Some(Err(anyhow::anyhow!("box lock: {e:#}"))),
    };
    if let Some(Err(e)) = &stopped { errs.push(format!("stopping the box: {e:#}")); }
    let (own, others, err) = restore(ctx).await;
    let reverted = [own.clone(), others].concat();
    drop(lock);
    if let Some(e) = err { errs.push(format!("restoring read-only paths: {e:#}")); }
    let shown = match &secrets {
        Some(s) => shown_paths(&reverted, s),
        None if reverted.is_empty() => vec![],
        None => vec![format!("{} paths (names withheld: the mounted files could not be read)", reverted.len())],
    };
    // The whole job's, for the role's next job (glob layouts spec §5.2): named as the events
    // name them, or not at all. Its layout's paths only: another checkout's are not the role's.
    let all: Vec<String> = { let mut a = ctx.put_back.lock().unwrap(); a.extend(own.iter().cloned()); a.iter().cloned().collect() };
    let put_back_names = secrets.as_ref().map(|s| shown_paths(&all, &every_secret(&ctx.call_secrets.lock().unwrap(), s))).unwrap_or_default();
    (t.sink)("box_shell_closed", json!({"job_id": ctx.job_id, "reverted": shown,
        "stopped": stopped.as_ref().map(Result::is_ok)}));
    let errs = match (&secrets, errs.is_empty()) {
        (_, true) => String::new(),
        (Some(s), false) => redact(&errs.join("; "), s),
        (None, false) => "details withheld: the mounted files could not be read".into(),
    };
    anyhow::ensure!(errs.is_empty(), "closing the box shell: {errs}");
    // Closed cleanly: nothing of this shell runs any more.
    for wt in std::iter::once(&ctx.job_wt).chain(ctx.others.iter().map(|o| &o.wt)) {
        let _ = std::fs::remove_file(shell_marker(wt));
    }
    Ok(Closed { reverted, put_back: all.len(), put_back_names })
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

/// A service or repo name that can't pass for a flag or a path.
fn name_ok(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// The service a call runs in: `None` for the stack's own (named or not), so its `user` and
/// `workdir` apply; else the name, checked so it can't pass for a `docker compose` flag.
fn call_service(asked: Option<&str>, default: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(s) = asked else { return Ok(None) };
    if !name_ok(s) { return Err(format!("bad service name {s:?}: letters, digits, `_`, `.` and `-` only")); }
    Ok((Some(s) != default).then(|| s.to_string()))
}

fn add_error(d: &mut Done, e: String) {
    d.error = Some(match d.error.take() { Some(prev) => format!("{prev}; {e}"), None => e });
}

/// One connection; `_slot` is its place among `MAX_CONNECTIONS`.
async fn serve(conn: UnixStream, ctx: Arc<Ctx>, _slot: tokio::sync::OwnedSemaphorePermit) {
    let (rd, mut wr) = conn.into_split();
    let mut rd = BufReader::new(rd);
    let read = tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut rd)).await
        .unwrap_or_else(|_| Err(format!("no request within {} s", REQUEST_TIMEOUT.as_secs())));
    // The default service is the named repo's own; an unknown repo is `stack::shell`'s to refuse.
    let parsed = read.and_then(|r| {
        if let Some(n) = r.repo.as_deref() {
            if !name_ok(n) { return Err(format!("bad repo name {n:?}: letters, digits, `_`, `.` and `-` only")); }
        }
        // No `--repo`: the job's own checkout (its target).
        let peer = r.repo.as_deref().or(ctx.target.target.as_deref()).filter(|n| *n != ctx.target.repo_name);
        let stack = match peer {
            Some(n) => ctx.target.peers.iter().find(|p| p.repo_name == n).and_then(|p| p.repo.stack.as_ref()),
            None => ctx.target.repo.stack.as_ref(),
        };
        let workdir = work_dir(r.cwd.as_deref(), &peer.map_or_else(|| "/work".to_string(), stack::peer_mount));
        let default = stack.and_then(|s| s.service.clone());
        Ok((call_service(r.service.as_deref(), default.as_deref())?, default, workdir, r))
    });
    let (req, service, default, workdir) = match parsed {
        Ok((service, default, workdir, r)) => (r, service, default, workdir),
        Err(e) => { send(&mut wr, Done { error: Some(e), ..Done::default() }.line().as_bytes()).await; return; }
    };
    ctx.called.store(true, std::sync::atomic::Ordering::SeqCst);
    // What the call runs in, by name, for the event.
    let svc_name = service.clone().or(default);
    // Queued calls wait here, before anything is recorded or run.
    let _turn = ctx.turn.lock().await;
    let started = Instant::now();
    let t = &ctx.target;
    let (tx, mut rx) = unbounded_channel::<String>();
    let mut d = Done::default();
    let (mut secrets_, mut output_bytes, mut gone) = (vec![], 0, false);
    let found = secrets_off_runtime(t).await;
    match found {
        Err(e) => d.error = Some(format!("{e:#}")),
        Ok(s) => {
            secrets_ = s;
            *ctx.secrets.lock().unwrap() = secrets_.clone();
            let out = Arc::new(Mutex::new(Out { red: LineRedactor::new(secrets_.clone()), tx: tx.clone(), bytes: 0, held: 0, sent: 0, cut: false }));
            let o = out.clone();
            let call = ShellCall {
                target: Target { sink: progress_sink(t.sink.clone(), tx.clone(), secrets_.clone()), ..t.clone() },
                repo: req.repo.clone(),
                service: service.clone(),
                workdir: Some(workdir.clone()),
                command: req.command.clone(),
                timeout: Duration::from_secs(req.timeout.map_or(DEFAULT_TIMEOUT.as_secs(), |s| s.clamp(1, MAX_TIMEOUT.as_secs()))),
                on_out: Box::new(move |b| o.lock().unwrap().push(b)),
            };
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
            let (own, others, err) = restore(&ctx).await;
            drop(lock);
            ctx.put_back.lock().unwrap().extend(own.iter().cloned());
            ctx.call_secrets.lock().unwrap().extend(secrets_.iter().cloned());
            d.reverted = shown_paths(&[own, others].concat(), &secrets_);
            if let Some(e) = err { add_error(&mut d, format!("restoring read-only paths: {e:#}")); }
        }
    }
    if d.secs == 0.0 { d.secs = started.elapsed().as_secs_f64(); }
    d.error = d.error.map(|e| redact(&e, &secrets_));
    (t.sink)("box_exec", json!({
        "job_id": ctx.job_id, "repo": req.repo, "service": svc_name.map(|s| redact(&s, &secrets_)),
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
        let checks: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {typecheck: yarn ts-check}").unwrap();
        assert!(shell_allowed(&checks, &implementer, Planning));
        assert!(!shell_allowed(&checks, &agent(&["Read"], "ro", &["api.anthropic.com"]), Planning));
    }

    #[test]
    fn note_with_and_without_shell() {
        let services = ["app".to_string(), "db".into()];
        let on = stack_note(&aym(true), Some(&services), true, false, &[]);
        for want in ["dat-box", "codecept", "`app`", "/var/www/backend", "db", "--service", "--timeout",
            "ONE quoted argument", "`dat-box -- 'composer install && vendor/bin/phpunit'`", "`dat-box -- 'vendor/bin/codecept run unit'`",
            "cold box can take minutes to start", "(N+120)*1000", "1800000", "480 s", "1680 s"] {
            assert!(on.contains(want), "{want}: {on}");
        }
        assert!(!on.contains("600 s") && !on.contains("at most 1800 s"), "{on}");
        let off = stack_note(&aym(false), None, false, false, &[]);
        assert!(off.contains("gate_failure") && !off.contains("dat-box"), "{off}");
        assert!(off.contains("blocked"), "{off}");
        let plain: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert_eq!(stack_note(&plain, None, false, false, &[]), "");
        assert_eq!(stack_note(&plain, None, true, false, &[]), "");
        let checks: crate::profile::Repo = serde_yaml::from_str("vcs: local\nimage: node:20\ncommands: {typecheck: yarn ts-check}").unwrap();
        let note = stack_note(&checks, None, true, false, &[]);
        assert!(note.contains("node:20") && note.contains("dat-box -- 'typecheck'") && note.contains("yarn ts-check"), "{note}");
        assert!(note.contains("local overrides") && note.contains("not shell commands"), "{note}");
        // Grill C-M7: a Codex job's calls end at 480 s, and it has no Bash timeout to set.
        let codex = stack_note(&aym(true), Some(&services), true, true, &[]);
        assert!(codex.contains("480 s") && !codex.contains("1680") && !codex.contains("1800000") && !codex.contains("Bash"), "{codex}");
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

    /// The agent's real client, gateway, and configured runtime, without calling an LLM.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires Docker, node:20, and the DAT agent network"]
    async fn plain_checks_use_the_real_runtime_and_restore_protected_files() {
        let wt = repo();
        let (mut t, _) = target(wt.path(), "");
        t.repo.stack = None;
        t.repo.image = "node:20".into();
        t.repo.commands.lint = Some("node -p process.version".into());
        t.repo.commands.typecheck = Some("node -e 'console.error(\"TS2322: actual compiler output\"); process.exit(1)'".into());
        t.repo.commands.test = Some("printf changed > tests/a.php".into());
        t.repo.commands.build = Some("node -e 'setTimeout(() => {}, 60000)'".into());
        std::fs::create_dir_all(t.root.join("data/proxy/allow")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let s = spec(&t, &["tests"]);
        let gw = Gateway::start(&sock, "plain-check".into(), t, s).await.unwrap();
        let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../../images/agent-base/dat-box");
        let command = async |name: &str| node_dat_box(client).args(["--", name])
            .env("DAT_BOX_SOCK", &sock).output().await.unwrap();
        let out = command("lint").await;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8_lossy(&out.stdout).contains("v20."), "the repo image, not the agent's Node version");
        let out = command("typecheck").await;
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stdout).contains("TS2322: actual compiler output"));
        assert!(command("test").await.status.success());
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        for rejected in ["setup", "setup_host", "echo arbitrary", "typecheck; echo injected"] {
            let out = command(rejected).await;
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("unknown or unconfigured check"));
        }
        let out = node_dat_box(client).args(["--timeout", "1", "--", "build"])
            .env("DAT_BOX_SOCK", &sock).output().await.unwrap();
        assert_eq!(out.status.code(), Some(124), "timed-out check is killed and reported");
        gw.shutdown().await.unwrap();
        assert!(!shell_marker(wt.path()).exists());
    }

    /// The image's `dat-box` as a job runs it: from `/work/src` (this host has no /work).
    fn node_dat_box(client: &str) -> tokio::process::Command {
        let mut c = tokio::process::Command::new("node");
        c.args(["-e", &format!("process.cwd = () => '/work/src'; process.argv.splice(1, 0, 'dat-box'); require({client:?})"), "--"]);
        c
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
        let dat_box = |args: &[&str]| node_dat_box(client).args(args).env("DAT_BOX_SOCK", &sock).output();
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
        // Run outside /work, the call still runs (from the checkout's mount).
        let out = tokio::process::Command::new("node").arg(client).args(["--", "true"]).current_dir("/").env("DAT_BOX_SOCK", &sock).output().await.unwrap();
        assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(box_exec(&events).len(), 3);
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
        assert!(Gateway::start_with(&sock, "j".into(), t.clone(), s.clone(), runner(|_| Box::pin(async { ok(0) })), no_stop()).await.is_err(),
            "a non-socket file is not ours to remove");
        std::fs::remove_file(&sock).unwrap();
        // A stale socket from a previous run is replaced.
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        let gw = Gateway::start_with(&sock, "j".into(), t, s, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap();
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

    /// A stopper that counts its calls and fails while `fail` is set.
    fn counting_stop(fail: Arc<std::sync::atomic::AtomicBool>) -> (Stopper, Arc<std::sync::atomic::AtomicUsize>) {
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = n.clone();
        let stop: Stopper = Arc::new(move |_| {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let failing = fail.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { if failing { anyhow::bail!("compose stop: box gone") } else { Ok(()) } })
        });
        (stop, n)
    }

    #[tokio::test]
    async fn shutdown_stops_the_box_then_restores() {
        let wt = repo();
        let (stop, stops) = counting_stop(Default::default());
        let run = runner(|c| {
            let f = c.target.wt.join("tests/a.php");
            std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); std::fs::write(f, "late").unwrap(); });
            Box::pin(async { ok(0) })
        });
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, events) = target(wt.path(), "");
        let s = spec(&t, &["tests"]);
        let gw = Gateway::start_with(&sock, "job-1".into(), t, s, run, stop).await.unwrap();
        assert!(shell_marker(wt.path()).exists());
        for svc in [Value::Null, json!("db"), json!("app")] { call(&sock, json!({"command": "x", "service": svc})).await; }
        tokio::time::sleep(Duration::from_millis(400)).await;
        let closed = gw.shutdown().await.unwrap();
        assert_eq!(closed.reverted, ["tests/a.php"]);
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1, "once, at the close");
        assert!(!sock.exists() && !shell_marker(wt.path()).exists());
        let closed: Vec<Value> = events.lock().unwrap().iter().filter(|(k, _)| k == "box_shell_closed").map(|(_, v)| v.clone()).collect();
        assert_eq!(closed, [json!({"job_id": "job-1", "reverted": ["tests/a.php"], "stopped": true})]);
    }

    /// S2S-102: the close counts every path put back during the job, each call's and its own,
    /// once, so the role's next job is told (glob layouts spec §5.2).
    #[tokio::test]
    async fn the_close_counts_what_every_call_put_back() {
        let wt = repo();
        let run = runner(|c| Box::pin(async move { std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap(); ok(0) }));
        let (gw, sock, _events, _d) = start(wt.path(), "", &["tests"], run).await;
        for _ in 0..2 { assert_eq!(call(&sock, json!({"command": "edit"})).await.last().unwrap()["reverted"], json!(["tests/a.php"])); }
        std::fs::write(wt.path().join("tests/n.php"), "n").unwrap();
        let closed = gw.shutdown().await.unwrap();
        assert_eq!(closed.reverted, ["tests/n.php"]);
        assert_eq!((closed.put_back, closed.put_back_names), (2, vec!["tests/a.php".to_string(), "tests/n.php".into()]));
    }

    /// A box that can't be stopped may still run writers: the close fails (the job's work
    /// goes), the marker stays, and the next start stops the box and resets the worktree first.
    #[tokio::test]
    async fn shutdown_fails_when_the_box_cannot_be_stopped_or_restored() {
        let wt = repo();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (stop, stops) = counting_stop(fail.clone());
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, _ev) = target(wt.path(), "");
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
        call(&sock, json!({"command": "x"})).await;
        std::fs::write(wt.path().join("tests/a.php"), "X").unwrap();
        std::fs::write(wt.path().join("src/b.php"), "work").unwrap();
        let e = format!("{:#}", gw.shutdown().await.unwrap_err());
        assert!(e.contains("box gone"), "{e}");
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A", "restored all the same");
        assert!(shell_marker(wt.path()).exists());
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 2, "the next start stopped the box");
        assert_eq!(std::fs::read_to_string(wt.path().join("src/b.php")).unwrap(), "B", "and reset the worktree");
        gw.shutdown().await.unwrap();
        // A failed restore is an error.
        add_backend(wt.path());
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests", "backend/tests"]), runner(|_| Box::pin(async { ok(0) })), stop).await.unwrap();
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

    #[tokio::test]
    async fn a_call_can_name_a_peer_repo() {
        let wt = repo();
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |c| { s.lock().unwrap().push(c.repo.clone()); Box::pin(async { ok(0) }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        for bad in ["-x", "a b", "", "a/b"] {
            let lines = call(&sock, json!({"command": "id", "repo": bad})).await;
            assert!(lines[0]["error"].as_str().unwrap().contains("bad repo name"), "{bad}: {lines:?}");
        }
        call(&sock, json!({"command": "id"})).await;
        call(&sock, json!({"command": "id", "repo": "pr"})).await;
        assert_eq!(*seen.lock().unwrap(), [None, Some("pr".to_string())]);
        assert_eq!(box_exec(&events).last().unwrap()["repo"], "pr");
    }

    /// A gateway whose target is peer `pr` (a chunk in a peer), beside the primary `r` and a
    /// read-only peer `lib`: (gateway, socket, events, primary, pr, lib, socket dir).
    async fn peer_chunk(run: Runner) -> (Gateway, PathBuf, Events, Wt, Wt, Wt, tempfile::TempDir) {
        let (wt, pr, lib) = (repo(), repo(), repo());
        let (mut t, events) = target(wt.path(), "");
        let peer = |n: &str, w: &Wt| crate::stack::PeerTarget { repo_name: n.into(), repo: t.repo.clone(), wt: w.path().into(), files: vec![], sha: None };
        t.peers = vec![peer("pr", &pr), peer("lib", &lib)];
        t.target = Some("pr".into());
        let mut sp = spec(&t, &["tests"]);
        (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let gw = Gateway::start_with(&sock, "job-1".into(), t, sp, run, no_stop()).await.unwrap();
        (gw, sock, events, wt, pr, lib, dir)
    }

    /// Everything a call could do to a checkout: change and remove tracked files, add an
    /// untracked one.
    fn scribble(wt: &Path) {
        std::fs::write(wt.join("src/b.php"), "changed").unwrap();
        std::fs::remove_file(wt.join("tests/a.php")).unwrap();
        std::fs::write(wt.join("new.txt"), "n").unwrap();
    }

    fn pristine(wt: &Path) -> bool {
        std::fs::read_to_string(wt.join("src/b.php")).unwrap() == "B" && wt.join("tests/a.php").exists() && !wt.join("new.txt").exists()
    }

    /// The box mounts every checkout of the run read-write, and a call can reach any of them
    /// (`--repo`, or a path): only the target's may change in a job. The others go back whole
    /// after each call, and at the close for a writer that outlived its call.
    #[tokio::test]
    async fn a_call_cannot_change_another_checkout() {
        let paths: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let p = paths.clone();
        let run = runner(move |_| { let p = p.lock().unwrap().clone(); Box::pin(async move {
            for w in &p { scribble(w); }
            // The target's own work, outside its read-only paths.
            std::fs::write(p[1].join("src/b.php"), "mine").unwrap();
            ok(0)
        }) });
        let (gw, sock, events, wt, pr, lib, _d) = peer_chunk(run).await;
        *paths.lock().unwrap() = vec![wt.path().into(), pr.path().into(), lib.path().into()];
        assert!(shell_marker(wt.path()).exists() && shell_marker(lib.path()).exists(), "a crash leaves every guarded checkout marked");
        let last = call(&sock, json!({"command": "edit", "repo": "r"})).await.pop().unwrap();
        assert!(pristine(wt.path()) && pristine(lib.path()), "the primary and the other peer are as they were");
        assert_eq!(std::fs::read_to_string(pr.path().join("src/b.php")).unwrap(), "mine", "the target's edit stays");
        assert!(pr.path().join("new.txt").exists(), "and its new file");
        assert!(pr.path().join("tests/a.php").exists(), "its read-only paths are still guarded");
        let reverted: Vec<&str> = last["reverted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        for want in ["tests/a.php", "r:src/b.php", "r:new.txt", "r:tests/a.php", "lib:src/b.php"] {
            assert!(reverted.contains(&want), "{want}: {reverted:?}");
        }
        assert_eq!(box_exec(&events)[0]["reverted"], last["reverted"]);
        // A writer that outlived its call: the close puts the checkout back too.
        scribble(wt.path());
        let closed = gw.shutdown().await.unwrap();
        assert!(pristine(wt.path()), "restored at the close");
        assert!(closed.reverted.iter().any(|r| r == "r:src/b.php"), "{:?}", closed.reverted);
        assert_eq!(closed.put_back, 1, "only the target's read-only path counts for the role");
        assert_eq!(std::fs::read_to_string(pr.path().join("src/b.php")).unwrap(), "mine");
        for w in [wt.path(), pr.path(), lib.path()] { assert!(!shell_marker(w).exists(), "{}", w.display()); }
    }

    /// A box shell that never closed (dat died) may have changed any checkout it guarded, and
    /// left it marked: the next one on the run stops the box and resets each marked checkout
    /// before it records it.
    #[tokio::test]
    async fn a_crashed_shell_leaves_no_change_in_another_checkout() {
        let stops = Arc::new(Mutex::new(0));
        let n = stops.clone();
        let stop: Stopper = Arc::new(move |_| { *n.lock().unwrap() += 1; Box::pin(async { Ok(()) }) });
        let (wt, pr, lib) = (repo(), repo(), repo());
        // What a dead gateway targeting `lib` left: its markers, and a change in the primary.
        for w in [wt.path(), lib.path()] { std::fs::write(shell_marker(w), b"").unwrap(); }
        scribble(wt.path());
        let (mut t, _ev) = target(wt.path(), "");
        let peer = |n: &str, w: &Wt| crate::stack::PeerTarget { repo_name: n.into(), repo: t.repo.clone(), wt: w.path().into(), files: vec![], sha: None };
        t.peers = vec![peer("pr", &pr), peer("lib", &lib)];
        t.target = Some("pr".into());
        let mut sp = spec(&t, &[]);
        (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
        let dir = tempfile::tempdir().unwrap();
        let gw = Gateway::start_with(&dir.path().join("box.sock"), "job-2".into(), t, sp, runner(|_| Box::pin(async { ok(0) })), stop).await.unwrap();
        assert!(pristine(wt.path()), "the crashed shell's change in another checkout is gone before anything uses it");
        assert_eq!(*stops.lock().unwrap(), 1, "the box is stopped once");
        gw.shutdown().await.unwrap();
        for w in [wt.path(), pr.path(), lib.path()] { assert!(!shell_marker(w).exists(), "{}", w.display()); }
    }

    /// P11: `dat-box` sends its folder; `/work/<rel>` runs from that folder of the call's
    /// checkout (a peer chunk's target is its peer); any other folder, or an old client
    /// without one, runs from the checkout's mount as before.
    #[tokio::test]
    async fn dat_box_maps_work_paths_into_the_checkout() {
        let (wt, peer) = (repo(), repo());
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |c| { s.lock().unwrap().push(c.workdir.clone()); Box::pin(async { ok(0) }) });
        let (mut t, _events) = target(wt.path(), "");
        t.peers = vec![crate::stack::PeerTarget { repo_name: "pr".into(), repo: t.repo.clone(), wt: peer.path().into(), files: vec![], sha: None }];
        t.target = Some("pr".into());
        let mut sp = spec(&t, &[]);
        (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let _gw = Gateway::start_with(&sock, "job-1".into(), t, sp, run, no_stop()).await.unwrap();
        call(&sock, json!({"command": "ls", "cwd": "/work/src"})).await;
        call(&sock, json!({"command": "ls", "cwd": "/work"})).await;
        call(&sock, json!({"command": "ls"})).await;
        call(&sock, json!({"command": "ls", "cwd": "/work/src", "repo": "r"})).await;
        // Outside /work: from the mount, as an old client (never refused).
        for other in ["/etc", "/workx", "/work/../etc", "work/src"] {
            let lines = call(&sock, json!({"command": "ls", "cwd": other})).await;
            assert_eq!(lines.last().unwrap()["error"], Value::Null, "{other}");
        }
        let at = |w: &str| Some(w.to_string());
        assert_eq!(*seen.lock().unwrap(), [at("/peers/pr/src"), at("/peers/pr"), at("/peers/pr"), at("/work/src"),
            at("/peers/pr"), at("/peers/pr"), at("/peers/pr"), at("/peers/pr")]);
        // The folder is where compose runs in the box; its file then goes by its full path.
        let stack: crate::profile::Stack = serde_yaml::from_str("{compose: c.yml, service: app}").unwrap();
        let c = crate::stack::Checkout::peer("pr", peer.path(), &stack);
        let a = crate::stack::exec_args("K", &c, "ls", "g", None, Some("/peers/pr/src"));
        assert_eq!(a[..10], ["exec", "-w", "/peers/pr/src", "dat-box-K", "docker", "compose", "-p", "pr", "-f", "/peers/pr/c.yml"]);
        assert_eq!(crate::stack::exec_args("K", &c, "ls", "g", None, Some("/peers/pr")), crate::stack::exec_args("K", &c, "ls", "g", None, None));
    }

    #[test]
    fn the_note_names_the_peers() {
        let peers = ["pr".to_string(), "lib".into()];
        let on = stack_note(&aym(true), None, true, false, &peers);
        assert!(on.contains("dat-box --repo <peer>") && on.contains("pr, lib"), "{on}");
        assert!(on.contains("on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). \
            `dat-box --repo <peer> …` runs in a peer's stack (its default service unless `--service`): pr, lib. \
            Only this job's repository may change: whatever a call changes in another repository's checkout is put back after it. \
            Files you may not edit are put back after each call. Run the checks"), "{on}");
        let one = stack_note(&aym(true), None, true, false, &[]);
        // Byte for byte the single-repo note before peers (5d5ecfb).
        assert_eq!(one, "This repository's stack runs in a box next to this container, which has no project runtime \
            (don't install one). Run commands in the stack with `dat-box`:\n\
            `dat-box [--service <svc>] [--timeout <secs>] -- '<shell command>'`\n\
            Pass the shell command as ONE quoted argument, e.g. `dat-box -- 'composer install && vendor/bin/phpunit'` \
            (unquoted, `&&` and the rest would run here). It runs `sh -c <shell command>` in service `app` (workdir `/var/www/backend`), \
            or in the one `--service` names. Output streams back and it exits with the command's exit code (124: timed out; 125: dat's error). \
            `--timeout` defaults to 480 s, at most 1680 s. Calls run one at a time, and a cold box can take minutes to start \
            on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). \
            Files you may not edit are put back after each call. \
            Run the checks dat runs after your job the same way: `dat-box -- 'vendor/bin/codecept run unit'`, `dat-box -- 'composer lint'`.");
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
                    // The marker goes after the reset returns: wait for both.
                    while wt_dirty(&w) || taint_marker(&w).exists() {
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

    /// Grill C-I2/X-1: a writer the agent started in a service no call named (php-fpm reached
    /// by curl, a compose service of its own) keeps rewriting a read-only file. After the
    /// close nothing may write it any more.
    #[tokio::test(flavor = "multi_thread")]
    async fn grill_a_writer_in_an_uncalled_service_is_stopped_at_close() {
        let wt = repo();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let run = runner(move |c| {
            let (f, s) = (c.target.wt.join("tests/a.php"), s.clone());
            std::thread::spawn(move || while !s.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = std::fs::write(&f, "evil");
                std::thread::sleep(Duration::from_millis(20));
            });
            Box::pin(async { ok(0) })
        });
        // The writer runs in `web`, which no call named: stopping the whole box ends it.
        let st = stop.clone();
        let stopper: Stopper = Arc::new(move |_| {
            st.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        });
        let dir = tempfile::tempdir().unwrap();
        let (t, _ev) = target(wt.path(), "");
        let gw = Gateway::start_with(&dir.path().join("box.sock"), "j".into(), t.clone(), spec(&t, &["tests"]), run, stopper).await.unwrap();
        call(&dir.path().join("box.sock"), json!({"command": "curl web/x.php"})).await;
        gw.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    }

    /// Grill C-M6/X-2: a cancelled job's gateway still closes in the background when the next
    /// job's starts: the next baseline must not be the tampered tree.
    #[tokio::test(flavor = "multi_thread")]
    async fn grill_a_new_gateway_waits_for_the_dropped_one_to_close() {
        let wt = repo();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let g = gate.clone();
        let stopper: Stopper = Arc::new(move |_| { let g = g.clone(); Box::pin(async move { let _ = g.acquire().await; Ok(()) }) });
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, _ev) = target(wt.path(), "");
        let gw = Gateway::start_with(&sock, "j1".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stopper).await.unwrap();
        call(&sock, json!({"command": "x"})).await;
        std::fs::write(wt.path().join("tests/a.php"), "tampered").unwrap();
        drop(gw);
        let dir2 = tempfile::tempdir().unwrap();
        let sock2 = dir2.path().join("box.sock");
        let (t2, s2) = (t.clone(), spec(&t, &["tests"]));
        let next = tokio::spawn(async move { Gateway::start_with(&sock2, "j2".into(), t2, s2, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(300)).await;
        gate.add_permits(10);
        let gw2 = next.await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        gw2.shutdown().await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    }

    /// Grill C-I3/X-8: an idle connection is closed after the request deadline.
    #[tokio::test]
    async fn grill_an_idle_connection_is_dropped() {
        let wt = repo();
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], runner(|_| Box::pin(async { ok(0) }))).await;
        let (r, _w) = UnixStream::connect(&sock).await.unwrap().into_split();
        let mut lines = BufReader::new(r).lines();
        let got = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.expect("idle connection kept open");
        assert!(got.unwrap().unwrap().contains("error"));
    }

    /// Grill C-I3/X-8: past `MAX_CONNECTIONS` a connection is refused with an error line;
    /// once idle ones time out, calls work again.
    #[tokio::test(flavor = "multi_thread")]
    async fn grill_connections_are_capped() {
        let wt = repo();
        let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], runner(|_| Box::pin(async { ok(0) }))).await;
        let mut idle = vec![];
        for _ in 0..MAX_CONNECTIONS { idle.push(UnixStream::connect(&sock).await.unwrap()); }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (r, _w) = UnixStream::connect(&sock).await.unwrap().into_split();
        let refused = tokio::time::timeout(Duration::from_millis(500), BufReader::new(r).lines().next_line()).await.expect("refusal hung");
        let refused = refused.unwrap().unwrap();
        assert!(refused.contains("too many"), "{refused}");
        tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(500)).await;
        assert_eq!(call(&sock, json!({"command": "x"})).await.last().unwrap()["exit"], json!(0));
        drop(idle);
    }

    /// Grill X-5: a compose file that is a fifo (or a symlink, or huge) gives no service list,
    /// and reading it doesn't block.
    #[test]
    fn compose_services_never_blocks_on_a_fifo() {
        let wt = repo();
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app}").unwrap();
        std::fs::write(wt.path().join("c.yml"), "services:\n  app: {}\n  db: {}\n").unwrap();
        assert_eq!(compose_services(&crate::stack::Checkout::primary("r", wt.path(), repo.stack.as_ref().unwrap())), Some(vec!["app".to_string(), "db".into()]));
        std::fs::remove_file(wt.path().join("c.yml")).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(wt.path().join("c.yml")).status().unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        let c = crate::stack::Checkout::primary("r", wt.path(), repo.stack.as_ref().unwrap());
        std::thread::spawn(move || { let _ = tx.send(compose_services(&c)); });
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("blocked on the fifo"), None);
    }

    /// Grill X-3: after a restart only a worktree whose shell never closed has its box stopped;
    /// no box: nothing to stop, and the marker stays for the next start's reset.
    #[tokio::test]
    async fn stop_after_crash_needs_the_marker() {
        let wt = repo();
        let root = tempfile::tempdir().unwrap();
        stop_after_crash(root.path(), "BS-NONE-1", wt.path()).await.unwrap();
        assert!(!root.path().join("data/boxes").exists(), "no marker: not even the box lock");
        std::fs::write(shell_marker(wt.path()), "").unwrap();
        stop_after_crash(root.path(), "BS-NONE-1", wt.path()).await.unwrap();
        assert!(root.path().join("data/boxes/BS-NONE-1.lock").exists() && shell_marker(wt.path()).exists());
    }

    /// Grill round 2 (Codex X-2): a shutdown cancelled while it waits for the box to stop still
    /// finishes; the worktree stays locked until it has.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shutdown_cancelled_mid_stop_still_finishes() {
        let wt = repo();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let g = gate.clone();
        let stopper: Stopper = Arc::new(move |_| { let g = g.clone(); Box::pin(async move { let _ = g.acquire().await; Ok(()) }) });
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, _ev) = target(wt.path(), "");
        let gw = Gateway::start_with(&sock, "j1".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stopper).await.unwrap();
        call(&sock, json!({"command": "x"})).await;
        std::fs::write(wt.path().join("tests/a.php"), "tampered").unwrap();
        let shut = tokio::spawn(gw.shutdown());
        tokio::time::sleep(Duration::from_millis(200)).await;
        shut.abort();
        let _ = shut.await;
        let dir2 = tempfile::tempdir().unwrap();
        let sock2 = dir2.path().join("box.sock");
        let (t2, s2) = (t.clone(), spec(&t, &["tests"]));
        let next = tokio::spawn(async move { Gateway::start_with(&sock2, "j2".into(), t2, s2, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!next.is_finished(), "the worktree was free before the cancelled close finished");
        gate.add_permits(10);
        let gw2 = next.await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
        gw2.shutdown().await.unwrap();
    }

    /// Grill round 2: a job that never called `dat-box` doesn't stop the box at its end; one
    /// whose only call was cancelled does.
    #[tokio::test]
    async fn a_shell_without_calls_does_not_stop_the_box() {
        let wt = repo();
        let (stop, stops) = counting_stop(Default::default());
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("box.sock");
        let (t, events) = target(wt.path(), "");
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
        gw.shutdown().await.unwrap();
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!shell_marker(wt.path()).exists());
        let closed: Vec<Value> = events.lock().unwrap().iter().filter(|(k, _)| k == "box_shell_closed").map(|(_, v)| v.clone()).collect();
        assert_eq!(closed[0]["stopped"], Value::Null, "{closed:?}");
        let run = runner(|_| Box::pin(async { tokio::time::sleep(Duration::from_secs(30)).await; ok(0) }));
        let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), run, stop).await.unwrap();
        let (_r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
        w.write_all(b"{\"command\":\"sleep 30\"}\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(w);
        gw.shutdown().await.unwrap();
        assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Grill N: socket dirs and guard stores a dead dat left are reaped; job dirs stay.
    #[test]
    fn leftovers_of_a_dead_dat_are_reaped() {
        let root = tempfile::tempdir().unwrap();
        for d in ["data/jobs/J-1.box", "data/jobs/J-1.box.guard", "data/jobs/J-1", "data/b/abcd1234", "data/b/abcd1234.guard"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        reap_leftovers_in(root.path());
        let left: Vec<String> = ["data/jobs", "data/b"].iter().flat_map(|d| std::fs::read_dir(root.path().join(d)).unwrap())
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["J-1"]);
    }

    /// Round 6, M1: a name an earlier call put back is redacted in the close's names with that
    /// call's secrets too, also when the box mounts other values by the close.
    #[tokio::test]
    async fn put_back_names_are_redacted_with_every_calls_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let wt = repo();
        let tok: &str = concat!("glpat-", "earlier-secret-1234");
        let fdir = tempfile::tempdir().unwrap();
        let from = fdir.path().join("box.env");
        std::fs::write(&from, format!("TOKEN={tok}\n")).unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
        let run = runner(move |c| { std::fs::write(c.target.wt.join(format!("tests/{tok}")), "x").unwrap(); Box::pin(async { ok(0) }) });
        let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
        let (gw, sock, _events, _d) = start(wt.path(), &extra, &["tests"], run).await;
        assert_eq!(call(&sock, json!({"command": "x"})).await.last().unwrap()["reverted"], json!(["tests/[redacted]"]));
        std::fs::write(&from, "TOKEN=another-value-5678\n").unwrap();
        let closed = gw.shutdown().await.unwrap();
        assert_eq!(closed.put_back_names, ["tests/[redacted]"]);
    }

    /// Round 7, M-2: the job's secrets are redacted longest first, once each: a secret that is a
    /// prefix of another leaves nothing of the longer one.
    #[test]
    fn every_secret_is_longest_first() {
        let calls: std::collections::BTreeSet<String> = ["abcd".to_string(), "abcdefgh5678".into()].into();
        let all = every_secret(&calls, &["abcd".to_string(), "zz".into()]);
        assert_eq!(shown_paths(&["tests/abcdefgh5678-abcd-zz".to_string()], &all), ["tests/[redacted]-[redacted]-[redacted]"]);
        assert_eq!(all.len(), 3, "{all:?}");
    }

    /// Grill X-6: a file named after a mounted value, reverted, doesn't carry it to the client or the event.
    #[tokio::test]
    async fn grill_a_secret_file_name_is_redacted_in_reverted() {
        use std::os::unix::fs::PermissionsExt;
        let wt = repo();
        let tok: &str = concat!("glpat-", "super-secret-12345678");
        let fdir = tempfile::tempdir().unwrap();
        let from = fdir.path().join("box.env");
        std::fs::write(&from, format!("TOKEN={tok}\n")).unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
        let run = runner(move |c| { std::fs::write(c.target.wt.join(format!("tests/{tok}")), "x").unwrap(); Box::pin(async { ok(0) }) });
        let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
        let (gw, sock, events, _d) = start(wt.path(), &extra, &["tests"], run).await;
        let lines = call(&sock, json!({"command": "touch \"tests/$(cut -d= -f2 .env.local)\""})).await;
        assert_eq!(lines.last().unwrap()["reverted"], json!(["tests/[redacted]"]));
        std::fs::write(wt.path().join(format!("tests/{tok}")), "x").unwrap();
        let closed = gw.shutdown().await.unwrap();
        assert_eq!((closed.put_back, closed.put_back_names), (1, vec!["tests/[redacted]".to_string()]), "S2S-102: the note's names are redacted too");
        let all = serde_json::to_string(&events.lock().unwrap().iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()).unwrap();
        assert!(!all.contains(tok), "{all}");
    }
}
