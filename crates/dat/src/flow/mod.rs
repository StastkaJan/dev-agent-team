//! Issue state machine and `dat serve` loop (ARCHITECTURE.md §3, §5, §8).
//! Phase 1 path: TRIAGE → PLANNING → [PLAN_REVIEW] → CHUNKS → [LOCAL_REVIEW] → PR_DRAFT →
//! CI_WAIT → PR_READY → PR_MONITOR → DONE. Code review, QA, UAT: later phases.

use crate::config::{Agent, Credential};
use crate::tracker::{Issue, Tracker};
use crate::vcs::{Ci, Pr, Vcs};
use crate::executor::{Executor, FetchSpec, GateKind, GateSpec, JobSpec, LocalExecutor, ShippedFile, SyncSpec, WorktreeSpec, DEFAULT_HISTORY_DEPTH, REFS_DEPTH};
use crate::gates::GateResult;
use crate::{db, git, peers, pool, profile, runner};
use crate::workflow;
use dat_core::model::Suspension;
pub(crate) use crate::workflow::{worker_free, Route, Track};
use crate::boxshell::ShellSpec;
use crate::host::{Host, HostChoice};
use anyhow::{bail, Context, Result};
use dat_core::mcp::GatewayConfig;
use dat_core::model::IssueState;
use dat_core::stream::{ErrorKind, Signal};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};


mod chunk_lead;
mod chunks;
mod cleanup;
mod ctx;
mod gates;
mod hosts;
mod job;
mod peer_checkouts;
mod planning;
mod pr;
mod remote_ops;
mod review_loop;
mod serve;
mod start;
mod step;
mod store;
mod triage;
mod uat;
pub use chunk_lead::*;
pub(crate) use chunks::*;
pub use cleanup::*;
pub use ctx::*;
pub(crate) use gates::*;
pub use hosts::*;
pub use job::*;
use peer_checkouts::*;
pub(crate) use planning::*;
#[cfg(test)]
use pr::*;
use remote_ops::*;
pub use review_loop::*;
#[cfg(test)]
use serve::*;
pub use start::*;
#[cfg(test)]
use step::*;
pub use store::*;
#[cfg(test)]
use triage::*;
#[cfg(test)]
use uat::*;

const MAX_DEBATE_ROUNDS: usize = 2;
const MAX_GATE_FIXES: usize = 3;
const MAX_PLANNING_ROUNDS: u32 = 4;
/// Plan reviewer rounds before plan approval (workflows.md › Plan review).
const PLAN_REVIEW_ROUNDS: usize = 2;
const POLL_SECS: i64 = 300;
const CI_CHECK_SECS: i64 = 60;
/// Key prefix of runs started from a chat thread; they have no tracker ticket.
pub const CHAT_PREFIX: &str = "CHAT-";
pub(crate) const PR_CHECK_SECS: i64 = 600;
/// No CI status at all after this long → repo has no CI for the branch.
const NO_CI_AFTER_SECS: i64 = 1800;
/// CI still without a result this long after the push asks the member.
const CI_SLOW_SECS: i64 = 2 * 3600;
/// A waiting run's reachability probe: one handshake within this, at most once a minute (spec §3.5).
const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
const PROBE_EVERY: i64 = 60;
/// A lost connection retries the step (as `retry` would) this long before it escalates.

/// A red MR: repo, published commit, CI url, the failed job's log.
type CiRed = (String, String, String, Result<String>);

pub struct App {
    pub root: PathBuf,
    pub profile: profile::Profile,
    pub agents: BTreeMap<String, Agent>,
    pub model_override: Option<String>,
    pub creds: Vec<Credential>,
    pub conn: Mutex<Connection>,
    pub running: Mutex<HashMap<String, u32>>,
    pub sem: tokio::sync::Semaphore,
    pub tracker: Tracker,
    pub active: Mutex<HashSet<String>>,
    /// Set while a reaper pass runs, so passes don't overlap.
    pub reaping: Arc<std::sync::atomic::AtomicBool>,
    /// One connection manager per worker, made on first use.
    pub remotes: Mutex<HashMap<String, Arc<crate::worker::remote::RemoteExecutor>>>,
    /// Worker runs settled since this `dat serve` started (`settle_remote`, Task 10).
    pub settled: Mutex<HashSet<String>>,
    /// Set while a cleanup pass runs, so passes don't overlap. Process-wide (`ServeShared`).
    pub cleaning: Arc<std::sync::atomic::AtomicBool>,
    /// One turn per key: the cleanup loop and a new run of the key never interleave.
    /// Process-wide (`ServeShared`).
    pub cleanup_turns: CleanupTurns,
    /// The MCP gateway (`mcp::Docker`); tests swap in a fake.
    pub gateway: Arc<dyn crate::mcp::Gateway>,
    /// This machine's executor; tests swap in a fake. `None`: `LocalExecutor`.
    pub local: Option<Arc<dyn Executor>>,
}

/// Clears the flag when dropped, also during a panic.
struct ClearOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) { self.0.store(false, std::sync::atomic::Ordering::SeqCst); }
}

#[cfg(test)]
#[path = "../flow_e2e/mod.rs"]
mod scripted_e2e;

#[cfg(test)]
pub(crate) mod tests;
