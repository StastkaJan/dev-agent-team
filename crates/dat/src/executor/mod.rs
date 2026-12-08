//! The operations the issue track runs on the machine that owns a run (spec §3.1).
//! `LocalExecutor` is this machine and wraps runner/gates/stack/git unchanged;
//! `worker::remote::RemoteExecutor` sends each call to a LAN worker, whose daemon runs a
//! `LocalExecutor` of its own. Push, PRs, the tracker and the DB never go through here.

use crate::config::Agent;
use crate::gates::{self, GateResult};
use crate::profile::{Boxes, Repo};
use crate::runner::{self, Outcome};
use crate::{git, stack};
use anyhow::{bail, ensure, Context, Result};
use dat_core::stream::Signal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

mod glob_guard;
mod local;
mod shell;
use glob_guard::*;
pub use local::*;
pub use shell::*;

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
    /// A run's peer repos (protocol 6): the runner mounts only their checkouts at /peers, never
    /// one a dropped peer left on disk. `None`: a job outside a run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<Vec<String>>,
    /// A worker daemon's tmux (ADR 0007): the container runs in session `dat-job-<id>`. Set by
    /// the daemon, never sent.
    #[serde(skip)]
    pub tmux: Option<std::sync::Arc<dat_remote::server::term::Tmux>>,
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

/// A peer's code at one commit, for a run's peer worktrees on a worker (peer repos spec §7).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerCheckout {
    pub repo: String,
    pub sha: String,
    /// A writable peer's run branch in the worker's clone of the repo, checked out. `None`: a
    /// detached checkout at `sha`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// With `branch`: the switch (the laptop has checked the branch's reuse against its clone
    /// and the remote), so `branch` is put at `sha` whatever the worker's cache of it holds.
    /// Otherwise an existing `branch` is kept as it is (the run's commits), a missing one made at `sha`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reset: bool,
}

/// Run `key`'s peer worktrees: one checkout per peer at its `sha`, detached unless it names a branch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerWorktreeSpec {
    pub key: String,
    pub peers: Vec<PeerCheckout>,
    /// Peers whose worktrees already exist: left as they are, not removed as stale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<String>,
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
    /// Other repositories' stacks in the run's box (peer repos spec §6). Since protocol 6 a
    /// worker gate carries them too; the daemon checks each against its own peer worktrees.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<crate::stack::PeerTarget>,
    /// The checkout the gate runs in: a repo name (the primary's or a peer's); `None`: the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl GateSpec {
    /// The target checkout's worktree (`wt` when the target is the primary).
    pub fn job_wt(&self) -> Result<PathBuf> {
        Ok(crate::stack::target_peer(&self.repo_name, self.target.as_deref(), &self.peers)?.map_or_else(|| self.wt.clone(), |p| p.wt.clone()))
    }

    /// The target checkout's repository configuration (`repo` when the target is the primary).
    pub fn target_repo(&self) -> Result<&Repo> {
        Ok(crate::stack::target_peer(&self.repo_name, self.target.as_deref(), &self.peers)?.map_or(&self.repo, |p| &p.repo))
    }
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
    /// `prefix`: the repo's name, put in front of every path (multi-repo runs).
    Diff { base: String, stat: bool, #[serde(default, skip_serializing_if = "Option::is_none")] prefix: Option<String> },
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
    /// `git::is_clean`: no change in the worktree (a peer's, for the refresh check).
    IsClean,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitOut {
    Text(String),
    Commit(Option<String>),
    Files(Vec<String>),
    Bool(bool),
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
    /// A `/refs` sync only: commits besides the branch tips (peers' commits, spec §7), each kept
    /// under `refs/dat-peer/<sha>` so `git show <sha>:<path>` works on the shallow copy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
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
    /// Makes `spec`'s peer worktrees on the executing machine (moving existing ones, removing
    /// those of peers no longer listed): repo → worktree path there.
    fn prepare_peer_worktrees<'a>(&'a self, _spec: &'a PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        Box::pin(async { bail!("peer worktrees are not available through this executor") })
    }
    /// Moves peer `repo` of `spec`'s run to `sha`, in its box too (peer repos spec §6.5).
    /// Only an executor with a stack has peers: every other one refuses.
    fn refresh_peer<'a>(&'a self, _spec: &'a GateSpec, _repo: &'a str, _sha: &'a str, _sink: stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async { bail!("peer refreshes are not available through this executor") })
    }
}

impl<'e> dyn Executor + 'e {
    pub async fn head(&self, wt: &Path) -> Result<String> {
        self.git(wt, GitOp::Head).await?.text()
    }

    pub async fn diff(&self, wt: &Path, base: &str, stat: bool) -> Result<String> {
        self.git(wt, GitOp::Diff { base: base.into(), stat, prefix: None }).await?.text()
    }

    pub async fn diff_prefixed(&self, wt: &Path, base: &str, prefix: &str) -> Result<String> {
        self.git(wt, GitOp::Diff { base: base.into(), stat: false, prefix: Some(prefix.into()) }).await?.text()
    }

    pub async fn changed_files(&self, wt: &Path, base: &str) -> Result<Vec<String>> {
        match self.git(wt, GitOp::ChangedFiles { base: base.into() }).await? {
            GitOut::Files(f) => Ok(f),
            other => bail!("git changed_files: unexpected {other:?}"),
        }
    }

    /// `git::is_clean` of `wt`.
    pub async fn is_clean(&self, wt: &Path) -> Result<bool> {
        match self.git(wt, GitOp::IsClean).await? {
            GitOut::Bool(b) => Ok(b),
            other => bail!("git is_clean: unexpected {other:?}"),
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

/// Box events of run `key` into this root's event log (a gate's or a box shell's sink).
pub fn event_sink(root: &Path, key: &str) -> stack::Sink {
    let (root, k) = (root.to_path_buf(), key.to_string());
    std::sync::Arc::new(move |kind, data| {
        if let Ok(c) = crate::db::open(&root.join("data/state.db")) { let _ = crate::db::event(&c, Some(&k), None, kind, &data); }
    })
}

#[cfg(test)]
mod tests;
