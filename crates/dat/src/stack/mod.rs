//! Per-run Sysbox boxes for repos with a `stack:` (docs/superpowers/specs/2026-10-26-stack-boxes-design.md).
//! No database: box state lives in Docker labels, so the same code can run on a LAN worker.

use crate::gates::GateResult;
use crate::runner::RootMatch;
use crate::profile::{NetworkMode, PreloadImage, Repo, Stack};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

mod admission;
mod commands;
mod docker;
mod egress;
mod exec;
mod files;
mod images;
mod setup;
mod shell;
mod state;
mod sweep;
mod teardown;
pub use admission::*;
pub use commands::*;
pub use docker::*;
pub use egress::*;
pub use exec::*;
pub use files::*;
pub use images::*;
pub use setup::*;
pub use shell::*;
use state::*;
pub use sweep::*;
pub use teardown::*;

pub const BOX_IMAGE: &str = "dat/box";
/// Sysbox fakes these; ClickHouse (and others) abort on the empty sensor files.
pub const MASKED: &[&str] = &["/sys/class/thermal", "/sys/class/hwmon"];
pub const DOCKERFILE_TAG: &str = "dat-stack:latest";
pub const EGRESS_IMAGE: &str = "dat/egress";
/// `proxy` boxes: allowed besides `gates::REGISTRIES` and the repo's `egress:`.
const DOCKER_HOSTS: &[&str] = &["registry-1.docker.io", "auth.docker.io", "*.docker.com"];
/// Box proxy keys (and so their allowlist files in data/proxy/allow) start with this; agent
/// job keys don't, so the reaper can tell an orphaned box allowlist from a job's.
const BOX_PROXY_KEY: &str = "box-";
/// Docker's embedded DNS doesn't forward from internal networks, and the host's resolver is
/// usually a private address the egress drops.
// ponytail: fixed public resolvers; make them a `boxes:` setting if a network blocks these.
const RESOLVERS: &[&str] = &["1.1.1.1", "8.8.8.8"];
/// Never routed for a box: private, loopback, link-local, CGNAT, benchmark and multicast
/// ranges. That covers the LAN, VPNs, the host's bridges and every other container.
const BLOCKED: &[&str] = &["0.0.0.0/8", "10.0.0.0/8", "100.64.0.0/10", "127.0.0.0/8", "169.254.0.0/16", "172.16.0.0/12",
    "192.0.0.0/24", "192.168.0.0/16", "198.18.0.0/15", "224.0.0.0/3"];

pub fn box_name(key: &str) -> String {
    format!("dat-box-{key}")
}

/// The box's own internal network: only the box and its uplink are on it, dat-proxy
/// (`proxy`) or the box's egress container (`open`).
pub fn box_network(key: &str) -> String {
    box_name(key)
}

/// `open` boxes: routes the box's traffic to the public internet (`egress_script`).
pub fn egress_name(key: &str) -> String {
    format!("dat-egress-{key}")
}

pub fn cache_volume(repo: &str, n: usize) -> String {
    let safe: String = repo.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    format!("dat-boxcache-{safe}-{n}")
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoxInfo {
    pub key: String,
    /// `dat.root-id` and `dat.root` as `<id>\t<path>` (`runner::root_match_columns`).
    pub root: String,
    pub repo: String,
    pub memory: u64,
    pub volume: String,
    /// `dat.proxykey`: set on `proxy` boxes only, empty for `open` ones.
    pub proxy_key: String,
    pub managed: bool,
    pub running: bool,
}

/// `docker ps -a --filter label=dat.box --format …` columns for `parse_ps`.
pub const PS_FORMAT: &str = "{{.Label \"dat.box\"}}\t{{.Label \"dat.repo\"}}\t{{.Label \"dat.memory\"}}\t{{.Label \"dat.boxcache\"}}\t{{.Label \"dat.proxykey\"}}\t{{.Label \"dat.managed\"}}\t{{.State}}\t{{.Label \"dat.root-id\"}}\t{{.Label \"dat.root\"}}";

pub fn parse_ps(out: &str) -> Vec<BoxInfo> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            ((f.len() == 7 || f.len() == 9) && !f[0].is_empty()).then(|| BoxInfo {
                key: f[0].into(),
                root: if f.len() == 9 { format!("{}\t{}", f[7], f[8]) } else { String::new() },
                repo: f[1].into(),
                memory: f[2].parse().unwrap_or(0),
                volume: f[3].into(),
                proxy_key: f[4].into(),
                managed: f[5] == "true",
                running: f[6] == "running",
            })
        })
        .collect()
}

pub type Sink =std::sync::Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Every kind this module sends a `Sink`. A worker's box events become laptop event rows, so
/// the laptop takes only these from it (`remote::forward_box`).
/// gates.rs sends `gate_started` and boxshell `box_exec`/`box_shell_closed` through the same sink.
pub const SINK_KINDS: [&str; 7] = ["box_up", "box_failed", "box_waiting", "box_sweep_incomplete", "gate_started", "box_exec", "box_shell_closed"];

#[cfg(test)]
pub fn noop_sink() -> Sink {
    std::sync::Arc::new(|_, _| {})
}

/// What a worker's box takes from the laptop instead of a source checkout (spec §6): the
/// staged `files:` and the bare repo its host images are built from. `None` on the laptop.
#[derive(Clone, Debug)]
pub struct Shipped {
    /// `data/worker/files/<key>`, filled by the run's last `box_files` op.
    pub staged: PathBuf,
    /// The gate's manifest; the staged files must match it.
    pub files: Vec<crate::executor::ShippedFile>,
    /// `data/repos/remote/<repo>.git`, filled by code sync.
    pub bare: PathBuf,
    /// Each peer's `data/repos/remote/<repo>.git`, for its host-built images.
    pub peer_bares: std::collections::BTreeMap<String, PathBuf>,
}

/// Everything `stack.rs` needs for one run; owned, so it can travel to a worker later (#6).
#[derive(Clone)]
pub struct Target {
    pub root: PathBuf,
    pub key: String,
    pub repo_name: String,
    pub repo: Repo,
    pub wt: PathBuf,
    pub base_sha: Option<String>,
    pub boxes: crate::profile::Boxes,
    /// `serve` runs: the reaper may remove the box. `dat stack gate`: only `dat stack down`.
    pub managed: bool,
    /// Run events (box_up, box_waiting); the caller decides where they go.
    pub sink: Sink,
    /// A worker's box inputs from the laptop; `None` on this machine.
    pub shipped: Option<Shipped>,
    /// Other repositories' stacks in the same box, in setup order (peer repos spec §6). On a
    /// worker (protocol 6) these are the daemon's own peer worktrees, checked per gate.
    pub peers: Vec<PeerTarget>,
    /// The checkout a gate runs in: a repo name (the primary's or a peer's); `None`: the primary.
    pub target: Option<String>,
}

/// The peer a gate's `target` names: `None` for the primary (no target, or its own name), an
/// error for a name that is neither the primary nor a peer.
pub fn target_peer<'a>(repo_name: &str, target: Option<&str>, peers: &'a [PeerTarget]) -> Result<Option<&'a PeerTarget>> {
    match target.filter(|n| *n != repo_name) {
        None => Ok(None),
        Some(n) => peers.iter().find(|p| p.repo_name == n).map(Some).with_context(|| format!("{n} is not a peer of this run")),
    }
}

impl Target {
    /// The checkout gates run in.
    pub fn target_checkout(&self) -> Result<Checkout> {
        shell_checkout(self, self.target.as_deref())
    }

    /// The target peer; `None`: the primary.
    pub fn target_peer(&self) -> Result<Option<&PeerTarget>> {
        target_peer(&self.repo_name, self.target.as_deref(), &self.peers)
    }

    /// The target checkout's worktree (`wt` when the target is the primary): what the box
    /// shell's lock, markers and guard act on.
    pub fn job_wt(&self) -> Result<PathBuf> {
        Ok(self.target_peer()?.map_or_else(|| self.wt.clone(), |p| p.wt.clone()))
    }

    /// The target repo's configuration: its `commands` and `stack`.
    pub fn target_repo(&self) -> Result<&Repo> {
        Ok(self.target_peer()?.map_or(&self.repo, |p| &p.repo))
    }
}

/// One peer of a run: a configured repository with a compose `stack:`, checked out at `wt`
/// (`data/worktrees/peers/<repo>/<key>`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PeerTarget {
    pub repo_name: String,
    pub repo: Repo,
    pub wt: PathBuf,
    /// Worker runs: this peer's `files:`, shipped like the primary's (staged in
    /// `data/worker/files-peers/<key>/<repo>`). Empty on this machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<crate::executor::ShippedFile>,
    /// The peer's commit, for its host-built images on a worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
}

fn box_dir(root: &Path, key: &str) -> PathBuf {
    debug_assert!(valid_key(key), "unvalidated box key {key:?}");
    root.join("data/boxes").join(key)
}

/// Box keys name files under data/boxes and docker objects: ASCII alphanumerics, `-`, `_`, `.`
/// only, no `..`.
pub fn valid_key(k: &str) -> bool {
    // `<key>.gitdir` is a worktree's pin (git::pin_path).
    !k.is_empty() && !k.contains("..") && !k.ends_with(".gitdir") && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn check_key(k: &str) -> Result<()> {
    anyhow::ensure!(valid_key(k), "invalid box key {k:?}: use ASCII letters, digits, `-`, `_` and `.` (no `..`, no `/`, no `.gitdir` ending)");
    Ok(())
}

/// data/boxes/<key>.lock: held by `exec` and `teardown` so the reaper never races a live box.
fn lock_file(root: &Path, key: &str) -> Result<std::fs::File> {
    check_key(key)?;
    let dir = root.join("data/boxes");
    std::fs::create_dir_all(&dir)?;
    let p = dir.join(format!("{key}.lock"));
    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).with_context(|| p.display().to_string())
}

pub(crate) async fn lock_key(root: &Path, key: &str) -> Result<std::fs::File> {
    let (root, key) = (root.to_path_buf(), key.to_string());
    tokio::task::spawn_blocking(move || lock_key_blocking(&root, &key)).await?
}

/// `lock_key` for code without an async runtime: blocks the thread until the lock is free.
pub(crate) fn lock_key_blocking(root: &Path, key: &str) -> Result<std::fs::File> {
    let f = lock_file(root, key)?;
    f.lock().with_context(|| format!("box lock {key}"))?;
    Ok(f)
}

/// `None`: a run is using the box right now.
fn try_lock_key(root: &Path, key: &str) -> Result<Option<std::fs::File>> {
    let f = lock_file(root, key)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e).with_context(|| format!("box lock {key}")),
    }
}

#[cfg(test)]
mod tests;
