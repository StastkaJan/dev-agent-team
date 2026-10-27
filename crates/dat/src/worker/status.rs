//! Worker status (spec §7.3, §9): what `dat worker status | check | setup`, `dat doctor` and
//! `dat stack ls` learn from a worker. Plan 3 places runs with the same answer. The daemon
//! answers `{"status": StatusArgs}` with `{"capacity": Capacity}`, and nothing goes to its op
//! store. It reveals dat's version, Docker and Sysbox presence, the box budget, running boxes
//! and jobs (the asking laptop's boxes by key, other laptops' as counts), which of the asked
//! repositories can run, and doctor checks. It holds no path outside the worker root, and no
//! raw Docker error text.

use crate::stack::{BoxInfo, Limits};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

/// Images `dat worker setup` builds on a worker.
pub const SETUP_IMAGES: &[&str] = &["dat/box", "dat/egress", "dat/proxy", "dat/agent-base"];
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
const PROBE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {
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
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Runnable {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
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
    #[allow(dead_code)] // the laptop's checks (`dat worker check`) warn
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
}

/// `image` with `:latest` unless it names a tag or digest.
pub fn tagged(image: &str) -> String {
    let last = image.rsplit('/').next().unwrap_or(image);
    if image.contains('@') || last.contains(':') { image.to_string() } else { format!("{image}:latest") }
}

pub fn check_args(a: &StatusArgs) -> Result<()> {
    ensure!(a.repos.len() <= MAX_REPOS && a.agent_images.len() <= MAX_AGENT_IMAGES,
        "at most {MAX_REPOS} repositories and {MAX_AGENT_IMAGES} agent images");
    let image = |i: &str| -> Result<()> {
        ensure!(!i.is_empty() && i.len() <= 256 && !i.starts_with('-') && !i.chars().any(|c| c.is_whitespace() || c.is_control()),
            "{i:?} is not an image name");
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

async fn output(prog: &str, args: &[&str]) -> Option<Output> {
    let mut c = tokio::process::Command::new(prog);
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    tokio::time::timeout(PROBE_LIMIT, c.output()).await.ok()?.ok()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The facts behind a status answer. `docker` is `None` in in-process tests: they must not
/// touch the host's Docker. Every call is bounded by `PROBE_LIMIT`, and independent ones run
/// together, so a hung Docker costs a status answer at most three limits.
pub async fn gather(docker: Option<&str>, root: &Path) -> Facts {
    let ran = |o: &Option<Output>| o.as_ref().is_some_and(|o| o.status.success());
    let wt = root.join("data/worktrees");
    let made = std::fs::create_dir_all(&wt).is_ok();
    let wt_arg = wt.to_string_lossy().into_owned();
    let version = async {
        match docker {
            Some(d) => output(d, &["version", "--format", "{{.Server.Version}}"]).await,
            None => None,
        }
    };
    let (git, setsid, mount, version) = tokio::join!(
        output("git", &["--version"]),
        output("setsid", &["--version"]),
        async { if made { output("findmnt", &["-n", "-o", "OPTIONS", "-T", &wt_arg]).await } else { None } },
        version,
    );
    let mut f = Facts {
        git: ran(&git),
        setsid: ran(&setsid),
        mount_ok: mount.filter(|o| o.status.success()).map(|o| crate::stack::mount_flags_ok(&stdout(&o))),
        ..Default::default()
    };
    let Some(d) = docker else { return f };
    match version {
        Some(o) if o.status.success() => f.docker = Some(stdout(&o)).filter(|v| !v.is_empty() && v.len() <= 64),
        // Only whether it says "permission denied": Docker's own text never leaves the worker.
        Some(o) => f.docker_denied = String::from_utf8_lossy(&o.stderr).to_lowercase().contains("permission denied"),
        None => {}
    }
    if f.docker.is_none() {
        return f;
    }
    let (info, images, ps) = tokio::join!(
        output(d, &["info", "--format", "{{json .Runtimes}}"]),
        output(d, &["images", "--format", "{{.Repository}}:{{.Tag}}"]),
        output(d, &["ps", "-a", "--filter", "label=dat.box", "--format", crate::stack::PS_FORMAT]),
    );
    let ok = |o: Option<Output>| o.filter(|o| o.status.success());
    if let Some(o) = ok(info) {
        f.sysbox = stdout(&o).contains("sysbox-runc");
    }
    if let Some(o) = ok(images) {
        f.tags = stdout(&o).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty() && !l.contains("<none>")).collect();
    }
    if let Some(o) = ok(ps) {
        f.boxes = crate::stack::parse_ps(&String::from_utf8_lossy(&o.stdout)).into_iter()
            .filter(|b| crate::runner::root_match_columns(root, &b.root) == crate::runner::RootMatch::Ours)
            .collect();
    }
    // One inspect for every setup image present: a line each, in order.
    let present: Vec<&str> = SETUP_IMAGES.iter().copied().filter(|i| f.tags.contains(&tagged(i))).collect();
    if !present.is_empty() {
        let mut a = vec!["image", "inspect", "-f", "{{index .Config.Labels \"dat.setup\"}}"];
        a.extend(&present);
        let out = ok(output(d, &a).await).map(|o| stdout(&o)).unwrap_or_default();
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
        return no("Docker isn't running for the worker's user".into());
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
    let mut out = vec![match (&f.docker, f.docker_denied) {
        (Some(v), _) if crate::runner::docker_supported(v) => Check::ok("Docker", v.clone()),
        (Some(v), _) => Check::fail("Docker", format!("Docker {} or newer is needed (this daemon reports {v:?}); upgrade Docker", crate::runner::MIN_DOCKER)),
        (None, true) => Check::fail("Docker", "this user can't use Docker: `sudo usermod -aG docker $USER`, then log in again"),
        (None, false) => Check::fail("Docker", "install Docker and start it: `sudo systemctl enable --now docker`"),
    }];
    out.push(if f.sysbox { Check::ok("Sysbox", "runtime registered") } else { Check::fail("Sysbox", crate::stack::SYSBOX_FIX) });
    out.push(if f.git { Check::ok("Git", "installed") } else { Check::fail("Git", "install git") });
    out.push(if f.setsid { Check::ok("setsid", "installed") } else { Check::fail("setsid", "install util-linux, whose setsid starts the daemon") });
    let dir = worktrees.display().to_string();
    out.push(match f.mount_ok {
        Some(true) => Check::ok("Worktrees mount", "nosuid,nodev"),
        Some(false) => Check::fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &dir)),
        None => Check::fail("Worktrees mount", format!("couldn't check the mount of {dir}: install util-linux (findmnt)")),
    });
    for img in SETUP_IMAGES {
        let name = format!("Image {img}");
        out.push(if f.tags.contains(&tagged(img)) { Check::ok(&name, "present") }
            else { Check::fail(&name, "missing: run `dat worker setup <name>` on the laptop") });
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
        version: env!("CARGO_PKG_VERSION").into(),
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
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GB: u64 = 1 << 30;

    fn facts() -> Facts {
        Facts {
            docker: Some("29.1.2".into()), sysbox: true, mount_ok: Some(true), git: true, setsid: true,
            tags: ["dat/agent-base:latest", "dat/proxy:latest", "dat/box:latest", "dat/egress:latest", "ssp-app:latest", "node:20"]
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
        assert_eq!((c.version.as_str(), c.protocol), (env!("CARGO_PKG_VERSION"), crate::worker::proto::VERSION));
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
        assert!(t.elapsed() < PROBE_LIMIT * 2, "{:?}", t.elapsed());
        let docker = fake_docker(tmp.path(), "echo 'Got permission denied while trying to connect to unix:///secret/path' >&2; exit 1\n");
        let f = gather(Some(&docker), &tmp.path().join("w")).await;
        assert!(f.docker.is_none() && f.docker_denied);
        let c = capacity(&f, &StatusArgs::default(), &Limits { budget: GB, max: 1 }, Jobs::default(), 0, &[], "me", Path::new("/w"));
        assert!(!serde_json::to_string(&c).unwrap().contains("secret"));
    }

    #[test]
    fn status_questions_are_bounded() {
        let check = |v: serde_json::Value| check_args(&serde_json::from_value(v).unwrap());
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
}
