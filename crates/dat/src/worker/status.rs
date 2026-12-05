//! Worker status (spec §7.3, §9): what `dat worker status | check | setup`, `dat doctor` and
//! `dat stack ls` learn from a worker. Plan 3 places runs with the same answer. The daemon
//! answers `{"status": StatusArgs}` with `{"capacity": Capacity}`, and nothing goes to its op
//! store. It reveals dat's version, Docker and Sysbox presence, the box budget, running boxes
//! and jobs (the asking laptop's boxes by key, other laptops' as counts), which of the asked
//! repositories can run, and doctor checks. It holds no path outside the worker root, and no
//! raw Docker error text.
//!
//! `runnable` answers for the image names the laptop sends (agent, gate and preload images),
//! so a laptop can learn whether any named `repo:tag` exists on the worker, dat's or not.
//! Spec §7.3 (runnable repositories) and §11a (laptops cooperate) allow that; the reply never
//! lists the worker's images itself.
//!
//! Every probe is bounded by `PROBE_LIMIT` and all of `gather` by `GATHER_LIMIT`: what hasn't
//! answered by then is reported as timed out, and the answer still goes out.

use super::client::ToolConn;
use crate::profile::{NetworkMode, PreloadImage, Profile, Worker};
use crate::stack::{BoxInfo, Limits};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;
use tokio::time::Instant;

/// Images `dat worker setup` builds on a worker.
pub const SETUP_IMAGES: &[&str] = &["dat/box", "dat/egress", "dat/proxy", "dat/mcp", "dat/agent-base", "dat/agent-playwright"];
/// Repositories one status question may name.
pub const MAX_REPOS: usize = 64;
/// Plain preload images per repository.
pub const MAX_PLAIN: usize = 32;
/// Agent images one question may name.
pub const MAX_AGENT_IMAGES: usize = 16;
const PROXY_IMAGE: &str = "dat/proxy";
/// A repository name's length, at most.
const MAX_NAME: usize = 128;
/// One Docker or tool call while gathering facts, at most.
const PROBE_LIMIT: Duration = Duration::from_secs(5);
/// All of `gather`, at most: well inside the laptop's 15 s wait, ssh and hello included.
pub const GATHER_LIMIT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {
    /// The laptop's number for this ask, echoed in the answer; 0 when it sends none.
    #[serde(default)]
    pub id: u64,
    /// Images of the laptop's agent roles (config/agents.yaml).
    #[serde(default)]
    pub agent_images: Vec<String>,
    #[serde(default)]
    pub repos: Vec<RepoNeeds>,
}

/// What a repository needs from a worker; the laptop sends it, the worker judges it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoNeeds {
    pub name: String,
    /// The gate image (`repo.image`) of a repository without a stack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackNeeds>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackNeeds {
    /// `stack.memory` in bytes.
    pub memory: u64,
    /// `network: open`: needs dat/egress.
    pub open: bool,
    /// `preload_images` entries without a context: they must exist as `<image>:latest`.
    #[serde(default)]
    pub plain: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capacity {
    /// The ask's `id`.
    pub id: u64,
    /// Set when the worker couldn't answer (`status: …`); every other field is then empty.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// dat's package version on the worker.
    pub version: String,
    pub protocol: u32,
    pub arch: String,
    /// The Docker server's version; `None` when Docker doesn't answer this user.
    pub docker: Option<String>,
    pub sysbox: bool,
    pub boxes: BoxLoad,
    pub jobs: Jobs,
    /// Ops running on the worker, every laptop's.
    pub ops: usize,
    /// Setup images present, with their `dat.setup` label ("" when they have none).
    pub images: BTreeMap<String, String>,
    pub repos: BTreeMap<String, Runnable>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoxLoad {
    pub budget: u64,
    /// `stack.memory` of the running boxes of this worker's root.
    pub used: u64,
    pub max: usize,
    pub running: usize,
    /// The asking laptop's boxes, running or not.
    pub mine: Vec<MyBox>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MyBox {
    pub key: String,
    pub repo: String,
    pub memory: u64,
    pub running: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Jobs {
    pub running: usize,
    pub mine: usize,
    /// The worker owner's `jobs_max`; Plan 3 enforces it.
    pub max: Option<usize>,
    /// The tmux sessions of the asker's running jobs (ADR 0007): attachable from the
    /// Terminals screen of this machine's `dat remote serve`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Runnable {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl Capacity {
    /// The answer to ask `id` that the worker refused or failed.
    pub fn refused(id: u64, error: String) -> Capacity {
        Capacity { id, error, ..Default::default() }
    }
}

/// A doctor row, shaped like `settings::doctor`'s.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub warn: bool,
    pub detail: String,
}

impl Check {
    pub fn ok(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: true, warn: false, detail: detail.into() }
    }
    pub fn warn(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: true, warn: true, detail: detail.into() }
    }
    pub fn fail(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: false, warn: false, detail: detail.into() }
    }
}

/// What the worker found out about itself.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub docker: Option<String>,
    /// `docker version` failed with "permission denied": the user isn't in the docker group.
    pub docker_denied: bool,
    pub sysbox: bool,
    /// `repository:tag` of every local image.
    pub tags: BTreeSet<String>,
    pub setup_labels: BTreeMap<String, String>,
    /// This root's boxes on this Docker.
    pub boxes: Vec<BoxInfo>,
    /// `None`: findmnt couldn't tell.
    pub mount_ok: Option<bool>,
    pub git: bool,
    pub setsid: bool,
    /// `tmux -V`'s answer; `None`: no tmux, so agent jobs run without sessions (ADR 0007).
    pub tmux: Option<String>,
    /// Probes that didn't answer within their limit or `GATHER_LIMIT`: `git`, `setsid`, `tmux`,
    /// `findmnt`, `docker version`, `docker info`, `docker images`, `docker ps`,
    /// `docker image inspect`.
    pub timed_out: BTreeSet<&'static str>,
}

/// `image` with `:latest` unless it names a tag or digest.
pub fn tagged(image: &str) -> String {
    let last = image.rsplit('/').next().unwrap_or(image);
    if image.contains('@') || last.contains(':') { image.to_string() } else { format!("{image}:latest") }
}

/// An agent or gate image name a status question may carry.
fn image_name_ok(i: &str) -> bool {
    !i.is_empty() && i.len() <= 256 && !i.starts_with('-') && !i.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn check_args(a: &StatusArgs) -> Result<()> {
    ensure!(a.repos.len() <= MAX_REPOS && a.agent_images.len() <= MAX_AGENT_IMAGES,
        "at most {MAX_REPOS} repositories and {MAX_AGENT_IMAGES} agent images");
    let image = |i: &str| -> Result<()> {
        ensure!(image_name_ok(i), "{i:?} is not an image name");
        Ok(())
    };
    for i in &a.agent_images {
        image(i)?;
    }
    let mut seen = BTreeSet::new();
    for r in &a.repos {
        ensure!(r.name.len() <= MAX_NAME && crate::stack::valid_key(&r.name) && seen.insert(r.name.as_str()),
            "repository name {:?} is invalid or named twice", r.name);
        if let Some(i) = &r.image {
            image(i)?;
        }
        if let Some(s) = &r.stack {
            ensure!(s.plain.len() <= MAX_PLAIN, "{}: at most {MAX_PLAIN} preload images", r.name);
            for p in &s.plain {
                crate::worker::images::check_image_name(p)?;
            }
        }
    }
    Ok(())
}

enum Probe {
    Done(Output),
    /// Couldn't start (not installed), or nothing to probe.
    Failed,
    TimedOut,
}

/// `prog args`, killed at `PROBE_LIMIT` or at `deadline`, whichever comes first.
async fn output(prog: &str, args: &[&str], deadline: Instant) -> Probe {
    let now = Instant::now();
    if now >= deadline {
        return Probe::TimedOut;
    }
    let mut c = tokio::process::Command::new(prog);
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout_at(deadline.min(now + PROBE_LIMIT), c.output()).await {
        Err(_) => Probe::TimedOut,
        Ok(Ok(o)) => Probe::Done(o),
        Ok(Err(_)) => Probe::Failed,
    }
}

/// The probe's output, whether it succeeded or not; a timeout is noted under `name`.
fn seen(timed_out: &mut BTreeSet<&'static str>, name: &'static str, p: Probe) -> Option<Output> {
    match p {
        Probe::Done(o) => Some(o),
        Probe::Failed => None,
        Probe::TimedOut => {
            timed_out.insert(name);
            None
        }
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The facts behind a status answer. `docker` is `None` in in-process tests: they must not
/// touch the host's Docker. Each call is bounded by `PROBE_LIMIT`, independent ones run
/// together, and the whole is cut at `GATHER_LIMIT`: what is late goes to `timed_out`.
pub async fn gather(docker: Option<&str>, root: &Path) -> Facts {
    let deadline = Instant::now() + GATHER_LIMIT;
    let wt = root.join("data/worktrees");
    let made = std::fs::create_dir_all(&wt).is_ok();
    let wt_arg = wt.to_string_lossy().into_owned();
    let (git, setsid, tmux, mount, version) = tokio::join!(
        output("git", &["--version"], deadline),
        output("setsid", &["--version"], deadline),
        output("tmux", &["-V"], deadline),
        async { if made { output("findmnt", &["-n", "-o", "OPTIONS", "-T", &wt_arg], deadline).await } else { Probe::Failed } },
        async {
            match docker {
                Some(d) => output(d, &["version", "--format", "{{.Server.Version}}"], deadline).await,
                None => Probe::Failed,
            }
        },
    );
    let mut f = Facts::default();
    let t = &mut f.timed_out;
    let ok = |o: Option<Output>| o.filter(|o| o.status.success());
    f.git = ok(seen(t, "git", git)).is_some();
    f.setsid = ok(seen(t, "setsid", setsid)).is_some();
    f.tmux = ok(seen(t, "tmux", tmux)).map(|o| stdout(&o)).filter(|v| !v.is_empty() && v.len() <= 64);
    f.mount_ok = ok(seen(t, "findmnt", mount)).map(|o| crate::stack::mount_flags_ok(&stdout(&o)));
    let Some(d) = docker else { return f };
    match seen(t, "docker version", version) {
        Some(o) if o.status.success() => f.docker = Some(stdout(&o)).filter(|v| !v.is_empty() && v.len() <= 64),
        // Only whether it says "permission denied": Docker's own text never leaves the worker.
        Some(o) => f.docker_denied = String::from_utf8_lossy(&o.stderr).to_lowercase().contains("permission denied"),
        None => {}
    }
    if f.docker.is_none() {
        return f;
    }
    let (info, images, ps) = tokio::join!(
        output(d, &["info", "--format", "{{json .Runtimes}}"], deadline),
        output(d, &["images", "--format", "{{.Repository}}:{{.Tag}}"], deadline),
        output(d, &["ps", "-a", "--filter", "label=dat.box", "--format", crate::stack::PS_FORMAT], deadline),
    );
    if let Some(o) = ok(seen(t, "docker info", info)) {
        f.sysbox = stdout(&o).contains("sysbox-runc");
    }
    if let Some(o) = ok(seen(t, "docker images", images)) {
        f.tags = stdout(&o).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.contains("<none>")).collect();
    }
    if let Some(o) = ok(seen(t, "docker ps", ps)) {
        f.boxes = crate::stack::parse_ps(&String::from_utf8_lossy(&o.stdout)).into_iter()
            .filter(|b| crate::runner::root_match_columns(root, &b.root) == crate::runner::RootMatch::Ours)
            .collect();
    }
    // One inspect for every setup image present: a line each, in order.
    let present: Vec<&str> = SETUP_IMAGES.iter().copied().filter(|i| f.tags.contains(&tagged(i))).collect();
    if !present.is_empty() {
        let mut a = vec!["image", "inspect", "-f", "{{index .Config.Labels \"dat.setup\"}}"];
        a.extend(&present);
        // A failed inspect gives no labels at all, never "" (no label): the laptop then can't
        // tell, rather than finding every image unlabelled (`worker::stale`).
        let out = ok(seen(&mut f.timed_out, "docker image inspect", output(d, &a, deadline).await)).map(|o| stdout(&o));
        let Some(out) = out else { return f };
        let mut labels = out.lines();
        for img in present {
            // `dat worker setup` writes a hex digest; anything else is shown as no label.
            let l = labels.next().unwrap_or_default().trim();
            let l = if l.len() <= 64 && l.chars().all(|c| c.is_ascii_hexdigit()) { l } else { "" };
            f.setup_labels.insert(img.to_string(), l.to_string());
        }
    }
    f
}

/// Can repository `n` run on this worker? The first missing piece is the reason.
pub fn runnable(n: &RepoNeeds, agent_images: &[String], f: &Facts, budget: u64) -> Runnable {
    let no = |why: String| Runnable { ok: false, why };
    if f.docker.is_none() {
        if f.timed_out.contains("docker version") {
            return no("the worker's Docker didn't answer `docker version` in time".into());
        }
        return no("Docker isn't running for the worker's user".into());
    }
    if f.timed_out.contains("docker images") {
        return no("the worker's Docker didn't list its images in time (`docker images` timed out)".into());
    }
    let has = |img: &str| f.tags.contains(&tagged(img));
    let hint = |img: &str| if SETUP_IMAGES.contains(&img) { "`dat worker setup` builds it" } else { "build or pull it on the worker" };
    let mut need: Vec<&str> = agent_images.iter().map(String::as_str).collect();
    need.push(PROXY_IMAGE);
    if let Some(i) = &n.image {
        need.push(i);
    }
    if let Some(s) = &n.stack {
        need.push(crate::stack::BOX_IMAGE);
        if s.open {
            need.push(crate::stack::EGRESS_IMAGE);
        }
    }
    if let Some(missing) = need.iter().find(|i| !has(i)) {
        return no(format!("needs image {} ({})", tagged(missing), hint(missing)));
    }
    if let Some(s) = &n.stack {
        if !f.sysbox && f.timed_out.contains("docker info") {
            return no("couldn't check for Sysbox, which its box needs: `docker info` timed out".into());
        }
        if !f.sysbox {
            return no("needs Sysbox for its box".into());
        }
        if f.mount_ok != Some(true) {
            return no("the worker's data/worktrees isn't on a nosuid,nodev mount".into());
        }
        if s.memory > budget {
            return no(format!("stack.memory {} is over the worker's box memory budget {}", crate::stack::gib(s.memory), crate::stack::gib(budget)));
        }
        if let Some(p) = s.plain.iter().find(|p| !has(p)) {
            return no(format!("needs preload image {p}:latest (no context to build it from: build or pull it on the worker)"));
        }
    }
    Runnable { ok: true, why: String::new() }
}

/// The worker doctor (spec §9): each requirement, with the exact fix. dat runs none of them.
pub fn checks(f: &Facts, worktrees: &Path) -> Vec<Check> {
    let late = |probe: &str| f.timed_out.contains(probe);
    let mut out = vec![match (&f.docker, f.docker_denied) {
        (None, _) if late("docker version") => Check::fail("Docker", "`docker version` timed out: Docker isn't answering; check `systemctl status docker`"),
        (Some(v), _) if crate::runner::docker_supported(v) => Check::ok("Docker", v.clone()),
        (Some(v), _) => Check::fail("Docker", format!("Docker {} or newer is needed (this daemon reports {v:?}); upgrade Docker", crate::runner::MIN_DOCKER)),
        (None, true) => Check::fail("Docker", "this user can't use Docker: `sudo usermod -aG docker $USER`, then log in again"),
        (None, false) => Check::fail("Docker", "install Docker and start it: `sudo systemctl enable --now docker`"),
    }];
    out.push(if f.sysbox { Check::ok("Sysbox", "runtime registered") }
        else if late("docker info") { Check::fail("Sysbox", "`docker info` timed out, so Sysbox couldn't be checked") }
        else { Check::fail("Sysbox", crate::stack::SYSBOX_FIX) });
    out.push(if f.git { Check::ok("Git", "installed") }
        else if late("git") { Check::fail("Git", "`git --version` timed out") }
        else { Check::fail("Git", "install git") });
    out.push(if f.setsid { Check::ok("setsid", "installed") }
        else if late("setsid") { Check::fail("setsid", "`setsid --version` timed out") }
        else { Check::fail("setsid", "install util-linux, whose setsid starts the daemon") });
    out.push(match &f.tmux {
        Some(v) => Check::ok("tmux", v.clone()),
        None => Check::warn("tmux", "missing → jobs not attachable, and a daemon restart fails them: install tmux 2.9 or newer"),
    });
    let dir = worktrees.display().to_string();
    out.push(match f.mount_ok {
        Some(true) => Check::ok("Worktrees mount", "nosuid,nodev"),
        Some(false) => Check::fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &dir)),
        None => Check::fail("Worktrees mount", format!("couldn't check the mount of {dir}: findmnt failed or timed out")),
    });
    for img in SETUP_IMAGES {
        let name = format!("Image {img}");
        out.push(if f.tags.contains(&tagged(img)) { Check::ok(&name, "present") }
            else if late("docker images") { Check::fail(&name, "`docker images` timed out, so it couldn't be checked") }
            else { Check::fail(&name, "missing: run `dat worker setup <name>` on the laptop") });
    }
    if late("docker ps") {
        out.push(Check::fail("Boxes", "`docker ps` timed out: the box counts are unknown"));
    }
    out
}

/// The answer to `status` from the worker's facts. `owners` are (box key, laptop) pairs;
/// only `client`'s boxes are named.
#[allow(clippy::too_many_arguments)]
pub fn capacity(f: &Facts, args: &StatusArgs, l: &Limits, jobs: Jobs, ops: usize, owners: &[(String, String)], client: &str, worktrees: &Path) -> Capacity {
    let owner = |k: &str| owners.iter().find(|(key, _)| key == k).map(|(_, c)| c.as_str());
    let running: Vec<&BoxInfo> = f.boxes.iter().filter(|b| b.running).collect();
    let boxes = BoxLoad {
        budget: l.budget,
        max: l.max,
        running: running.len(),
        used: running.iter().map(|b| b.memory).sum(),
        mine: f.boxes.iter().filter(|b| owner(&b.key) == Some(client))
            .map(|b| MyBox { key: b.key.clone(), repo: b.repo.clone(), memory: b.memory, running: b.running })
            .collect(),
    };
    Capacity {
        id: args.id,
        error: String::new(),
        version: super::version().into(),
        protocol: super::proto::VERSION,
        arch: std::env::consts::ARCH.into(),
        docker: f.docker.clone(),
        sysbox: f.sysbox,
        boxes,
        jobs,
        ops,
        images: f.setup_labels.clone(),
        repos: args.repos.iter().map(|n| (n.name.clone(), runnable(n, &args.agent_images, f, l.budget))).collect(),
        checks: checks(f, worktrees),
    }
}

/// One worker as `dat worker status` reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerStatus {
    pub name: String,
    pub drain: bool,
    /// The laptop's `jobs:` for this worker.
    pub jobs: usize,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The worker's answer, without the ask's `id` (internal to the connection).
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "without_id")]
    pub capacity: Option<Capacity>,
    /// dat's images there that aren't built from this laptop's contexts (`worker::stale`): the
    /// worker takes no run until `dat worker setup` rebuilds them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stale_images: Vec<String>,
    /// A paired worker: its owner fixes images there (`dat worker setup --local`).
    pub paired: bool,
    /// A paired worker's path for the probe's connection: `direct` or `relay`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// A paired worker's release from its welcome; none for a checkout, ssh and `command:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// A paired worker's open update attempt: `{state, to, mode, waiting_for?, retrying?}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<Value>,
    /// A paired worker's relay token about to expire, from its welcome: `{id, expires_at}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_token: Option<Value>,
}

impl WorkerStatus {
    /// This laptop's verdict on the worker's images (`worker::stale`), kept for `dat hosts`.
    pub fn judge_images(&mut self, root: &Path) {
        if let Some(cap) = self.capacity.as_mut() {
            if let super::stale::Verdict::Stale(st) = super::stale::judge(root, &self.name, cap, self.paired) {
                self.stale_images = st;
            }
        }
    }
}

fn without_id<S: serde::Serializer>(c: &Option<Capacity>, s: S) -> std::result::Result<S::Ok, S::Error> {
    let mut v = serde_json::to_value(c).map_err(serde::ser::Error::custom)?;
    if let Some(m) = v.as_object_mut() {
        m.remove("id");
    }
    v.serialize(s)
}

/// What the laptop asks a worker about its repositories, and the verdicts it gives itself:
/// a repository with `setup_host` never runs on a worker (spec §11a).
pub fn laptop_needs(root: &Path, p: &Profile) -> (StatusArgs, BTreeMap<String, Runnable>) {
    let agent_images: BTreeSet<String> = crate::config::load_agents(root)
        .map(|a| a.into_values().map(|a| a.image).collect())
        .unwrap_or_else(|_| ["dat/agent-base".to_string()].into());
    let mut args = StatusArgs { id: 0, agent_images: agent_images.into_iter().take(MAX_AGENT_IMAGES).collect(), repos: vec![] };
    let mut own = BTreeMap::new();
    for (name, r) in p.repos.iter() {
        if r.commands.setup_host.is_some() {
            own.insert(name.clone(), Runnable { ok: false,
                why: "`setup_host` runs with your own git and npm credentials, so this repository runs on the laptop only".into() });
            continue;
        }
        // The worker refuses a whole question with a name it can't take: judge those here.
        if name.len() > MAX_NAME || !crate::stack::valid_key(name) {
            own.insert(name.clone(), Runnable { ok: false, why: "its name can't be sent to a worker (use letters, digits, `-`, `_` and `.`)".into() });
            continue;
        }
        if args.repos.len() == MAX_REPOS {
            own.insert(name.clone(), Runnable { ok: false, why: format!("only {MAX_REPOS} repositories are asked about at once") });
            continue;
        }
        let stack = r.stack.as_ref().map(|st| StackNeeds {
            memory: crate::profile::parse_bytes(&st.memory).unwrap_or(u64::MAX),
            open: st.network == NetworkMode::Open,
            plain: st.preload_images.iter().filter_map(|e| match e { PreloadImage::Plain(i) => Some(i.clone()), _ => None }).collect(),
        });
        let gate = stack.is_none().then(|| r.image.clone());
        if let Some(why) = unaskable(gate.as_deref(), stack.as_ref()) {
            own.insert(name.clone(), Runnable { ok: false, why });
            continue;
        }
        args.repos.push(RepoNeeds { name: name.clone(), image: gate, stack });
    }
    (args, own)
}

/// Why `check_args` on the worker would refuse a repository's images, which would refuse the
/// whole question: `None` when it can be asked about.
fn unaskable(gate: Option<&str>, stack: Option<&StackNeeds>) -> Option<String> {
    if let Some(i) = gate.filter(|i| !image_name_ok(i)) {
        return Some(format!("its image {i:?} is not an image name a worker takes"));
    }
    let plain = stack.map_or(&[][..], |s| &s.plain[..]);
    if plain.len() > MAX_PLAIN {
        return Some(format!("it has {} plain preload images; a worker checks at most {MAX_PLAIN}", plain.len()));
    }
    plain.iter().find_map(|i| crate::worker::images::check_image_name(i).err()
        .map(|e| format!("{e:#}, so a worker can't take it: preload a local image (pull and tag it on the worker, or build it from a context)")))
}

/// One worker's status within `limit`: reachable once the handshake works, then its answer.
/// A worker on another protocol version answered: it is reachable, with "update dat on …".
///
/// `rpc` on the worker starts its daemon when none runs (and that daemon runs its stale
/// cleanup), so a probe, and the app polling status, brings back a daemon the user stopped.
///
/// One deadline covers the whole probe. With `STATUS_TIMEOUT` (15 s): ssh's connect (at most
/// its `ConnectTimeout=10`, a LAN takes milliseconds), auth, hello and ping, then the worker's
/// gather, cut at its 8 s `GATHER_LIMIT`. A connect slower than about 7 s turns the worker's
/// answer into "no answer within 15 s".
pub async fn probe(root: &Path, name: &str, w: &Worker, args: &StatusArgs, own: &BTreeMap<String, Runnable>, client: &str, limit: Duration) -> WorkerStatus {
    let mut s = WorkerStatus { name: name.into(), drain: w.drain, jobs: w.jobs, paired: w.paired.is_some(), ..Default::default() };
    let deadline = Instant::now() + limit;
    let late = || format!("no answer within {} s (a daemon that is just starting can take up to 90 s)", limit.as_secs());
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::connect(root, name, w, client)).await {
        Err(_) => {
            s.error = Some(late());
            return s;
        }
        Ok(Err(e)) if e.downcast_ref::<super::VersionMismatch>().is_some() => {
            s.reachable = true;
            s.error = Some(e.to_string());
            return s;
        }
        Ok(Err(e)) => {
            s.error = Some(format!("{e:#}"));
            return s;
        }
        Ok(Ok(c)) => c,
    };
    s.reachable = true;
    s.rtt_ms = Some(c.rtt.as_millis() as u64);
    s.via = c.via.map(|v| v.as_str().to_string());
    s.release = c.release.clone();
    s.update = c.update.clone();
    s.relay_token = relay_token_of(c.relay_token.as_ref());
    match tokio::time::timeout_at(deadline, c.status(args)).await {
        Err(_) => s.error = Some(late()),
        Ok(Err(e)) => s.error = Some(format!("{e:#}")),
        Ok(Ok(mut cap)) => {
            cap.repos.extend(own.clone());
            s.capacity = Some(cap);
        }
    }
    s
}

/// Every worker of `p` (or those in `only`), in parallel, each within `limit`.
pub async fn status_all(root: &Path, p: &Profile, only: &[String], limit: Duration) -> Vec<WorkerStatus> {
    let (args, own) = laptop_needs(root, p);
    let client = super::client_id(root);
    let mut set = tokio::task::JoinSet::new();
    let picked: Vec<(String, Worker)> = p.workers.iter().filter(|(n, _)| only.is_empty() || only.contains(n))
        .map(|(n, w)| (n.clone(), w.clone())).collect();
    for (i, (name, w)) in picked.iter().cloned().enumerate() {
        let (args, own, client) = (args.clone(), own.clone(), client.clone());
        let root = root.to_path_buf();
        set.spawn(async move {
            let mut s = probe(&root, &name, &w, &args, &own, &client, limit).await;
            s.judge_images(&root);
            (i, s)
        });
    }
    let mut out: Vec<Option<WorkerStatus>> = vec![None; picked.len()];
    while let Some(r) = set.join_next().await {
        if let Ok((i, s)) = r {
            out[i] = Some(s);
        }
    }
    out.into_iter().zip(picked).map(|(s, (name, w))| s.unwrap_or(WorkerStatus {
        name, drain: w.drain, jobs: w.jobs, paired: w.paired.is_some(), error: Some("the status probe failed".into()), ..Default::default()
    })).collect()
}

/// `dat doctor`'s Workers section for one worker (spec §9).
pub fn doctor_rows(s: &WorkerStatus) -> Vec<Value> {
    let clean = super::cli::field;
    let name = format!("Worker {}", s.name);
    let Some(c) = &s.capacity else {
        return vec![json!({"name": name, "ok": true, "warn": true,
            "detail": format!("{}; `dat worker check {}` says more", clean(s.error.as_deref().unwrap_or("unreachable")), s.name)})];
    };
    let failing: Vec<&Check> = c.checks.iter().filter(|x| !x.ok).collect();
    let mut rows = vec![match failing.first() {
        Some(f) => {
            let fix = if s.paired { "its owner's `dat worker setup --local` there fixes what it can".to_string() }
                else { format!("`dat worker setup {}` fixes what it can", s.name) };
            json!({"name": name, "ok": false, "detail": format!("{}: {} ({} check(s) fail; {fix})", clean(&f.name), clean(&f.detail), failing.len())})
        }
        None => json!({"name": name, "ok": true, "detail": clean(&summary(s))}),
    }];
    let no: Vec<String> = c.repos.iter().filter(|(_, r)| !r.ok).map(|(n, r)| format!("{}: {}", clean(n), clean(&r.why))).collect();
    if !no.is_empty() {
        let yes: Vec<String> = c.repos.iter().filter(|(_, r)| r.ok).map(|(n, _)| clean(n)).collect();
        let tail = if yes.is_empty() { String::new() } else { format!("; runnable: {}", yes.join(", ")) };
        rows.push(json!({"name": format!("{name} repos"), "ok": true, "warn": true, "detail": no.join("; ") + &tail}));
    }
    rows
}

/// `dat stack ls` rows for a worker: this laptop's boxes there, then its budget line.
pub fn ls_lines(s: &WorkerStatus) -> Vec<String> {
    let clean = super::cli::field;
    let Some(c) = &s.capacity else {
        return vec![format!("{}: unreachable: {}", s.name, clean(s.error.as_deref().unwrap_or("?")))];
    };
    let gib = crate::stack::gib;
    let mut out: Vec<String> = c.boxes.mine.iter()
        .map(|b| format!("{}\t{}\t{}\t{}\t-\t{}", s.name, clean(&b.key), clean(&b.repo), gib(b.memory), if b.running { "running" } else { "stopped" }))
        .collect();
    out.push(format!("{}: budget {}, used {}, boxes {}/{} ({} this laptop's)", s.name, gib(c.boxes.budget), gib(c.boxes.used),
        c.boxes.running, c.boxes.max, c.boxes.mine.len()));
    out
}

/// A worker's open update attempt in words (spec §11): "updating to X (…)". A state this dat
/// doesn't know (a newer worker's) gets no parenthesis.
pub fn update_text(u: &Value) -> String {
    let to = u.get("to").and_then(Value::as_str).map(super::cli::field);
    let waiting = u.get("waiting_for").and_then(Value::as_u64);
    let retrying = u.get("retrying").and_then(Value::as_bool).unwrap_or(false);
    let optional = u.get("mode").and_then(Value::as_str) == Some("optional");
    let jobs = |n: u64| format!("{n} {}", if n == 1 { "job" } else { "jobs" });
    let what = match u.get("state").and_then(Value::as_str) {
        Some("fetching") => Some(if retrying { "retrying download".to_string() } else { "downloading".into() }),
        Some("building") => Some(if retrying { "retrying image build".to_string() } else { "building images".into() }),
        Some("draining") => Some(match (optional, waiting) {
            (true, Some(n)) => format!("waiting for an idle moment, {} running", jobs(n)),
            (true, None) => "waiting for an idle moment".into(),
            (false, Some(n)) => format!("waiting for {}", jobs(n)),
            (false, None) => "waiting for running jobs".into(),
        }),
        Some("applying") => Some("applying".into()),
        _ => None,
    };
    let head = to.map_or("updating".to_string(), |t| format!("updating to {t}"));
    match what {
        Some(w) => format!("{head} ({w})"),
        None => head,
    }
}

/// The newest time a JS Date holds, in unix seconds (Settings formats `expires_at` as one).
const JS_DATE_MAX_S: i64 = 8_640_000_000_000;

/// A welcome's `relay_token` as the status keeps it: `{"id": string|null, "expires_at": i64}` with the
/// expiry within a JS Date's range; anything else from the worker is dropped.
fn relay_token_of(v: Option<&Value>) -> Option<Value> {
    let v = v?;
    let at = v.get("expires_at")?.as_i64().filter(|at| (-JS_DATE_MAX_S..=JS_DATE_MAX_S).contains(at))?;
    let id = match v.get("id") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(_) => return None,
    };
    Some(serde_json::json!({"id": id, "expires_at": at}))
}

/// "relay token valid through 2026-11-20" / "relay token expired after 2026-11-01": the last UTC day it
/// works, the day `--expires` named; none without an expiry.
pub fn relay_token_text(v: &Value, now: i64) -> Option<String> {
    let at = v["expires_at"].as_i64()?;
    let verb = if at <= now { "expired after" } else { "valid through" };
    Some(format!("relay token {verb} {}", dat_org::day::last_day(at)))
}

/// One line about a worker, for `dat worker status`, setup and doctor.
pub fn summary(s: &WorkerStatus) -> String {
    let drain = if s.drain { "; draining" } else { "" };
    let token = s.relay_token.as_ref().and_then(|v| relay_token_text(v, crate::db::now())).map_or(String::new(), |t| format!("; {t}"));
    let Some(c) = &s.capacity else {
        return format!("{}: {}{token}{drain}", if s.reachable { "reachable, no status" } else { "unreachable" }, s.error.as_deref().unwrap_or("?"));
    };
    let gib = crate::stack::gib;
    let docker = c.docker.as_deref().map_or("no Docker".to_string(), |v| format!("Docker {v}"));
    let via = s.via.as_deref().map_or(String::new(), |v| format!(" via {v}"));
    let mut line = format!("reachable in {} ms{via}, dat {}, {docker}, {}, boxes {}/{} ({} of {}), jobs {}/{} from here ({} on the worker{})",
        s.rtt_ms.unwrap_or(0), s.release.as_deref().unwrap_or(&c.version), if c.sysbox { "Sysbox" } else { "no Sysbox" }, c.boxes.running, c.boxes.max,
        gib(c.boxes.used), gib(c.boxes.budget), c.jobs.mine, s.jobs, c.jobs.running,
        c.jobs.max.map_or(String::new(), |m| format!(", max {m}")));
    if let Some(u) = &s.update {
        line += &format!("; {}", update_text(u));
    }
    let names = |ok: bool| c.repos.iter().filter(|(_, r)| r.ok == ok).map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    if !names(true).is_empty() {
        line += &format!("; runnable: {}", names(true));
    }
    if !names(false).is_empty() {
        line += &format!("; not runnable: {}", names(false));
    }
    if !s.stale_images.is_empty() {
        let fix = if s.paired { format!("its owner runs `dat worker setup --local` on {}", s.name) } else { format!("`dat worker setup {}`", s.name) };
        line += &format!("; stale images: {} ({fix})", s.stale_images.join(", "));
    }
    let failing = c.checks.iter().filter(|x| !x.ok).count();
    if failing > 0 {
        line += &format!("; {failing} check(s) fail (`dat worker check {}`)", s.name);
    }
    line + &token + drain
}
#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn seen(cap: Option<Capacity>, error: Option<&str>) -> WorkerStatus {
        WorkerStatus { name: "desk".into(), jobs: 3, reachable: cap.is_some(), rtt_ms: Some(4), error: error.map(String::from), capacity: cap, drain: false, stale_images: vec![], ..Default::default() }
    }

    #[test]
    fn a_paired_row_warns_about_the_relay_token() {
        let now = crate::db::now();
        let day = |at: i64| dat_org::day::utc_day(at - 1);
        let cap = Capacity { version: "checkout-1".into(), ..Default::default() };
        let row = |cap: Option<Capacity>, at: i64| WorkerStatus { paired: true, reachable: true, relay_token: Some(json!({"expires_at": at})), ..seen(cap, Some("x")) };
        let soon = now + 3 * 86_400;
        let s = summary(&row(Some(cap.clone()), soon));
        assert!(s.ends_with(&format!("; relay token valid through {}", day(soon))), "{s}");
        let s = summary(&row(Some(cap.clone()), now - 86_400));
        assert!(s.ends_with(&format!("; relay token expired after {}", day(now - 86_400))), "{s}");
        let s = summary(&row(None, soon));
        assert!(s.starts_with("reachable, no status") && s.contains(&format!("relay token valid through {}", day(soon))), "{s}");
        assert_eq!(relay_token_text(&json!({"id": "t"}), now), None, "no expiry, no text");
        assert!(!summary(&seen(Some(cap), None)).contains("relay token"));
    }

    /// A welcome's `relay_token` comes from the worker: only `{id: string|null, expires_at: i64}` within
    /// a JS Date's range reaches the status (Settings formats it as a date).
    #[test]
    fn a_malformed_relay_token_note_is_dropped() {
        let ok = json!({"id": "tabcdefghijkl", "expires_at": 1_900_000_000});
        assert_eq!(relay_token_of(Some(&ok)), Some(ok.clone()));
        assert_eq!(relay_token_of(Some(&json!({"expires_at": 5}))), Some(json!({"id": null, "expires_at": 5})));
        for bad in [json!({"expires_at": "nope"}), json!({"expires_at": -10_000_000_000_000_i64}), json!({"expires_at": 8_640_000_000_001_i64}), json!({"expires_at": i64::MIN}), json!({"expires_at": i64::MAX}),
                    json!({"expires_at": 1.5}), json!({"id": 7, "expires_at": 5}), json!("x"), json!(null), json!({})] {
            assert_eq!(relay_token_of(Some(&bad)), None, "{bad}");
        }
        assert_eq!(relay_token_of(None), None);
    }

    /// `--expires 2026-11-20` stores the next midnight; the text names the 20th, the day the admin chose.
    #[test]
    fn the_relay_token_text_names_the_last_valid_day() {
        let at = dat_org::day::day_start("2026-11-21").unwrap();
        let v = json!({"expires_at": at});
        assert_eq!(relay_token_text(&v, at - 86_400).as_deref(), Some("relay token valid through 2026-11-20"));
        assert_eq!(relay_token_text(&v, at - 1).as_deref(), Some("relay token valid through 2026-11-20"));
        assert_eq!(relay_token_text(&v, at).as_deref(), Some("relay token expired after 2026-11-20"));
    }

    #[test]
    fn a_paired_row_names_the_workers_release_and_update() {
        let cap = Capacity { version: "checkout-1".into(), ..Default::default() };
        let row = |release: Option<&str>, update: Option<Value>| WorkerStatus { paired: true, release: release.map(String::from), update, ..seen(Some(cap.clone()), None) };
        let s = summary(&row(Some("0.2.0"), Some(json!({"state":"draining","to":"0.3.0","mode":"needed","waiting_for":1}))));
        assert!(s.contains("dat 0.2.0, ") && !s.contains("checkout-1"), "{s}");
        assert!(s.contains("updating to 0.3.0 (waiting for 1 job)"), "{s}");
        let n = |u: Value| summary(&row(Some("0.2.0"), Some(u)));
        assert!(n(json!({"state":"draining","to":"0.3.0","mode":"needed","waiting_for":2})).contains("updating to 0.3.0 (waiting for 2 jobs)"));
        assert!(n(json!({"state":"draining","to":"0.3.0","mode":"optional"})).contains("updating to 0.3.0 (waiting for an idle moment)"));
        assert!(n(json!({"state":"draining","to":"0.3.0","mode":"optional","waiting_for":2})).contains("updating to 0.3.0 (waiting for an idle moment, 2 jobs running)"));
        assert!(n(json!({"state":"fetching","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (downloading)"));
        assert!(n(json!({"state":"fetching","to":"0.3.0","mode":"needed","retrying":true})).contains("updating to 0.3.0 (retrying download)"));
        assert!(n(json!({"state":"building","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (building images)"));
        assert!(n(json!({"state":"building","to":"0.3.0","mode":"needed","retrying":true})).contains("updating to 0.3.0 (retrying image build)"));
        assert!(n(json!({"state":"applying","to":"0.3.0","mode":"needed"})).contains("updating to 0.3.0 (applying)"));
        let unknown = n(json!({"state":"quantum","to":"0.3.0","mode":"needed"}));
        assert!(unknown.contains("updating to 0.3.0") && !unknown.contains("0.3.0 ("), "{unknown}");
        // A later release's step, as this build serializes it in `welcome.update`.
        let later = n(json!({"state": crate::update::state::Step::Unknown, "to": "0.3.0", "mode": "needed"}));
        assert!(later.contains("updating to 0.3.0") && !later.contains("0.3.0 ("), "{later}");
        // No release (a checkout) keeps the capacity's version.
        assert!(summary(&row(None, None)).contains("dat checkout-1"));
    }

    #[test]
    fn doctor_warns_about_an_unreachable_worker_and_fails_a_broken_one() {
        let r = doctor_rows(&seen(None, Some("no answer within 15 s")));
        assert_eq!((r.len(), r[0]["ok"].clone(), r[0]["warn"].clone()), (1, json!(true), json!(true)), "{r:?}");
        assert!(r[0]["detail"].as_str().unwrap().contains("dat worker check desk"));
        let mut cap = Capacity { version: "0.1.0".into(), docker: Some("29.1.2".into()), ..Default::default() };
        cap.checks = vec![Check::ok("Docker", "29.1.2"), Check::fail("Sysbox", crate::stack::SYSBOX_FIX)];
        cap.repos.insert("calc".into(), Runnable { ok: true, why: String::new() });
        cap.repos.insert("aym".into(), Runnable { ok: false, why: "needs image ssp-app:latest".into() });
        let r = doctor_rows(&seen(Some(cap), None));
        assert_eq!((r[0]["name"].clone(), r[0]["ok"].clone()), (json!("Worker desk"), json!(false)));
        assert!(r[0]["detail"].as_str().unwrap().starts_with("Sysbox: install Sysbox"), "{r:?}");
        assert_eq!((r[1]["name"].clone(), r[1]["warn"].clone()), (json!("Worker desk repos"), json!(true)));
        assert_eq!(r[1]["detail"], "aym: needs image ssp-app:latest; runnable: calc");
    }

    #[test]
    fn a_paired_workers_fixes_name_setup_local_and_its_path() {
        let mut cap = Capacity { version: "0.1.0".into(), ..Default::default() };
        cap.checks = vec![Check::fail("Image dat/agent-base", "stale")];
        let st = WorkerStatus { paired: true, via: Some("relay".into()), stale_images: vec!["dat/agent-base".into()], ..seen(Some(cap), None) };
        let line = summary(&st);
        assert!(line.starts_with("reachable in 4 ms via relay,"), "{line}");
        assert!(line.contains("`dat worker setup --local` on desk") && !line.contains("setup desk"), "{line}");
        let r = doctor_rows(&st);
        let d = r[0]["detail"].as_str().unwrap();
        assert!(d.contains("`dat worker setup --local` there") && !d.contains("setup desk"), "{d}");
        let json = serde_json::to_value(&st).unwrap();
        assert_eq!((json["via"].clone(), json["paired"].clone()), (json!("relay"), json!(true)));
        let ssh = serde_json::to_value(seen(None, Some("x"))).unwrap();
        assert!(ssh.get("via").is_none(), "{ssh}");
    }

    #[test]
    fn worker_text_cannot_forge_rows_or_columns() {
        let mut cap = Capacity::default();
        cap.checks = vec![Check::fail("Dock\ner", "bad\tcol\nFIX  fake")];
        cap.repos.insert("a\nb".into(), Runnable { ok: false, why: "x\ty\nz".into() });
        cap.boxes.mine = vec![MyBox { key: "K\n1".into(), repo: "r\tr".into(), memory: GB, running: true }];
        let st = seen(Some(cap), None);
        for r in doctor_rows(&st) {
            for k in ["name", "detail"] {
                assert!(!r[k].as_str().unwrap().contains(['\n', '\t']), "{r:?}");
            }
        }
        let l = ls_lines(&st);
        assert_eq!(l[0], "desk\tK 1\tr r\t1.0 GiB\t-\trunning");
        assert!(!seen(None, Some("a\nb\tc")).error.is_none());
        assert_eq!(ls_lines(&seen(None, Some("a\nb\tc"))), ["desk: unreachable: a b c"]);
    }

    #[test]
    fn stack_ls_lists_only_this_laptops_boxes_on_a_worker() {
        let mut cap = Capacity::default();
        cap.boxes = BoxLoad { budget: 16 * GB, used: 6 * GB, max: 2, running: 2,
            mine: vec![MyBox { key: "K-1".into(), repo: "aym".into(), memory: 6 * GB, running: true }] };
        assert_eq!(ls_lines(&seen(Some(cap), None)), [
            "desk\tK-1\taym\t6.0 GiB\t-\trunning".to_string(),
            "desk: budget 16.0 GiB, used 6.0 GiB, boxes 2/2 (1 this laptop's)".to_string(),
        ]);
        assert_eq!(ls_lines(&seen(None, Some("down"))), ["desk: unreachable: down"]);
    }

    fn facts() -> Facts {
        Facts {
            docker: Some("29.1.2".into()), sysbox: true, mount_ok: Some(true), git: true, setsid: true, tmux: Some("tmux 3.4".into()),
            tags: ["dat/agent-base:latest", "dat/agent-playwright:latest", "dat/proxy:latest", "dat/mcp:latest", "dat/box:latest", "dat/egress:latest", "ssp-app:latest", "node:20"]
                .map(String::from).into(),
            ..Default::default()
        }
    }

    fn needs(stack: Option<StackNeeds>) -> RepoNeeds {
        RepoNeeds { name: "r".into(), image: Some("node:20".into()), stack }
    }

    fn st(memory: u64, open: bool, plain: &[&str]) -> Option<StackNeeds> {
        Some(StackNeeds { memory, open, plain: plain.iter().map(|s| s.to_string()).collect() })
    }

    #[test]
    fn images_get_latest_unless_tagged() {
        assert_eq!(tagged("dat/box"), "dat/box:latest");
        assert_eq!(tagged("node:20"), "node:20");
        assert_eq!(tagged("localhost:5000/x"), "localhost:5000/x:latest");
        assert_eq!(tagged("x@sha256:ab"), "x@sha256:ab");
    }

    #[test]
    fn a_repo_runs_where_its_images_and_box_needs_are() {
        let agents = vec!["dat/agent-base".to_string()];
        let why = |n: RepoNeeds, f: Facts| runnable(&n, &agents, &f, 8 * GB).why;
        assert!(runnable(&needs(None), &agents, &facts(), 8 * GB).ok);
        assert!(runnable(&needs(st(4 * GB, true, &["ssp-app"])), &agents, &facts(), 8 * GB).ok);
        assert!(why(needs(None), Facts { docker: None, ..facts() }).contains("Docker"));
        assert!(why(needs(None), Facts { tags: Default::default(), ..facts() }).contains("dat/agent-base:latest"));
        assert!(why(needs(st(4 * GB, false, &[])), Facts { sysbox: false, ..facts() }).contains("Sysbox"));
        assert!(why(needs(st(GB, false, &[])), Facts { mount_ok: Some(false), ..facts() }).contains("nosuid"));
        assert!(why(needs(st(16 * GB, false, &[])), facts()).contains("budget"));
        assert!(why(needs(st(GB, false, &["ssp-rabbit"])), facts()).contains("ssp-rabbit:latest"));
        let mut no_egress = facts();
        no_egress.tags.remove("dat/egress:latest");
        assert!(runnable(&needs(st(GB, false, &[])), &agents, &no_egress, 8 * GB).ok, "proxy boxes need no egress image");
        assert!(why(needs(st(GB, true, &[])), no_egress).contains("dat/egress"));
    }

    #[test]
    fn other_laptops_boxes_are_only_counted() {
        let b = |key: &str, memory: u64, running: bool| BoxInfo {
            key: key.into(), root: String::new(), repo: "r".into(), memory, volume: "v".into(), proxy_key: String::new(), managed: true, running,
        };
        let f = Facts { boxes: vec![b("MINE-1", 2 * GB, true), b("THEIRS-1", 4 * GB, true), b("MINE-2", GB, false)], ..facts() };
        let owners = vec![("MINE-1".to_string(), "me".to_string()), ("MINE-2".into(), "me".into()), ("THEIRS-1".into(), "them".into())];
        let c = capacity(&f, &StatusArgs::default(), &Limits { budget: 16 * GB, max: 3 }, Jobs::default(), 0, &owners, "me", Path::new("/w/data/worktrees"));
        assert_eq!((c.boxes.running, c.boxes.used, c.boxes.max, c.boxes.budget), (2, 6 * GB, 3, 16 * GB));
        assert_eq!(c.boxes.mine.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(), ["MINE-1", "MINE-2"]);
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("THEIRS") && !text.contains("them"), "{text}");
        assert_eq!((c.version.as_str(), c.protocol), (crate::worker::version(), crate::worker::proto::VERSION));
    }

    #[test]
    fn checks_print_the_exact_fix() {
        let wt = Path::new("/home/u/w/data/worktrees");
        let find = |f: Facts, name: &str| checks(&f, wt).into_iter().find(|c| c.name == name).unwrap();
        assert!(checks(&facts(), wt).iter().all(|c| c.ok), "{:?}", checks(&facts(), wt));
        let d = find(Facts { docker: None, docker_denied: true, ..facts() }, "Docker");
        assert!(!d.ok && d.detail.contains("sudo usermod -aG docker $USER"), "{}", d.detail);
        assert!(find(Facts { docker: Some("27.5.1".into()), ..facts() }, "Docker").detail.contains("28 or newer"));
        let m = find(Facts { mount_ok: Some(false), ..facts() }, "Worktrees mount");
        assert!(m.detail.contains("sudo mount --bind -o nosuid,nodev /home/u/w/data/worktrees") && m.detail.contains("/etc/fstab"), "{}", m.detail);
        assert!(find(Facts { sysbox: false, ..facts() }, "Sysbox").detail.contains("sysbox-runc"));
        assert!(!find(Facts { git: false, ..facts() }, "Git").ok);
        let t = find(Facts { tmux: None, ..facts() }, "tmux");
        assert!(t.ok && t.warn && t.detail.starts_with("missing → jobs not attachable"), "{t:?}");
        assert!(find(Facts { mount_ok: None, ..facts() }, "Worktrees mount").detail.contains("findmnt failed or timed out"));
        let late = Facts { sysbox: false, tags: Default::default(), timed_out: ["docker info", "docker images", "docker ps"].into(), ..facts() };
        assert!(find(late.clone(), "Sysbox").detail.contains("timed out"));
        assert!(find(late.clone(), "Image dat/box").detail.contains("timed out"));
        assert!(!find(late.clone(), "Boxes").ok);
        assert!(runnable(&needs(None), &[], &late, GB).why.contains("timed out"));
        assert!(!find(Facts { tags: Default::default(), ..facts() }, "Image dat/box").ok);
    }

    fn fake_docker(dir: &Path, script: &str) -> String {
        let p = dir.join("docker");
        crate::worker::testing::write_script(&p, &format!("#!/bin/sh\n[ \"$1\" = noop ] && exit 0\n{script}"));
        p.display().to_string()
    }

    #[tokio::test]
    async fn facts_come_from_docker_and_keep_only_this_roots_boxes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("w");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let docker = fake_docker(&bin, &format!(r#"case "$1" in
  version) echo 29.1.2 ;;
  info) echo '{{"runc":{{}},"sysbox-runc":{{}}}}' ;;
  images) printf 'dat/box:latest\ndat/proxy:latest\n<none>:<none>\nnode:20\n' ;;
  image) printf 'abc123\nnot a digest\n' ;;
  ps) printf 'K1\tr\t1024\tv\t\ttrue\trunning\t\t{root}\nK2\tr\t2048\tv\t\ttrue\trunning\t\t/elsewhere\n' ;;
esac
"#, root = root.display()));
        let f = gather(Some(&docker), &root).await;
        assert_eq!(f.docker.as_deref(), Some("29.1.2"));
        assert!(f.sysbox);
        assert_eq!(f.tags, ["dat/box:latest", "dat/proxy:latest", "node:20"].map(String::from).into());
        assert_eq!(f.setup_labels, [("dat/box".to_string(), "abc123".to_string()), ("dat/proxy".into(), String::new())].into());
        assert_eq!(f.boxes.iter().map(|b| b.key.as_str()).collect::<Vec<_>>(), ["K1"]);
    }

    #[tokio::test]
    async fn a_hung_or_denied_docker_is_bounded_and_unquoted() {
        let tmp = tempfile::tempdir().unwrap();
        let docker = fake_docker(tmp.path(), "exec sleep 30\n");
        let t = std::time::Instant::now();
        let f = gather(Some(&docker), &tmp.path().join("w")).await;
        assert!(f.docker.is_none() && !f.docker_denied);
        assert!(t.elapsed() < PROBE_LIMIT + Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(f.timed_out.contains("docker version"), "{:?}", f.timed_out);
        let d = checks(&f, Path::new("/w")).into_iter().find(|c| c.name == "Docker").unwrap();
        assert!(d.detail.contains("timed out"), "{}", d.detail);
        assert!(runnable(&needs(None), &[], &f, GB).why.contains("in time"));
        let docker = fake_docker(tmp.path(), "echo 'Got permission denied while trying to connect to unix:///secret/path' >&2; exit 1\n");
        let f = gather(Some(&docker), &tmp.path().join("w")).await;
        assert!(f.docker.is_none() && f.docker_denied);
        let c = capacity(&f, &StatusArgs::default(), &Limits { budget: GB, max: 1 }, Jobs::default(), 0, &[], "me", Path::new("/w"));
        assert!(!serde_json::to_string(&c).unwrap().contains("secret"));
    }

    #[test]
    fn status_questions_are_bounded() {
        let check = |v: serde_json::Value| check_args(&serde_json::from_value(v).unwrap());
        let a: StatusArgs = serde_json::from_value(json!({"id": 7})).unwrap();
        assert_eq!((a.id, serde_json::from_value::<StatusArgs>(json!({})).unwrap().id), (7, 0), "a missing id is 0");
        let c = capacity(&facts(), &a, &Limits { budget: GB, max: 1 }, Jobs::default(), 0, &[], "me", Path::new("/w"));
        assert_eq!((c.id, c.error.as_str()), (7, ""));
        assert!(!serde_json::to_string(&c).unwrap().contains("\"error\""), "no error field on an answer");
        assert!(check(json!({"agent_images": ["dat/agent-base"], "repos": [
            {"name": "calc", "image": "node:20", "stack": {"memory": 1, "open": false, "plain": ["ssp-app"]}}]})).is_ok());
        assert!(check(json!({"repos": [{"name": "a/b"}]})).is_err());
        assert!(check(json!({"repos": [{"name": "x", "image": "-oops"}]})).is_err());
        assert!(check(json!({"agent_images": ["a b"]})).is_err());
        assert!(check(json!({"repos": [{"name": "x", "stack": {"memory": 1, "open": false, "plain": ["ssp-app:dev"]}}]})).is_err());
        assert!(check(json!({"repos": [{"name": "x"}, {"name": "x"}]})).is_err());
        let many: Vec<serde_json::Value> = (0..65).map(|i| json!({"name": format!("r{i}")})).collect();
        assert!(check(json!({"repos": many})).is_err());
        assert!(serde_json::from_value::<StatusArgs>(json!({"repos": [], "paths": ["/etc"]})).is_err(), "unknown fields are refused");
    }

    #[tokio::test]
    async fn an_outdated_worker_is_reachable_and_says_update() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(),
            "workers:\n  old: {root: /tmp/o, command: [sh, -c, 'read l; echo \"{\\\"ok\\\":{\\\"version\\\":99,\\\"worker\\\":\\\"old\\\"}}\"; sleep 5']}\n", "{}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let all = status_all(tmp.path(), &p, &[], Duration::from_secs(3)).await;
        assert!(all[0].reachable, "{:?}", all[0]);
        assert!(all[0].error.as_deref().unwrap().starts_with("update dat on old"), "{:?}", all[0]);
        assert!(summary(&all[0]).starts_with("reachable, no status: update dat on old"), "{}", summary(&all[0]));
    }

    #[test]
    fn status_json_hides_the_ask_id() {
        let s = WorkerStatus { name: "w".into(), capacity: Some(Capacity { id: 7, version: "1".into(), ..Default::default() }), ..Default::default() };
        let v = serde_json::to_value(&s).unwrap();
        assert!(v["capacity"].get("id").is_none() && v["capacity"]["version"] == "1", "{v}");
    }

    #[tokio::test]
    async fn one_dead_worker_does_not_stall_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(),
            "workers:\n  hangs: {root: /tmp/h, command: [sleep, '30']}\n  dies: {root: /tmp/d, command: ['false']}\n", "{}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let started = std::time::Instant::now();
        let all = status_all(tmp.path(), &p, &[], Duration::from_secs(1)).await;
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert_eq!(all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["dies", "hangs"]);
        assert!(all.iter().all(|s| !s.reachable && s.capacity.is_none()));
        assert!(all[1].error.as_deref().unwrap().contains("no answer within 1 s"), "{:?}", all[1]);
        assert!(summary(&all[0]).starts_with("unreachable: "), "{}", summary(&all[0]));
    }

    #[test]
    fn setup_host_repos_stay_on_the_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n",
            "calc: {vcs: local, source: /x}\nweb: {vcs: local, source: /y, commands: {setup_host: npm ci --ignore-scripts}}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let (args, own) = laptop_needs(tmp.path(), &p);
        assert_eq!(args.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["calc"]);
        assert_eq!(args.agent_images, ["dat/agent-base"], "no config/agents.yaml: the default image");
        assert!(!own["web"].ok && own["web"].why.contains("setup_host"));
    }

    #[test]
    fn repos_a_worker_cannot_take_are_judged_on_the_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        let many: Vec<String> = (0..=MAX_PLAIN).map(|i| format!("p{i}")).collect();
        crate::profile::test_bundle(tmp.path(), "{}\n", &format!(
            "calc: {{vcs: local, source: /x}}\n\
             reg: {{vcs: local, source: /y, stack: {{dockerfile: Dockerfile, preload_images: [redis, 'registry.local:5000/team/redis']}}}}\n\
             many: {{vcs: local, source: /z, stack: {{dockerfile: Dockerfile, preload_images: [{}]}}}}\n\
             odd: {{vcs: local, source: /o, image: 'node 20'}}\n", many.join(", ")));
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let (args, own) = laptop_needs(tmp.path(), &p);
        assert_eq!(args.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["calc"]);
        check_args(&args).expect("the worker takes the rest of the question");
        assert!(!own["reg"].ok && own["reg"].why.contains("registry.local:5000/team/redis"), "{:?}", own["reg"]);
        assert!(!own["many"].ok && own["many"].why.contains("33 plain preload images"), "{:?}", own["many"]);
        assert!(!own["odd"].ok && own["odd"].why.contains("node 20"), "{:?}", own["odd"]);
    }
}
