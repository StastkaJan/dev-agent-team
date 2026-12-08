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

mod call;
mod close;
mod gateway;
mod note;
mod worktree;
use call::*;
pub use close::*;
pub use gateway::*;
pub use note::*;
pub use worktree::*;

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

#[cfg(test)]
mod tests;
