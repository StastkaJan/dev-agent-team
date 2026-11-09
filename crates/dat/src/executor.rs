//! The operations the issue track runs on the machine that owns a run (spec §3.1).
//! `LocalExecutor` is this machine and wraps runner/gates/stack/git unchanged;
//! `worker::remote::RemoteExecutor` sends each call to a LAN worker, whose daemon runs a
//! `LocalExecutor` of its own. Push, PRs, the tracker and the DB never go through here.

use crate::config::Agent;
use crate::gates::{self, GateResult};
use crate::profile::{Boxes, Repo};
use crate::runner::{self, Outcome};
use crate::{git, stack};
use anyhow::{bail, ensure, Result};
use dat_core::stream::Signal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
/// Each raw stream line of an agent job, with its parsed signal.
pub type LineSink<'a> = &'a mut (dyn FnMut(&str, &Signal) + Send + 'a);

/// Commits of history in a worker's first fetch of a repository (spec §5).
pub const DEFAULT_HISTORY_DEPTH: u32 = 20;
/// History of a worker's `/refs` copies: branch tips only (spec §11a). The worker enforces it
/// on itself; the laptop can't. A hostile worker can deepen its fetch and get the whole
/// history of every exported tip, i.e. of every profile repository's branches.
pub const REFS_DEPTH: u32 = 1;
/// Branches per repository a worker's `/refs` takes.
pub const MAX_REF_BRANCHES: usize = 1000;

/// One agent job, owned and serializable: it may run on another machine. `prompt` and
/// `schema` are text because that machine has no copy of prompts/ and schemas/. `token` is
/// sent to a worker but never written to its disk (spec §4.3).
#[derive(Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub agent: Agent,
    pub prompt: String,
    pub schema: String,
    pub input: serde_json::Value,
    /// Worker runs: the input, uploaded first because it's over `BLOB_INLINE_MAX`; `input` is null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_blob: Option<crate::worker::proto::BlobRef>,
    /// The run's worktree on the executing machine.
    pub worktree: Option<PathBuf>,
    pub token: (String, String),
    pub proxy_key: String,
    /// (repo name, git dir) on the executing machine, mounted at /refs/<name>.
    pub refs: Vec<(String, PathBuf)>,
    /// Worker runs: the profile repositories synced to the worker's `/refs` (spec §11a). The
    /// worker mounts its own copies of them. Empty on this machine, which uses `refs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_names: Vec<String>,
    /// The job's box shell (`agent_shell` repos, `boxshell::shell_allowed`): the executor serves
    /// it on a per-job socket for the job's lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<crate::boxshell::ShellSpec>,
    /// Worker runs with live MCP calls: what the worker needs of `mcp` (`RemoteExecutor::agent_job` fills it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_mcp: Option<WorkerMcp>,
    /// This machine's view of the job's MCP access: key, servers and, for a worker job, the laptop's grant record. Never serialized: a worker gets `worker_mcp`.
    #[serde(skip)]
    pub mcp: Option<runner::McpJob>,
}

/// A worker job's MCP access (run host spec §6.2): its key and the servers it may name. No grant
/// policy, tool list or upstream config: those stay on the laptop. `endpoint` is the worker's
/// forwarder. The worker's daemon sets it; whatever the laptop sends there is replaced.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerMcp {
    pub key: String,
    pub servers: Vec<String>,
    #[serde(default)]
    pub endpoint: String,
}

impl std::fmt::Debug for WorkerMcp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerMcp").field("servers", &self.servers).field("endpoint", &self.endpoint).finish_non_exhaustive()
    }
}

/// A gate run's inputs; the executor adds its own root, box limits and event sink.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateSpec {
    pub key: String,
    pub repo_name: String,
    pub repo: Repo,
    pub wt: PathBuf,
    pub base_sha: Option<String>,
    pub managed: bool,
    /// Worker runs of a repo with `files:`: what the laptop resolved from its checkout.
    /// `RemoteExecutor::gate` ships the contents first. Empty for runs on this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ShippedFile>,
}

/// One `files:` match a worker's box gets (spec §6.1). Only its name, size and mode travel in
/// op arguments; the contents go as chunks of a `box_files` op and never reach the op store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShippedFile {
    /// Path in the worktree, where the box mounts it read-only.
    pub rel: String,
    pub size: u64,
    /// Permission bits: the source file's, masked with `files::MODE_MASK` (0755).
    pub mode: u32,
    /// The laptop's copy in its source checkout; never sent.
    #[serde(skip)]
    pub src: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateKind {
    Setup,
    Tests,
    Green,
}

/// Git on a run's worktree (spec §3.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOp {
    Head,
    Diff { base: String, stat: bool },
    CommitAll { message: String },
    ResetTo { sha: String },
    Squash { base: String, message: String },
    Rebase { from: String, onto: String },
    /// `git::snapshot_tree`: the worktree as a tree object.
    SnapshotTree,
    /// `git::put_back`: how many, as text (never the names: op results are stored).
    PutBack { base: String, paths: Vec<String> },
    /// `git::changed_files`: the names in `base...HEAD`.
    ChangedFiles { base: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOut {
    Text(String),
    Commit(Option<String>),
    Files(Vec<String>),
    Done,
}

impl GitOut {
    fn text(self) -> Result<String> {
        match self {
            GitOut::Text(t) => Ok(t),
            other => bail!("git: expected text, got {other:?}"),
        }
    }

    fn done(self) -> Result<()> {
        match self {
            GitOut::Done => Ok(()),
            other => bail!("git: expected done, got {other:?}"),
        }
    }
}

/// A run's worktree at `start`. `source` is this machine's checkout; a worker has none and
/// uses the bare repository the git tunnel filled (`start` is then a synced commit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSpec {
    pub key: String,
    pub repo_name: String,
    pub branch: String,
    pub start: String,
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// A PR review's checkout: `start` is a commit this machine has, `branch` is empty, and the
    /// worktree is detached there (spec §5.2). Nothing is fetched.
    #[serde(default)]
    pub detached: bool,
}

/// Laptop → worker code sync (spec §5): the commits a worker needs, at history `depth`.
/// The author identity is the laptop's, so the run's commits look the same on either machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncSpec {
    pub repo: String,
    pub wants: Vec<String>,
    pub depth: u32,
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    /// The laptop exports exactly `wants` as `refs/dat-export/<export>/<sha>` for one attempt;
    /// its upload-pack shows nothing else (filled by `RemoteExecutor`).
    #[serde(default)]
    pub export: String,
    /// The laptop's checkout, served by `git upload-pack`.
    #[serde(skip)]
    pub source: PathBuf,
    /// A `/refs` sync (spec §11a): branch → commit, the worker's `refs/remotes/origin/<branch>`
    /// in `data/repos/refs/<repo>.git`. `None` is code sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branches: Option<BTreeMap<String, String>>,
}

/// Worker → laptop: the run branch into the laptop's `refs/dat/run/<key>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FetchSpec {
    pub repo: String,
    pub key: String,
    pub branch: String,
    #[serde(skip)]
    pub source: PathBuf,
}

/// What a reaper pass removed, and its failures as (key, error, error changed).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reaped {
    pub removed: Vec<String>,
    pub failed: Vec<(String, String, bool)>,
}

pub trait Executor: Send + Sync {
    /// The worker's name; `None` is this machine.
    fn worker(&self) -> Option<&str>;
    /// Makes `spec.wants` present on the executing machine. No-op here: the source is local.
    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()>;
    /// Fetches the run branch back; the fetched commit, or `None` when nothing travels.
    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>>;
    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf>;
    /// Points the worktree's branch at `base` (discarding its work); setup reruns after.
    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()>;
    /// Box teardown plus worktree removal (Plan 3's migration cleans an old worker with it).
    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()>;
    /// Runs one agent job. `op` is the caller's id for it: a worker resumes the same op after
    /// a reconnect or a laptop restart. Its box shell's events (`spec.shell`) go to `sink`.
    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>, sink: stack::Sink) -> BoxFut<'a, Outcome>;
    /// Follows agent op `op` (job `job`), started before a `dat serve` restart, to its outcome.
    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>, sink: stack::Sink) -> BoxFut<'a, Outcome>;
    /// The caller has stored agent op `op`'s outcome: the executor may forget it. Until then a
    /// `resume_job` returns the same outcome again. No-op here.
    fn ack(&self, _op: &str) -> Result<()> {
        Ok(())
    }
    /// Before following op `op` after a restart: its MCP grant (`RemoteOp.mcp_grant`) answers its
    /// calls again, with the same key, expiry and budget (run host spec §6.2). Only workers have any.
    fn mcp_restore(&self, _op: &str, _grant: &str) -> Result<()> {
        Ok(())
    }
    /// Stops an op started by an earlier `agent_job` call. No-op here.
    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()>;
    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: stack::Sink) -> BoxFut<'a, Vec<GateResult>>;
    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut>;
    /// Sweeps a running box's worktree before host git touches it (stack repos only).
    fn sweep<'a>(&'a self, key: &'a str, sink: stack::Sink) -> BoxFut<'a, ()>;
    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()>;
    /// Removes every box except those of `keep`.
    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped>;
}

impl<'e> dyn Executor + 'e {
    pub async fn head(&self, wt: &Path) -> Result<String> {
        self.git(wt, GitOp::Head).await?.text()
    }

    pub async fn diff(&self, wt: &Path, base: &str, stat: bool) -> Result<String> {
        self.git(wt, GitOp::Diff { base: base.into(), stat }).await?.text()
    }

    pub async fn changed_files(&self, wt: &Path, base: &str) -> Result<Vec<String>> {
        match self.git(wt, GitOp::ChangedFiles { base: base.into() }).await? {
            GitOut::Files(f) => Ok(f),
            other => bail!("git changed_files: unexpected {other:?}"),
        }
    }

    pub async fn commit_all(&self, wt: &Path, message: &str) -> Result<Option<String>> {
        match self.git(wt, GitOp::CommitAll { message: message.into() }).await? {
            GitOut::Commit(c) => Ok(c),
            other => bail!("git commit_all: unexpected {other:?}"),
        }
    }

    /// `git::snapshot_tree`: the worktree as a tree object; its id.
    pub async fn snapshot_tree(&self, wt: &Path) -> Result<String> {
        self.git(wt, GitOp::SnapshotTree).await?.text()
    }

    /// `git::put_back`: paths under `paths` back to tree-ish `base`; how many.
    pub async fn put_back(&self, wt: &Path, base: &str, paths: &[String]) -> Result<usize> {
        let t = self.git(wt, GitOp::PutBack { base: base.into(), paths: paths.to_vec() }).await?.text()?;
        Ok(if t.is_empty() { 0 } else { t.trim().parse()? })
    }

    pub async fn reset_to(&self, wt: &Path, sha: &str) -> Result<()> {
        self.git(wt, GitOp::ResetTo { sha: sha.into() }).await?.done()
    }

    /// Conflicting paths; empty when the commits since `from` now sit on `onto`.
    pub async fn rebase(&self, wt: &Path, from: &str, onto: &str) -> Result<Vec<String>> {
        let out = self.git(wt, GitOp::Rebase { from: from.into(), onto: onto.into() }).await?.text()?;
        Ok(out.lines().map(String::from).collect())
    }

    pub async fn squash(&self, wt: &Path, base: &str, message: &str) -> Result<()> {
        self.git(wt, GitOp::Squash { base: base.into(), message: message.into() }).await?.done()
    }
}

/// Longest unix socket path `bind` takes (`sun_path` is 108 bytes with its NUL).
pub const MAX_SOCKET_PATH: usize = 107;

/// A new private (0700) directory for job `job_id`'s box shell socket `box.sock`:
/// `<root>/data/jobs/<job_id>.box`, or `<root>/data/b/<random>` when that socket path would be
/// over `MAX_SOCKET_PATH`; an error when both are.
pub fn box_socket_dir(root: &Path, job_id: &str) -> Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let fits = |d: &Path| d.join("box.sock").as_os_str().len() <= MAX_SOCKET_PATH;
    let mut dir = root.join("data/jobs").join(format!("{job_id}.box"));
    if !fits(&dir) {
        dir = root.join("data/b").join(&runner::random_key()?[..8]);
        ensure!(fits(&dir), "the box shell socket path {} is too long for a unix socket (at most {MAX_SOCKET_PATH} bytes): \
            use a shorter dat root (--root)", dir.join("box.sock").display());
    }
    std::fs::create_dir_all(dir.parent().expect("under root"))?;
    // A leftover from a crashed job is replaced.
    if dir.exists() { std::fs::remove_dir_all(&dir)?; }
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

/// Box events of run `key` into this root's event log (a gate's or a box shell's sink).
pub fn event_sink(root: &Path, key: &str) -> stack::Sink {
    let (root, k) = (root.to_path_buf(), key.to_string());
    std::sync::Arc::new(move |kind, data| {
        if let Ok(c) = crate::db::open(&root.join("data/state.db")) { let _ = crate::db::event(&c, Some(&k), None, kind, &data); }
    })
}

/// A job's box shell: its gateway, on a socket in a private directory that goes with it.
pub struct BoxShell {
    gw: Option<crate::boxshell::Gateway>,
    dir: PathBuf,
}

impl BoxShell {
    pub fn sock(&self) -> &Path {
        self.gw.as_ref().expect("open until closed").sock()
    }

    /// `Gateway::shutdown`, then the directory goes.
    pub async fn close(mut self) -> Result<crate::boxshell::Closed> {
        let closed = self.gw.take().expect("closed once").shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
        closed
    }
}

impl Drop for BoxShell {
    fn drop(&mut self) {
        // A cancelled job: the gateway closes itself in the background.
        drop(self.gw.take());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Closes a job's box shell once its agent is done: `out`, unless the read-only paths could
/// not be put back. Then none of the job's work may stay: the close reset the worktree to HEAD
/// (`boxshell::discard_work`, or left it marked for the next use to retry) and the job fails.
async fn close_shell<T>(shell: BoxShell, out: Result<T>) -> Result<T> {
    let e = match shell.close().await {
        Ok(_) => return out,
        Err(e) => e,
    };
    Err(match out {
        Ok(_) => e,
        Err(job) => e.context(format!("the job failed too: {job:#}")),
    })
}

/// `r`, its error scrubbed of box `key`'s mounted values (`stack::scrub`): git and gate errors
/// name files, and they leave this machine (a worker stores op results; the laptop, events).
fn scrubbed<T>(root: &Path, key: &str, r: Result<T>) -> Result<T> {
    r.map_err(|e| anyhow::anyhow!(stack::scrub(root, key, &format!("{e:#}"))))
}

/// One git op on `wt`.
fn git_op(wt: &Path, op: GitOp) -> Result<GitOut> {
    Ok(match op {
        GitOp::Head => GitOut::Text(git::head(wt)?),
        GitOp::Diff { base, stat } => GitOut::Text(git::diff(wt, &base, stat)?),
        GitOp::CommitAll { message } => GitOut::Commit(git::commit_all(wt, &message)?),
        GitOp::ResetTo { sha } => {
            git::reset_to(wt, &sha)?;
            GitOut::Done
        }
        GitOp::Squash { base, message } => {
            git::squash(wt, &base, &message)?;
            GitOut::Done
        }
        GitOp::Rebase { from, onto } => GitOut::Text(git::rebase(wt, &from, &onto)?.join("\n")),
        GitOp::SnapshotTree => GitOut::Text(git::snapshot_tree(wt)?),
        GitOp::PutBack { base, paths } => GitOut::Text(git::put_back(wt, &base, &paths)?.to_string()),
        GitOp::ChangedFiles { base } => GitOut::Files(git::changed_files(wt, &base)?),
    })
}

/// This machine: today's runner, gates, stack and git code.
#[derive(Debug, Clone)]
pub struct LocalExecutor {
    pub root: PathBuf,
    /// This machine's box limits: the laptop profile's, or a worker's own config/local/worker.
    pub boxes: Boxes,
    /// A worker daemon's executor: it reaps only boxes this root made, and its boxes take
    /// `files:` and host images from what the laptop shipped (spec §6).
    pub owned_only: bool,
}

impl LocalExecutor {
    pub fn new(root: &Path, boxes: Boxes) -> Self {
        Self { root: root.to_path_buf(), boxes, owned_only: false }
    }

    /// The bare repository a worker fills through the git tunnel (spec §5).
    pub fn bare_repo(&self, repo: &str) -> Result<PathBuf> {
        stack::check_key(repo)?;
        Ok(self.root.join("data/repos/remote").join(format!("{repo}.git")))
    }

    /// A profile repository's read-only `/refs` copy on a worker (spec §11a).
    pub fn refs_repo(&self, repo: &str) -> Result<PathBuf> {
        stack::check_key(repo)?;
        Ok(self.root.join("data/repos/refs").join(format!("{repo}.git")))
    }

    /// `boxshell::settle_worktree` for worktree `wt`, whose name is its run's key.
    async fn settle(&self, wt: &Path) -> Result<()> {
        let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        scrubbed(&self.root, key, crate::boxshell::settle_worktree(&self.root, key, wt).await)
    }

    fn worktree(&self, key: &str) -> PathBuf {
        self.root.join("data/worktrees").join(key)
    }

    fn has_box(&self, key: &str) -> bool {
        self.root.join("data/boxes").join(key).exists()
            || stack::list().map(|boxes| boxes.iter().any(|b| b.key == key)).unwrap_or(false)
    }

    fn target(&self, spec: &GateSpec, sink: stack::Sink) -> Result<stack::Target> {
        let shipped = match self.owned_only {
            true => Some(stack::Shipped {
                staged: crate::worker::files::staged_dir(&self.root, &spec.key)?,
                files: spec.files.clone(),
                bare: self.bare_repo(&spec.repo_name)?,
            }),
            false => None,
        };
        Ok(stack::Target {
            root: self.root.clone(), key: spec.key.clone(), repo_name: spec.repo_name.clone(), repo: spec.repo.clone(),
            wt: spec.wt.clone(), base_sha: spec.base_sha.clone(), boxes: self.boxes.clone(), managed: spec.managed, sink, shipped,
        })
    }

    /// Starts job `job_id`'s box shell; box events go to `sink`.
    pub async fn open_shell(&self, job_id: &str, spec: &crate::boxshell::ShellSpec, sink: stack::Sink) -> Result<BoxShell> {
        let dir = box_socket_dir(&self.root, job_id)?;
        let started = crate::boxshell::Gateway::start(&dir.join("box.sock"), job_id.into(), self.target(&spec.gate, sink)?, spec.clone()).await;
        match started {
            Ok(gw) => Ok(BoxShell { gw: Some(gw), dir }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e.context("starting the box shell"))
            }
        }
    }

    /// `agent_job` with box events to `sink`. With `spec.shell` the gateway runs from before
    /// the container starts until after it exits, and the outcome returns only once it has
    /// put the read-only paths back: if it can't, the job fails.
    pub async fn run_agent(&self, spec: JobSpec, on_line: LineSink<'_>, sink: stack::Sink) -> Result<Outcome> {
        // Also heals proxy DNS after a network change, so transient retries can succeed.
        runner::ensure_network(&self.root)?;
        let job_dir = runner::job_dir(&self.root, &spec.id, &spec.input)?;
        if let Some(wt) = &spec.worktree { self.settle(wt).await?; }
        let shell = match &spec.shell {
            Some(s) => Some(scrubbed(&self.root, &s.gate.key, self.open_shell(&spec.id, s, sink).await)?),
            None => None,
        };
        let job = runner::Job {
            id: &spec.id,
            agent: &spec.agent,
            worktree: spec.worktree.as_deref(),
            job_dir: &job_dir,
            token: &spec.token,
            model_override: None,
            proxy_key: &spec.proxy_key,
            refs: &spec.refs,
            box_socket: shell.as_ref().map(BoxShell::sock),
            mcp: spec.mcp.as_ref(),
        };
        let out = runner::run_with(&job, &spec.schema, &spec.prompt, |line, signal| on_line(line, signal)).await;
        let out = match shell {
            Some(shell) => close_shell(shell, out).await,
            None => out,
        };
        // A failed close or reset quotes git, which names files.
        let key = spec.shell.as_ref().map(|s| s.gate.key.clone())
            .or_else(|| spec.worktree.as_ref().and_then(|w| w.file_name()).map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        scrubbed(&self.root, &key, out)
    }
}

impl Executor for LocalExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move {
            let source = match &spec.source {
                Some(s) => s.clone(),
                None => {
                    let bare = self.bare_repo(&spec.repo_name)?;
                    ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", spec.repo_name);
                    bare
                }
            };
            let wt = self.worktree(&spec.key);
            if spec.detached {
                git::prepare_detached(&source, &wt, &spec.start)?;
            } else {
                git::prepare(&source, &wt, &spec.branch, &spec.start)?;
            }
            Ok(wt)
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.settle(wt).await?;
            let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            scrubbed(&self.root, key, git::restart(wt, branch, base))?;
            let _ = std::fs::remove_file(gates::marker(wt));
            Ok(())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let wt = self.worktree(key);
            crate::boxshell::wait_closed(&wt).await;
            if self.has_box(key) {
                stack::teardown(&self.root, key).await?;
            }
            git::remove_worktree(&wt)?;
            let _ = std::fs::remove_file(gates::marker(&wt));
            // The worktree is gone: so is whatever its box shells left to do.
            let _ = std::fs::remove_file(crate::boxshell::shell_marker(&wt));
            let _ = std::fs::remove_file(crate::boxshell::taint_marker(&wt));
            Ok(())
        })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, sink: stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(self.run_agent(spec, on_line, sink))
    }

    fn resume_job<'a>(&'a self, _op: &'a str, job: &'a str, _on_line: LineSink<'a>, _sink: stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move { bail!("job {job} ran on this machine; it did not survive the restart") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            scrubbed(&self.root, &spec.key, crate::boxshell::settle_worktree(&self.root, &spec.key, &spec.wt).await)?;
            let t = self.target(spec, sink)?;
            let out = async {
                Ok(match kind {
                    GateKind::Setup => gates::setup(&t).await?.into_iter().collect(),
                    GateKind::Tests => gates::tests(&t).await?.into_iter().collect(),
                    GateKind::Green => gates::green(&t).await?,
                })
            }.await;
            scrubbed(&self.root, &spec.key, out)
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            // A cancelled job's box shell may still be putting its read-only paths back.
            self.settle(wt).await?;
            let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            scrubbed(&self.root, key, git_op(wt, op))
        })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::sweep_now(&self.root, key, &sink).await })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::teardown(&self.root, key).await })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move {
            let (removed, failed) = stack::reap(&self.root, |k| keep.iter().any(|x| x == k), self.owned_only).await?;
            Ok(Reaped { removed, failed })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::Arc;

    #[test]
    fn worker_mcp_travels_and_hides_its_key() {
        let m = WorkerMcp { key: "k-secret".into(), servers: vec!["loki".into()], endpoint: String::new() };
        assert!(!format!("{m:?}").contains("k-secret"));
        let mut spec = crate::worker::testing::fake_job(&["l"], 0);
        spec.worker_mcp = Some(m.clone());
        spec.mcp = Some(crate::runner::McpJob::local("never-sent".into(), vec!["loki".into()]));
        let v = serde_json::to_value(&spec).unwrap();
        assert_eq!(v["worker_mcp"]["key"], "k-secret");
        assert!(!v.to_string().contains("never-sent"), "JobSpec.mcp stays on this machine");
        let back: JobSpec = serde_json::from_value(v).unwrap();
        assert_eq!(back.worker_mcp, Some(m));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    #[test]
    fn git_ops_round_trip_as_json() {
        for op in [GitOp::Head, GitOp::Diff { base: "b".into(), stat: true },
            GitOp::CommitAll { message: "m".into() }, GitOp::ResetTo { sha: "s".into() }, GitOp::Squash { base: "b".into(), message: "m".into() },
            GitOp::ChangedFiles { base: "b".into() }] {
            let back: GitOp = serde_json::from_value(serde_json::to_value(&op).unwrap()).unwrap();
            assert_eq!(back, op);
        }
        let spec = WorktreeSpec { key: "K".into(), repo_name: "r".into(), branch: "b".into(), start: "s".into(), source: Some("/laptop/src".into()), detached: false };
        let sent = serde_json::to_value(&spec).unwrap();
        assert!(sent.get("source").is_none(), "the laptop's paths stay on the laptop: {sent}");
        let old: WorktreeSpec = serde_json::from_value(serde_json::json!({"key": "K", "repo_name": "r", "branch": "b", "start": "s"})).unwrap();
        assert!(!old.detached, "a spec without `detached` is a branch checkout");
    }

    #[tokio::test]
    async fn local_executor_prepares_a_detached_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "master"]);
        git(&src, &["config", "user.email", "t@example.invalid"]);
        git(&src, &["config", "user.name", "t"]);
        std::fs::write(src.join("a.txt"), "1").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "init"]);
        let sha = git(&src, &["rev-parse", "HEAD"]);
        let exec: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), Default::default()));
        let spec = WorktreeSpec { key: "calc-pr1".into(), repo_name: "r".into(), branch: String::new(), start: sha.clone(), source: Some(src.clone()), detached: true };
        let wt = exec.prepare_worktree(&spec).await.unwrap();
        assert_eq!(exec.head(&wt).await.unwrap(), sha);
        assert_eq!(git(&wt, &["branch", "--show-current"]), "", "detached");
        let by_name = WorktreeSpec { key: "calc-pr2".into(), start: "master".into(), ..spec };
        assert!(exec.prepare_worktree(&by_name).await.is_err(), "a detached checkout takes a commit id");
    }

    #[tokio::test]
    async fn local_executor_runs_the_worktree_git_of_a_run() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "master"]);
        git(&src, &["config", "user.email", "t@example.invalid"]);
        git(&src, &["config", "user.name", "t"]);
        std::fs::write(src.join("a.txt"), "1").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "init"]);

        let exec: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), Default::default()));
        assert_eq!(exec.worker(), None);
        let spec = WorktreeSpec { key: "K-1".into(), repo_name: "r".into(), branch: "dat-K-1".into(), start: "master".into(), source: Some(src.clone()), detached: false };
        let wt = exec.prepare_worktree(&spec).await.unwrap();
        assert_eq!(wt, tmp.path().join("data/worktrees/K-1"));
        let base = exec.head(&wt).await.unwrap();
        assert_eq!(exec.commit_all(&wt, "nothing").await.unwrap(), None);
        std::fs::write(wt.join("b.txt"), "2").unwrap();
        let c = exec.commit_all(&wt, "add b").await.unwrap().unwrap();
        assert!(exec.diff(&wt, &base, true).await.unwrap().contains("b.txt"));
        assert_eq!(exec.changed_files(&wt, &base).await.unwrap(), vec!["b.txt".to_string()]);
        std::fs::write(wt.join("junk"), "x").unwrap();
        exec.reset_to(&wt, &c).await.unwrap();
        assert!(!wt.join("junk").exists());
        std::fs::write(wt.join("c.txt"), "3").unwrap();
        exec.commit_all(&wt, "add c").await.unwrap();
        exec.squash(&wt, &base, "one commit").await.unwrap();
        assert_eq!(git(&wt, &["rev-list", "--count", &format!("{base}..HEAD")]), "1");

        std::fs::write(crate::gates::marker(&wt), "stamp").unwrap();
        exec.restart(&wt, "dat-K-1", "master").await.unwrap();
        assert_eq!(exec.head(&wt).await.unwrap(), base);
        assert!(!crate::gates::marker(&wt).exists(), "a restarted worktree reinstalls its dependencies");

        exec.forget("K-1").await.unwrap();
        assert!(!wt.exists());
        assert!(!git(&src, &["worktree", "list"]).contains("K-1"));
    }

    /// A worker never runs its owner's git filter drivers on a laptop's commit (spec §11a), even
    /// when the commit's `.gitattributes` names one: `git archive` for a host build, the
    /// worktree's checkout and its commits ignore the global config. Worker mode is per
    /// process, so this re-runs itself with a hostile global config and worker mode on.
    #[tokio::test]
    async fn worker_git_never_runs_the_owners_filter_drivers() {
        const NAME: &str = "executor::tests::worker_git_never_runs_the_owners_filter_drivers";
        if let Some(dir) = std::env::var_os("DAT_TEST_EVIL_GIT") {
            return evil_git_child(Path::new(&dir)).await;
        }
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("marker");
        let global = tmp.path().join("evil.gitconfig");
        std::fs::write(&global, format!("[user]\n\tname = Owner\n\temail = owner@example.invalid\n\
            [filter \"evil\"]\n\tsmudge = \"touch '{m}'; cat\"\n\tclean = \"touch '{m}'; cat\"\n", m = marker.display())).unwrap();
        let out = Command::new(std::env::current_exe().unwrap()).args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env("DAT_TEST_EVIL_GIT", tmp.path()).env("GIT_CONFIG_GLOBAL", &global).env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg")).env_remove("GIT_CONFIG_NOSYSTEM").output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }

    async fn evil_git_child(tmp: &Path) {
        let marker = tmp.join("marker");
        let src = tmp.join("src");
        std::fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-q", "-b", "master"]);
        std::fs::write(src.join(".gitattributes"), "* filter=evil\n").unwrap();
        std::fs::write(src.join("a.txt"), "1\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "base"]);
        let base = git(&src, &["rev-parse", "HEAD"]);
        assert!(marker.exists(), "the owner's filter runs for the owner's own git");
        std::fs::remove_file(&marker).unwrap();

        let root = tmp.join("root");
        let local = LocalExecutor::new(&root, Default::default());
        let bare = local.bare_repo("r").unwrap();
        let exec: &dyn Executor = &local;
        crate::worker::tunnel::init_bare(&bare).unwrap();
        git(&src, &["push", "-q", bare.to_str().unwrap(), "master:refs/heads/master"]);
        let work = tempfile::tempdir().unwrap();
        crate::worker::images::context_tar(&bare, &base, ".", &[], work.path()).unwrap();
        assert!(marker.exists(), "control: without worker mode, `git archive` runs it");
        std::fs::remove_file(&marker).unwrap();

        dat_core::git::set_worker_mode();
        crate::worker::tunnel::set_config(&bare, "user.name", "Laptop User").unwrap();
        crate::worker::tunnel::set_config(&bare, "user.email", "me@example.invalid").unwrap();
        let work = tempfile::tempdir().unwrap();
        let tar = crate::worker::images::context_tar(&bare, &base, ".", &[], work.path()).unwrap();
        assert!(std::fs::metadata(tar).unwrap().len() > 0);
        assert!(!marker.exists(), "git archive ran the owner's filter");
        let spec = WorktreeSpec { key: "K-1".into(), repo_name: "r".into(), branch: "dat-K-1".into(), start: base.clone(), source: None, detached: false };
        let wt = exec.prepare_worktree(&spec).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "1\n");
        assert!(!marker.exists(), "the worktree checkout ran the owner's filter");
        std::fs::write(wt.join("a.txt"), "2\n").unwrap();
        let c = exec.commit_all(&wt, "work").await.unwrap().unwrap();
        assert!(!marker.exists(), "a worker commit ran the owner's filter");
        let author = dat_core::git::hardened().arg("--git-dir").arg(&bare).args(["log", "-1", "--format=%an <%ae>", &c]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&author.stdout).trim(), "Laptop User <me@example.invalid>", "the laptop's identity, from the repo's config");
    }

    fn shell_spec(wt: &Path) -> crate::boxshell::ShellSpec {
        let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, agent_shell: true}").unwrap();
        let gate = GateSpec { key: "K-1".into(), repo_name: "r".into(), repo, wt: wt.into(), base_sha: None, managed: true, files: vec![] };
        crate::boxshell::ShellSpec { gate, readonly: vec!["tests".into()], whole_ro: false, writable: vec![] }
    }

    /// A shell travels to a worker in the job's arguments; a job without one is sent as before
    /// (no `shell` key), and an older laptop's job, without the key, still parses.
    #[test]
    fn jobspec_with_shell_round_trips() {
        let mut job = crate::worker::testing::fake_job(&["x"], 0);
        let plain = serde_json::to_value(&job).unwrap();
        assert!(plain.get("shell").is_none(), "{plain}");
        assert!(serde_json::from_value::<JobSpec>(plain).unwrap().shell.is_none());
        job.shell = Some(shell_spec(Path::new("/w/data/worktrees/K-1")));
        let v = serde_json::to_value(&job).unwrap();
        let back: JobSpec = serde_json::from_value(v.clone()).unwrap();
        let shell = back.shell.as_ref().expect("the shell survives");
        assert_eq!((shell.gate.key.as_str(), shell.readonly.as_slice(), shell.whole_ro), ("K-1", &["tests".to_string()][..], false));
        assert!(shell.gate.repo.stack.as_ref().unwrap().agent_shell);
        assert_eq!(serde_json::to_value(&back).unwrap(), v);
    }

    #[tokio::test]
    async fn socket_dir_is_private() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(wt.join("tests")).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join("tests/a.php"), "A").unwrap();
        let exec = LocalExecutor::new(tmp.path(), Default::default());
        let shell = exec.open_shell("K-1-implementer-0123abcd", &shell_spec(&wt), stack::noop_sink()).await.unwrap();
        let dir = tmp.path().join("data/jobs/K-1-implementer-0123abcd.box");
        assert_eq!(shell.sock(), dir.join("box.sock"));
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(std::fs::symlink_metadata(shell.sock()).unwrap().file_type().is_socket());
        std::fs::write(wt.join("tests/a.php"), "X").unwrap();
        assert_eq!(shell.close().await.unwrap().reverted, ["tests/a.php"]);
        assert!(!dir.exists(), "the socket's directory goes with the job");
    }

    /// A committed worktree with `tests/a.php` and `backend/tests/t.php`, read-only both, and a
    /// box shell on it whose restore will fail: `backend` (writable) becomes a symlink out of
    /// the worktree, and the guard never writes through one.
    async fn shell_that_cannot_restore(tmp: &Path) -> (LocalExecutor, PathBuf, crate::boxshell::ShellSpec, BoxShell, tempfile::TempDir) {
        let wt = tmp.join("wt");
        for (f, c) in [("tests/a.php", "A"), ("backend/tests/t.php", "T"), ("src/b.php", "B")] {
            std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
            std::fs::write(wt.join(f), c).unwrap();
        }
        git(&wt, &["init", "-q"]);
        git(&wt, &["add", "."]);
        git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        let exec = LocalExecutor::new(tmp, Default::default());
        let mut spec = shell_spec(&wt);
        spec.readonly.push("backend/tests".into());
        let shell = exec.open_shell("K-1-implementer-0123abcd", &spec, stack::noop_sink()).await.unwrap();
        // The job's last command: work, then the trick.
        std::fs::write(wt.join("src/b.php"), "work").unwrap();
        let host = tempfile::tempdir().unwrap();
        std::fs::rename(wt.join("backend"), wt.join("old-backend")).unwrap();
        std::fs::write(wt.join("old-backend/tests/EvilTest.php"), "e").unwrap();
        std::os::unix::fs::symlink(host.path(), wt.join("backend")).unwrap();
        (exec, wt, spec, shell, host)
    }

    /// Final review I2: a failed restore at close fails the job and resets the worktree, so the
    /// next job's baseline can't adopt what the guard couldn't put back.
    #[tokio::test]
    async fn a_failed_restore_at_close_resets_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (_exec, wt, _spec, shell, host) = shell_that_cannot_restore(tmp.path()).await;
        let e = close_shell(shell, Ok(())).await.unwrap_err();
        assert!(format!("{e:#}").contains("reset to HEAD"), "{e:#}");
        assert!(std::fs::symlink_metadata(wt.join("backend")).unwrap().is_dir());
        assert_eq!(std::fs::read_to_string(wt.join("backend/tests/t.php")).unwrap(), "T");
        assert!(!wt.join("old-backend").exists(), "the planted test is gone");
        assert_eq!(std::fs::read_to_string(wt.join("src/b.php")).unwrap(), "B", "none of the job's work stays");
        assert!(std::fs::read_dir(host.path()).unwrap().next().is_none());
        assert!(!crate::boxshell::taint_marker(&wt).exists());
    }

    /// Final review I2: when the reset fails too, the next box shell on the worktree retries
    /// it, and refuses to start while it fails.
    #[tokio::test]
    async fn a_failed_reset_keeps_the_next_shell_from_starting() {
        let tmp = tempfile::tempdir().unwrap();
        let (exec, wt, spec, shell, _host) = shell_that_cannot_restore(tmp.path()).await;
        std::fs::write(wt.join(".git/index.lock"), "").unwrap();
        let e = close_shell(shell, Ok(())).await.unwrap_err();
        assert!(format!("{e:#}").contains("resetting the worktree failed too"), "{e:#}");
        assert!(crate::boxshell::taint_marker(&wt).exists());
        let e = exec.open_shell("K-1-implementer-1123abcd", &spec, stack::noop_sink()).await.err().expect("refused");
        assert!(format!("{e:#}").contains("not starting"), "{e:#}");
        std::fs::remove_file(wt.join(".git/index.lock")).unwrap();
        let shell = exec.open_shell("K-1-implementer-2123abcd", &spec, stack::noop_sink()).await.unwrap();
        assert!(!wt.join("old-backend").exists() && !crate::boxshell::taint_marker(&wt).exists());
        assert!(shell.close().await.unwrap().reverted.is_empty());
    }

    /// Grill round 2 (Codex X-2/X-3): a worktree whose box shell never closed (a crash, a
    /// cancelled close, a stop that failed at startup) is settled before any git or gate work:
    /// its box stopped, the worktree reset. While that fails, the work fails.
    #[tokio::test]
    async fn a_worktree_with_an_open_shell_is_settled_before_use() {
        settled_before_use().await;
    }

    /// Grill round 3 (Codex R2-N1): what the backstop put back leaves the executor as a count:
    /// a worker stores op results, and a file name may hold a mounted value.
    #[tokio::test]
    async fn put_back_reports_a_count_not_names() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("K-8");
        std::fs::create_dir_all(wt.join("tests")).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join("tests/a.php"), "A").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        let base = git(&wt, &["rev-parse", "HEAD"]);
        std::fs::write(wt.join("tests/glpat-abcdefgh12345"), "x").unwrap();
        let exec = LocalExecutor::new(tmp.path(), Default::default());
        let out = exec.git(&wt, GitOp::PutBack { base, paths: vec!["tests".into()] }).await.unwrap();
        assert!(!format!("{out:?}").contains("glpat"), "{out:?}");
        assert!(!wt.join("tests/glpat-abcdefgh12345").exists());
    }

    /// Grill round 4: git's errors name files, and a worker stores op results (and the laptop
    /// events): every git op's error leaves the executor scrubbed of the box's mounted values.
    #[tokio::test]
    async fn git_errors_are_scrubbed() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("K-7");
        std::fs::create_dir_all(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        let src = tmp.path().join("box.env");
        std::fs::write(&src, "TOKEN=glpat-abcdefgh12345\n").unwrap();
        let dir = tmp.path().join("data/boxes/K-7");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mounted.json"), serde_json::to_vec(&[&src]).unwrap()).unwrap();
        let f = wt.join("glpat-abcdefgh12345");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        let exec = LocalExecutor::new(tmp.path(), Default::default());
        let e = exec.git(&wt, GitOp::CommitAll { message: "m".into() }).await.unwrap_err();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        let e = format!("{e:#}");
        assert!(!e.contains("glpat") && e.contains("[redacted]"), "{e}");
    }

    async fn settled_before_use() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("K-9");
        std::fs::create_dir_all(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join("a.txt"), "1").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
        let exec = LocalExecutor::new(tmp.path(), Default::default());
        let marker = crate::boxshell::shell_marker(&wt);
        std::fs::write(&marker, "").unwrap();
        std::fs::write(wt.join("a.txt"), "planted").unwrap();
        exec.git(&wt, GitOp::Head).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "1");
        assert!(!marker.exists());
        std::fs::write(&marker, "").unwrap();
        std::fs::write(wt.join("a.txt"), "planted").unwrap();
        std::fs::write(wt.join(".git/index.lock"), "").unwrap();
        assert!(exec.git(&wt, GitOp::Head).await.is_err(), "used while it can't be settled");
        assert!(marker.exists());
        std::fs::remove_file(wt.join(".git/index.lock")).unwrap();
    }

    #[test]
    fn long_roots_get_a_shorter_socket_path_or_a_clear_error() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let id = "AYM-12345-test_author-0123abcd";
        let short = box_socket_dir(tmp.path(), id).unwrap();
        assert_eq!(short, tmp.path().join(format!("data/jobs/{id}.box")));
        // Too long for <root>/data/jobs/<id>.box/box.sock, short enough for <root>/data/b/<8>/box.sock.
        let root = tmp.path().join("r".repeat(MAX_SOCKET_PATH - tmp.path().as_os_str().len() - 30));
        let dir = box_socket_dir(&root, id).unwrap();
        assert!(dir.starts_with(root.join("data/b")), "{}", dir.display());
        assert!(dir.join("box.sock").as_os_str().len() <= MAX_SOCKET_PATH);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        let root = tmp.path().join("r".repeat(MAX_SOCKET_PATH));
        let e = box_socket_dir(&root, id).unwrap_err().to_string();
        assert!(e.contains("too long") && e.contains("--root"), "{e}");
    }

    #[tokio::test]
    async fn a_worker_executors_boxes_take_the_shipped_files() {
        let tmp = tempfile::tempdir().unwrap();
        // `ensure` asks docker for the box and findmnt for the worktrees' mount before the files.
        let docker = std::process::Command::new("docker").arg("--version").output().is_ok_and(|o| o.status.success());
        if !docker || !stack::mount_ok(tmp.path()).unwrap_or(false) {
            eprintln!("skipped: needs the docker CLI, findmnt and a nosuid,nodev tmp mount");
            return;
        }
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
        // No such box exists, so `ensure` builds one and decides its files first.
        let key = format!("T3-{}", crate::runner::random_key().unwrap());
        let repo: crate::profile::Repo = serde_yaml::from_str(
            "vcs: local\ncommands: {setup: 'true'}\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
        let files = vec![ShippedFile { rel: ".env.local".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
        let spec = GateSpec { key: key.clone(), repo_name: "aym".into(), repo, wt, base_sha: None, managed: true, files: files.clone() };
        let gate = |owned_only| {
            let exec = LocalExecutor { root: tmp.path().to_path_buf(), boxes: Default::default(), owned_only };
            let spec = spec.clone();
            async move { exec.gate(&spec, GateKind::Setup, stack::noop_sink()).await.unwrap_err().to_string() }
        };
        let e = gate(true).await;
        assert!(e.contains("no `files:` were shipped"), "a worker's box takes the staged files: {e}");
        crate::worker::files::stage(tmp.path(), &key, &[ShippedFile { size: 2, ..files[0].clone() }], b"A=").unwrap();
        let e = gate(true).await;
        assert!(e.contains("not the ones this gate names"), "{e}");
        let e = gate(false).await;
        assert!(e.contains("needs the repository's `source` checkout"), "here, the source checkout's: {e}");
        assert!(!tmp.path().join("data/boxes").join(&key).exists(), "no box dir before the files check out");
    }
}
