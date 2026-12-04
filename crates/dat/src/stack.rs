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

pub struct Limits {
    pub budget: u64,
    pub max: usize,
}

pub(crate) fn mem_total(meminfo: &str) -> Option<u64> {
    let kb: u64 = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb * 1024)
}

pub fn limits(b: &crate::profile::Boxes) -> anyhow::Result<Limits> {
    let budget = match &b.memory_budget {
        Some(s) => crate::profile::parse_bytes(s)?,
        None => mem_total(&std::fs::read_to_string("/proc/meminfo").unwrap_or_default()).unwrap_or(8 << 30) / 2,
    };
    Ok(Limits { budget, max: b.max })
}

pub enum Admit {
    /// Cache volume this box leases.
    Volume(String),
    /// Why it has to wait.
    Wait(String),
    /// Why it can never be admitted on this worker.
    Never(String),
}

pub fn gib(b: u64) -> String {
    format!("{:.1} GiB", b as f64 / (1u64 << 30) as f64)
}

pub fn admit(boxes: &[BoxInfo], repo_name: &str, stack: &Stack, memory: u64, l: &Limits) -> Admit {
    if l.max == 0 || stack.max_boxes == 0 {
        return Admit::Never(format!("boxes.max is {} and {repo_name}'s stack.max_boxes is {}; both must be at least 1", l.max, stack.max_boxes));
    }
    if memory > l.budget {
        return Admit::Never(format!("{repo_name} needs {} but the box memory budget is {}; {}", gib(memory), gib(l.budget), BUDGET_FIX));
    }
    let held = |bs: Vec<&BoxInfo>| {
        let keys: Vec<String> = bs.iter().map(|b| if b.managed { b.key.clone() } else { format!("{} (unmanaged)", b.key) }).collect();
        format!("; held by {}. Unmanaged boxes from `dat stack gate` stay until `dat stack down <key>`", keys.join(", "))
    };
    if boxes.len() >= l.max {
        return Admit::Wait(format!("{} of {} boxes running{}", boxes.len(), l.max, held(boxes.iter().collect())));
    }
    let used: u64 = boxes.iter().map(|b| b.memory).sum();
    if used + memory > l.budget {
        return Admit::Wait(format!("box memory budget: {} in use + {} needed > {}{}", gib(used), gib(memory), gib(l.budget), held(boxes.iter().collect())));
    }
    let mine = || boxes.iter().filter(|b| b.repo == repo_name).collect::<Vec<_>>();
    if mine().len() >= stack.max_boxes {
        return Admit::Wait(format!("{repo_name}: max_boxes {} reached{}", stack.max_boxes, held(mine())));
    }
    let volumes: Vec<String> = (0..stack.max_boxes).map(|n| cache_volume(repo_name, n)).collect();
    match volumes.iter().find(|v| !boxes.iter().any(|b| &b.volume == *v)) {
        Some(v) => Admit::Volume(v.clone()),
        None => Admit::Wait(format!("{repo_name}: all cache volumes leased{}", held(boxes.iter().filter(|b| volumes.contains(&b.volume)).collect()))),
    }
}

/// `dat stack ls`'s machine column for a box on this Docker: this root's (or unlabelled) is
/// `local`; another root's (a worker daemon sharing this Docker) is `other-root`.
pub fn machine(root: &Path, b: &BoxInfo) -> &'static str {
    match crate::runner::root_match_columns(root, &b.root) {
        crate::runner::RootMatch::Theirs => "other-root",
        _ => "local",
    }
}

/// One `dat stack ls` row.
pub fn ls_line(machine: &str, b: &BoxInfo) -> String {
    format!("{machine}\t{}\t{}\t{}\t{}\t{}{}", b.key, b.repo, gib(b.memory), b.volume, if b.running { "running" } else { "stopped" },
        if b.managed { String::new() } else { format!("\t(manual: `dat stack down {}`)", b.key) })
}

/// The machine's box budget, for `dat stack ls`.
pub fn budget_line(boxes: &[BoxInfo], l: &Limits) -> String {
    let used: u64 = boxes.iter().map(|b| b.memory).sum();
    format!("budget {}, used {}, boxes {}/{}", gib(l.budget), gib(used), boxes.len(), l.max)
}

pub const BUDGET_FIX: &str = "set boxes.memory_budget in config/local/<profile>/profile.yaml or lower stack.memory";

pub struct BoxSpec<'a> {
    pub key: &'a str,
    pub repo_name: &'a str,
    /// Every checkout's `stack.memory` and `stack.cpus`, summed (`box_resources`).
    pub memory: u64,
    pub cpus: f64,
    /// [0] the primary, then each peer (spec §6.1).
    pub checkouts: &'a [Checkout],
    pub volume: &'a str,
    /// `proxy` mode: the box's dat-proxy username (its allowlist). `None` in `open` mode.
    pub proxy_key: Option<&'a str>,
    /// data/boxes/<key>: override.yml and (proxy mode) docker-config.json, mounted at /dat.
    pub box_dir: &'a Path,
    /// Per checkout (same order as `checkouts`): (source file, path relative to its worktree).
    pub files: &'a [Vec<(PathBuf, String)>],
    /// Created by `serve` (reaped automatically) rather than `dat stack gate`.
    pub managed: bool,
    /// The host daemon's storage driver. The inner dockerd uses the same image store, so a
    /// preloaded image keeps its ID (classic overlay2 IDs are config digests, containerd's
    /// are manifest digests).
    pub storage_driver: Option<&'a str>,
}

/// One repository checkout in a run's box (spec §6.1): [0] the primary, then each peer.
#[derive(Debug, Clone)]
pub struct Checkout {
    pub repo: String,
    pub wt: PathBuf,
    /// Where the worktree is mounted in the box: `/work`, or `/peers/<repo>`.
    pub mount: String,
    /// compose project name; `None` for the primary.
    pub project: Option<String>,
    pub stack: Stack,
}

/// Where peer `repo`'s worktree is mounted in the box.
pub fn peer_mount(repo: &str) -> String {
    format!("/peers/{repo}")
}

impl Checkout {
    pub fn primary(repo: &str, wt: &Path, stack: &Stack) -> Checkout {
        Checkout { repo: repo.into(), wt: wt.into(), mount: "/work".into(), project: None, stack: stack.clone() }
    }

    pub fn peer(repo: &str, wt: &Path, stack: &Stack) -> Checkout {
        Checkout { repo: repo.into(), wt: wt.into(), mount: peer_mount(repo), project: Some(repo.into()), stack: stack.clone() }
    }

    pub fn is_primary(&self) -> bool {
        self.project.is_none()
    }

    /// The compose override's file name under /dat.
    pub fn override_file(&self) -> String {
        if self.is_primary() { "override.yml".into() } else { format!("override-{}.yml", self.repo) }
    }

    pub fn override_path(&self) -> String {
        format!("/dat/{}", self.override_file())
    }

    /// Where this checkout's `stack.cache` dirs live in the box.
    pub fn cache_root(&self) -> String {
        if self.is_primary() { CACHE_DIR.into() } else { format!("{CACHE_DIR}/{}", self.repo) }
    }
}

/// `docker run` arguments for a box. Pure, so the access rules are testable.
pub fn box_run_args(s: &BoxSpec) -> Vec<String> {
    debug_assert!(!s.checkouts.is_empty() && s.files.len() <= s.checkouts.len());
    let mut a: Vec<String> = vec![
        "run".into(), "-d".into(), "--name".into(), box_name(s.key), "--runtime=sysbox-runc".into(),
        "--network".into(), box_network(s.key),
        "--label".into(), format!("dat.box={}", s.key),
        "--label".into(), format!("dat.repo={}", s.repo_name),
        "--label".into(), format!("dat.memory={}", s.memory),
        "--label".into(), format!("dat.boxcache={}", s.volume),
        "--label".into(), format!("dat.managed={}", s.managed),
        "--memory".into(), s.memory.to_string(),
        "--cpus".into(), s.cpus.to_string(),
        "--pids-limit".into(), "8192".into(),
    ];
    // data/boxes/<key> is under the root: an agent start freezes only its own root's boxes.
    a.extend(crate::runner::root_labels(s.box_dir.ancestors().nth(3).unwrap_or(s.box_dir)));
    if let Some(key) = s.proxy_key {
        a.extend(["--label".into(), format!("dat.proxykey={key}")]);
        for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
            a.extend(["-e".into(), format!("{var}={}", proxy_url(key))]);
        }
        a.extend(["-e".into(), format!("NO_PROXY={}", no_proxy(&[]))]);
    }
    // The primary's worktree, the cache volume and the primary's files, then each peer's.
    for (i, c) in s.checkouts.iter().enumerate() {
        a.extend(["-v".into(), format!("{}:{}", c.wt.display(), c.mount)]);
        if i == 0 {
            a.extend(["-v".into(), format!("{}:/var/lib/docker", s.volume)]);
        }
        for (src, rel) in s.files.get(i).into_iter().flatten() {
            a.extend(["-v".into(), format!("{}:{}/{rel}:ro", src.display(), c.mount)]);
        }
    }
    a.extend(["-v".into(), format!("{}:/dat:ro", s.box_dir.display())]);
    a.extend(["--entrypoint".into(), "dockerd".into(), BOX_IMAGE.into(), "--host=unix:///var/run/docker.sock".into()]);
    if let Some(d) = s.storage_driver {
        a.push(format!("--storage-driver={d}"));
    }
    a
}

fn compose_in_box(key: &str, c: &Checkout, compose: &str) -> Vec<String> {
    let mut a: Vec<String> = ["exec", "-w", &c.mount, &box_name(key), "docker", "compose"].map(String::from).to_vec();
    if let Some(p) = &c.project { a.extend(["-p".into(), p.clone()]); }
    a.extend(["-f".into(), compose.into(), "-f".into(), c.override_path()]);
    a
}

/// The shell form of `compose_in_box`, for commands run through `in_box`. `global`: options
/// before `-f` (`--progress plain`), `sub`: the subcommand and its arguments.
pub(crate) fn compose_sh(c: &Checkout, compose: &str, global: &str, with_override: bool, sub: &str) -> String {
    let mut s = String::from("docker compose");
    if let Some(p) = &c.project { s += &format!(" -p {}", sh_quote(p)); }
    if !global.is_empty() { s += &format!(" {global}"); }
    s += &format!(" -f {}", sh_quote(compose));
    if with_override { s += &format!(" -f {}", c.override_path()); }
    format!("{s} {sub}")
}

/// A peer refresh's compose commands in its mount (spec §6.5): stop, then (after the sweep and
/// the host checkout) build and recreate; source is bind-mounted, so plain `up -d` would keep
/// the old containers.
fn refresh_steps(c: &Checkout, compose: &str) -> [String; 3] {
    [
        compose_sh(c, compose, "", true, "stop"),
        compose_sh(c, compose, "--progress plain", true, "build"),
        compose_sh(c, compose, "", true, "up -d --force-recreate"),
    ]
}

/// Every container of a peer's project, with its state and exit code (spec §8).
fn peer_ps(c: &Checkout, compose: &str) -> String {
    compose_sh(c, compose, "", true, "ps -a --format json")
}

/// The JSON of a `compose ps` run whose stderr came along (compose prints warnings there).
fn ps_listing(out: &str) -> String {
    out.lines().map(str::trim).filter(|l| l.starts_with('{') || l.starts_with('[')).collect::<Vec<_>>().join("\n")
}

/// `docker exec` arguments that run one gate command in the stack. `gate` marks its processes
/// (compose: `DAT_GATE=<gate>` in the environment, which children inherit; Dockerfile: the
/// inner container's name) so a timed-out gate can be killed (`kill_args`).
/// `service`: another compose service (no stack `user`/`workdir`); `None`: the stack's own.
pub fn exec_args(key: &str, c: &Checkout, cmd: &str, gate: &str, service: Option<&str>, workdir: Option<&str>) -> Vec<String> {
    let stack = &c.stack;
    let mut a: Vec<String> = vec!["exec".into(), "-w".into(), c.mount.clone(), box_name(key)];
    if let Some(compose) = &stack.compose {
        a = compose_in_box(key, c, compose);
        // Called from a folder in the checkout (P11): compose runs there, so its file goes by its full path.
        if let Some(w) = workdir.filter(|w| *w != c.mount) {
            a[2] = w.into();
            let f = a.iter().position(|x| x == "-f").unwrap() + 1;
            a[f] = Path::new(&c.mount).join(compose).display().to_string();
        }
        a.extend(["exec".into(), "-T".into(), "-e".into(), format!("DAT_GATE={gate}")]);
        if service.is_none() {
            if let Some(u) = &stack.user { a.extend(["-u".into(), u.clone()]); }
            if let Some(w) = &stack.workdir { a.extend(["-w".into(), w.clone()]); }
        }
        a.push(service.map(String::from).or_else(|| stack.service.clone()).unwrap_or_default());
    } else {
        // The box's own network, like in-box builds (the inner default bridge has no DNS for dat-proxy).
        a.extend(["docker", "run", "--rm", "--name", &gate_container(gate), "--network", "host", "-v"].map(String::from));
        a.push(format!("{m}:{m}", m = c.mount));
        a.push("-w".into());
        a.push(stack.workdir.clone().unwrap_or_else(|| c.mount.clone()));
        if let Some(u) = &stack.user { a.extend(["-u".into(), u.clone()]); }
        a.push(DOCKERFILE_TAG.into());
    }
    a.extend(["sh".into(), "-c".into(), cmd.into()]);
    a
}

fn gate_container(gate: &str) -> String {
    format!("dat-gate-{gate}")
}

/// Kills every process in the service whose environment has `DAT_GATE=<gate>`; exits non-zero
/// if it can't tell (no `tr`) or one survives, so the caller falls back to a restart. Only sh,
/// tr, grep and kill: works in busybox and debian images. Two passes catch late forks.
fn kill_script(gate: &str) -> String {
    kill_marked(&format!("DAT_GATE={gate}"))
}

/// `kill_script` for every process with an environment line matching `line` (a `grep -x` regex).
fn kill_marked(line: &str) -> String {
    let marked = format!("tr '\\0' '\\n' < \"$p/environ\" 2>/dev/null | grep -qx '{line}'");
    format!("command -v tr >/dev/null || exit 1; for pass in 1 2; do for p in /proc/[0-9]*; do \
        [ \"${{p#/proc/}}\" = \"$$\" ] && continue; {marked} && kill -9 \"${{p#/proc/}}\" 2>/dev/null; done; done; \
        sleep 1; for p in /proc/[0-9]*; do [ -d \"$p\" ] || continue; {marked} && exit 1; done; exit 0")
}

/// Run in a box as `sh -c LEFTOVER_GATES sh <kill_marked script>`: removes every inner
/// `dat-gate-*` container (Dockerfile stacks), then kills every gate process (any `DAT_GATE=`)
/// in each running inner container (compose stacks). Exits non-zero unless all of it worked.
/// Needs no knowledge of the box's stack: a dead daemon's state says nothing about its gates.
const LEFTOVER_GATES: &str = "fail=0; gates=$(docker ps -aq --filter name=^dat-gate-) || fail=1; \
    [ -z \"$gates\" ] || docker rm -f $gates >/dev/null || fail=1; \
    cs=$(docker ps -q) || fail=1; \
    for c in $cs; do docker exec -u 0 \"$c\" sh -c \"$1\" || fail=1; done; exit $fail";

/// `docker exec` arguments that stop every gate still running in box `key`.
fn leftover_gates_args(key: &str) -> Vec<String> {
    vec!["exec".into(), box_name(key), "sh".into(), "-c".into(), LEFTOVER_GATES.into(), "sh".into(), kill_marked("DAT_GATE=.*")]
}

/// Stops the gate work a killed dat left running in this root's box `key`: once it is dead,
/// nothing enforces those gates' timeouts, and the redo would run its gates beside them (and
/// reset the worktree under them). When that can't be confirmed (docker failed or hung, a
/// container without `sh` or `tr`), `ready` goes, so the next gate tears the box down and
/// rebuilds it, which stops everything in it. Sync; the docker call is bounded by `limit`.
/// Returns whether the gates were stopped.
pub fn stop_leftover_gates_with(docker: &str, root: &Path, key: &str, limit: Duration) -> bool {
    if !valid_key(key) {
        return false;
    }
    let args = leftover_gates_args(key);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let stopped = crate::runner::docker_output_sync(docker, &args, limit).is_some_and(|(st, _)| st.success());
    if !stopped {
        eprintln!("{}: could not confirm that no gate of the previous dat still runs; it is rebuilt before its next gate", box_name(key));
        let _ = std::fs::remove_file(box_dir(root, key).join("ready"));
    }
    stopped
}

/// `stop_leftover_gates_with` for each running box of this root (`root_match` says ours; with
/// `unlabelled`, boxes without root labels count too). Another root's boxes are never touched.
pub fn stop_all_leftover_gates_with(docker: &str, root: &Path, unlabelled: bool, limit: Duration) {
    let format = format!("{{{{.Names}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
    let ps = ["ps", "--filter", "label=dat.box", "--filter", "status=running", "--format", &format];
    let Some((_, out)) = crate::runner::docker_output_sync(docker, &ps, crate::runner::FREEZE.call).filter(|(st, _)| st.success()) else {
        // Can't tell which boxes run: every box of this root is rebuilt before its next gate.
        eprintln!("docker ps of boxes failed; every box is rebuilt before its next gate");
        for d in std::fs::read_dir(root.join("data/boxes")).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(d.path().join("ready"));
        }
        return;
    };
    for line in out.lines() {
        let (name, cols) = line.split_once('\t').unwrap_or((line, ""));
        let ours = match crate::runner::root_match_columns(root, cols) {
            crate::runner::RootMatch::Ours => true,
            crate::runner::RootMatch::Theirs => false,
            crate::runner::RootMatch::Unlabelled => unlabelled,
        };
        if let Some(key) = name.strip_prefix("dat-box-").filter(|k| ours && valid_key(k)) {
            stop_leftover_gates_with(docker, root, key, limit);
        }
    }
}

/// `docker exec` arguments that stop a timed-out gate's processes in the box.
pub fn kill_args(key: &str, c: &Checkout, gate: &str) -> Vec<String> {
    match &c.stack.compose {
        Some(compose) => {
            let mut a = compose_in_box(key, c, compose);
            a.extend(["exec", "-T", "-u", "0"].map(String::from));
            a.extend([c.stack.service.clone().unwrap_or_default(), "sh".into(), "-c".into(), kill_script(gate)]);
            a
        }
        None => vec!["exec".into(), box_name(key), "docker".into(), "rm".into(), "-f".into(), gate_container(gate)],
    }
}

/// Fallback when `kill_args` fails for a compose stack: restart the gate's service.
pub fn restart_args(key: &str, c: &Checkout) -> Option<Vec<String>> {
    let mut a = compose_in_box(key, c, c.stack.compose.as_deref()?);
    a.extend(["restart".into(), c.stack.service.clone().unwrap_or_default()]);
    Some(a)
}

/// `proxy` boxes: dat-proxy with the box's key as username.
pub fn proxy_url(key: &str) -> String {
    format!("http://{key}:x@{}:3128", crate::runner::PROXY)
}

/// `localhost`, loopback and the compose services: in-stack HTTP must not go to the proxy.
pub fn no_proxy(services: &[String]) -> String {
    ["localhost", "127.0.0.1"].into_iter().map(String::from).chain(services.iter().cloned()).collect::<Vec<_>>().join(",")
}

const CACHE_DIR: &str = "/var/lib/docker/dat-cache";

/// dat-owned compose override; the project's compose file stays as the agent left it.
/// `built`: services with a `build:` section. Their RUN steps run on the inner default bridge
/// (compose's bake refuses `network: host`), which has no DNS for `dat-proxy`: in `proxy` mode
/// they get `proxy_ip`, dat-proxy's address as the box resolves it, as a host entry. `proxy`
/// mode also keeps in-stack HTTP off the proxy (`NO_PROXY`). `cache`: `stack.cache`, bind
/// mounts from /var/lib/docker/dat-cache (the box cache volume; RESET_SCRIPT prunes only
/// Docker volumes, so these dirs outlive the run).
pub fn override_yaml(services: &[String], built: &[String], network: NetworkMode, cache: &BTreeMap<String, Vec<String>>, cache_root: &str,
    no_proxy_names: &[String], proxy_ip: Option<&str>) -> String {
    if services.is_empty() { return "services: {}\n".into(); }
    let env = match network {
        NetworkMode::Proxy => { let np = Value::from(no_proxy(no_proxy_names)).to_string(); format!("    environment: {{NO_PROXY: {np}, no_proxy: {np}}}\n") }
        NetworkMode::Open => String::new(),
    };
    let mut s = String::from("services:\n");
    for svc in services {
        s += &format!("  {svc}:\n    tmpfs: [{}]\n{env}", MASKED.join(", "));
        if let (NetworkMode::Proxy, Some(ip), true) = (network, proxy_ip, built.contains(svc)) {
            s += &format!("    build: {{extra_hosts: [{}]}}\n", Value::from(format!("dat-proxy:{ip}")));
        }
        if let Some(paths) = cache.get(svc) {
            let dir: String = svc.chars().map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '-' }).collect();
            let mounts: Vec<String> = paths.iter().enumerate()
                .map(|(i, p)| Value::from(format!("{cache_root}/{dir}/{i}:{p}")).to_string()).collect();
            s += &format!("    volumes: [{}]\n", mounts.join(", "));
        }
    }
    s
}

/// What `docker compose config --format json` says about one project.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ComposeInfo {
    /// Every service.
    pub services: Vec<String>,
    /// Services with a `build:`.
    pub built: Vec<String>,
    /// The names other containers reach this project's by: services, then each one's
    /// `container_name` and network aliases (spec §6.4: projects reach each other by alias).
    pub names: Vec<String>,
}

/// `out`: `docker compose config --format json` as the box exec returns it, stderr included, so
/// warning lines (an obsolete `version:`) may come before the JSON.
pub fn compose_services(out: &str) -> anyhow::Result<ComposeInfo> {
    let json = out.find("\n{").map_or(out, |i| &out[i + 1..]);
    let v: Value = serde_json::from_str(json).context("compose config is not JSON")?;
    let services = v["services"].as_object().context("compose config has no services")?;
    let built = services.iter().filter(|(_, s)| s.get("build").is_some()).map(|(n, _)| n.clone()).collect();
    let mut names: Vec<String> = services.keys().cloned().collect();
    for s in services.values() {
        let aliases = s["networks"].as_object().into_iter().flat_map(|n| n.values())
            .flat_map(|n| n["aliases"].as_array().into_iter().flatten()).filter_map(Value::as_str);
        for name in s["container_name"].as_str().into_iter().chain(aliases) {
            if !names.iter().any(|n| n == name) { names.push(name.into()); }
        }
    }
    Ok(ComposeInfo { services: services.keys().cloned().collect(), built, names })
}

/// `proxy` boxes: Docker CLI config in the box; inner containers get the proxy, their only way out.
pub fn docker_config(proxy: &str, no_proxy: &str) -> String {
    serde_json::json!({"proxies": {"default": {"httpProxy": proxy, "httpsProxy": proxy, "noProxy": no_proxy}}}).to_string()
}

/// `proxy` boxes: the hosts dat-proxy lets the box reach; with peers, the union of every
/// repo's (spec §6.4), first occurrence kept.
pub fn allowlist(repos: &[&Repo]) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for repo in repos {
        let all = DOCKER_HOSTS.iter().chain(crate::gates::REGISTRIES).map(|h| h.to_string()).chain(repo.egress.iter().cloned());
        for h in all {
            if !hosts.contains(&h) { hosts.push(h); }
        }
    }
    hosts
}

/// data/proxy/allow/<key>
fn allowlist_path(root: &Path, proxy_key: &str) -> PathBuf {
    root.join("data/proxy/allow").join(proxy_key)
}

/// This root's box proxy keys start with this: `box-<root id>-`. Several roots on one Docker
/// share dat-proxy's allowlist dir, and each reaps only its own.
fn own_proxy_prefix(root: &Path) -> Result<String> {
    Ok(format!("{BOX_PROXY_KEY}{}-", crate::runner::root_id(root)?))
}

/// A new box's proxy key (and allowlist file name).
fn new_proxy_key(root: &Path) -> Result<String> {
    Ok(format!("{}{}", own_proxy_prefix(root)?, crate::runner::random_key()?))
}

/// Box allowlist files (names in data/proxy/allow) of this root (`own`: `own_proxy_prefix`)
/// that no box claims any more. `live`: the proxy keys of existing boxes and box dirs. Agent
/// job allowlists, other roots' and untagged (older) box allowlists are never touched.
fn orphan_allowlists(files: &[String], live: &[String], own: &str) -> Vec<String> {
    files.iter().filter(|f| f.starts_with(own) && !live.contains(f)).cloned().collect()
}

/// `dat doctor`: the egress image is needed only if some repo's boxes run `open`.
pub fn needs_egress_image<'a>(repos: impl IntoIterator<Item = &'a Repo>) -> bool {
    repos.into_iter().any(|r| r.stack.as_ref().is_some_and(|s| s.network == NetworkMode::Open))
}

/// `open` boxes: `docker run` arguments for a box's egress container. It starts on Docker's default bridge
/// (its uplink); `box_net_up` then connects it to the box network.
pub fn egress_run_args(root: &Path, key: &str, host_addrs: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["run", "-d", "--name"].map(String::from).to_vec();
    a.push(egress_name(key));
    a.extend(["--label".into(), format!("dat.egress={key}")]);
    a.extend(crate::runner::root_labels(root));
    a.extend(["--network", "bridge", "--read-only", "--cap-drop", "ALL", "--cap-add", "NET_ADMIN", "--cap-add", "NET_RAW",
        "--security-opt", "no-new-privileges", "--sysctl", "net.ipv4.ip_forward=1",
        // No IPv6 through the egress, whatever Docker's and the kernel's defaults are.
        "--sysctl", "net.ipv6.conf.all.forwarding=0", "--sysctl", "net.ipv6.conf.all.disable_ipv6=1", "--memory", "64m", "--pids-limit", "32", "--entrypoint", "sh", EGRESS_IMAGE, "-c"].map(String::from));
    a.push(egress_script(host_addrs));
    a
}

/// Runs in the egress container: forwards and masquerades the box's traffic out of the uplink
/// (the interface with the default route), except to `BLOCKED`, the uplink's own subnet and
/// the host's IPv4 addresses at start (a worker with a public IP). Nothing is accepted for
/// the container itself, and IPv6 is dropped in every direction (`set -e`: no ip6tables, no
/// egress). Prints `ready` once the rules are in.
pub fn egress_script(host_addrs: &[String]) -> String {
    let drops: Vec<String> = BLOCKED.iter().map(|n| n.to_string()).chain(host_addrs.iter().cloned()).collect();
    format!("set -e; ip6tables -P INPUT DROP; ip6tables -P FORWARD DROP; ip6tables -P OUTPUT DROP; up=$(ip route show default | awk '{{print $5; exit}}'); [ -n \"$up\" ]; \
        net=$(ip -4 route show dev \"$up\" scope link | awk '{{print $1; exit}}'); \
        iptables -P INPUT DROP; iptables -P FORWARD DROP; iptables -A INPUT -i lo -j ACCEPT; \
        iptables -A FORWARD -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT; \
        for n in {} $net; do iptables -A FORWARD -d \"$n\" -j DROP; done; \
        iptables -A FORWARD -o \"$up\" -j ACCEPT; iptables -t nat -A POSTROUTING -o \"$up\" -j MASQUERADE; \
        echo ready; exec sleep 2147483647", drops.join(" "))
}

/// Box root's route and resolvers, set after every start: through the egress container.
pub fn route_script(egress_ip: &str) -> String {
    let ns: String = RESOLVERS.iter().map(|r| format!("nameserver {r}\\n")).collect();
    format!("ip route replace default via {egress_ip} && printf '{ns}' > /etc/resolv.conf")
}

/// The host's own IPv4 addresses (`ip -o -4 addr show` output): the egress drops them too.
pub fn host_addrs(ip_addr: &str) -> Vec<String> {
    ip_addr.lines().filter_map(|l| {
        let mut w = l.split_whitespace();
        w.position(|x| x == "inet")?;
        Some(w.next()?.split('/').next()?.to_string())
    }).collect()
}

/// The Docker host's own IPv4 addresses, listed from the daemon's side: a short-lived
/// `dat/egress` container on the host network runs `ip`. dat may run elsewhere (a remote
/// `DOCKER_HOST` or context, or dat itself in a container), and the egress must drop the
/// addresses of the machine its packets leave from. A snapshot: a later DHCP or VPN change
/// reaches a box's egress only when the box next starts.
fn docker_host_addrs() -> Result<Vec<String>> {
    let name = format!("dat-addrs-{}", crate::runner::random_key()?);
    let hint = "listing the Docker host's addresses (`docker run --network host --userns host dat/egress ip -o -4 addr show`)";
    let mut child = std::process::Command::new("docker")
        // `--userns host`: a daemon with `userns-remap` refuses host networking without it.
        .args(["run", "--rm", "--name", &name, "--network", "host", "--userns", "host", "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--read-only", "--memory", "32m", "--pids-limit", "8", "--entrypoint", "ip", EGRESS_IMAGE, "-o", "-4", "addr", "show"])
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .spawn().context(hint)?;
    let deadline = Instant::now() + ADDRS_TIMEOUT;
    while child.try_wait()?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let _ = docker(&["rm", "-f", &name]);
            anyhow::bail!("{hint}: timed out after {} s", ADDRS_TIMEOUT.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output()?;
    anyhow::ensure!(out.status.success(), "{hint}: {}", String::from_utf8_lossy(&out.stderr).trim());
    required_addrs(&String::from_utf8_lossy(&out.stdout)).context(hint)
}

const ADDRS_TIMEOUT: Duration = Duration::from_secs(60);
/// How long this process reuses the Docker host's address list: boxes starting together (under
/// `.admit.lock`) run one lister, not one each.
const ADDRS_TTL: Duration = Duration::from_secs(60);

/// `docker_host_addrs`, reused for `ADDRS_TTL`.
fn docker_host_addrs_cached() -> Result<Vec<String>> {
    static CACHE: std::sync::Mutex<Option<(Instant, Vec<String>)>> = std::sync::Mutex::new(None);
    cached_addrs(&CACHE, ADDRS_TTL, docker_host_addrs)
}

/// A fresh list in `cache`, or a new one from `list`. Only a non-empty list is kept: an error or
/// an empty list fails this start, and the next one lists again.
fn cached_addrs(cache: &std::sync::Mutex<Option<(Instant, Vec<String>)>>, ttl: Duration,
    list: impl FnOnce() -> Result<Vec<String>>) -> Result<Vec<String>> {
    let mut c = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, addrs)) = c.as_ref() {
        if at.elapsed() < ttl {
            return Ok(addrs.clone());
        }
    }
    let addrs = list()?;
    anyhow::ensure!(!addrs.is_empty(), "the Docker host has no IPv4 address listed; refusing to start an egress that drops none of them");
    *c = Some((Instant::now(), addrs.clone()));
    Ok(addrs)
}

/// `host_addrs`, failing closed: every host has at least 127.0.0.1, so an empty list means
/// output we can't parse, and the egress would drop none of the host's addresses.
fn required_addrs(ip_addr: &str) -> Result<Vec<String>> {
    let addrs = host_addrs(ip_addr);
    anyhow::ensure!(!addrs.is_empty(),
        "no IPv4 address in `ip -o -4 addr show` output ({} bytes); refusing to start an egress that drops none of the host's addresses", ip_addr.len());
    Ok(addrs)
}

#[derive(Debug, PartialEq)]
pub enum ImageSource {
    /// Image ID in the worker's image store, preloaded into the box.
    Host(String),
    /// Branch changed the context: build it inside the box.
    Build { context: String, build_args: BTreeMap<String, String> },
    /// Worker: no image of the base commit's context yet; build it on the host from the
    /// worker's bare repo (spec §6.2).
    HostBuild { context: String, build_args: BTreeMap<String, String> },
}

/// `labelled`: host image with `dat.context=<tree hash>` (the branch's HEAD here, the base
/// commit's on a worker); `latest`: host `<image>:latest`; `changed`: the run's branch changed
/// the context compared with its base; `on_worker`: the box is on a LAN worker (spec §6.2).
pub fn resolve_source(entry: &PreloadImage, labelled: Option<String>, latest: Option<String>, changed: bool, on_worker: bool) -> anyhow::Result<ImageSource> {
    let missing = || match (entry, on_worker) {
        (PreloadImage::Plain(_), true) => anyhow::anyhow!("image {} is not on this worker, and a plain `preload_images` entry has no context \
            to build it from: give it a `context`, or build it on the worker by hand", entry.image()),
        _ => anyhow::anyhow!("image {} is not on this worker; build it as the project's README says (see `dat stack images`)", entry.image()),
    };
    match entry {
        PreloadImage::Plain(_) => latest.map(ImageSource::Host).ok_or_else(missing),
        PreloadImage::Built { context, build_args, .. } => {
            let in_box = || ImageSource::Build { context: context.clone(), build_args: build_args.clone() };
            match (labelled, changed, on_worker) {
                (_, true, true) => Ok(in_box()),
                (Some(id), _, _) => Ok(ImageSource::Host(id)),
                (None, false, true) => Ok(ImageSource::HostBuild { context: context.clone(), build_args: build_args.clone() }),
                (None, false, false) => latest.map(ImageSource::Host).ok_or_else(missing),
                (None, true, false) => Ok(in_box()),
            }
        }
    }
}

pub fn mount_flags_ok(options: &str) -> bool {
    let o: Vec<&str> = options.split(',').collect();
    o.contains(&"nosuid") && o.contains(&"nodev")
}

pub const MOUNT_FIX: &str = "box repos need the worktrees folder on a nosuid,nodev mount (box root writes files as host root): \
    sudo mount --bind -o nosuid,nodev <dir> <dir>, and add `<dir> <dir> none bind,nosuid,nodev 0 0` to /etc/fstab";

pub const SYSBOX_FIX: &str = "install Sysbox (https://github.com/nestybox/sysbox); on Fedora use the static binaries from the Ubuntu .deb and register `sysbox-runc` in /etc/docker/daemon.json";

pub fn mount_ok(dir: &Path) -> anyhow::Result<bool> {
    let out = std::process::Command::new("findmnt").args(["-n", "-o", "OPTIONS", "-T"]).arg(dir).output()?;
    anyhow::ensure!(out.status.success(), "findmnt {} failed", dir.display());
    Ok(mount_flags_ok(String::from_utf8_lossy(&out.stdout).trim()))
}

const MAX_FILES_PER_PATTERN: usize = 50;

/// `files:` patterns → (file in the source checkout, path in the worktree): each match a
/// regular file inside the checkout that the checkout ignores, at most 50 per pattern. The
/// source's half of the rules; `check_branch_ignores` is the run's branch's half.
fn resolve_patterns(source: &Path, patterns: &[String]) -> anyhow::Result<Vec<(PathBuf, String)>> {
    if patterns.is_empty() {
        return Ok(vec![]);
    }
    anyhow::ensure!(source.join(".git").exists(), "`files:` needs a working checkout as `source` ({})", source.display());
    let inside = source.canonicalize().with_context(|| source.display().to_string())?;
    let mut out: Vec<(PathBuf, String)> = Vec::new();
    for pat in patterns {
        anyhow::ensure!(!pat.starts_with(':'), "files: {pat:?} is a magic git pathspec; list file paths or globs");
        let ls = crate::git::git_cmd(source)?
            .args(["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--", pat]).output()?;
        anyhow::ensure!(ls.status.success(), "git ls-files {pat} in {}", source.display());
        let rels: Vec<String> = String::from_utf8(ls.stdout)?.split('\0').filter(|s| !s.is_empty()).map(String::from).collect();
        // Patterns are pathspecs: a directory matches every ignored file below it.
        anyhow::ensure!(rels.len() <= MAX_FILES_PER_PATTERN, "files: {pat} matched {} files; list files, not directories", rels.len());
        if rels.is_empty() {
            let tracked = crate::git::git_cmd(source)?.args(["ls-files", "--", pat]).output()?;
            anyhow::ensure!(tracked.stdout.is_empty(),
                "files: {pat:?} is tracked by git, so every worktree already has it; remove it from `files:`");
            anyhow::bail!("files: {pat:?} matched nothing ignored in {}", source.display());
        }
        for rel in rels {
            let src = source.join(&rel);
            let meta = std::fs::symlink_metadata(&src).with_context(|| src.display().to_string())?;
            anyhow::ensure!(meta.is_file(), "files: {rel:?} must be a regular file");
            inside_checkout(&inside, &src, &rel)?;
            if !out.iter().any(|(_, r)| r == &rel) { out.push((src, rel)); }
        }
    }
    Ok(out)
}

/// A symlinked directory on the way would leave the checkout (`inside`, canonical). Git never
/// lists a path through one today; this holds even if it did.
fn inside_checkout(inside: &Path, src: &Path, rel: &str) -> anyhow::Result<()> {
    let real = src.canonicalize().with_context(|| src.display().to_string())?;
    anyhow::ensure!(real.starts_with(inside), "files: {rel:?} resolves outside {}", inside.display());
    Ok(())
}

/// Each worktree path must still be ignored in the run's branch: a mounted file is never committed.
/// Blocking, and bounded: a fifo rule file is removed first (git would block on it), and git is
/// killed after `guard::GIT_LIMIT`.
pub fn check_branch_ignores(wt: &Path, rels: &[String]) -> anyhow::Result<()> {
    if rels.is_empty() { return Ok(()); }
    crate::boxshell::guard::remove_special_rule_files(wt, rels, false, &Default::default())?;
    for rel in rels {
        let mut cmd = crate::git::git_cmd(wt)?;
        cmd.args(["check-ignore", "-q", "--", rel]);
        let ignored = crate::boxshell::guard::output_within(cmd, crate::boxshell::guard::GIT_LIMIT).context("git check-ignore")?;
        ignore_verdict(ignored.status.code(), &String::from_utf8_lossy(&ignored.stderr), rel)?;
    }
    Ok(())
}

/// The stack's `files:` as (file to mount, path in the worktree): patterns from the source
/// checkout, then each `{path, from}` entry's own `from` file (absolute, private), which
/// replaces any checkout copy of that path.
pub fn resolve_source_files(source: &Path, stack: &Stack) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let patterns: Vec<String> = stack.files.iter().filter_map(|f| match f {
        crate::profile::FileEntry::Pattern(p) => Some(p.clone()),
        _ => None,
    }).collect();
    let mut out = resolve_patterns(source, &patterns)?;
    for (path, from) in stack.mapped() {
        anyhow::ensure!(from.is_absolute(), "files: {path:?} `from` {} must be an absolute path (is HOME set?)", from.display());
        crate::profile::check_from_file(&from)?;
        out.retain(|(_, r)| r != &path);
        out.push((from, path));
    }
    Ok(out)
}

/// Both halves on one machine: the source checkout's files, still ignored in the worktree.
pub fn resolve_files(source: &Path, wt: &Path, stack: &Stack) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let files = resolve_source_files(source, stack)?;
    check_branch_ignores(wt, &files.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;
    Ok(files)
}

/// `git check-ignore -q` exit code: 0 ignored, 1 not ignored, anything else (128: not a
/// repository, bad path) is a real error, not "not ignored".
fn ignore_verdict(code: Option<i32>, stderr: &str, rel: &str) -> anyhow::Result<()> {
    match code {
        Some(0) => Ok(()),
        Some(1) => anyhow::bail!("files: {rel:?} is not ignored in the run's branch; it would be committed"),
        _ => anyhow::bail!("git check-ignore failed for {rel:?}: {}", stderr.trim()),
    }
}

/// `docker inspect -f` template for the source of the mount at `mount`.
fn mount_source_format(mount: &str) -> String {
    format!("{{{{range .Mounts}}}}{{{{if eq .Destination \"{mount}\"}}}}{{{{.Source}}}}{{{{end}}}}{{{{end}}}}")
}

/// `docker run` arguments for the teardown fixer: a throwaway box that sweeps a worktree the host can't.
fn fixer_args(key: &str, wt: &str, uid: u32, gid: u32) -> Vec<String> {
    ["run", "--rm", "--name"].map(String::from).into_iter()
        .chain([format!("dat-fix-{key}")])
        .chain(["--runtime=sysbox-runc", "--network", "none", "-v"].map(String::from))
        .chain([format!("{wt}:/work")])
        .chain(["--entrypoint", "sh", BOX_IMAGE, "-c"].map(String::from))
        .chain([sweep_script(uid, gid, &["/work"])]).collect()
}

/// Run in the box as box root: worktree files back to the host user, no setuid/setgid.
/// `-xdev` skips the read-only `files:` mounts.
pub fn sweep_script(uid: u32, gid: u32, roots: &[&str]) -> String {
    let r = roots.join(" ");
    format!("find {r} -xdev ! -user {uid} -exec chown -h {uid}:{gid} {{}} + ; find {r} -xdev -perm /6000 -exec chmod u-s,g-s {{}} + ; true")
}

/// Prints the first file not owned by the host user; empty = clean.
pub fn owner_check_script(uid: u32, roots: &[&str]) -> String {
    let r = roots.join(" ");
    format!("find {r} -xdev ! -user {uid} -print -quit")
}

/// Prints the first setuid/setgid file; empty = clean.
pub fn setuid_check(roots: &[&str]) -> String {
    format!("find {} -xdev -perm /6000 -print -quit", roots.join(" "))
}

/// Inner daemon back to images only: no containers, volumes or networks from a previous run.
/// Chained with `&&` so the first failing step becomes the exit status.
pub const RESET_SCRIPT: &str = "c=$(docker ps -aq) && { [ -z \"$c\" ] || docker rm -f $c >/dev/null; } && docker volume prune -af >/dev/null && docker network prune -f >/dev/null";

/// `proxy` boxes: Docker writes `ndots:0` into the box's resolv.conf; inner containers inherit
/// it, and an inner resolver with ndots set never forwards single-label names, so `dat-proxy`
/// would not resolve there. Rewritten in place: it is a bind mount.
pub const RESOLV_FIX: &str = "r=$(sed 's/ ndots:0//' /etc/resolv.conf) && printf '%s\\n' \"$r\" > /etc/resolv.conf";

/// `proxy` boxes: dat-proxy's address on the box's network, for in-box builds (their RUN steps
/// run on the inner default bridge, which can't resolve `dat-proxy`).
fn proxy_address(key: &str) -> Result<String> {
    let format = format!("{{{{(index .NetworkSettings.Networks \"{}\").IPAddress}}}}", box_network(key));
    let out = docker(&["inspect", "-f", &format, crate::runner::PROXY])?;
    let ip = String::from_utf8_lossy(&out.stdout).trim().to_string();
    anyhow::ensure!(out.status.success() && ip.parse::<std::net::IpAddr>().is_ok(),
        "{} has no address on {}: {}", crate::runner::PROXY, box_network(key), String::from_utf8_lossy(&out.stderr).trim());
    Ok(ip)
}

/// `proxy` boxes: the Docker CLI config dat wrote to /dat, installed for box root.
const COPY_CONFIG: &str = "mkdir -p /root/.docker && cp /dat/docker-config.json /root/.docker/config.json";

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

const EXEC_TIMEOUT: Duration = Duration::from_secs(3600);
/// How long a box waits for capacity, and how often it looks again. Short in unit tests, so
/// a box test never waits hours on someone else's box.
const WAIT_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 * 3600 });
const WAIT_POLL: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 15 });

fn docker(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

async fn docker_async(args: &[String], timeout: Duration) -> Result<(bool, String)> {
    let (status, text) = docker_timed(args, timeout).await?;
    Ok(match status {
        Some(ok) => (ok, text),
        None => (false, with_timeout_note(&text, &format!("timed out after {} s", timeout.as_secs()))),
    })
}

/// Output so far, then the timeout note on its own line.
fn with_timeout_note(text: &str, note: &str) -> String {
    if text.is_empty() || text.ends_with('\n') { format!("{text}{note}") } else { format!("{text}\n{note}") }
}

/// (exit ok, stdout and stderr as they arrived); the status is `None` on timeout, and the text
/// is then what the command printed so far. Only the `docker` client is killed on timeout;
/// what it started keeps running.
async fn docker_timed(args: &[String], timeout: Duration) -> Result<(Option<bool>, String)> {
    use std::sync::{Arc, Mutex};
    fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: Option<R>, buf: Arc<Mutex<Vec<u8>>>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let Some(mut r) = r else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = r.read(&mut chunk).await {
                buf.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    }
    let mut child = tokio::process::Command::new("docker").args(args).kill_on_drop(true)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (mut out, mut err) = (pump(child.stdout.take(), buf.clone()), pump(child.stderr.take(), buf.clone()));
    let done = tokio::time::timeout(timeout, async {
        let status = child.wait().await;
        let _ = (&mut out).await;
        let _ = (&mut err).await;
        status
    }).await;
    let status = match done {
        Ok(status) => Some(status?.success()),
        Err(_) => {
            let _ = child.start_kill();
            out.abort();
            err.abort();
            None
        }
    };
    let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    Ok((status, text))
}

/// Stops a timed-out gate inside the box: by marker, else (compose) by restarting its service.
/// Docker's diagnostics are scrubbed (`scrub`): compose quotes the agent's compose file.
async fn kill_gate(root: &Path, key: &str, c: &Checkout, gate: &str) -> String {
    let (ok, out) = docker_async(&kill_args(key, c, gate), Duration::from_secs(60)).await.unwrap_or_else(|e| (false, format!("{e:#}")));
    if ok { return "its processes were killed".into(); }
    let out = scrub(root, key, out.trim());
    let Some(restart) = restart_args(key, c) else { return format!("removing its container failed: {out}") };
    eprintln!("gate {gate} in {}: kill by marker failed ({out}); restarting the service", box_name(key));
    match docker_async(&restart, Duration::from_secs(300)).await {
        Ok((true, _)) => "its service was restarted".into(),
        Ok((false, o)) => format!("restarting its service failed: {}", scrub(root, key, o.trim())),
        Err(e) => format!("restarting its service failed: {}", scrub(root, key, &format!("{e:#}"))),
    }
}

/// `text` (docker or compose diagnostics about box `key`) without the values of the files the
/// box mounted, read from the box dir, not from the worktree or the compose file the agent may
/// have changed. When those can't be read, nothing of `text` is shown.
pub fn scrub(root: &Path, key: &str, text: &str) -> String {
    match mounted_secrets(root, key) {
        Ok(s) => crate::redact::redact(text, &s),
        Err(e) => format!("[diagnostic withheld: {e:#}]"),
    }
}

/// `names` with box `key`'s mounted values redacted; `None` (withhold them) when its mounted
/// files can't be read.
pub fn scrub_names(root: &Path, key: &str, names: &[String]) -> Option<Vec<String>> {
    let s = mounted_secrets(root, key).ok()?;
    Some(names.iter().map(|n| crate::redact::redact(n, &s)).collect())
}

/// How to get a box whose mounted files can't be read for redaction going again.
fn down_hint(key: &str) -> String {
    format!("fix the file or run `dat stack down {key}`, and the next box mounts today's `files:`")
}

/// `data/boxes/<key>/mounted.json`: the files box `key` mounted at its start (on a worker, its
/// copies in `files/`), for redaction that doesn't depend on today's `files:` resolving.
fn mounted_list(root: &Path, key: &str) -> PathBuf {
    box_dir(root, key).join("mounted.json")
}

/// Secret values of the files box `key` mounted: `mounted.json`, and the worker copies of a box
/// made before that file existed. No box dir: none.
fn mounted_secrets(root: &Path, key: &str) -> Result<Vec<String>> {
    crate::redact::secrets(&mounted_files(root, key)?).with_context(|| down_hint(key))
}

/// What box `key` mounted. No box dir: nothing. A box dir without `mounted.json` (a box made
/// before it existed) is an error, unless it has its worker copies: nothing says what it mounted.
fn mounted_files(root: &Path, key: &str) -> Result<Vec<(PathBuf, String)>> {
    if !valid_key(key) { return Ok(vec![]); }
    let dir = box_dir(root, key);
    let copies: Vec<(PathBuf, String)> = std::fs::read_dir(dir.join("files")).into_iter().flatten().flatten().map(|e| (e.path(), String::new())).collect();
    let mut files: Vec<(PathBuf, String)> = match std::fs::read(mounted_list(root, key)) {
        Ok(b) => serde_json::from_slice::<Vec<PathBuf>>(&b).context("mounted.json")?.into_iter().map(|p| (p, String::new())).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(!dir.join("state.json").exists() || dir.join("files").exists(),
                "box {key} has no list of the files it mounted (made by an older dat): `dat stack down {key}` rebuilds it");
            vec![]
        }
        Err(e) => return Err(e).context("mounted.json"),
    };
    files.extend(copies);
    Ok(files)
}

/// `docker exec <box> sh -c <script>` as box root, in /work.
async fn in_box(key: &str, script: &str, timeout: Duration) -> Result<(bool, String)> {
    in_box_at(key, "/work", &[], script, timeout).await
}

/// `docker exec` arguments for `sh -c <script>` in `dir`, with `env` set.
fn in_box_args(key: &str, dir: &str, env: &[(String, String)], script: &str) -> Vec<String> {
    let mut a = vec!["exec".to_string()];
    for (k, v) in env { a.extend(["-e".into(), format!("{k}={v}")]); }
    a.extend(["-w".into(), dir.into(), box_name(key), "sh".into(), "-c".into(), script.into()]);
    a
}

/// `in_box` in another directory, with environment.
async fn in_box_at(key: &str, dir: &str, env: &[(String, String)], script: &str, timeout: Duration) -> Result<(bool, String)> {
    docker_async(&in_box_args(key, dir, env, script), timeout).await
}

pub fn list() -> Result<Vec<BoxInfo>> {
    let out = docker(&["ps", "-a", "--filter", "label=dat.box", "--format", PS_FORMAT])?;
    anyhow::ensure!(out.status.success(), "docker ps: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

fn ids() -> Result<(u32, u32)> {
    let id = |f: &str| -> Result<u32> { Ok(String::from_utf8(std::process::Command::new("id").arg(f).output()?.stdout)?.trim().parse()?) };
    Ok((id("-u")?, id("-g")?))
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

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

/// A box's way out of its network (`box_net_up`).
enum Uplink {
    /// `proxy`: dat-proxy at this URL (with the box's key).
    Proxy(String),
    /// `open`: the egress container at this address, the box's default route.
    Egress(String),
}

impl Uplink {
    fn network(&self) -> NetworkMode {
        match self { Uplink::Proxy(_) => NetworkMode::Proxy, Uplink::Egress(_) => NetworkMode::Open }
    }
}

/// `dat-box-<key>`, internal with an isolated gateway (no host address on the bridge), with
/// the box's uplink on it: dat-proxy when the box has a proxy key, else its egress container.
/// Both reused if they exist; the proxy is reconnected, as `ensure_network` may have
/// recreated it.
/// `docker network create` of the box network, labelled with the box, its mode and the root
/// (`reap` on another root leaves it alone).
fn box_net_args(root: &Path, key: &str, mode: &str) -> Vec<String> {
    let mut labels = vec![format!("dat.box={key}"), format!("dat.network={mode}")];
    labels.extend(crate::runner::root_labels(root).into_iter().filter(|a| a != "--label"));
    crate::runner::internal_network_args(&box_network(key), &labels)
}

fn box_net_up(root: &Path, key: &str, proxy_key: Option<&str>) -> Result<Uplink> {
    let net = box_network(key);
    if !docker(&["network", "inspect", &net])?.status.success() {
        crate::runner::require_isolated_gateways()?;
        let mode = if proxy_key.is_some() { "proxy" } else { "open" };
        let args = box_net_args(root, key, mode);
        let out = docker(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        anyhow::ensure!(out.status.success() || stderr(&out).contains("already exists"), "network create {net}: {}", stderr(&out));
    }
    match proxy_key {
        Some(k) => {
            crate::runner::ensure_network(root)?;
            let out = docker(&["network", "connect", &net, crate::runner::PROXY])?;
            anyhow::ensure!(out.status.success() || stderr(&out).contains("already exists"), "connect {} to {net}: {}", crate::runner::PROXY, stderr(&out));
            Ok(Uplink::Proxy(proxy_url(k)))
        }
        None => Ok(Uplink::Egress(egress_up(root, key, &net)?)),
    }
}

/// The box's egress container, started if it isn't running and connected to `net`; returns
/// its address there.
fn egress_up(root: &Path, key: &str, net: &str) -> Result<String> {
    let eg = egress_name(key);
    let running = docker(&["inspect", "-f", "{{.State.Running}}", &eg])?;
    if String::from_utf8_lossy(&running.stdout).trim() != "true" {
        let _ = docker(&["rm", "-f", &eg]);
        let args = egress_run_args(root, key, &docker_host_addrs_cached()?);
        let out = docker(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        anyhow::ensure!(out.status.success(), "egress start {eg}: {}", stderr(&out));
        let ready = (0..40).any(|_| {
            let logs = docker(&["logs", &eg]).map(|o| String::from_utf8_lossy(&o.stdout).contains("ready")).unwrap_or(false);
            logs || { std::thread::sleep(Duration::from_millis(250)); false }
        });
        anyhow::ensure!(ready, "egress {eg} did not set up its rules: {}", String::from_utf8_lossy(&docker(&["logs", &eg])?.stderr).trim());
    }
    let out = docker(&["network", "connect", net, &eg])?;
    anyhow::ensure!(out.status.success() || stderr(&out).contains("already exists"), "connect {eg} to {net}: {}", stderr(&out));
    let ip = docker(&["inspect", "-f", &format!("{{{{(index .NetworkSettings.Networks \"{net}\").IPAddress}}}}"), &eg])?;
    let ip = String::from_utf8_lossy(&ip.stdout).trim().to_string();
    anyhow::ensure!(!ip.is_empty(), "{eg} has no address on {net}");
    Ok(ip)
}

/// Default route and resolvers in the box, through its egress container.
async fn route_box(key: &str, egress_ip: &str) -> Result<()> {
    let (ok, out) = in_box(key, &route_script(egress_ip), Duration::from_secs(30)).await?;
    anyhow::ensure!(ok, "route via egress in {}: {}", box_name(key), out.trim());
    Ok(())
}

/// Removes the box network and whichever uplink the box had (either mode, either version).
fn box_net_down(key: &str) -> Result<()> {
    let net = box_network(key);
    // Best effort: `network rm` below fails (active endpoints) if the proxy is still on it.
    let _ = docker(&["network", "disconnect", "-f", &net, crate::runner::PROXY]);
    let out = docker(&["rm", "-f", &egress_name(key)])?;
    anyhow::ensure!(out.status.success() || not_found(&stderr(&out), &egress_name(key)), "rm {}: {}", egress_name(key), stderr(&out));
    let out = docker(&["network", "rm", &net])?;
    anyhow::ensure!(out.status.success() || not_found(&stderr(&out), &net), "network rm {net}: {}", stderr(&out));
    Ok(())
}

/// Box setup failure. `Gate`: may be the branch's doing, so the agent gets it as gate `box`.
/// `Infra`: the worker's problem; escalates.
enum SetupErr {
    Gate(anyhow::Error),
    Infra(anyhow::Error),
}

/// Every failure point of box setup. Whether the branch can cause it decides `SetupErr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Dockerd, DockerConfig, ResolvConf, Reset, PreloadHost, PreloadLoad, PreloadTag, PreloadBuild, WorkerBuild, Prune,
    InBoxBuild, ComposeConfig, ComposeBuild, Prepare, ComposeUp, FinalSweep,
}

impl Step {
    fn label(self) -> &'static str {
        match self {
            Step::Dockerd => "inner dockerd", Step::DockerConfig => "docker config", Step::ResolvConf => "resolv.conf",
            Step::Reset => "reset inner daemon", Step::PreloadHost => "preload host", Step::PreloadLoad => "load",
            Step::PreloadTag => "tag", Step::PreloadBuild => "build", Step::WorkerBuild => "worker build", Step::Prune => "image prune",
            Step::InBoxBuild => "docker build", Step::ComposeConfig => "compose config", Step::ComposeBuild => "compose build",
            Step::Prepare => "prepare", Step::ComposeUp => "compose up", Step::FinalSweep => "final sweep",
        }
    }

    /// Dockerfile, compose file, prepare and a rebuilt preload context come from the branch;
    /// the rest is the worker's doing.
    fn branch_caused(self) -> bool {
        match self {
            Step::InBoxBuild | Step::ComposeConfig | Step::ComposeBuild | Step::Prepare | Step::ComposeUp | Step::PreloadBuild => true,
            Step::Dockerd | Step::DockerConfig | Step::ResolvConf | Step::Reset | Step::PreloadHost | Step::PreloadLoad
            | Step::PreloadTag | Step::WorkerBuild | Step::Prune | Step::FinalSweep => false,
        }
    }

    fn fail(self, e: anyhow::Error) -> SetupErr {
        if self.branch_caused() { SetupErr::Gate(e) } else { SetupErr::Infra(e) }
    }
}

impl From<anyhow::Error> for SetupErr {
    fn from(e: anyhow::Error) -> Self { SetupErr::Infra(e) }
}

impl From<std::io::Error> for SetupErr {
    fn from(e: std::io::Error) -> Self { SetupErr::Infra(e.into()) }
}

/// Sweeps /work back to the host user, then checks. `Ok(Some(path))` is a file the sweep left
/// behind; `Err` means the check itself could not run (host-safety: unverified is not clean).
/// What a sweep of a running box left behind. Setuid/setgid files are fatal. Files a running
/// service re-created as root right after the sweep are not: teardown verifies the worktree
/// from the host once the box is gone.
struct Swept {
    setuid: Option<String>,
    owner: Option<String>,
}

/// The box paths a sweep covers: the worktree of every checkout, the peers' as `state.json`
/// recorded them. An unreadable `state.json` is an error: its peers would go unswept.
fn sweep_roots(root: &Path, key: &str) -> Result<Vec<String>> {
    let peers = read_state(&box_dir(root, key))?.map(|s| s.peers).unwrap_or_default();
    Ok(std::iter::once("/work".to_string()).chain(peers.iter().map(|p| format!("/peers/{}", p.repo))).collect())
}

async fn sweep(root: &Path, key: &str) -> Result<Swept> {
    let (uid, gid) = ids()?;
    let roots = sweep_roots(root, key)?;
    let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
    let check = |script: String| async move {
        let (ok, out) = in_box(key, &script, Duration::from_secs(120)).await?;
        anyhow::ensure!(ok, "sweep check could not run in {}: {}", box_name(key), out.trim());
        let left = out.trim();
        anyhow::Ok((!left.is_empty()).then(|| left.to_string()))
    };
    in_box(key, &sweep_script(uid, gid, &roots), Duration::from_secs(300)).await?;
    let mut owner = check(owner_check_script(uid, &roots)).await?;
    if owner.is_some() {
        tokio::time::sleep(Duration::from_secs(2)).await; // a starting service may still be writing
        in_box(key, &sweep_script(uid, gid, &roots), Duration::from_secs(300)).await?;
        owner = check(owner_check_script(uid, &roots)).await?;
    }
    Ok(Swept { setuid: check(setuid_check(&roots)).await?, owner })
}

/// Runs one gate command in the run's box, creating the box first if needed.
pub async fn exec(t: &Target, name: &str, cmd: &str) -> Result<GateResult> {
    exec_timeout(t, name, cmd, EXEC_TIMEOUT).await
}

async fn exec_timeout(t: &Target, name: &str, cmd: &str, timeout: Duration) -> Result<GateResult> {
    let c = t.target_checkout()?;
    let _lock = lock_key(&t.root, &t.key).await?;
    if let Some(failed) = ensure(t).await? {
        return Ok(failed);
    }
    // A down peer is never the branch's doing: an error that escalates, not a gate result.
    check_peers(t).await?;
    let gate = crate::runner::random_key()?[..12].to_string();
    let (ok, text) = match docker_timed(&exec_args(&t.key, &c, cmd, &gate, None, None), timeout).await? {
        (Some(ok), text) => (ok, text),
        // The tail keeps what the gate printed before it hung; the note goes last.
        (None, text) => (false, with_timeout_note(&text, &format!("timed out after {} s; {}", timeout.as_secs(),
            kill_gate(&t.root, &t.key, &c, &gate).await))),
    };
    settle_sweep(&t.root, &t.key, sweep(&t.root, &t.key).await, &t.sink)?;
    // The gate ran: its verdict stands even when its output can't be scrubbed.
    let found = { let t = t.clone(); tokio::task::spawn_blocking(move || box_secrets(&t)).await? };
    let output = match found {
        Ok(secrets) => finish_output(&text, &secrets),
        Err(e) => format!("[dat] the output is withheld: the mounted `files:` could not be read for redaction ({})",
            scrub(&t.root, &t.key, &format!("{e:#}"))),
    };
    Ok(GateResult { name: name.into(), ok, output })
}

/// Before a gate (spec §8): each peer project's containers. A down service (restarting,
/// exited non-zero, or the stack's own service missing or not running) gets one `up -d`; still
/// down after PEER_SETTLE, or a failed `up -d`, is an error that escalates, "peer <repo>: <service> is down",
/// with why `up -d` failed if it did.
/// Caller holds the key lock; the box is up.
async fn check_peers(t: &Target) -> Result<()> {
    for c in checkouts(t)?.iter().filter(|c| !c.is_primary()) {
        let Some(compose) = &c.stack.compose else { continue };
        let Some(first) = peer_down(t, c, compose).await? else { continue };
        let up = match in_box_at(&t.key, &c.mount, &[], &compose_sh(c, compose, "", true, "up -d"), Duration::from_secs(900)).await {
            Ok((true, _)) => None,
            Ok((false, out)) => Some(scrub(&t.root, &t.key, out.trim())),
            Err(e) => Some(scrub(&t.root, &t.key, &format!("{e:#}"))),
        };
        // `up -d` leaves a service Docker is restarting alone (aym's nginx exits until ch-1
        // resolves): give a restart loop PEER_SETTLE to end before calling it down.
        let mut after = peer_down(t, c, compose).await?;
        let settle = Instant::now();
        while up.is_none() && after.is_some() && settle.elapsed() < PEER_SETTLE {
            tokio::time::sleep(Duration::from_secs(2)).await;
            after = peer_down(t, c, compose).await?;
        }
        recovery_verdict(&c.repo, &first, up, after)?;
    }
    Ok(())
}

const PEER_SETTLE: Duration = Duration::from_secs(60);

/// After one `up -d` for peer `repo`'s down service `first`: still down is an error; a failed
/// `up -d` is one even when the second look finds nothing down (naming `first`), with why.
fn recovery_verdict(repo: &str, first: &str, up: Option<String>, after: Option<String>) -> Result<()> {
    match (after, up) {
        (None, None) => Ok(()),
        (Some(svc), None) => bail!("peer {repo}: {svc} is down"),
        (svc, Some(why)) => bail!("peer {repo}: {} is down (up -d failed: {why})", svc.as_deref().unwrap_or(first)),
    }
}

/// The first down service of peer `c`'s project, if any (`peers::peer_down`).
async fn peer_down(t: &Target, c: &Checkout, compose: &str) -> Result<Option<String>> {
    let failed = |out: &str| anyhow::anyhow!("peer {}: compose ps failed: {}", c.repo, scrub(&t.root, &t.key, out.trim()));
    let (ok, out) = in_box_at(&t.key, &c.mount, &[], &peer_ps(c, compose), Duration::from_secs(60)).await
        .map_err(|e| failed(&format!("{e:#}")))?;
    if !ok { return Err(failed(&out)); }
    let service = c.stack.service.as_deref().context("peer stack without `service`")?;
    crate::peers::peer_down(&ps_listing(&out), service).map_err(|e| failed(&format!("{e:#}: {out}")))
}

/// Which in-box halves of a refresh run (stop and sweep, rebuild and recreate): a running box
/// is always stopped and swept before the host checkout moves (its services write as root);
/// only a `ready` one is rebuilt, since the next `ensure` rebuilds any other.
fn refresh_phases(running: bool, ready: bool) -> (bool, bool) {
    (running, running && ready)
}

/// Moves peer `repo` of run `t` to `sha` (the in-box half of spec §6.5): in a running box its
/// project is stopped and its mount swept back to the host user; then the host checkout moves
/// (forced, untracked files cleaned, ignored ones kept) and `state.json` records the commit;
/// then a `ready` box rebuilds and recreates the project. No running box: only the checkout.
/// Takes the key lock. Failures read "peer <repo>: <step> failed: …", scrubbed.
pub async fn refresh_peer(t: &Target, repo: &str, sha: &str) -> Result<()> {
    let _lock = lock_key(&t.root, &t.key).await?;
    let cs = checkouts(t)?;
    let c = cs.iter().find(|c| !c.is_primary() && c.repo == repo).ok_or_else(|| anyhow::anyhow!("peer {repo}: not part of this run"))?;
    let p = t.peers.iter().find(|p| p.repo_name == repo).context("peer target")?;
    let compose = c.stack.compose.as_deref().context("peer without compose")?;
    let steps = refresh_steps(c, compose);
    let failed = |step: &str, out: &str| anyhow::anyhow!("peer {repo}: {step} failed: {}", scrub(&t.root, &t.key, out.trim()));
    let run = |dir: &str, script: String, step: &'static str, timeout: Duration| {
        let dir = dir.to_string();
        async move {
            match in_box_at(&t.key, &dir, &[], &script, timeout).await {
                Ok((true, _)) => Ok(()),
                Ok((false, out)) => Err(failed(step, &out)),
                Err(e) => Err(failed(step, &format!("{e:#}"))),
            }
        }
    };
    let dir = box_dir(&t.root, &t.key);
    let running = box_running(&t.key).map_err(|e| failed("box check", &format!("{e:#}")))?;
    let ready = dir.join("ready").exists();
    let (stop, rebuild) = refresh_phases(running, ready);
    if stop {
        // A half-built box may have no project to stop: best effort there, the sweep is not.
        match run(&c.mount, steps[0].clone(), "compose stop", Duration::from_secs(300)).await {
            Err(e) if !ready => eprintln!("{}: {e:#}", box_name(&t.key)),
            r => r?,
        }
        let (uid, gid) = ids()?;
        run("/", sweep_script(uid, gid, &[&c.mount]), "sweep", Duration::from_secs(300)).await?;
    }
    let checkout = || -> Result<()> {
        // A worker has no checkout: the peer's commit came into its bare clone (spec §7).
        let git_dir = match &t.shipped {
            Some(sh) => crate::git::common_dir(sh.peer_bares.get(repo).context("peer without a bare clone")?)?,
            None => crate::git::common_dir(&p.repo.source_path().context("the repository has no `source` checkout")?)?,
        };
        crate::git::prepare_detached(&git_dir, &c.wt, sha)
    };
    checkout().map_err(|e| failed("checkout", &format!("{e:#}")))?;
    // The worktree is at `sha` now, whatever happens next: so is the box's record of it (a
    // stopped box's too; a rebuild starts over).
    if let Some(mut s) = read_state(&dir)? {
        for sp in s.peers.iter_mut().filter(|sp| sp.repo == repo) { sp.sha = Some(sha.into()); }
        write_state(&dir, &s)?;
    }
    if rebuild {
        run(&c.mount, steps[1].clone(), "compose build", Duration::from_secs(3600)).await?;
        run(&c.mount, steps[2].clone(), "compose up", Duration::from_secs(900)).await?;
    }
    Ok(())
}

/// What `shell` reports; the output went to the caller as it arrived.
#[derive(Debug)]
pub struct ShellResult {
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub secs: f64,
}

/// Holds the key lock for `shell`; when the call is dropped before it finished, kills the
/// in-box command and sweeps before the lock goes. Inside a runtime that work runs as a task,
/// off the dropping thread; without one, the kill blocks (no sweep).
struct ShellGuard {
    lock: Option<std::fs::File>,
    /// Set while the command may still run.
    armed: Option<(PathBuf, String, Checkout, String, Sink)>,
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        let Some((root, key, c, gate, sink)) = self.armed.take() else { return };
        let lock = self.lock.take();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let note = kill_gate(&root, &key, &c, &gate).await;
                    if note.contains("failed") { eprintln!("dropped shell call in {}: {note}", box_name(&key)); }
                    if let Err(e) = settle_sweep(&root, &key, sweep(&root, &key).await, &sink) {
                        eprintln!("dropped shell call in {}: {e:#}", box_name(&key));
                    }
                    drop(lock);
                });
            }
            Err(_) => {
                let args = kill_args(&key, &c, &gate);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::runner::docker_call_sync("docker", &args, Duration::from_secs(60));
                drop(lock);
            }
        }
    }
}

/// The checkout a shell call runs in: the primary (no name, or its own), or a peer by name.
fn shell_checkout(t: &Target, repo: Option<&str>) -> Result<Checkout> {
    let mut cs = checkouts(t)?;
    let Some(name) = repo else { return Ok(cs.swap_remove(0)) };
    match cs.iter().position(|c| c.repo == name) {
        Some(i) => Ok(cs.swap_remove(i)),
        None => bail!("{name} is not a peer of this run{}", match t.peers.is_empty() {
            true => String::new(),
            false => format!(" (peers: {})", t.peers.iter().map(|p| p.repo_name.as_str()).collect::<Vec<_>>().join(", ")),
        }),
    }
}

/// Runs `cmd` as `sh -c` in a compose service of the box in checkout `repo` (`None`: the target's,
/// `Target::target_checkout`; `service` `None`: that stack's own), from box folder `workdir`
/// (`None`: the checkout's mount), passing stdout and stderr merged to `on_out` as they arrive.
/// Returns when `sh` exits, not when background children close the pipes. Dropping the future
/// kills the command and frees the lock.
pub async fn shell(t: &Target, repo: Option<&str>, service: Option<&str>, workdir: Option<&str>, cmd: &str, timeout: Duration,
    on_out: &mut (dyn FnMut(&[u8]) + Send)) -> Result<ShellResult> {
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    anyhow::ensure!(stack.compose.is_some(), "the box shell needs a compose stack");
    let lock = lock_key(&t.root, &t.key).await?;
    if let Some(failed) = ensure(t).await? {
        bail!("{}", failed.output);
    }
    let c = match repo { Some(_) => shell_checkout(t, repo)?, None => t.target_checkout()? };
    let mut marked = c.clone(); // kill_args/restart_args act on `stack.service`
    if let Some(s) = service { marked.stack.service = Some(s.into()); }
    let gate = crate::runner::random_key()?[..12].to_string();
    let mut guard = ShellGuard { lock: Some(lock), armed: Some((t.root.clone(), t.key.clone(), marked.clone(), gate.clone(), t.sink.clone())) };
    let started = Instant::now();
    let args = exec_args(&t.key, &c, cmd, &gate, service, workdir);
    let mut child = tokio::process::Command::new("docker").args(&args).kill_on_drop(true)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    // Bounded: a command printing faster than the caller reads is slowed, not buffered.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: Option<R>, tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let Some(mut r) = r else { return };
            let mut chunk = vec![0u8; 8192];
            while let Ok(n @ 1..) = r.read(&mut chunk).await {
                if tx.send(chunk[..n].to_vec()).await.is_err() { break; }
            }
        })
    }
    let pumps = [pump(child.stdout.take(), tx.clone()), pump(child.stderr.take(), tx)];
    let deadline = tokio::time::Instant::now() + timeout;
    let status = {
        let mut wait = std::pin::pin!(child.wait());
        loop {
            tokio::select! {
                Some(c) = rx.recv() => on_out(&c),
                s = &mut wait => break Some(s?),
                _ = tokio::time::sleep_until(deadline) => break None,
            }
        }
    };
    // `sh` is done (or killed): hand over what is buffered, but don't wait for background children.
    let _ = tokio::time::timeout(Duration::from_secs(1), async { while let Some(c) = rx.recv().await { on_out(&c); } }).await;
    for p in &pumps { p.abort(); }
    let timed_out = status.is_none();
    if timed_out {
        let _ = child.start_kill();
        kill_gate(&t.root, &t.key, &marked, &gate).await;
    }
    guard.armed = None;
    let secs = started.elapsed().as_secs_f64();
    settle_sweep(&t.root, &t.key, sweep(&t.root, &t.key).await, &t.sink)?;
    Ok(ShellResult { exit: status.and_then(|s| s.code()), timed_out, secs })
}

/// Run in a box: stops every inner container, which ends every process in it: the compose
/// services (called or not), whatever ran in them, and containers a service started through
/// the inner daemon. More than one pass, as one may start another. Fails unless none runs.
const STOP_ALL: &str = "for pass in 1 2 3; do c=$(docker ps -q) || exit 1; [ -z \"$c\" ] && exit 0; \
    docker stop -t 10 $c >/dev/null; done; c=$(docker ps -q) || exit 1; [ -z \"$c\" ]";

/// `data/boxes/<key>/stopped`: `stop_box` stopped the stack; the next `ensure` starts it again.
fn stopped_marker(root: &Path, key: &str) -> PathBuf {
    box_dir(root, key).join("stopped")
}

/// Box shell close (and a box shell's start after a crash): from here on nothing in box `key`
/// may write the worktree. Stops every inner container (`STOP_ALL`) and marks the box so the
/// next `ensure` brings its stack up again; a box where that fails is torn down. Then the
/// worktree is swept back to the host user. No running box: nothing to do. Errors are
/// scrubbed. The caller holds the key lock.
pub async fn stop_box(root: &Path, key: &str, sink: &Sink) -> Result<()> {
    // Before a teardown removes the box dir that names them.
    let secrets = mounted_secrets(root, key);
    let scrubbed = |text: &str| match &secrets {
        Ok(s) => crate::redact::redact(text, s),
        Err(e) => format!("[diagnostic withheld: {e:#}]"),
    };
    // Not knowing whether it runs is a failed stop, not a stopped box.
    let stopped = match box_running(key) {
        Ok(false) => return Ok(()),
        Err(e) => Err(format!("can't tell whether it runs: {e:#}")),
        Ok(true) => match std::fs::write(stopped_marker(root, key), "") {
            Ok(()) => match in_box(key, STOP_ALL, Duration::from_secs(300)).await {
                Ok((true, _)) => Ok(()),
                Ok((false, out)) => Err(out),
                Err(e) => Err(format!("{e:#}")),
            },
            Err(e) => Err(format!("marking the box: {e:#}")),
        },
    };
    if let Err(why) = stopped {
        eprintln!("{}: stopping its containers failed ({}); removing the box", box_name(key), scrubbed(why.trim()));
        return teardown_locked(root, key).await.map_err(|e| anyhow::anyhow!("removing {}: {}", box_name(key), scrubbed(&format!("{e:#}"))));
    }
    let swept = sweep(root, key).await;
    if swept.is_err() && matches!(box_running(key), Ok(false)) {
        // The box died after the stop: nothing writes any more; teardown checks the worktree.
        let _ = std::fs::remove_file(box_dir(root, key).join("ready"));
        return Ok(());
    }
    settle_sweep(root, key, swept, sink)
}

/// Whether a running box's `mounted.json` lets it be reused. One made by an older dat has none:
/// what it mounted is unknown, so redaction can't trust it.
/// Today's `files:` say nothing about what it mounted back then, so such a box is rebuilt.
fn reusable_manifest(root: &Path, key: &str) -> bool {
    if mounted_list(root, key).exists() { return true; }
    let _ = std::fs::remove_file(box_dir(root, key).join("ready"));
    false
}

/// A reused box `stop_box` stopped: its stack up again (`compose up -d`, as at setup). False
/// when that failed: the box is rebuilt. Caller holds the key lock.
async fn start_stopped(t: &Target, cs: &[Checkout]) -> bool {
    let marker = stopped_marker(&t.root, &t.key);
    if !marker.exists() { return true; }
    for c in cs {
        let Some(compose) = &c.stack.compose else { continue };
        match in_box_at(&t.key, &c.mount, &[], &compose_sh(c, compose, "", true, "up -d"), Duration::from_secs(900)).await {
            Ok((true, _)) => {}
            failed => {
                let why = match failed { Ok((_, out)) => out, Err(e) => format!("{e:#}") };
                eprintln!("{}: starting its stopped stack failed ({}); rebuilding it", box_name(&t.key), scrub(&t.root, &t.key, why.trim()));
                let _ = std::fs::remove_file(box_dir(&t.root, &t.key).join("ready"));
                return false;
            }
        }
    }
    std::fs::remove_file(&marker).is_ok()
}

/// A gate's output as the agent sees it: scrubbed first (so a secret cut by the tail leaves no fragment), then tailed.
fn finish_output(text: &str, secrets: &[String]) -> String {
    crate::gates::tail(&crate::redact::redact(text, secrets))
}

/// A sweep's outcome for a running box: setuid/setgid left behind (or a sweep that could not
/// run) is fatal and drops `ready`, so the next gate rebuilds the box; files a service
/// re-created as root are a `box_sweep_incomplete` event.
fn settle_sweep(root: &Path, key: &str, swept: Result<Swept>, sink: &Sink) -> Result<()> {
    if !matches!(swept, Ok(Swept { setuid: None, .. })) {
        let _ = std::fs::remove_file(box_dir(root, key).join("ready")); // next call rebuilds
    }
    // File names and docker output may hold a mounted value.
    let swept = swept.map_err(|e| anyhow::anyhow!(scrub(root, key, &format!("{e:#}"))))?;
    if let Some(left) = swept.setuid {
        bail!("sweep left setuid/setgid {} in the worktree of {}; refusing to continue", scrub(root, key, &left), box_name(key));
    }
    if let Some(left) = swept.owner {
        sink("box_sweep_incomplete", json!({"path": scrub(root, key, &left)}));
    }
    Ok(())
}

/// Sweeps the worktree of a running box now, before the host runs git on it: a service may
/// have created root-owned files since the last gate. No-op when no box runs for `key`. If
/// the key lock is busy, an `exec` is running and sweeps when it finishes.
pub async fn sweep_now(root: &Path, key: &str, sink: &Sink) -> Result<()> {
    if !box_running(key)? {
        return Ok(());
    }
    let Some(_lock) = try_lock_key(root, key)? else { return Ok(()) };
    sweep_locked(root, key, sink).await
}

/// `sweep_now`, but a busy key lock is waited for (at most `wait`) instead of skipped: for a
/// caller that needs the sweep done before it goes on, as a box shell's close does (Grill
/// round 3, item 5).
pub async fn sweep_waiting(root: &Path, key: &str, sink: &Sink, wait: std::time::Duration) -> Result<()> {
    if !box_running(key)? {
        return Ok(());
    }
    let _lock = tokio::time::timeout(wait, lock_key(root, key)).await
        .with_context(|| format!("box lock {key}: busy for {} s", wait.as_secs()))??;
    sweep_locked(root, key, sink).await
}

/// The sweep, with `key`'s lock held.
async fn sweep_locked(root: &Path, key: &str, sink: &Sink) -> Result<()> {
    let swept = sweep(root, key).await;
    if tolerate_sweep_error(swept.is_ok(), box_running(key).unwrap_or(true)) {
        // The box died (crash, OOM) between the check and the sweep: nothing writes as root
        // any more, so let the caller's git run; teardown verifies the worktree from the host.
        eprintln!("sweep of {} skipped: the box stopped ({})", box_name(key), scrub(root, key, &format!("{:#}", swept.err().unwrap())));
        let _ = std::fs::remove_file(box_dir(root, key).join("ready"));
        return Ok(());
    }
    settle_sweep(root, key, swept, sink)
}

/// A sweep that could not run is not an error once the box is gone. A sweep that ran and
/// found setuid files is always fatal (`settle_sweep`).
fn tolerate_sweep_error(sweep_ran: bool, still_running: bool) -> bool {
    !sweep_ran && !still_running
}

/// Whether box `key` runs. Only a container docker says doesn't exist counts as not running:
/// a failed `docker inspect` is an error, never "nothing runs".
fn box_running(key: &str) -> Result<bool> {
    let out = docker(&["inspect", "-f", "{{.State.Running}}", &box_name(key)])?;
    running_state(out.status.success(), &String::from_utf8_lossy(&out.stdout), &stderr(&out), &box_name(key))
}

/// Docker's answer that `name` doesn't exist (`No such object: <name>`, in either case), not
/// any error that says "no such" (a host, a socket, a context): those are errors.
fn not_found(stderr: &str, name: &str) -> bool {
    let (e, name) = (stderr.to_ascii_lowercase(), name.to_ascii_lowercase());
    ["no such object: ", "no such container: ", "no such network: "].iter().any(|m| e.contains(&format!("{m}{name}")))
        || e.contains(&format!("network {name} not found"))
}

fn running_state(ok: bool, stdout: &str, stderr: &str, name: &str) -> Result<bool> {
    match (ok, stdout.trim()) {
        (true, "true") => Ok(true),
        (true, "false") => Ok(false),
        (false, _) if not_found(stderr, name) => Ok(false),
        _ => bail!("docker inspect: {}", if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() }),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Reuse { Yes, Rebuild, WrongWorktree }

/// Reuse only a box whose setup finished (`ready`) and whose last sweep was clean; one that is
/// stopped or has no `ready` is torn down and rebuilt. A reusable box must serve this worktree,
/// and is rebuilt if the repo's `stack.network` changed since it was made (`same_network`) or
/// its peers did (`same_peers`: repos and worktrees; a moved peer commit is refresh's).
fn reuse_decision(running: bool, ready: bool, owner: &str, wt: &Path, same_network: bool, same_peers: bool) -> Reuse {
    match (running && ready, Path::new(owner) == wt) {
        (false, _) => Reuse::Rebuild,
        (true, false) => Reuse::WrongWorktree,
        (true, true) if same_network && same_peers => Reuse::Yes,
        (true, true) => Reuse::Rebuild,
    }
}

/// Whether a box made with state `s` has exactly these peers, in this order (repos and worktrees).
fn same_peers(s: &State, peers: &[PeerTarget]) -> bool {
    s.peers.iter().map(|p| (p.repo.as_str(), p.wt.clone()))
        .eq(peers.iter().map(|p| (p.repo_name.as_str(), p.wt.display().to_string())))
}

/// Every checkout the box serves: the run's own repository first, then each peer in order.
pub fn checkouts(t: &Target) -> Result<Vec<Checkout>> {
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    let mut cs = vec![Checkout::primary(&t.repo_name, &t.wt, stack)];
    for p in &t.peers {
        // The name becomes a mount path, a compose project and file names: checked again here.
        anyhow::ensure!(crate::peers::name_ok(&p.repo_name), "peer {:?}: not a valid compose project name", p.repo_name);
        let stack = p.repo.stack.as_ref().filter(|s| s.compose.is_some())
            .with_context(|| format!("peer {}: has no compose `stack:`", p.repo_name))?;
        cs.push(Checkout::peer(&p.repo_name, &p.wt, stack));
    }
    Ok(cs)
}

/// Every checkout preloads into one inner daemon as `<image>:latest`: two repos naming one
/// image would overwrite each other's, unless both mean the same host image (plain entries).
fn preload_clash(cs: &[Checkout]) -> Result<()> {
    let label = |c: &Checkout| if c.is_primary() { c.repo.clone() } else { format!("peer {}", c.repo) };
    for (i, a) in cs.iter().enumerate() {
        for b in &cs[i + 1..] {
            for ea in &a.stack.preload_images {
                let image = ea.image();
                let Some(eb) = b.stack.preload_images.iter().find(|e| e.image() == image) else { continue };
                if matches!((ea, eb), (PreloadImage::Plain(_), PreloadImage::Plain(_))) { continue; }
                bail!("preload image {image}: {} and {} both preload it, and the box holds one {image}:latest; rename one", label(a), label(b));
            }
        }
    }
    Ok(())
}

/// A peer's setup failure is never its branch's doing (the run changes only the primary):
/// it escalates, named for the peer (spec §6.3). The primary's is unchanged.
fn peer_setup_err(c: &Checkout, e: SetupErr) -> SetupErr {
    if c.is_primary() { return e; }
    let (SetupErr::Gate(inner) | SetupErr::Infra(inner)) = e;
    SetupErr::Infra(anyhow::anyhow!("peer {}: {inner:#}", c.repo))
}

/// The files a new box mounts, decided before admission: resolved from the source checkout
/// here, or on a worker the staged ones the laptop shipped. Either way, the run's branch must
/// still ignore each one.
pub fn box_files(t: &Target, cs: &[Checkout]) -> Result<Vec<Vec<(PathBuf, String)>>> {
    anyhow::ensure!(cs.len() == t.peers.len() + 1, "box files: {} checkouts for {} repositories", cs.len(), t.peers.len() + 1);
    let c = &cs[0];
    let primary = match (&t.shipped, t.repo.source_path()) {
        (Some(sh), _) => {
            let staged = crate::worker::files::verify_staged(&sh.staged, &sh.files)?;
            check_branch_ignores(&c.wt, &staged.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>())?;
            staged
        }
        (None, Some(src)) => resolve_files(&src, &c.wt, &c.stack)?,
        (None, None) if c.stack.patterns().is_empty() => vec![],
        (None, None) => bail!("`files:` needs the repository's `source` checkout"),
    };
    let mut all = vec![primary];
    // A peer's files: from its own source checkout, still ignored in its worktree (spec §6.1);
    // on a worker, the ones the laptop shipped for it.
    for (c, p) in cs[1..].iter().zip(&t.peers) {
        let peer = |e: anyhow::Error| anyhow::anyhow!("peer {}: {e:#}", c.repo);
        let files = match (&t.shipped, p.repo.source_path()) {
            (Some(_), _) => {
                let staged = crate::worker::files::verify_staged(&crate::worker::files::staged_peer_dir(&t.root, &t.key, &c.repo)?, &p.files).map_err(peer)?;
                check_branch_ignores(&c.wt, &staged.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>()).map_err(peer)?;
                staged
            }
            (None, Some(src)) => resolve_files(&src, &c.wt, &c.stack).map_err(peer)?,
            (None, None) if c.stack.patterns().is_empty() => vec![],
            (None, None) => bail!("peer {}: `files:` needs the repository's `source` checkout", c.repo),
        };
        all.push(files);
    }
    Ok(all)
}

/// Secret values to scrub from what the box prints: of the files a new box would mount and,
/// on a worker, of the copies the running box mounted at its start (`mount_files`), which a
/// later shipment doesn't change.
///
/// When today's `files:` don't resolve (a moved checkout file, a branch that un-ignores one)
/// but the box is up, the files it mounted are enough: they are what it can print. A mounted
/// file that can't be read is an error.
pub fn box_secrets(t: &Target) -> Result<Vec<String>> {
    // No list (an older box): today's files, which a reuse rebuilds it with (`ensure`).
    let mounted = mounted_files(&t.root, &t.key).unwrap_or_default();
    let files = match checkouts(t).and_then(|cs| box_files(t, &cs)) {
        Ok(f) => [f.concat(), mounted].concat(),
        Err(e) if mounted_list(&t.root, &t.key).exists() => {
            eprintln!("{}: `files:` don't resolve ({}); redacting what the box mounted", box_name(&t.key), scrub(&t.root, &t.key, &format!("{e:#}")));
            mounted
        }
        Err(e) => return Err(e),
    };
    crate::redact::secrets(&files).with_context(|| down_hint(&t.key))
}

/// What the box mounts. On a worker: copies in `data/boxes/<key>/files` (dir 0700, files their
/// shipped mode), which teardown removes with the box dir (spec §6.1). Here: the source
/// checkout's files. A worker re-verifies the staging under the caller's staging lock, so the
/// copies are exactly the gate's manifest.
fn mount_files(t: &Target, dir: &Path, files: &[(PathBuf, String)]) -> Result<Vec<(PathBuf, String)>> {
    let Some(sh) = &t.shipped else { return Ok(files.to_vec()) };
    let staged = crate::worker::files::verify_staged(&sh.staged, &sh.files)?;
    if staged.is_empty() {
        return Ok(vec![]);
    }
    let into = dir.join("files");
    // Exclusive: a fresh box dir has none, and mkdir never follows a symlink planted there.
    std::fs::create_dir(&into).with_context(|| format!("create {}", into.display()))?;
    crate::worker::files::copy_into(&staged, &sh.files, &into)
}

/// A worker's copies of peer `p`'s shipped files, `data/boxes/<key>/files-peers/<repo>`: as the
/// primary's (`mount_files`). Here, the files are mounted where they are.
fn mount_peer_files(t: &Target, dir: &Path, p: &PeerTarget, files: &[(PathBuf, String)]) -> Result<Vec<(PathBuf, String)>> {
    if t.shipped.is_none() { return Ok(files.to_vec()); }
    let staged = crate::worker::files::verify_staged(&crate::worker::files::staged_peer_dir(&t.root, &t.key, &p.repo_name)?, &p.files)?;
    if staged.is_empty() {
        return Ok(vec![]);
    }
    use std::os::unix::fs::DirBuilderExt;
    let parent = dir.join("files-peers");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&parent).with_context(|| format!("create {}", parent.display()))?;
    anyhow::ensure!(std::fs::symlink_metadata(&parent)?.is_dir(), "{} must be a directory", parent.display());
    let into = parent.join(&p.repo_name);
    std::fs::create_dir(&into).with_context(|| format!("create {}", into.display()))?;
    crate::worker::files::copy_into(&staged, &p.files, &into)
}

/// Box up and healthy. `Some(result)` is a box setup failure the branch may have caused,
/// reported as gate `box`; worker-side failures are `Err`. Caller holds the key lock.
async fn ensure(t: &Target) -> Result<Option<GateResult>> {
    let name = box_name(&t.key);
    let running = docker(&["inspect", "-f", "{{.State.Running}}", &name])?;
    // Reuse only a box whose setup finished and whose last sweep was clean.
    let is_running = String::from_utf8_lossy(&running.stdout).trim() == "true";
    let cs = checkouts(t)?;
    let stack = &cs[0].stack;
    let state = read_state(&box_dir(&t.root, &t.key))?;
    let owner = state.as_ref().map(|s| s.wt.clone()).unwrap_or_default();
    let same_network = state.as_ref().is_some_and(|s| s.network() == stack.network);
    let same_peers = state.as_ref().is_some_and(|s| same_peers(s, &t.peers));
    match reuse_decision(is_running, box_dir(&t.root, &t.key).join("ready").exists(), &owner, &t.wt, same_network, same_peers) {
        Reuse::Yes => {
            let proxy_key = state.and_then(|s| s.proxy_key);
            // dat-proxy or the egress container may have been recreated since the last gate.
            if let Uplink::Egress(ip) = box_net_up(&t.root, &t.key, proxy_key.as_deref())? {
                route_box(&t.key, &ip).await?;
            }
            if reusable_manifest(&t.root, &t.key) && start_stopped(t, &cs).await {
                return Ok(None);
            }
        }
        Reuse::WrongWorktree => bail!("box {name} serves worktree {owner:?}, not {}; `dat stack down {}` first", t.wt.display(), t.key),
        Reuse::Rebuild => {}
    }
    if running.status.success() || box_dir(&t.root, &t.key).exists() {
        // Stopped, half-built, or a leftover dir from a failed teardown: verify and clean first.
        teardown_locked(&t.root, &t.key).await?;
    }
    preload_clash(&cs)?;
    let mut checked: Vec<&Path> = Vec::new();
    for c in &cs {
        let worktrees = c.wt.parent().context("worktree parent")?;
        if checked.contains(&worktrees) { continue; }
        anyhow::ensure!(mount_ok(worktrees)?, "{}", MOUNT_FIX.replace("<dir>", &worktrees.display().to_string()));
        checked.push(worktrees);
    }
    let files = box_files(t, &cs)?;
    // The box holds every checkout's stack; admission, max_boxes and the cache volume are the primary's (spec §6.4).
    let (memory, cpus) = box_resources(&cs)?;
    let limits = limits(&t.boxes)?;
    let dir = box_dir(&t.root, &t.key);
    let started = Instant::now();
    let mut waited = false;
    let driver = host_storage_driver()?;
    let proxy_key = match stack.network {
        NetworkMode::Proxy => Some(new_proxy_key(&t.root)?),
        NetworkMode::Open => None,
    };
    // Admission and `docker run` under one lock, so two runs can't lease one volume.
    let (uplink, secrets) = loop {
        std::fs::create_dir_all(t.root.join("data/boxes"))?;
        let lock = std::fs::File::create(t.root.join("data/boxes/.admit.lock"))?;
        lock.lock()?;
        match admit(&list()?, &t.repo_name, stack, memory, &limits) {
            Admit::Never(reason) => bail!("box can never start on this worker: {reason}"),
            Admit::Wait(reason) => {
                drop(lock);
                if !waited { (t.sink)("box_waiting", json!({"reason": reason})); waited = true; }
                anyhow::ensure!(started.elapsed() < WAIT_LIMIT, "no box capacity for {} min: {reason}", WAIT_LIMIT.as_secs() / 60);
                tokio::time::sleep(WAIT_POLL).await;
            }
            Admit::Volume(volume) => {
                std::fs::create_dir_all(&dir)?;
                let _ = std::fs::remove_file(dir.join("ready"));
                // state.json first: the reaper treats an allowlist no state.json claims as orphaned.
                // Peer commits are unknown here; refresh records them.
                let peers = t.peers.iter().map(|p| StatePeer { repo: p.repo_name.clone(), wt: p.wt.display().to_string(), sha: None }).collect();
                write_state(&dir, &State { wt: t.wt.display().to_string(), proxy_key: proxy_key.clone(), managed: t.managed, peers })?;
                // After state.json: a failed copy leaves a dir teardown can verify and clean.
                let mounted = {
                    // The staged files are read under the key's staging lock (and the gate's
                    // turn, which the daemon holds): no removal or shipment lands mid-copy.
                    let _staging = match &t.shipped {
                        Some(sh) => Some(crate::worker::files::staging_lock(&sh.staged).await),
                        None => None,
                    };
                    let mut per: Vec<Vec<(PathBuf, String)>> = files.clone();
                    per[0] = mount_files(t, &dir, &files[0])?;
                    for (i, p) in t.peers.iter().enumerate() {
                        per[i + 1] = mount_peer_files(t, &dir, p, &files[i + 1])?;
                    }
                    per
                };
                // Setup output may print them (`prepare`): scrubbed from every failure below.
                std::fs::write(mounted_list(&t.root, &t.key), serde_json::to_vec(&mounted.iter().flatten().map(|(p, _)| p).collect::<Vec<_>>())?)?;
                let secrets = crate::redact::secrets(&[files.concat(), mounted.concat()].concat())?;
                let uplink = box_net_up(&t.root, &t.key, proxy_key.as_deref())?;
                let repos: Vec<&Repo> = std::iter::once(&t.repo).chain(t.peers.iter().map(|p| &p.repo)).collect();
                write_box_files(&t.root, &dir, &repos, proxy_key.as_deref(), &cs, &mounted)?;
                let spec = BoxSpec { key: &t.key, repo_name: &t.repo_name, memory, cpus, checkouts: &cs, volume: &volume,
                    proxy_key: proxy_key.as_deref(), box_dir: &dir, files: &mounted, managed: t.managed,
                    storage_driver: driver.as_deref() };
                let out = docker(&box_run_args(&spec).iter().map(String::as_str).collect::<Vec<_>>())?;
                drop(lock);
                anyhow::ensure!(out.status.success(), "box start failed: {}", crate::redact::redact(String::from_utf8_lossy(&out.stderr).trim(), &secrets));
                break (uplink, secrets);
            }
        }
    };
    let waited_secs = started.elapsed().as_secs();
    let mut phases: Vec<(String, f64)> = Vec::new();
    let mut images: Vec<Value> = Vec::new();
    let (gate, e) = match setup_box(t, &cs, &dir, &uplink, &mut phases, &mut images).await {
        Ok(()) => {
            (t.sink)("box_up", json!({"waited_secs": waited_secs, "phases": phases, "images": images}));
            return Ok(None);
        }
        Err(SetupErr::Gate(e)) => (true, e),
        Err(SetupErr::Infra(e)) => (false, e),
    };
    let output = setup_failed(&t.sink, &phases, gate, &e, &secrets);
    if let Err(te) = teardown_locked(&t.root, &t.key).await {
        return Err(te.context(format!("teardown after a failed box setup ({output})")));
    }
    if gate { return Ok(Some(GateResult { name: "box".into(), ok: false, output })); }
    bail!("{}: {}", setup_failed_prefix(t.shipped.is_some()), crate::redact::redact(&format!("{e:#}"), &secrets))
}

/// How an escalated box setup failure starts: only a worker's box is "this worker"'s.
fn setup_failed_prefix(on_worker: bool) -> &'static str {
    if on_worker { "box setup failed on this worker" } else { "box setup failed" }
}

/// What a box needs: every checkout's `stack.memory` and `stack.cpus`, summed (spec §6.4).
pub fn box_resources(cs: &[Checkout]) -> Result<(u64, f64)> {
    let mut memory = 0u64;
    let mut cpus = 0.0;
    for c in cs {
        memory += crate::profile::parse_bytes(&c.stack.memory).with_context(|| format!("{}: stack.memory", c.repo))?;
        cpus += c.stack.cpus;
    }
    Ok((memory, cpus))
}

/// Reports a failed box setup as `box_failed`; returns the error as the agent and the event
/// see it: scrubbed, then tailed.
fn setup_failed(sink: &Sink, phases: &[(String, f64)], gate: bool, e: &anyhow::Error, secrets: &[String]) -> String {
    let output = finish_output(&format!("{e:#}"), secrets);
    sink("box_failed", json!({"phases": phases, "error": output, "escalated": !gate}));
    output
}

/// The files dat mounts at /dat (override.yml, placeholders.json, and in `proxy` mode
/// docker-config.json) plus, in `proxy` mode, the box's allowlist for dat-proxy.
/// `repos`: the primary's, then each peer's (their `egress:` make one allowlist).
fn write_box_files(root: &Path, dir: &Path, repos: &[&Repo], proxy_key: Option<&str>, cs: &[Checkout], files: &[Vec<(PathBuf, String)>]) -> Result<()> {
    let network = if proxy_key.is_some() { NetworkMode::Proxy } else { NetworkMode::Open };
    for (i, c) in cs.iter().enumerate() {
        std::fs::write(dir.join(c.override_file()), override_yaml(&[], &[], network, &BTreeMap::new(), &c.cache_root(), &[], None))?;
        let rels = files.get(i).map(|f| f.iter().map(|(_, r)| r).collect::<Vec<_>>()).unwrap_or_default();
        let name = if c.is_primary() { "placeholders.json".to_string() } else { format!("placeholders-{}.json", c.repo) };
        std::fs::write(dir.join(name), serde_json::to_string(&rels)?)?;
    }
    if let Some(k) = proxy_key {
        std::fs::write(dir.join("docker-config.json"), docker_config(&proxy_url(k), &no_proxy(&[])))?;
        let allow = allowlist_path(root, k);
        std::fs::create_dir_all(allow.parent().context("allowlist dir")?)?;
        std::fs::write(allow, allowlist(repos).join("\n"))?;
    }
    Ok(())
}

async fn setup_box(t: &Target, cs: &[Checkout], dir: &Path, uplink: &Uplink, phases: &mut Vec<(String, f64)>, images: &mut Vec<Value>) -> Result<(), SetupErr> {
    let key = &t.key;
    let mut phase = |name: &str, since: Instant| phases.push((name.into(), since.elapsed().as_secs_f64()));
    let step = |s: Step, (ok, out): (bool, String)| if ok { Ok(out) } else { Err(s.fail(anyhow::anyhow!("{} failed:\n{out}", s.label()))) };

    let since = Instant::now();
    let mut ready = false;
    for _ in 0..60 {
        if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { ready = true; break; }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !ready { return Err(Step::Dockerd.fail(anyhow::anyhow!("inner dockerd did not start in 30 s"))); }
    let mut proxy_ip = None;
    match uplink {
        Uplink::Proxy(_) => {
            step(Step::DockerConfig, in_box(key, COPY_CONFIG, Duration::from_secs(30)).await?)?;
            step(Step::ResolvConf, in_box(key, RESOLV_FIX, Duration::from_secs(30)).await?)?;
            proxy_ip = Some(proxy_address(key).map_err(|e| Step::ResolvConf.fail(e))?);
        }
        Uplink::Egress(ip) => route_box(key, ip).await?,
    }
    step(Step::Reset, in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await?)?;
    phase("dockerd", since);

    // Each phase over every checkout, the primary first, then each peer (spec §6.3).
    let since = Instant::now();
    for c in cs {
        for entry in &c.stack.preload_images {
            images.push(preload(t, c, entry).await.map_err(|e| peer_setup_err(c, e))?);
        }
    }
    step(Step::Prune, in_box(key, "docker image prune -f >/dev/null; docker builder prune -f --keep-storage 10GB >/dev/null", Duration::from_secs(600)).await?)?;
    phase("images", since);

    // From here on, failures may come from the branch (its Dockerfile, compose file, prepare).
    let since = Instant::now();
    let primary = &cs[0];
    if let Some(df) = &primary.stack.dockerfile {
        checkout_step(key, primary, Step::InBoxBuild, &[], &build_cmd(Some(df), DOCKERFILE_TAG, &BTreeMap::new(), "."), Duration::from_secs(3600)).await?;
    }
    // Every compose file's config first, then every override, then every build.
    let mut configs: Vec<(&Checkout, &str, ComposeInfo)> = Vec::new();
    for c in cs {
        let Some(compose) = &c.stack.compose else { continue };
        let config = checkout_step(key, c, Step::ComposeConfig, &[], &compose_sh(c, compose, "", false, "config --format json"), Duration::from_secs(60)).await?;
        let info = compose_services(&config).map_err(|e| peer_setup_err(c, Step::ComposeConfig.fail(e)))?;
        if let Some(svc) = c.stack.cache.keys().find(|s| !info.services.contains(s)) {
            return Err(peer_setup_err(c, Step::ComposeConfig.fail(anyhow::anyhow!("`stack.cache`: the compose file has no service {svc:?}"))));
        }
        configs.push((c, compose, info));
    }
    // Projects reach each other by name (spec §6.4): one NO_PROXY from every project's names.
    let mut names: Vec<String> = Vec::new();
    for name in configs.iter().flat_map(|(.., i)| &i.names) {
        if !names.contains(name) { names.push(name.clone()); }
    }
    for (c, _, i) in &configs {
        std::fs::write(dir.join(c.override_file()), override_yaml(&i.services, &i.built, uplink.network(), &c.stack.cache, &c.cache_root(), &names, proxy_ip.as_deref()))
            .map_err(|e| peer_setup_err(c, e.into()))?;
    }
    if let (Uplink::Proxy(proxy), false) = (uplink, configs.is_empty()) {
        // Service names bypass the proxy for inner containers too.
        std::fs::write(dir.join("docker-config.json"), docker_config(proxy, &no_proxy(&names)))?;
        step(Step::DockerConfig, in_box(key, COPY_CONFIG, Duration::from_secs(30)).await?)?;
    }
    for (c, compose, ..) in &configs {
        checkout_step(key, c, Step::ComposeBuild, &[], &compose_sh(c, compose, "--progress plain", true, "build"), Duration::from_secs(3600)).await?;
    }
    phase("build", since);

    // All prepares before any up (spec §6.3): a network one repo's prepare creates is there
    // for every repo's `up`, whichever is the primary.
    let since = Instant::now();
    for c in cs {
        if let Some(prepare) = &c.stack.prepare {
            checkout_step(key, c, Step::Prepare, &[("DAT_CACHE".into(), c.cache_root())], prepare, Duration::from_secs(1800)).await?;
        }
    }
    phase("prepare", since);

    let since = Instant::now();
    for (c, compose, ..) in &configs {
        checkout_step(key, c, Step::ComposeUp, &[], &compose_sh(c, compose, "", true, "up -d"), Duration::from_secs(900)).await?;
    }
    if !configs.is_empty() { phase("up", since); }
    let swept = sweep(&t.root, key).await?;
    if let Some(left) = swept.setuid {
        return Err(Step::FinalSweep.fail(anyhow::anyhow!("sweep left setuid/setgid {left}")));
    }
    if let Some(left) = swept.owner {
        (t.sink)("box_sweep_incomplete", json!({"path": left}));
    }
    std::fs::write(dir.join("ready"), "")?; // last step: only now may exec reuse this box
    Ok(())
}

/// One setup step of checkout `c`, run in its mount. A peer's failure is named for the peer
/// and escalates (`peer_setup_err`).
async fn checkout_step(key: &str, c: &Checkout, s: Step, env: &[(String, String)], script: &str, timeout: Duration) -> Result<String, SetupErr> {
    let (ok, out) = in_box_at(key, &c.mount, env, script, timeout).await.map_err(|e| peer_setup_err(c, e.into()))?;
    if ok { Ok(out) } else { Err(peer_setup_err(c, s.fail(anyhow::anyhow!("{} failed:\n{out}", s.label())))) }
}

/// In-box `docker build` on the box's network. Plain progress, not `-q`: a failed build must
/// show the failing step's own output (the gate keeps the tail), or the agent can't fix it.
pub fn build_cmd(dockerfile: Option<&str>, tag: &str, build_args: &BTreeMap<String, String>, context: &str) -> String {
    let file = dockerfile.map(|f| format!(" -f {}", sh_quote(f))).unwrap_or_default();
    let args: String = build_args.iter().map(|(k, v)| format!(" --build-arg {}", sh_quote(&format!("{k}={v}")))).collect();
    format!("docker build --network host --progress=plain{file} -t {}{args} {}", sh_quote(tag), sh_quote(context))
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Commands that build the worker's host images; labelled builds give exact matches.
pub fn image_hints(repo: &Repo, source: &Path) -> Vec<String> {
    let Some(stack) = &repo.stack else { return vec![] };
    let src = source.display().to_string();
    stack.preload_images.iter().map(|e| match e {
        PreloadImage::Plain(i) => format!("docker image inspect {i} >/dev/null  # build it as the project's README says"),
        PreloadImage::Built { image, context, build_args } => {
            let args: String = build_args.iter().map(|(k, v)| format!("--build-arg {} ", sh_quote(&format!("{k}={v}")))).collect();
            format!("docker build --label dat.context=$(git -C {} rev-parse HEAD:{}) {args}-t {image} {}",
                sh_quote(&src), sh_quote(context), sh_quote(&format!("{src}/{context}")))
        }
    }).collect()
}

fn host_storage_driver() -> Result<Option<String>> {
    let out = docker(&["info", "--format", "{{.Driver}}"])?;
    anyhow::ensure!(out.status.success(), "docker info: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|d| !d.is_empty()))
}

fn host_id(reference: &str) -> Result<Option<String>> {
    let out = docker(&["image", "inspect", "-f", "{{.Id}}", reference])?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

pub(crate) fn host_labelled(image: &str, tree: &str) -> Result<Option<String>> {
    let out = docker(&["images", "--no-trunc", "--filter", &format!("reference={image}"), "--filter", &format!("label=dat.context={tree}"), "--format", "{{.ID}}"])?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().next().map(String::from))
}

/// On a worker: the tree id of `context` at the run's base in the bare repo, or None when the
/// worktree changed it since `base`. A changed context (one only the branch has, too) is built in
/// the box as in a local run, so its base tree isn't needed.
fn worker_base_context(bare: &Path, wt: &Path, base: &str, context: &str) -> Result<Option<String>> {
    if crate::git::path_changed(wt, base, context)? {
        return Ok(None);
    }
    crate::worker::images::context_tree(bare, base, context).map(Some)
}

/// One `preload_images` entry into the box, tagged `<image>:latest`; drops its other versions there.
async fn preload(t: &Target, c: &Checkout, entry: &PreloadImage) -> Result<Value, SetupErr> {
    let image = entry.image();
    let host = |e: anyhow::Error| Step::PreloadHost.fail(e);
    if t.shipped.is_some() {
        // A laptop named this entry: never an option, a tag or a path outside the repository.
        crate::worker::images::check_entry(entry).map_err(host)?;
    }
    let latest = host_id(&format!("{image}:latest")).map_err(host)?;
    // The run's base commit is the primary's; a peer's is its own commit, which only a worker
    // builds from (here its worktree is what is built).
    let peer = t.peers.iter().find(|p| !c.is_primary() && p.repo_name == c.repo);
    let base = match peer {
        None => t.base_sha.as_deref(),
        Some(p) => p.sha.as_deref().filter(|_| t.shipped.is_some()),
    };
    let bare = |sh: &Shipped| match peer {
        None => Ok(sh.bare.clone()),
        Some(p) => sh.peer_bares.get(&p.repo_name).cloned().with_context(|| format!("peer {}: no bare repository on this worker", p.repo_name)),
    };
    let (labelled, changed) = match (entry, &t.shipped) {
        // A worker labels by the context at the run's base: its bare repo has none of the
        // branch's work, and a context the branch changed is built in the box (spec §6.2).
        (PreloadImage::Built { context, .. }, Some(sh)) => {
            let base = base.context("a worker builds host images at the run's base commit, and the gate names none").map_err(host)?;
            match worker_base_context(&bare(sh).map_err(host)?, &c.wt, base, context).map_err(host)? {
                Some(tree) => (host_labelled(image, &tree).map_err(host)?, false),
                None => (None, true),
            }
        }
        (PreloadImage::Built { context, .. }, None) => {
            let dirty = crate::git::path_dirty(&c.wt, context).map_err(host)?;
            let labelled = if dirty { None } else { host_labelled(image, &crate::git::tree_hash(&c.wt, context).map_err(host)?).map_err(host)? };
            let changed = match base { Some(base) => crate::git::path_changed(&c.wt, base, context).map_err(host)?, None => false };
            (labelled, changed)
        }
        (PreloadImage::Plain(_), _) => (None, false),
    };
    let tag = format!("{image}:latest");
    let key = &t.key;
    let fail = |s: Step, out: String| s.fail(anyhow::anyhow!("{image}: {} failed:\n{out}", s.label()));
    let (source, built) = match resolve_source(entry, labelled, latest, changed, t.shipped.is_some()).map_err(host)? {
        ImageSource::HostBuild { context, build_args } => {
            let sh = t.shipped.as_ref().context("only a worker builds host images").map_err(host)?;
            let base = base.context("no base commit to build at").map_err(host)?;
            // The box's own verified copies (`mount_files`), not the staging: a later shipment
            // or a reap can't change what this build reads.
            let files = match peer {
                None => crate::worker::files::staged_pairs(&box_dir(&t.root, key).join("files"), &sh.files),
                Some(p) => crate::worker::files::staged_pairs(&box_dir(&t.root, key).join("files-peers").join(&p.repo_name), &p.files),
            };
            let id = crate::worker::images::build(&t.root, &bare(sh).map_err(host)?, base, image, &context, &build_args, &files).await
                .map_err(|e| Step::WorkerBuild.fail(e))?;
            (ImageSource::Host(id), true)
        }
        s => (s, false),
    };
    match source {
        ImageSource::Host(id) => {
            let (present, _) = in_box(key, &format!("docker image inspect {id} >/dev/null 2>&1"), Duration::from_secs(30)).await?;
            if !present {
                let pipe = tokio::process::Command::new("sh").args(["-c", "docker save \"$1\" | docker exec -i \"$2\" docker load -q", "sh", &id, &box_name(key)])
                    .kill_on_drop(true).output();
                let out = tokio::time::timeout(Duration::from_secs(1800), pipe).await.context("image load timed out")??;
                if !out.status.success() { return Err(fail(Step::PreloadLoad, String::from_utf8_lossy(&out.stderr).into_owned())); }
            }
            let (ok, out) = in_box(key, &format!("docker tag {id} {} && for i in $(docker images --no-trunc -q {}); do [ \"$i\" = {id} ] || docker rmi -f \"$i\" >/dev/null; done",
                sh_quote(&tag), sh_quote(image)), Duration::from_secs(120)).await?;
            if !ok { return Err(fail(Step::PreloadTag, out)); }
            Ok(json!({"image": image, "source": if built { "worker-build" } else { "host" }, "id": id, "copied": !present}))
        }
        ImageSource::Build { context, build_args } => {
            let (ok, out) = in_box_at(key, &c.mount, &[], &build_cmd(None, &tag, &build_args, &context), Duration::from_secs(3600)).await?;
            if !ok { return Err(fail(Step::PreloadBuild, out)); } // the branch changed the context
            Ok(json!({"image": image, "source": "build", "context": context}))
        }
        ImageSource::HostBuild { .. } => Err(host(anyhow::anyhow!("{image}: the worker build was not made"))),
    }
}

/// First file under `wt` not owned by `uid` or with setuid/setgid, as seen by the host user.
/// A non-zero exit (e.g. a root-owned directory we cannot traverse) counts as dirty.
fn host_dirty(wt: &Path, uid: u32) -> Result<Option<String>> {
    let out = std::process::Command::new("find").arg(wt)
        .args(["(", "!", "-user", &uid.to_string(), "-o", "-perm", "/6000", ")", "-print", "-quit"]).output()?;
    let first = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !first.is_empty() { return Ok(Some(first)); }
    if !out.status.success() {
        return Ok(Some(format!("{} (host check failed: {})", wt.display(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(None)
}

/// Removes the empty mount-point files Docker created for `files:`. Agents can rewrite the
/// worktree, so nothing here follows a symlink: no component of `rel` may be one, and the
/// parent must canonicalize to a path inside the worktree.
fn remove_placeholders(wt: &Path, rels: &[String]) {
    let Ok(root) = wt.canonicalize() else { return };
    for rel in rels {
        let rel = Path::new(rel);
        if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_))) { continue; }
        let mut at = wt.to_path_buf();
        let no_links = rel.components().all(|c| {
            at.push(c);
            std::fs::symlink_metadata(&at).is_ok_and(|m| !m.file_type().is_symlink())
        });
        let p = wt.join(rel);
        let inside = p.parent().and_then(|d| d.canonicalize().ok()).is_some_and(|d| d.starts_with(&root));
        if no_links && inside && std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_file() && m.len() == 0) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// What teardown needs to finish after the container is gone; lives in the box dir until the
/// worktree has verified clean.
#[derive(Debug, Clone, PartialEq)]
struct State {
    wt: String,
    /// `proxy` boxes only; the key names the box's allowlist file.
    proxy_key: Option<String>,
    managed: bool,
    /// The box's peers, in setup order (spec §6.6); teardown verifies each worktree.
    peers: Vec<StatePeer>,
}

/// A peer as its box recorded it. `sha`: the commit checked out, once refresh knows it.
#[derive(Debug, Clone, PartialEq)]
struct StatePeer {
    repo: String,
    wt: String,
    sha: Option<String>,
}

impl State {
    /// The mode the box was made with: a proxy key means `proxy`.
    fn network(&self) -> NetworkMode {
        if self.proxy_key.is_some() { NetworkMode::Proxy } else { NetworkMode::Open }
    }
}

fn write_state(dir: &Path, s: &State) -> Result<()> {
    let mut v = json!({"wt": s.wt, "managed": s.managed});
    if let Some(k) = &s.proxy_key { v["proxy_key"] = json!(k); }
    if !s.peers.is_empty() {
        v["peers"] = s.peers.iter().map(|p| json!({"repo": p.repo, "wt": p.wt, "sha": p.sha})).collect();
    }
    // Atomic (tmp + fsync + rename): an unreadable state.json blocks the box until fixed by hand.
    let (path, tmp) = (dir.join("state.json"), dir.join("state.json.tmp"));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(v.to_string().as_bytes()).and_then(|()| f.sync_all())
            .with_context(|| format!("writing {}", tmp.display()))?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    if let Ok(d) = std::fs::File::open(dir) { let _ = d.sync_all(); }
    Ok(())
}

/// `Ok(None)`: no state.json. One that exists but can't be read is an error, never "no
/// state": it is the only record of the box's worktrees and allowlist.
fn read_state(dir: &Path) -> Result<Option<State>> {
    let path = dir.join("state.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    parse_state(&text).map(Some)
        .with_context(|| format!("{} is unreadable; check the box's worktrees yourself, then fix or remove it", path.display()))
}

fn parse_state(text: &str) -> Option<State> {
    let v: Value = serde_json::from_str(text).ok()?;
    Some(State {
        wt: v["wt"].as_str()?.to_string(),
        proxy_key: v["proxy_key"].as_str().filter(|k| !k.is_empty()).map(String::from),
        managed: v["managed"].as_bool().unwrap_or(false),
        // A peer's name goes into sweep paths and file names: a bad one makes the state unreadable.
        peers: match v.get("peers") {
            None => vec![],
            Some(ps) => ps.as_array()?.iter().map(|p| Some(StatePeer {
                repo: p["repo"].as_str().filter(|r| crate::peers::name_ok(r))?.to_string(),
                wt: p["wt"].as_str()?.to_string(),
                sha: p["sha"].as_str().map(String::from),
            })).collect::<Option<_>>()?,
        },
    })
}

/// Teardown under the key lock (waits for a run using the box to finish its command). Unlike
/// `down`, a key with no box is not an error.
pub async fn teardown(root: &Path, key: &str) -> Result<()> {
    let _lock = lock_key(root, key).await?;
    teardown_locked(root, key).await
}

/// `dat stack down <key>`: waits for a run using the box to finish its command. A key with neither a container nor a box dir
/// is an error instead of a silent success. Returns the line to print.
pub async fn down(root: &Path, key: &str) -> Result<String> {
    check_key(key)?;
    // Unknown keys must not leave a lock file behind: look before locking, then recheck under it.
    let exists = || -> Result<bool> { Ok(list()?.iter().any(|b| b.key == key) || box_dir(root, key).exists()) };
    down_report(key, exists()?)?;
    let _lock = lock_key(root, key).await?;
    let line = down_report(key, exists()?)?;
    teardown_locked(root, key).await?;
    Ok(line)
}

fn down_report(key: &str, existed: bool) -> Result<String> {
    anyhow::ensure!(existed, "no box {key}");
    Ok(format!("removed {key}"))
}

fn worktree_unknown(key: &str) -> String {
    format!("teardown {key}: worktree unknown (no state.json, no /work mount), so it can't be verified; \
        remove data/boxes/{key} after checking the worktree yourself")
}

/// Inner stack down, box removed, then the worktree verified from the host (as the host user)
/// and fixed by a one-shot container if needed. Dirty after that is an error for the user.
/// Works from state.json when the container is already gone (a retry after a dirty Err).
/// Caller holds the key lock.
async fn teardown_locked(root: &Path, key: &str) -> Result<()> {
    let dir = box_dir(root, key);
    // First: an unreadable state.json stops teardown before anything is removed.
    let state = read_state(&dir).with_context(|| format!("teardown {key}"))?;
    let info = list()?.into_iter().find(|b| b.key == key);
    if info.is_none() && !dir.exists() {
        return box_net_down(key);
    }
    let (uid, gid) = ids()?;
    let mut wt = state.as_ref().map(|s| s.wt.clone()).unwrap_or_default();
    // `proxy` boxes (either version) have a key; `open` and egress-era boxes have none.
    let mut proxy_key = state.as_ref().and_then(|s| s.proxy_key.clone()).unwrap_or_default();
    if let Some(info) = &info {
        if wt.is_empty() {
            wt = String::from_utf8_lossy(&docker(&["inspect", "-f", &mount_source_format("/work"), &box_name(key)])?.stdout).trim().to_string();
        }
        if proxy_key.is_empty() {
            proxy_key = info.proxy_key.clone();
        }
        let mut usable = info.running;
        if !info.running {
            let _ = docker(&["start", &box_name(key)]);
            for _ in 0..40 {
                if docker(&["exec", &box_name(key), "docker", "info"])?.status.success() { usable = true; break; }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if usable {
            match in_box(key, RESET_SCRIPT, Duration::from_secs(300)).await {
                Ok((true, _)) => {}
                Ok((false, out)) => eprintln!("teardown {key}: reset failed: {}", scrub(root, key, out.trim())),
                Err(e) => eprintln!("teardown {key}: reset failed: {}", scrub(root, key, &format!("{e:#}"))),
            }
            let roots = sweep_roots(root, key)?;
            let _ = in_box(key, &sweep_script(uid, gid, &roots.iter().map(String::as_str).collect::<Vec<_>>()), Duration::from_secs(300)).await;
        } else {
            eprintln!("teardown {key}: box could not be started, removing it without a sweep");
        }
        // Remove first: after this no box process can still write into the worktree.
        let out = docker(&["rm", "-f", &box_name(key)])?;
        anyhow::ensure!(out.status.success(), "docker rm {}: {}", box_name(key), String::from_utf8_lossy(&out.stderr).trim());
    }
    box_net_down(key)?;
    anyhow::ensure!(!wt.is_empty(), "{}", worktree_unknown(key));
    let peers = state.map(|s| s.peers).unwrap_or_default();
    verify_worktrees(root, key, &dir, &wt, &peers, uid, gid).await?;
    // The key is a file name; dat-proxy itself only accepts these characters.
    if !proxy_key.is_empty() && proxy_key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        let _ = std::fs::remove_file(allowlist_path(root, &proxy_key));
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// The primary's worktree, then each peer's `state.json` recorded, each with its placeholders.
async fn verify_worktrees(root: &Path, key: &str, dir: &Path, wt: &str, peers: &[StatePeer], uid: u32, gid: u32) -> Result<()> {
    verify_worktree(root, key, wt, &dir.join("placeholders.json"), uid, gid).await?;
    for p in peers {
        verify_worktree(root, key, &p.wt, &dir.join(format!("placeholders-{}.json", p.repo)), uid, gid).await
            .with_context(|| format!("peer {}", p.repo))?;
    }
    Ok(())
}

/// The host's check of a worktree once nothing can write to it: Docker's empty root-owned
/// `files:` mount points are dropped first (they would be flagged), then root-owned or setuid
/// files are fixed by a one-shot container. Dirty after that is an error for the user.
async fn verify_worktree(root: &Path, key: &str, wt: &str, placeholders: &Path, uid: u32, gid: u32) -> Result<()> {
    if let Ok(list) = std::fs::read_to_string(placeholders) {
        let rels: Vec<String> = serde_json::from_str(&list).unwrap_or_default();
        remove_placeholders(Path::new(wt), &rels);
    }
    // A vanished worktree is clean; mounting it would make dockerd create a root-owned dir.
    if Path::new(wt).exists() {
        let mut dirty = host_dirty(Path::new(wt), uid)?;
        if dirty.is_some() {
            let fixer = format!("dat-fix-{key}");
            let _ = docker(&["rm", "-f", &fixer]); // a fixer left by a killed teardown
            let fix = fixer_args(key, wt, uid, gid);
            let (ok, text) = docker_async(&fix, Duration::from_secs(600)).await?;
            if !ok {
                eprintln!("teardown {key}: fixer failed: {}", scrub(root, key, text.trim()));
                let _ = docker(&["rm", "-f", &fixer]);
            }
            dirty = host_dirty(Path::new(wt), uid)?;
        }
        if let Some(bad) = dirty {
            bail!("worktree {wt} still has root-owned or setuid files after teardown of {key}: {}", scrub(root, key, &bad));
        }
    }
    Ok(())
}

/// Reaper retry delay after `failures` consecutive failed teardowns: 1, 2, 4 … minutes, at most 30.
pub fn backoff_secs(failures: u32) -> u64 {
    (60u64 << failures.saturating_sub(1).min(5)).min(1800)
}

/// data/boxes/<key>/next_try: "<unix secs> <consecutive failures>".
fn read_next_try(root: &Path, key: &str) -> Option<(u64, u32)> {
    let s = std::fs::read_to_string(box_dir(root, key).join("next_try")).ok()?;
    let mut f = s.split_whitespace();
    Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
}

/// False while a failed teardown of `key` backs off. A successful teardown removes the box dir,
/// which resets it.
fn reap_due(root: &Path, key: &str, now: u64) -> bool {
    read_next_try(root, key).is_none_or(|(at, _)| now >= at)
}

/// Keeps the last teardown error in data/boxes/<key>/last_error and schedules the next try;
/// true if the error differs from the previous one (one event per distinct failure).
fn note_failure(root: &Path, key: &str, err: &str, now: u64) -> bool {
    let dir = box_dir(root, key);
    let _ = std::fs::create_dir_all(&dir);
    let failures = read_next_try(root, key).map_or(0, |(_, n)| n).saturating_add(1);
    let _ = std::fs::write(dir.join("next_try"), format!("{} {failures}", now + backoff_secs(failures)));
    let p = dir.join("last_error");
    if std::fs::read_to_string(&p).is_ok_and(|s| s == err) { return false; }
    let _ = std::fs::write(&p, err);
    true
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A reaper teardown that failed: (key, error, error text changed since the last attempt).
pub type ReapFailure = (String, String, bool);

/// The teardown loop of `reap`: tries every candidate and carries on past failures. `teardown`
/// runs with the key lock held.
async fn reap_with<F, Fut>(root: &Path, boxes: &[BoxInfo], keep: impl Fn(&str) -> bool, now: u64, teardown: F) -> (Vec<String>, Vec<ReapFailure>)
where F: Fn(String) -> Fut, Fut: std::future::Future<Output = Result<()>> {
    let (mut removed, mut failed) = (Vec::new(), Vec::new());
    let mut candidates: Vec<String> = boxes.iter().filter(|b| b.managed && !keep(&b.key)).map(|b| b.key.clone()).collect();
    if let Ok(entries) = std::fs::read_dir(root.join("data/boxes")) {
        for e in entries.flatten() {
            let key = e.file_name().to_string_lossy().into_owned();
            if key.starts_with('.') || key.ends_with(".lock") || !e.path().is_dir() || boxes.iter().any(|b| b.key == key) { continue; }
            match read_state(&e.path()) {
                Ok(s) => if s.is_some_and(|s| s.managed) && !keep(&key) { candidates.push(key); },
                // Kept: teardown would refuse it too.
                Err(e) => eprintln!("reaper: leaving data/boxes/{key}: {e:#}"),
            }
        }
    }
    for key in candidates {
        if !reap_due(root, &key, now) { continue; } // backing off after failures
        let result = match try_lock_key(root, &key) {
            Ok(None) => continue, // in use by a run right now
            Ok(Some(_lock)) => teardown(key.clone()).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => removed.push(key),
            Err(e) => {
                let err = format!("{e:#}");
                let changed = note_failure(root, &key, &err, now);
                failed.push((key, err, changed));
            }
        }
    }
    (removed, failed)
}

/// Removes every managed box whose run no longer needs one (`keep` says which runs do).
/// Also finishes teardowns that removed the container but left the box dir (worktree was dirty),
/// and removes box networks, egress containers and box allowlists nothing owns any more.
/// Skips boxes a run holds the lock for. `owned_only` (a worker daemon): only boxes this root
/// made, and no orphan passes, since a laptop on the same Docker owns the rest.
pub async fn reap(root: &Path, keep: impl Fn(&str) -> bool, owned_only: bool) -> Result<(Vec<String>, Vec<ReapFailure>)> {
    let listed = list()?;
    // Never another root's (one Docker, several roots); unlabelled ones as before.
    let boxes: Vec<BoxInfo> = listed.iter()
        .filter(|b| crate::runner::root_match_columns(root, &b.root) != crate::runner::RootMatch::Theirs)
        .filter(|b| !owned_only || box_dir(root, &b.key).exists()).cloned().collect();
    let (removed, mut failed) = reap_with(root, &boxes, &keep, unix_now(), |key| async move { teardown_locked(root, &key).await }).await;
    if owned_only {
        return Ok((removed, failed));
    }
    let cols = crate::runner::PS_ROOT_COLUMNS;
    let nets = docker(&["network", "ls", "--filter", "label=dat.box", "--format", &format!("{{{{.Label \"dat.box\"}}}}\t{cols}")])?;
    let egress = docker(&["ps", "-a", "--filter", "label=dat.egress", "--format", &format!("{{{{.Label \"dat.egress\"}}}}\t{cols}")])?;
    let labelled: Vec<(String, RootMatch)> = [nets, egress].iter()
        .flat_map(|o| String::from_utf8_lossy(&o.stdout).lines().map(|l| {
            let (key, rest) = l.split_once('\t').unwrap_or((l, ""));
            (key.trim().to_string(), crate::runner::root_match_columns(root, rest))
        }).collect::<Vec<_>>())
        .collect();
    for key in orphan_keys(labelled, &listed, |k| box_dir(root, k).exists(), &keep) {
        if let Ok(Some(_lock)) = try_lock_key(root, &key) {
            if !box_dir(root, &key).exists() && !list()?.iter().any(|b| b.key == key) {
                if let Err(e) = box_net_down(&key) { failed.push((key.clone(), format!("{e:#}"), false)); }
            }
        }
    }
    reap_allowlists(root)?;
    Ok((removed, failed))
}

/// Keys with a box network or egress container but no box, no box dir, and not kept: a kept key
/// may be a box being created, whose network exists before its container. Never another root's
/// (one Docker, several roots: it may be creating that box right now); unlabelled ones as before.
fn orphan_keys(labelled: Vec<(String, RootMatch)>, boxes: &[BoxInfo], has_dir: impl Fn(&str) -> bool, keep: impl Fn(&str) -> bool) -> Vec<String> {
    let mut labelled: Vec<String> = labelled.into_iter().filter(|(_, m)| *m != RootMatch::Theirs).map(|(k, _)| k).collect();
    labelled.retain(|k| !k.is_empty());
    labelled.sort();
    labelled.dedup();
    labelled.retain(|k| !boxes.iter().any(|b| &b.key == k) && !has_dir(k) && !keep(k));
    labelled
}

/// Removes this root's `proxy` box allowlists no box claims (a teardown killed midway). File
/// names are read before the live keys: a box writes state.json before its allowlist, so a new
/// box's file is always claimed. Only this root's box dirs are read, so another root's files
/// (one proxy dir, several roots) are left alone by their name.
fn reap_allowlists(root: &Path) -> Result<()> {
    reap_allowlists_with(root, list)
}

/// `reap_allowlists` with the live boxes from `boxes`. A box dir whose state.json can't be
/// read may claim any file: then nothing is removed this round.
fn reap_allowlists_with(root: &Path, boxes: impl FnOnce() -> Result<Vec<BoxInfo>>) -> Result<()> {
    let own = own_proxy_prefix(root)?;
    let Ok(entries) = std::fs::read_dir(root.join("data/proxy/allow")) else { return Ok(()) };
    let files: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let mut live: Vec<String> = boxes()?.into_iter().map(|b| b.proxy_key).collect();
    if let Ok(dirs) = std::fs::read_dir(root.join("data/boxes")) {
        for d in dirs.flatten() {
            // Flock files (`K.lock`, `.admit.lock`) sit beside the box dirs; only dirs are boxes.
            if !d.file_type().is_ok_and(|t| t.is_dir()) { continue; }
            match read_state(&d.path()) {
                Ok(s) => live.extend(s.and_then(|s| s.proxy_key)),
                Err(e) => {
                    eprintln!("reaper: keeping every box allowlist: {e:#}");
                    return Ok(());
                }
            }
        }
    }
    for f in orphan_allowlists(&files, &live, &own) {
        let _ = std::fs::remove_file(allowlist_path(root, &f));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_secret_cut_by_the_tail_leaves_no_fragment() {
        let secret = "SECRETVALUE-abcdefgh";
        let text = format!("{secret}{}", "y".repeat(5990)); // tail cuts 10 bytes into the secret
        let out = finish_output(&text, &[secret.to_string()]);
        assert!(!out.contains(&secret[10..]) && !out.contains(&secret[10..14]), "{}", &out[..30]);
    }

    #[test]
    fn gate_output_is_redacted() {
        let out = finish_output("npm ERR glpat-abcdefgh12345 denied", &["glpat-abcdefgh12345".to_string()]);
        assert!(out.contains("[redacted]") && !out.contains("glpat-"), "{out}");
    }

    use std::path::PathBuf;

    fn compose_repo() -> Repo {
        serde_yaml::from_str("vcs: local\negress: [repo.packagist.org]\nstack: {compose: docker-compose.yml, service: app, user: '1000', workdir: /var/docker/backend, cpus: 8}").unwrap()
    }

    #[test]
    fn leftover_gates_go_in_every_inner_container() {
        // The box side, against a fake inner docker: two gate containers, two services.
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path();
        crate::worker::testing::write_script(&bin.join("docker"), "#!/bin/sh\n[ \"$1\" = noop ] && exit 0\n\
            d=$(dirname \"$0\"); printf '%s\\n' \"$*\" >> \"$d/inner.log\"\n\
            case \"$*\" in 'ps -aq --filter name=^dat-gate-') echo g1; echo g2 ;; 'ps -q') echo s1; echo s2 ;; \
            exec*) [ \"$4\" = \"$(cat \"$d/fail_in\" 2>/dev/null)\" ] && exit 1 ;; esac; exit 0\n");
        let args = leftover_gates_args("K");
        assert_eq!(&args[..5], ["exec", "dat-box-K", "sh", "-c", LEFTOVER_GATES]);
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let run = || std::process::Command::new("sh").args(&args[3..]).env("PATH", &path).status().unwrap().success();
        assert!(run());
        let log = std::fs::read_to_string(bin.join("inner.log")).unwrap();
        assert!(log.contains("rm -f g1 g2\n"), "{log}");
        for s in ["s1", "s2"] {
            assert!(log.contains(&format!("exec -u 0 {s} sh -c {}", kill_marked("DAT_GATE=.*"))), "{s}: {log}");
        }
        std::fs::write(bin.join("fail_in"), "s1").unwrap();
        assert!(!run(), "a container it could not clean fails the whole stop");
        assert!(kill_marked("DAT_GATE=.*").contains("grep -qx 'DAT_GATE=.*'"));
    }

    #[test]
    fn sink_kinds_lists_every_kind_this_module_emits() {
        let src = [include_str!("stack.rs"), include_str!("boxshell/mod.rs")].concat();
        let mut found = vec![];
        for pat in ["sink)(\"", "sink(\""] {
            for rest in src.split(pat).skip(1) {
                found.push(rest.split('"').next().unwrap());
            }
        }
        assert!(found.len() >= SINK_KINDS.len(), "{found:?}");
        for k in found {
            assert!(SINK_KINDS.contains(&k), "{k} is emitted but not in SINK_KINDS: a worker's {k} would be dropped");
        }
    }

    #[test]
    fn build_cmd_shows_step_output() {
        let args = BTreeMap::from([("DOCKER_UID".to_string(), "1000".to_string())]);
        assert_eq!(build_cmd(None, "ssp-app:latest", &args, "_docker/app"),
            "docker build --network host --progress=plain -t 'ssp-app:latest' --build-arg 'DOCKER_UID=1000' '_docker/app'");
        let c = build_cmd(Some("ci/Dockerfile"), DOCKERFILE_TAG, &BTreeMap::new(), ".");
        assert_eq!(c, "docker build --network host --progress=plain -f 'ci/Dockerfile' -t 'dat-stack:latest' '.'");
    }

    #[test]
    fn box_run_args_are_locked_down() {
        let repo = compose_repo();
        let files = vec![(PathBuf::from("/src/.env"), ".env".to_string())];
        let cs = [primary(&repo)];
        let open = BoxSpec { key: "AYM-1", repo_name: "aym", memory: 10 << 30, cpus: 8.0,
            checkouts: &cs, volume: "dat-boxcache-aym-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/AYM-1"), files: &[files], managed: true,
            storage_driver: Some("overlay2") };
        let proxied = BoxSpec { proxy_key: Some("box-k123"), ..open };
        for spec in [&open, &proxied] {
            locked_down(spec);
        }
        // Open mode: no proxy at all.
        let a = box_run_args(&open).join(" ");
        assert!(a.contains("--label dat.root=/root "), "the agent start freezes only its own root's boxes: {a}");
        assert!(!a.contains("PROXY") && !a.contains("proxykey") && !a.contains("dat-proxy"), "{a}");
        // Proxy mode: the proxy env with the box's key, and the key label for teardown.
        let a = box_run_args(&proxied).join(" ");
        for want in ["--label dat.proxykey=box-k123", "-e HTTPS_PROXY=http://box-k123:x@dat-proxy:3128", "-e https_proxy=http://box-k123:x@dat-proxy:3128",
            "-e HTTP_PROXY=http://box-k123:x@dat-proxy:3128", "-e http_proxy=http://box-k123:x@dat-proxy:3128", "-e NO_PROXY=localhost,127.0.0.1"] {
            assert!(a.contains(want), "missing {want:?} in {a}");
        }
    }

    fn locked_down(spec: &BoxSpec) {
        let a = box_run_args(spec).join(" ");
        assert!(a.ends_with("--host=unix:///var/run/docker.sock --storage-driver=overlay2"), "{a}");
        for want in ["--runtime=sysbox-runc", "--network dat-box-AYM-1", "--label dat.box=AYM-1", "--label dat.repo=aym",
            "--label dat.memory=10737418240", "--label dat.boxcache=dat-boxcache-aym-0", "--label dat.managed=true",
            "--memory 10737418240", "--cpus 8", "--pids-limit 8192",
            "-v /wt/AYM-1:/work", "-v dat-boxcache-aym-0:/var/lib/docker", "-v /src/.env:/work/.env:ro",
            "-v /root/data/boxes/AYM-1:/dat:ro", "--entrypoint dockerd dat/box --host=unix:///var/run/docker.sock"] {
            assert!(a.contains(want), "missing {want:?} in {a}");
        }
        for banned in ["--privileged", "docker.sock:", "-p ", "--publish", "--cap-add", "--device", "--security-opt", "--userns=host",
            "--network host", "tcp://", "dat-agents"] {
            assert!(!a.contains(banned), "{banned:?} in {a}");
        }
        // Whatever the spelling, the box never joins the host network (exec_args does, inside the box).
        let args = box_run_args(spec);
        assert!(args.windows(2).all(|w| !(w[0] == "--network" && w[1] == "host")) && !args.iter().any(|x| x == "--net=host" || x == "--network=host"), "{args:?}");
    }

    fn primary(repo: &Repo) -> Checkout {
        Checkout::primary("aym", Path::new("/wt/AYM-1"), repo.stack.as_ref().unwrap())
    }

    #[test]
    fn one_checkout_gives_todays_compose_commands() {
        let repo = compose_repo();
        let c = primary(&repo);
        assert_eq!((c.mount.as_str(), c.project.as_deref(), c.override_path().as_str(), c.cache_root().as_str()),
            ("/work", None, "/dat/override.yml", "/var/lib/docker/dat-cache"));
        assert!(c.is_primary());
        assert_eq!(compose_sh(&c, "c.yml", "", false, "config --format json"), "docker compose -f 'c.yml' config --format json");
        assert_eq!(compose_sh(&c, "c.yml", "--progress plain", true, "build"), "docker compose --progress plain -f 'c.yml' -f /dat/override.yml build");
        assert_eq!(compose_sh(&c, "c.yml", "", true, "up -d"), "docker compose -f 'c.yml' -f /dat/override.yml up -d");
        assert_eq!(in_box_args("K", "/work", &[], "true"), ["exec", "-w", "/work", "dat-box-K", "sh", "-c", "true"]);
    }

    #[test]
    fn one_checkout_gives_todays_sweep_and_teardown_commands() {
        assert_eq!(sweep_script(1000, 1001, &["/work"]),
            "find /work -xdev ! -user 1000 -exec chown -h 1000:1001 {} + ; find /work -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
        assert_eq!(owner_check_script(1000, &["/work"]), "find /work -xdev ! -user 1000 -print -quit");
        assert_eq!(setuid_check(&["/work"]), "find /work -xdev -perm /6000 -print -quit");
        assert_eq!(mount_source_format("/work"), "{{range .Mounts}}{{if eq .Destination \"/work\"}}{{.Source}}{{end}}{{end}}");
        assert_eq!(fixer_args("K-1", "/wt/K-1", 1000, 1001),
            ["run", "--rm", "--name", "dat-fix-K-1", "--runtime=sysbox-runc", "--network", "none", "-v", "/wt/K-1:/work",
             "--entrypoint", "sh", "dat/box", "-c", &sweep_script(1000, 1001, &["/work"])]);
    }

    #[test]
    fn box_run_args_for_one_checkout_are_todays() {
        let repo = compose_repo();
        let cs = [primary(&repo)];
        let files = vec![vec![(PathBuf::from("/src/.env"), ".env".to_string())]];
        let spec = BoxSpec { key: "AYM-1", repo_name: "aym", memory: 10 << 30, cpus: 8.0,
            checkouts: &cs, volume: "dat-boxcache-aym-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/AYM-1"),
            files: &files, managed: true, storage_driver: Some("overlay2") };
        let mut want: Vec<String> = ["run", "-d", "--name", "dat-box-AYM-1", "--runtime=sysbox-runc", "--network", "dat-box-AYM-1",
            "--label", "dat.box=AYM-1", "--label", "dat.repo=aym", "--label", "dat.memory=10737418240",
            "--label", "dat.boxcache=dat-boxcache-aym-0", "--label", "dat.managed=true",
            "--memory", "10737418240", "--cpus", "8", "--pids-limit", "8192"].map(String::from).to_vec();
        want.extend(crate::runner::root_labels(Path::new("/root")));
        want.extend(["-v", "/wt/AYM-1:/work", "-v", "dat-boxcache-aym-0:/var/lib/docker", "-v", "/src/.env:/work/.env:ro",
            "-v", "/root/data/boxes/AYM-1:/dat:ro", "--entrypoint", "dockerd", "dat/box", "--host=unix:///var/run/docker.sock",
            "--storage-driver=overlay2"].map(String::from));
        assert_eq!(box_run_args(&spec), want);
    }

    #[test]
    fn exec_args_for_compose_and_dockerfile() {
        let repo = compose_repo();
        assert_eq!(exec_args("AYM-1", &primary(&repo), "vendor/bin/codecept run", "g1", None, None),
            ["exec", "-w", "/work", "dat-box-AYM-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
             "exec", "-T", "-e", "DAT_GATE=g1", "-u", "1000", "-w", "/var/docker/backend", "app", "sh", "-c", "vendor/bin/codecept run"]);
        let df: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
        assert_eq!(exec_args("K", &Checkout::primary("k", Path::new("/wt/K"), df.stack.as_ref().unwrap()), "make test", "g2", None, None),
            ["exec", "-w", "/work", "dat-box-K", "docker", "run", "--rm", "--name", "dat-gate-g2", "--network", "host", "-v", "/work:/work",
             "-w", "/work", DOCKERFILE_TAG, "sh", "-c", "make test"]);
    }

    #[test]
    fn exec_args_for_another_service() {
        let repo = compose_repo();
        let c = primary(&repo);
        let a = exec_args("K", &c, "ls", "g1", Some("db"), None);
        assert!(a.windows(2).any(|w| w == ["exec", "-T"]) && a.iter().any(|x| x == "db"), "{a:?}");
        assert!(!a.iter().skip(8).any(|x| x == "-w" || x == "-u"), "{a:?}");
        assert_eq!(a.last().unwrap(), "ls");
        assert!(exec_args("K", &c, "ls", "g1", None, None).contains(&"-u".to_string()));
    }

    #[test]
    fn timed_out_gates_are_killed_by_marker() {
        let repo = compose_repo();
        let s = &primary(&repo);
        let kill = kill_args("AYM-1", s, "g1");
        assert_eq!(kill[..16], ["exec", "-w", "/work", "dat-box-AYM-1", "docker", "compose", "-f", "docker-compose.yml", "-f", "/dat/override.yml",
             "exec", "-T", "-u", "0", "app", "sh"]);
        assert_eq!(kill[16], "-c");
        assert!(kill[17].contains("grep -qx 'DAT_GATE=g1'") && kill[17].contains("kill -9"), "{}", kill[17]);
        assert_eq!(restart_args("AYM-1", s).unwrap(), ["exec", "-w", "/work", "dat-box-AYM-1", "docker", "compose", "-f", "docker-compose.yml",
            "-f", "/dat/override.yml", "restart", "app"]);
        let df: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
        let s = &Checkout::primary("k", Path::new("/wt/K"), df.stack.as_ref().unwrap());
        assert_eq!(kill_args("K", s, "g2"), ["exec", "dat-box-K", "docker", "rm", "-f", "dat-gate-g2"]);
        assert!(restart_args("K", s).is_none());
    }

    #[test]
    fn compose_services_and_which_build() {
        let json = r#"{"name":"x","services":{"app":{"build":{"context":"."}},"redis":{"image":"redis:7"}}}"#;
        let i = compose_services(json).unwrap();
        assert_eq!((i.services, i.built), (vec!["app".to_string(), "redis".into()], vec!["app".to_string()]));
        assert!(compose_services("not json").is_err());
    }

    /// The box's exec output carries compose's stderr too: a warning line (an obsolete
    /// `version:`, as puppeteer-runner's file has) comes before the JSON.
    #[test]
    fn compose_warnings_before_the_json_are_skipped() {
        let out = "time=\"2026-11-11T21:39:28+01:00\" level=warning msg=\"docker-compose.yml: the attribute `version` is obsolete\"\n\
            {\"name\":\"x\",\"services\":{\"node\":{\"image\":\"n\"}}}\n";
        assert_eq!(compose_services(out).unwrap().services, ["node"]);
        assert!(compose_services("level=warning msg=x\nstill not json").is_err());
    }

    #[test]
    fn override_masks_sysfs_for_every_service() {
        use NetworkMode::*;
        let none = BTreeMap::new();
        assert_eq!(override_yaml(&["app".into(), "ch-1".into()], &[], Open, &none, CACHE_DIR, &["app".into(), "ch-1".into()], None),
            "services:\n  app:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n  ch-1:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n");
        let env = "    environment: {NO_PROXY: \"localhost,127.0.0.1,app,ch-1\", no_proxy: \"localhost,127.0.0.1,app,ch-1\"}\n";
        assert_eq!(override_yaml(&["app".into(), "ch-1".into()], &[], Proxy, &none, CACHE_DIR, &["app".into(), "ch-1".into()], None),
            format!("services:\n  app:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n{env}  ch-1:\n    tmpfs: [/sys/class/thermal, /sys/class/hwmon]\n{env}"));
        for mode in [Proxy, Open] {
            assert_eq!(override_yaml(&[], &[], mode, &none, CACHE_DIR, &[], None), "services: {}\n");
            let parsed: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["app".into(), "db".into()], &["app".into()], mode, &none, CACHE_DIR,
                &["app".into(), "db".into()], Some("10.9.0.2"))).unwrap();
            assert!(parsed["services"]["db"].get("build").is_none());
            // Never `network: host`: compose's bake refuses it without an entitlement a compose
            // file can't grant. RUN steps stay on the inner default bridge.
            assert!(parsed["services"]["app"]["build"].get("network").is_none(), "{parsed:?}");
            let np = &parsed["services"]["app"]["environment"]["no_proxy"];
            match mode {
                // That bridge has no DNS for dat-proxy: the build gets its address as a host entry.
                Proxy => {
                    assert_eq!(parsed["services"]["app"]["build"]["extra_hosts"], serde_yaml::from_str::<serde_yaml::Value>("[dat-proxy:10.9.0.2]").unwrap());
                    assert_eq!(np, "localhost,127.0.0.1,app,db");
                }
                // The default bridge reaches the internet directly.
                Open => {
                    assert!(parsed["services"]["app"].get("build").is_none(), "{parsed:?}");
                    assert!(parsed["services"]["app"].get("environment").is_none(), "{parsed:?}");
                }
            }
        }
    }

    #[test]
    fn override_mounts_cache_dirs_from_the_cache_volume() {
        let cache = BTreeMap::from([("app".to_string(), vec!["/root/.cache/composer".to_string(), "/tmp/x".into()])]);
        let parsed: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["app".into(), "db".into()], &[], NetworkMode::Open, &cache, CACHE_DIR, &["app".into(), "db".into()], None)).unwrap();
        assert_eq!(parsed["services"]["app"]["volumes"][0], "/var/lib/docker/dat-cache/app/0:/root/.cache/composer");
        assert_eq!(parsed["services"]["app"]["volumes"][1], "/var/lib/docker/dat-cache/app/1:/tmp/x");
        assert!(parsed["services"]["db"].get("volumes").is_none());
        assert!(!RESET_SCRIPT.contains("dat-cache"), "the reset keeps cache dirs");
    }

    #[test]
    fn proxy_config_and_allowlist() {
        let c: serde_json::Value = serde_json::from_str(&docker_config(&proxy_url("box-k"), &no_proxy(&["redis".into()]))).unwrap();
        assert_eq!(c["proxies"]["default"]["httpsProxy"], "http://box-k:x@dat-proxy:3128");
        assert_eq!(c["proxies"]["default"]["noProxy"], "localhost,127.0.0.1,redis");
        assert_eq!(no_proxy(&[]), "localhost,127.0.0.1");
        let hosts = allowlist(&[&compose_repo()]);
        for h in ["registry-1.docker.io", "auth.docker.io", "*.docker.com", "registry.npmjs.org", "repo.packagist.org"] {
            assert!(hosts.iter().any(|x| x == h), "{h}");
        }
        // Only this root's box allowlists nobody claims; agent job allowlists (no prefix) stay,
        // and so do another root's on the same proxy dir (it may be creating that box now) and
        // untagged ones from before roots tagged them.
        let files = ["box-r1-a", "box-r1-b", "0123abcd", "box-r1-c", "box-r2-d", "box-e"].map(String::from);
        assert_eq!(orphan_allowlists(&files, &["box-r1-b".into(), "".into()], "box-r1-"), ["box-r1-a", "box-r1-c"]);
    }

    #[test]
    fn box_proxy_keys_carry_their_roots_id() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ka = new_proxy_key(a.path()).unwrap();
        let prefix = own_proxy_prefix(a.path()).unwrap();
        assert_eq!(prefix, format!("box-{}-", crate::runner::root_id(a.path()).unwrap()));
        assert!(ka.starts_with(&prefix) && ka.len() > prefix.len(), "{ka}");
        assert!(ka.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "dat-proxy takes it: {ka}");
        assert_ne!(new_proxy_key(a.path()).unwrap(), ka);
        let kb = new_proxy_key(b.path()).unwrap();
        assert!(!kb.starts_with(&prefix), "{kb}");
        assert!(orphan_allowlists(&[ka.clone(), kb], &[], &prefix) == [ka]);
    }

    #[test]
    fn a_single_repo_target_has_one_checkout_at_work() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Target { target: None, root: tmp.path().into(), key: "K-1".into(), repo_name: "aym".into(), repo: compose_repo(),
            wt: PathBuf::from("/wt/K-1"), base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None, peers: vec![] };
        let cs = checkouts(&t).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!((cs[0].repo.as_str(), cs[0].wt.as_path(), cs[0].mount.as_str(), cs[0].project.as_deref()),
            ("aym", Path::new("/wt/K-1"), "/work", None));
        assert_eq!(sweep_roots(tmp.path(), "K-1").unwrap(), ["/work"]);
        assert_eq!(box_files(&t, &cs).unwrap(), vec![Vec::<(PathBuf, String)>::new()]);
    }

    fn peered_target(root: &Path) -> Target {
        let peer: Repo = serde_yaml::from_str("vcs: local\negress: [registry.npmjs.org, peer-only.example.net]\nstack: {compose: dc.yml, service: worker, memory: 2g, cpus: 2, cache: {worker: [/root/.npm]}, prepare: 'mkdir -p \"$DAT_CACHE/x\"'}").unwrap();
        Target { target: None, root: root.into(), key: "AYM-1".into(), repo_name: "aym".into(), repo: compose_repo(), wt: PathBuf::from("/wt/AYM-1"),
            base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None,
            peers: vec![PeerTarget { repo_name: "pr".into(), repo: peer, wt: PathBuf::from("/r/data/worktrees/peers/pr/AYM-1") , files: vec![], sha: None }] }
    }

    #[test]
    fn a_peer_gets_its_own_mount_project_override_and_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        assert_eq!(cs.len(), 2);
        let p = &cs[1];
        assert_eq!((p.mount.as_str(), p.project.as_deref(), p.override_path().as_str(), p.cache_root().as_str()),
            ("/peers/pr", Some("pr"), "/dat/override-pr.yml", "/var/lib/docker/dat-cache/pr"));
        assert_eq!(compose_sh(p, "dc.yml", "--progress plain", true, "build"),
            "docker compose -p 'pr' --progress plain -f 'dc.yml' -f /dat/override-pr.yml build");
        assert_eq!(exec_args("AYM-1", p, "ls", "g", None, None)[..12],
            ["exec", "-w", "/peers/pr", "dat-box-AYM-1", "docker", "compose", "-p", "pr", "-f", "dc.yml", "-f", "/dat/override-pr.yml"]);
        assert_eq!(restart_args("AYM-1", p).unwrap().last().unwrap(), "worker");
        let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Open, &p.stack.cache, &p.cache_root(), &["worker".into()], None)).unwrap();
        assert_eq!(y["services"]["worker"]["volumes"][0], "/var/lib/docker/dat-cache/pr/worker/0:/root/.npm");
        assert_eq!(in_box_args("AYM-1", "/peers/pr", &[("DAT_CACHE".into(), p.cache_root())], "true"),
            ["exec", "-e", "DAT_CACHE=/var/lib/docker/dat-cache/pr", "-w", "/peers/pr", "dat-box-AYM-1", "sh", "-c", "true"]);
        assert_eq!(sweep_script(1, 2, &["/work", "/peers/pr"]),
            "find /work /peers/pr -xdev ! -user 1 -exec chown -h 1:2 {} + ; find /work /peers/pr -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
        // The primary keeps today's names; compose_in_box names only a peer's project.
        assert_eq!((cs[0].mount.as_str(), cs[0].override_path().as_str(), cs[0].cache_root().as_str()),
            ("/work", "/dat/override.yml", "/var/lib/docker/dat-cache"));
        assert_eq!(compose_in_box("AYM-1", p, "dc.yml"),
            ["exec", "-w", "/peers/pr", "dat-box-AYM-1", "docker", "compose", "-p", "pr", "-f", "dc.yml", "-f", "/dat/override-pr.yml"]);
        assert_eq!(compose_in_box("AYM-1", &cs[0], "dc.yml"),
            ["exec", "-w", "/work", "dat-box-AYM-1", "docker", "compose", "-f", "dc.yml", "-f", "/dat/override.yml"]);
    }

    #[test]
    fn the_shell_runs_in_the_named_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let t = peered_target(tmp.path());
        assert_eq!(shell_checkout(&t, None).unwrap().mount, "/work");
        assert_eq!(shell_checkout(&t, Some("pr")).unwrap().mount, "/peers/pr");
        assert_eq!(shell_checkout(&t, Some("aym")).unwrap().mount, "/work", "the primary by name");
        let e = shell_checkout(&t, Some("nope")).unwrap_err().to_string();
        assert!(e.contains("nope is not a peer of this run"), "{e}");
    }

    #[test]
    fn job_wt_is_the_target_checkouts_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let t = peered_target(tmp.path());
        assert_eq!(t.job_wt().unwrap(), Path::new("/wt/AYM-1"));
        let own = Target { target: Some("aym".into()), ..t.clone() };
        assert_eq!(own.job_wt().unwrap(), Path::new("/wt/AYM-1"), "the primary by name");
        let peer = Target { target: Some("pr".into()), ..t.clone() };
        assert_eq!(peer.job_wt().unwrap(), Path::new("/r/data/worktrees/peers/pr/AYM-1"));
        assert_eq!(peer.wt, Path::new("/wt/AYM-1"), "wt stays the primary's");
        let spec = crate::executor::GateSpec { key: "AYM-1".into(), repo_name: "aym".into(), repo: t.repo.clone(), wt: t.wt.clone(), base_sha: None,
            managed: true, files: vec![], peers: t.peers.clone(), target: Some("pr".into()) };
        assert_eq!(spec.job_wt().unwrap(), peer.job_wt().unwrap());
        assert!(Target { target: Some("nope".into()), ..t.clone() }.job_wt().is_err(), "an unknown target is never the primary");
        assert!(serde_json::to_value(crate::executor::GateSpec { target: None, ..spec }).unwrap().get("target").is_none());
    }

    #[test]
    fn a_gate_targets_a_peer_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = peered_target(tmp.path());
        t.peers[0].repo.commands.test = Some("npm test".into());
        t.target = Some("pr".into());
        let c = t.target_checkout().unwrap();
        assert_eq!((c.mount.as_str(), c.project.as_deref()), ("/peers/pr", Some("pr")));
        assert_eq!(exec_args("AYM-1", &c, "npm test", "g", None, None)[..8],
            ["exec", "-w", "/peers/pr", "dat-box-AYM-1", "docker", "compose", "-p", "pr"]);
        assert_eq!(t.target_repo().unwrap().commands.test.as_deref(), Some("npm test"), "the peer's commands");
        t.target = None;
        assert_eq!(t.target_checkout().unwrap().mount, "/work");
        assert!(t.target_repo().unwrap().commands.test.is_none(), "the primary's own");
        t.target = Some("nope".into());
        assert!(t.target_checkout().is_err() && t.target_repo().is_err());
    }

    #[test]
    fn a_peer_refresh_stops_sweeps_rebuilds_and_recreates() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        let p = &cs[1];
        assert_eq!(refresh_steps(p, "dc.yml"), [
            "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml stop".to_string(),
            "docker compose -p 'pr' --progress plain -f 'dc.yml' -f /dat/override-pr.yml build".into(),
            "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml up -d --force-recreate".into(),
        ]);
        assert_eq!(peer_ps(p, "dc.yml"), "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml ps -a --format json");
    }

    #[test]
    fn a_running_box_is_always_swept_before_a_refresh_and_only_a_ready_one_rebuilt() {
        assert_eq!(refresh_phases(true, true), (true, true));
        assert_eq!(refresh_phases(true, false), (true, false), "half-built: swept, rebuilt by the next ensure");
        assert_eq!(refresh_phases(false, true), (false, false));
        assert_eq!(refresh_phases(false, false), (false, false));
    }

    #[tokio::test]
    async fn only_a_peer_of_the_run_is_refreshed_and_a_run_without_peers_has_none_to_check() {
        let tmp = tempfile::tempdir().unwrap();
        let e = refresh_peer(&peered_target(tmp.path()), "aym", "abc").await.unwrap_err();
        assert_eq!(e.to_string(), "peer aym: not part of this run");
        let t = Target { peers: vec![], ..peered_target(tmp.path()) };
        check_peers(&t).await.unwrap();
    }

    #[test]
    fn a_failed_recovery_is_down_even_when_the_second_look_is_clean() {
        let e = recovery_verdict("pr", "echo", Some("no such image".into()), None).unwrap_err().to_string();
        assert_eq!(e, "peer pr: echo is down (up -d failed: no such image)");
        let e = recovery_verdict("pr", "echo", Some("x".into()), Some("db".into())).unwrap_err().to_string();
        assert_eq!(e, "peer pr: db is down (up -d failed: x)");
        let e = recovery_verdict("pr", "echo", None, Some("echo".into())).unwrap_err().to_string();
        assert_eq!(e, "peer pr: echo is down");
        recovery_verdict("pr", "echo", None, None).unwrap();
    }

    #[test]
    fn compose_warnings_around_a_ps_listing_are_not_json() {
        let out = "time=\"x\" level=warning msg=\"version is obsolete\"\n{\"Service\":\"w\",\"State\":\"exited\",\"ExitCode\":2}\n";
        assert_eq!(ps_listing(out), "{\"Service\":\"w\",\"State\":\"exited\",\"ExitCode\":2}");
        assert_eq!(crate::peers::peer_down(&ps_listing(out), "w").unwrap().as_deref(), Some("w"));
        assert_eq!(ps_listing("[]"), "[]");
    }

    #[test]
    fn a_peer_without_a_compose_stack_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = peered_target(tmp.path());
        t.peers[0].repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile}").unwrap();
        assert_eq!(checkouts(&t).unwrap_err().to_string(), "peer pr: has no compose `stack:`");
        t.peers[0].repo = serde_yaml::from_str("vcs: local").unwrap();
        assert_eq!(checkouts(&t).unwrap_err().to_string(), "peer pr: has no compose `stack:`");
    }

    #[test]
    fn box_run_args_mount_each_peer_and_its_files_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let t = peered_target(tmp.path());
        let cs = checkouts(&t).unwrap();
        let files = vec![vec![(PathBuf::from("/src/.env"), ".env".to_string())], vec![(PathBuf::from("/psrc/.env"), ".env".to_string())]];
        let spec = BoxSpec { key: "AYM-1", repo_name: "aym", memory: 1 << 30, cpus: 8.0, checkouts: &cs,
            volume: "dat-boxcache-aym-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/AYM-1"), files: &files, managed: true, storage_driver: None };
        let a = box_run_args(&spec).join(" ");
        let at = |s: &str| a.find(s).unwrap_or_else(|| panic!("missing {s:?} in {a}"));
        assert!(at("-v /wt/AYM-1:/work ") < at("-v dat-boxcache-aym-0:/var/lib/docker ") && at("-v /src/.env:/work/.env:ro") < at("-v /r/data/worktrees/peers/pr/AYM-1:/peers/pr ")
            && at("-v /r/data/worktrees/peers/pr/AYM-1:/peers/pr ") < at("-v /psrc/.env:/peers/pr/.env:ro") && at("-v /psrc/.env:/peers/pr/.env:ro") < at("-v /root/data/boxes/AYM-1:/dat:ro"), "{a}");
    }

    #[test]
    fn a_failing_peer_step_is_a_box_failure_naming_the_peer() {
        let c = Checkout::peer("pr", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
        let e = peer_setup_err(&c, Step::ComposeUp.fail(anyhow::anyhow!("compose up failed:\nport is already allocated")));
        let SetupErr::Infra(e) = e else { panic!("a peer's failure escalates, never reaches the implementer") };
        assert_eq!(format!("{e:#}"), "peer pr: compose up failed:\nport is already allocated");
        let primary = Checkout::primary("aym", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
        assert!(matches!(peer_setup_err(&primary, Step::ComposeUp.fail(anyhow::anyhow!("x"))), SetupErr::Gate(_)), "the primary's stays branch-caused");
        let SetupErr::Infra(e) = peer_setup_err(&c, Step::PreloadHost.fail(anyhow::anyhow!("x: preload host failed"))) else { panic!("Infra stays Infra") };
        assert_eq!(format!("{e:#}"), "peer pr: x: preload host failed");
    }

    #[test]
    fn a_peers_files_come_from_its_own_source_and_must_be_ignored_in_its_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
        for d in [&src, &wt] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(src.join(".env"), "P=1\n").unwrap();
        git_in(&src, &["init", "-q"]);
        std::fs::write(src.join(".gitignore"), ".env\n").unwrap();
        git_in(&wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), ".env\n").unwrap();
        let mut t = peered_target(tmp.path());
        t.peers[0].wt = wt.clone();
        t.peers[0].repo = serde_yaml::from_str(&format!("vcs: local\nsource: {}\nstack: {{compose: dc.yml, service: worker, files: [.env]}}", src.display())).unwrap();
        let cs = checkouts(&t).unwrap();
        assert_eq!(box_files(&t, &cs).unwrap(), vec![vec![], vec![(src.join(".env"), ".env".to_string())]]);
        std::fs::write(wt.join(".gitignore"), "").unwrap();
        let e = format!("{:#}", box_files(&t, &cs).unwrap_err());
        assert!(e.starts_with("peer pr: ") && e.contains("not ignored"), "{e}");
        t.peers[0].repo.source = None;
        let e = box_files(&t, &checkouts(&t).unwrap()).unwrap_err().to_string();
        assert_eq!(e, "peer pr: `files:` needs the repository's `source` checkout");
    }

    #[test]
    fn two_repos_preloading_one_image_name_is_a_setup_error_naming_both() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = peered_target(tmp.path());
        t.repo = serde_yaml::from_str("vcs: local\nstack: {compose: dc.yml, service: app, preload_images: [redis, {image: app-base, context: docker/base}]}").unwrap();
        t.peers[0].repo = serde_yaml::from_str("vcs: local\nstack: {compose: dc.yml, service: worker, preload_images: [redis]}").unwrap();
        // One host image under one name: preloaded twice, the same either way.
        preload_clash(&checkouts(&t).unwrap()).unwrap();
        t.peers[0].repo = serde_yaml::from_str("vcs: local\nstack: {compose: dc.yml, service: worker, preload_images: [{image: app-base, context: base}]}").unwrap();
        assert_eq!(preload_clash(&checkouts(&t).unwrap()).unwrap_err().to_string(),
            "preload image app-base: aym and peer pr both preload it, and the box holds one app-base:latest; rename one");
        t.peers[0].repo = serde_yaml::from_str("vcs: local\nstack: {compose: dc.yml, service: worker, preload_images: [app-base]}").unwrap();
        assert!(preload_clash(&checkouts(&t).unwrap()).is_err(), "a built image and a plain one of the same name clash too");
    }

    #[test]
    fn a_peered_box_sums_memory_and_cpus() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        let (mem, cpus) = box_resources(&cs).unwrap();
        let primary = crate::profile::parse_bytes(&compose_repo().stack.unwrap().memory).unwrap();
        assert_eq!((mem, cpus), (primary + (2 << 30), 8.0 + 2.0));
        assert_eq!(box_resources(&cs[..1]).unwrap(), (primary, 8.0), "one checkout: the stack's own");
    }

    #[test]
    fn no_proxy_lists_services_aliases_and_container_names_of_every_project() {
        let json = r#"{"services":{"rabbit":{"container_name":"aym-rabbit","networks":{"intranet":{"aliases":["mq"]},"default":null}},"app":{"build":{}}}}"#;
        let i = compose_services(json).unwrap();
        assert_eq!(i.services, ["app", "rabbit"]);
        assert_eq!(i.built, ["app"]);
        assert_eq!(i.names, ["app", "rabbit", "aym-rabbit", "mq"]);
        let names = vec!["app".to_string(), "rabbit".into(), "aym-rabbit".into(), "worker".into()];
        let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Proxy, &BTreeMap::new(), CACHE_DIR, &names, None)).unwrap();
        assert_eq!(y["services"]["worker"]["environment"]["NO_PROXY"], "localhost,127.0.0.1,app,rabbit,aym-rabbit,worker");
        let a = allowlist(&[&compose_repo(), &peered_target(Path::new("/r")).peers[0].repo]);
        assert!(a.iter().any(|h| h == "repo.packagist.org") && a.iter().any(|h| h == "registry.npmjs.org"));
        // A host only the peer's `egress:` names (not in REGISTRIES): the union, not the primary's list.
        assert!(!crate::gates::REGISTRIES.contains(&"peer-only.example.net"));
        assert!(a.iter().any(|h| h == "peer-only.example.net"), "the peer's egress is on the box allowlist: {a:?}");
        assert!(!allowlist(&[&compose_repo()]).iter().any(|h| h == "peer-only.example.net"));
        assert_eq!(a.iter().filter(|h| *h == "registry-1.docker.io").count(), 1, "deduped: {a:?}");
    }

    #[test]
    fn a_box_is_reused_only_with_the_same_peers() {
        let wt = Path::new("/wt/K-1");
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, true, true), Reuse::Yes);
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, true, false), Reuse::Rebuild, "peers added or removed");
        let t = peered_target(Path::new("/r"));
        let peer = |repo: &str, wt: &str| StatePeer { repo: repo.into(), wt: wt.into(), sha: Some("abc".into()) };
        let s = |peers| State { wt: "/wt/AYM-1".into(), proxy_key: None, managed: true, peers };
        assert!(same_peers(&s(vec![peer("pr", "/r/data/worktrees/peers/pr/AYM-1")]), &t.peers), "a moved sha is refresh's, not a rebuild");
        assert!(!same_peers(&s(vec![]), &t.peers), "a peer added");
        assert!(!same_peers(&s(vec![peer("pr", "/r/data/worktrees/peers/pr/AYM-1")]), &[]), "a peer removed");
        assert!(!same_peers(&s(vec![peer("pr", "/elsewhere")]), &t.peers), "another worktree");
        assert!(same_peers(&s(vec![]), &[]), "no peers either side");
    }

    #[test]
    fn state_json_is_replaced_atomically_and_its_tmp_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let s = State { wt: "/w".into(), proxy_key: None, managed: true, peers: vec![] };
        write_state(dir.path(), &s).unwrap();
        // A link to the old file keeps the old bytes: the new state was renamed in, not truncated over it.
        let old = dir.path().join("old.json");
        std::fs::hard_link(dir.path().join("state.json"), &old).unwrap();
        let before = std::fs::read_to_string(&old).unwrap();
        // A tmp left by a crash mid-write is never read as the state, and the next write replaces it.
        std::fs::write(dir.path().join("state.json.tmp"), "{not json").unwrap();
        assert_eq!(read_state(dir.path()).unwrap(), Some(s.clone()));
        let s2 = State { wt: "/w2".into(), ..s };
        write_state(dir.path(), &s2).unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), before, "state.json was rewritten in place");
        assert!(!dir.path().join("state.json.tmp").exists(), "no tmp file is left behind");
        assert_eq!(read_state(dir.path()).unwrap(), Some(s2));
    }

    #[test]
    fn state_json_records_peers_only_when_there_are_any() {
        let dir = tempfile::tempdir().unwrap();
        let s = State { wt: "/w".into(), proxy_key: None, managed: true,
            peers: vec![StatePeer { repo: "pr".into(), wt: "/r/data/worktrees/peers/pr/K".into(), sha: Some("abc".into()) }] };
        write_state(dir.path(), &s).unwrap();
        assert_eq!(read_state(dir.path()).unwrap(), Some(s));
        write_state(dir.path(), &State { wt: "/w".into(), proxy_key: None, managed: true, peers: vec![] }).unwrap();
        assert!(!std::fs::read_to_string(dir.path().join("state.json")).unwrap().contains("peers"));
        let root = tempfile::tempdir().unwrap();
        let bd = root.path().join("data/boxes/K");
        std::fs::create_dir_all(&bd).unwrap();
        write_state(&bd, &State { wt: "/w".into(), proxy_key: None, managed: true,
            peers: vec![StatePeer { repo: "pr".into(), wt: "/p".into(), sha: None }] }).unwrap();
        assert_eq!(sweep_roots(root.path(), "K").unwrap(), ["/work", "/peers/pr"]);
        std::fs::write(bd.join("state.json"), r#"{"wt":"/w","managed":true,"peers":[{"repo":"../x","wt":"/p"}]}"#).unwrap();
        let e = format!("{:#}", read_state(&bd).unwrap_err());
        assert!(e.contains("state.json is unreadable"), "a peer name no sweep path may hold is no state either: {e}");
        assert!(sweep_roots(root.path(), "K").is_err(), "unreadable peers are not left unswept");
    }

    /// Spec §6.2: a peer's `files:` values are redacted like the primary's.
    #[test]
    fn a_peers_mapped_file_is_redacted() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = (tmp.path().join("psrc"), tmp.path().join("pwt"));
        for d in [&src, &wt] {
            std::fs::create_dir_all(d).unwrap();
            git_in(d, &["init", "-q"]);
            std::fs::write(d.join(".gitignore"), ".env\n").unwrap();
        }
        let from = tmp.path().join("peer.env");
        std::fs::write(&from, "TOKEN=peer-secret-987654\n").unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut t = peered_target(&tmp.path().join("root"));
        t.peers[0].wt = wt;
        t.peers[0].repo = serde_yaml::from_str(&format!("vcs: local\nsource: {}\nstack: {{compose: dc.yml, service: worker, files: [{{path: .env, from: {}}}]}}",
            src.display(), from.display())).unwrap();
        let got = box_secrets(&t).unwrap();
        assert!(got.contains(&"peer-secret-987654".to_string()), "{got:?}");
    }

    #[test]
    fn a_peer_with_a_bad_name_or_a_short_file_list_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut t = peered_target(tmp.path());
        let cs = checkouts(&t).unwrap();
        // The checkouts of another target: one peer more than `t` has.
        t.peers.clear();
        assert_eq!(box_files(&t, &cs).unwrap_err().to_string(), "box files: 2 checkouts for 1 repositories");
        let mut t = peered_target(tmp.path());
        for bad in ["Pr", "../pr", "", "-pr", "p r"] {
            t.peers[0].repo_name = bad.into();
            assert_eq!(checkouts(&t).unwrap_err().to_string(), format!("peer {bad:?}: not a valid compose project name"));
        }
    }

    #[test]
    fn a_local_setup_failure_does_not_blame_a_worker() {
        assert_eq!(setup_failed_prefix(false), "box setup failed");
        assert_eq!(setup_failed_prefix(true), "box setup failed on this worker");
    }

    #[tokio::test]
    async fn teardown_verifies_every_peer_worktree_and_drops_its_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, dir) = (tmp.path(), tmp.path().join("data/boxes/K"));
        let (wt, pwt) = (root.join("wt"), root.join("data/worktrees/peers/pr/K"));
        for d in [&dir, &wt, &pwt] { std::fs::create_dir_all(d).unwrap(); }
        for f in [wt.join(".env"), pwt.join(".env"), pwt.join("kept")] { std::fs::write(f, "").unwrap(); }
        std::fs::write(dir.join("placeholders.json"), r#"[".env"]"#).unwrap();
        std::fs::write(dir.join("placeholders-pr.json"), r#"[".env"]"#).unwrap();
        let peers = [StatePeer { repo: "pr".into(), wt: pwt.display().to_string(), sha: None }];
        let (uid, gid) = ids().unwrap();
        verify_worktrees(root, "K", &dir, &wt.display().to_string(), &peers, uid, gid).await.unwrap();
        assert!(!wt.join(".env").exists() && !pwt.join(".env").exists(), "placeholders left behind");
        assert!(pwt.join("kept").exists(), "only listed placeholders go");
    }

    #[tokio::test]
    async fn teardown_refuses_an_unreadable_state_and_keeps_the_box_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data/boxes/K");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"wt":"/w","managed":true,"peers":[{"repo":"../x","wt":"/p"}]}"#).unwrap();
        let e = format!("{:#}", teardown(tmp.path(), "K").await.unwrap_err());
        assert!(e.starts_with("teardown K: ") && e.contains(&format!("{} is unreadable", dir.join("state.json").display())), "{e}");
        assert!(dir.join("state.json").exists(), "the only record of the box's worktrees is kept");
    }

    #[test]
    fn the_allowlist_reaper_keeps_allowlists_while_a_box_state_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let own = own_proxy_prefix(root).unwrap();
        let allow = root.join("data/proxy/allow");
        std::fs::create_dir_all(&allow).unwrap();
        let file = allow.join(format!("{own}lost"));
        std::fs::write(&file, "").unwrap();
        let dir = root.join("data/boxes/K");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"wt":"/w","proxy_key":"x","peers":[{"repo":"Bad","wt":"/p"}]}"#).unwrap();
        reap_allowlists_with(root, || Ok(vec![])).unwrap();
        assert!(file.exists(), "removed an allowlist an unreadable state.json may claim");
        std::fs::remove_file(dir.join("state.json")).unwrap();
        reap_allowlists_with(root, || Ok(vec![])).unwrap();
        assert!(!file.exists(), "with no state.json the orphan goes, as today");
        // Real roots keep flock files next to the box dirs; they are not boxes.
        std::fs::write(file.as_path(), "").unwrap();
        std::fs::write(root.join("data/boxes/K.lock"), "").unwrap();
        std::fs::write(root.join("data/boxes/.admit.lock"), "").unwrap();
        reap_allowlists_with(root, || Ok(vec![])).unwrap();
        assert!(!file.exists(), "lock files in data/boxes must not stop the reaper");
    }

    #[test]
    fn no_proxy_names_are_quoted_in_the_override() {
        let names = vec!["a\"b".to_string(), "c}d".into()];
        let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["w".into()], &[], NetworkMode::Proxy, &BTreeMap::new(), CACHE_DIR, &names, None)).unwrap();
        assert_eq!(y["services"]["w"]["environment"]["NO_PROXY"], "localhost,127.0.0.1,a\"b,c}d");
        assert_eq!(y["services"]["w"]["tmpfs"][0], "/sys/class/thermal", "nothing injected");
    }

    #[test]
    fn box_files_and_allowlist_only_in_proxy_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, dir) = (tmp.path(), tmp.path().join("data/boxes/K-1"));
        std::fs::create_dir_all(&dir).unwrap();
        let files = vec![(PathBuf::from("/src/.env"), ".env".to_string())];
        let cs = [primary(&compose_repo())];
        let files = vec![files];
        write_box_files(root, &dir, &[&compose_repo()], None, &cs, &files).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("override.yml")).unwrap(), "services: {}\n");
        assert_eq!(std::fs::read_to_string(dir.join("placeholders.json")).unwrap(), "[\".env\"]");
        assert!(!dir.join("docker-config.json").exists(), "open mode wrote a proxy config");
        assert!(!root.join("data/proxy/allow").exists(), "open mode wrote an allowlist");

        write_box_files(root, &dir, &[&compose_repo()], Some("box-k1"), &cs, &files).unwrap();
        let allow = std::fs::read_to_string(root.join("data/proxy/allow/box-k1")).unwrap();
        assert_eq!(allow, allowlist(&[&compose_repo()]).join("\n"));
        assert!(allow.lines().any(|h| h == "repo.packagist.org"), "the repo's egress: is on the box allowlist");
        let c: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("docker-config.json")).unwrap()).unwrap();
        assert_eq!(c["proxies"]["default"]["httpProxy"], "http://box-k1:x@dat-proxy:3128");
    }

    #[test]
    fn doctor_wants_the_egress_image_only_for_open_boxes() {
        let proxied = compose_repo();
        let open: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: D, network: open}").unwrap();
        let plain: Repo = serde_yaml::from_str("vcs: local").unwrap();
        assert!(!needs_egress_image([&proxied, &plain]));
        assert!(needs_egress_image([&proxied, &open]));
    }

    #[test]
    fn egress_routes_public_traffic_only() {
        let tmp = tempfile::tempdir().unwrap();
        let a = egress_run_args(tmp.path(), "AYM-1", &["203.0.113.7".into()]);
        let joined = a.join(" ");
        for want in ["--name dat-egress-AYM-1", "--label dat.egress=AYM-1", "--network bridge", "--read-only", "--cap-drop ALL",
            "--cap-add NET_ADMIN", "--cap-add NET_RAW", "--sysctl net.ipv4.ip_forward=1", "--entrypoint sh dat/egress -c"] {
            assert!(joined.contains(want), "missing {want:?} in {joined}");
        }
        assert!(!joined.contains("--privileged") && !joined.contains("-p ") && !joined.contains("docker.sock"), "{joined}");
        let script = a.last().unwrap();
        assert_eq!(script, &egress_script(&["203.0.113.7".into()]));
        assert!(script.contains("iptables -P INPUT DROP") && script.contains("iptables -P FORWARD DROP"), "{script}");
        for want in ["--security-opt no-new-privileges", "--sysctl net.ipv6.conf.all.forwarding=0", "--sysctl net.ipv6.conf.all.disable_ipv6=1"] {
            assert!(joined.contains(want), "missing {want:?} in {joined}");
        }
        // IPv6 policies first, under set -e, so a missing ip6tables fails closed before any accept.
        assert!(script.starts_with("set -e; ip6tables -P INPUT DROP; ip6tables -P FORWARD DROP; ip6tables -P OUTPUT DROP;"), "{script}");
        for n in ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "100.64.0.0/10", "169.254.0.0/16", "127.0.0.0/8", "203.0.113.7", "$net"] {
            assert!(script.contains(&format!(" {n}")), "{n} not dropped: {script}");
        }
        // Drops come before the accept, or they would never match.
        assert!(script.find("-j DROP; done").unwrap() < script.find("-o \"$up\" -j ACCEPT").unwrap(), "{script}");
        assert!(script.contains("MASQUERADE") && script.contains("echo ready"), "{script}");
        assert_eq!(route_script("172.27.0.2"),
            "ip route replace default via 172.27.0.2 && printf 'nameserver 1.1.1.1\\nnameserver 8.8.8.8\\n' > /etc/resolv.conf");
        let ip = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n3: wlp1s0    inet 192.168.88.15/24 brd 192.168.88.255 scope global\n";
        assert_eq!(host_addrs(ip), ["127.0.0.1", "192.168.88.15"]);
        assert_eq!(cache_volume("my repo/x", 1), "dat-boxcache-my-repo-x-1");
    }

    #[test]
    fn an_empty_host_address_list_is_an_error() {
        let e = format!("{:#}", required_addrs("").unwrap_err());
        assert!(e.contains("no IPv4 address"), "{e}");
        assert!(required_addrs("2: eth0    inet6 fe80::1/64 scope link\n").is_err());
        assert_eq!(required_addrs("1: lo    inet 127.0.0.1/8 scope host lo\n").unwrap(), ["127.0.0.1"]);
    }

    #[test]
    fn host_addresses_are_reused_for_a_minute_and_failures_never() {
        let cache = std::sync::Mutex::new(None);
        let calls = std::cell::Cell::new(0);
        let list = |r: Result<Vec<String>>| { calls.set(calls.get() + 1); r };
        assert!(cached_addrs(&cache, ADDRS_TTL, || list(Err(anyhow::anyhow!("no docker")))).is_err());
        assert!(cached_addrs(&cache, ADDRS_TTL, || list(Ok(vec![]))).is_err(), "an empty list fails closed");
        assert!(cache.lock().unwrap().is_none(), "nothing kept from a failure");
        let a = vec!["127.0.0.1".to_string()];
        assert_eq!(cached_addrs(&cache, ADDRS_TTL, || list(Ok(a.clone()))).unwrap(), a);
        assert_eq!(cached_addrs(&cache, ADDRS_TTL, || list(Err(anyhow::anyhow!("not run")))).unwrap(), a, "within the minute: no lister");
        assert_eq!(calls.get(), 3);
        let b = vec!["10.0.0.1".to_string()];
        assert_eq!(cached_addrs(&cache, Duration::ZERO, || list(Ok(b.clone()))).unwrap(), b, "past it: listed again");
        assert!(cached_addrs(&cache, Duration::ZERO, || list(Err(anyhow::anyhow!("gone")))).is_err(), "a failed relisting still fails");
        assert_eq!(calls.get(), 5);
    }

    /// Real Docker: the addresses come from the daemon's host. Here dat and dockerd share a
    /// netns, so they must equal this machine's own `ip` list, loopback and LAN source included.
    #[test]
    fn docker_host_addresses_come_from_the_daemon() {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return; }
        let mut got = docker_host_addrs().unwrap();
        let mut local = host_addrs(&sh_out("ip", &["-o", "-4", "addr", "show"]));
        got.sort();
        local.sort();
        assert_eq!(got, local);
        let route = sh_out("ip", &["route", "get", "1.1.1.1"]);
        let lan = route.split_whitespace().skip_while(|w| *w != "src").nth(1).unwrap_or_default().to_string();
        assert!(got.contains(&"127.0.0.1".to_string()) && got.contains(&lan), "{got:?} lacks 127.0.0.1 or the LAN {lan}");
        assert!(sh_out("docker", &["ps", "-aq", "--filter", "name=dat-addrs-"]).is_empty(), "an address lister was left behind");
    }

    fn info(key: &str, repo: &str, gib: u64, volume: &str) -> BoxInfo {
        BoxInfo { key: key.into(), root: String::new(), repo: repo.into(), memory: gib << 30, volume: volume.into(), proxy_key: String::new(), managed: true, running: true }
    }

    #[test]
    fn parse_ps_reads_labels() {
        // An open box has no proxy key label: the column is empty.
        let out = "AYM-1\taym\t10737418240\tdat-boxcache-aym-0\t\ttrue\trunning\nX-2\tcalc\t1024\tdat-boxcache-calc-0\tbox-k2\tfalse\texited\n";
        let b = parse_ps(out);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], info("AYM-1", "aym", 10, "dat-boxcache-aym-0"));
        assert!(!b[1].running && !b[1].managed && b[1].proxy_key == "box-k2");
    }

    #[test]
    fn admission_respects_budget_count_and_repo_cap() {
        let stack = compose_repo().stack.unwrap(); // max_boxes 2
        let l = Limits { budget: 13 << 30, max: 2 };
        assert!(matches!(admit(&[], "aym", &stack, 10 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-aym-0"));
        let one = [info("A", "aym", 10, "dat-boxcache-aym-0")];
        assert!(matches!(admit(&one, "aym", &stack, 10 << 30, &l), Admit::Wait(r) if r.contains("budget")));
        assert!(matches!(admit(&one, "aym", &stack, 3 << 30, &l), Admit::Volume(v) if v == "dat-boxcache-aym-1"));
        let two = [info("A", "calc", 1, "dat-boxcache-calc-0"), info("B", "calc", 1, "dat-boxcache-calc-1")];
        assert!(matches!(admit(&two, "aym", &stack, 1 << 30, &l), Admit::Wait(r) if r.contains("boxes running")));
        let roomy = Limits { budget: 64 << 30, max: 5 };
        let mine = [info("A", "aym", 1, "dat-boxcache-aym-0"), info("B", "aym", 1, "dat-boxcache-aym-1")];
        assert!(matches!(admit(&mine, "aym", &stack, 1 << 30, &roomy), Admit::Wait(r) if r.contains("max_boxes")));
    }

    #[test]
    fn admission_names_holders_and_refuses_the_impossible() {
        let stack = compose_repo().stack.unwrap();
        let l = Limits { budget: 13 << 30, max: 2 };
        let mut gate = info("ACC-A", "aym", 10, "dat-boxcache-aym-0");
        gate.managed = false;
        let held = [gate, info("X-1", "calc", 1, "dat-boxcache-calc-0")];
        let Admit::Wait(r) = admit(&held, "aym", &stack, 1 << 30, &l) else { panic!("should wait") };
        assert!(r.contains("held by ACC-A (unmanaged), X-1") && r.contains("dat stack down"), "{r}");
        let Admit::Never(r) = admit(&[], "aym", &stack, 14 << 30, &l) else { panic!("over budget must never fit") };
        assert!(r.contains("boxes.memory_budget"), "{r}");
        assert!(matches!(admit(&[], "aym", &stack, 1 << 30, &Limits { budget: 13 << 30, max: 0 }), Admit::Never(_)));
        let none = Stack { max_boxes: 0, ..stack.clone() };
        assert!(matches!(admit(&[], "aym", &none, 1 << 30, &l), Admit::Never(_)));
    }

    #[test]
    fn key_lock_is_exclusive_and_teardown_errors_dedupe() {
        let tmp = tempfile::tempdir().unwrap();
        let held = lock_file(tmp.path(), "K-1").unwrap();
        held.lock().unwrap();
        assert!(try_lock_key(tmp.path(), "K-1").unwrap().is_none(), "a held key must look busy");
        assert!(try_lock_key(tmp.path(), "K-2").unwrap().is_some());
        drop(held);
        // A child another test forks can hold the fd until its exec; give it a moment.
        assert!((0..100).any(|_| try_lock_key(tmp.path(), "K-1").unwrap().is_some()
            || { std::thread::sleep(Duration::from_millis(10)); false }));
        assert!(tmp.path().join("data/boxes/K-1.lock").is_file());
        assert!(note_failure(tmp.path(), "K-1", "dirty: a", 1000));
        assert!(!note_failure(tmp.path(), "K-1", "dirty: a", 1000));
        assert!(note_failure(tmp.path(), "K-1", "dirty: b", 1000));
        assert_eq!(std::fs::read_to_string(tmp.path().join("data/boxes/K-1/last_error")).unwrap(), "dirty: b");
    }

    #[test]
    fn timeout_note_follows_the_partial_output() {
        assert_eq!(with_timeout_note("", "timed out"), "timed out");
        assert_eq!(with_timeout_note("ran 3 tests\n", "timed out"), "ran 3 tests\ntimed out");
        assert_eq!(with_timeout_note("ran 3 te", "timed out"), "ran 3 te\ntimed out");
    }

    #[test]
    fn a_dead_box_does_not_block_the_commit() {
        assert!(tolerate_sweep_error(false, false), "box gone: commit proceeds");
        assert!(!tolerate_sweep_error(false, true), "box alive but unsweepable: error");
        assert!(!tolerate_sweep_error(true, false) && !tolerate_sweep_error(true, true), "a sweep that ran is judged by settle_sweep");
    }

    #[test]
    fn failing_teardowns_back_off() {
        let schedule: Vec<u64> = (1..=8).map(backoff_secs).collect();
        assert_eq!(schedule, [60, 120, 240, 480, 960, 1800, 1800, 1800]);
        assert_eq!(backoff_secs(u32::MAX), 1800);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert!(reap_due(root, "K-1", 0), "no failure yet: due");
        note_failure(root, "K-1", "dirty", 1000);
        assert!(!reap_due(root, "K-1", 1059) && reap_due(root, "K-1", 1060));
        note_failure(root, "K-1", "dirty", 1060); // second failure: 2 minutes
        assert!(!reap_due(root, "K-1", 1179) && reap_due(root, "K-1", 1180));
        note_failure(root, "K-1", "other", 1180); // a new error still counts as a consecutive failure
        assert!(!reap_due(root, "K-1", 1419) && reap_due(root, "K-1", 1420));
        // Success removes the box dir, and with it the backoff.
        std::fs::remove_dir_all(root.join("data/boxes/K-1")).unwrap();
        assert!(reap_due(root, "K-1", 1180));
    }

    #[test]
    fn down_names_a_missing_box_and_the_manual_fix_for_an_unknown_worktree() {
        assert_eq!(down_report("K-1", true).unwrap(), "removed K-1");
        assert_eq!(down_report("K-2", false).unwrap_err().to_string(), "no box K-2");
        let m = worktree_unknown("K-1");
        assert!(m.contains("remove data/boxes/K-1 after checking the worktree yourself"), "{m}");
    }

    #[test]
    fn keys_are_plain_names() {
        for k in ["AYM-1", "calcstack-1", "a_b.c", "K1"] { assert!(valid_key(k), "{k}"); }
        for k in ["", "../x", "a/b", "..", "a..b", "a b", "k\u{e9}", "-/", "K-1.gitdir"] { assert!(!valid_key(k), "{k:?}"); }
    }

    #[tokio::test]
    async fn down_on_an_unknown_key_leaves_no_lock_file() {
        if std::process::Command::new("docker").arg("info").output().map_or(true, |o| !o.status.success()) { return; }
        let root = tempfile::tempdir().unwrap();
        let e = down(root.path(), "NOPE-UNKNOWN-1").await.unwrap_err().to_string();
        assert_eq!(e, "no box NOPE-UNKNOWN-1");
        assert!(!root.path().join("data/boxes").exists() || std::fs::read_dir(root.path().join("data/boxes")).unwrap().next().is_none());
        assert!(down(root.path(), "../x").await.unwrap_err().to_string().contains("invalid box key"));
        assert!(!root.path().join("data/x.lock").exists());
    }

    #[test]
    fn check_ignore_exit_128_is_an_error_not_unignored() {
        assert!(ignore_verdict(Some(0), "", "a").is_ok());
        assert!(ignore_verdict(Some(1), "", "a").unwrap_err().to_string().contains("is not ignored"));
        let e = ignore_verdict(Some(128), "fatal: not a git repository\n", ".env").unwrap_err().to_string();
        assert_eq!(e, "git check-ignore failed for \".env\": fatal: not a git repository");
    }

    #[test]
    fn boxes_of_another_root_on_this_docker_say_so() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = info("K-1", "r", 2, "v0");
        b.root = String::new();
        assert_eq!(machine(tmp.path(), &b), "local");
        b.root = format!("<no value>\t{}", tmp.path().display());
        assert_eq!(machine(tmp.path(), &b), "local");
        b.root = "someone-else\t/elsewhere".into();
        assert_eq!(machine(tmp.path(), &b), "other-root");
    }

    #[test]
    fn ls_marks_manual_boxes_and_prints_the_budget() {
        let mut b = info("K-1", "r", 2, "v0");
        assert_eq!(ls_line("local", &b), "local\tK-1\tr\t2.0 GiB\tv0\trunning");
        b.managed = false;
        assert!(ls_line("local", &b).ends_with("\t(manual: `dat stack down K-1`)"), "{}", ls_line("local", &b));
        let l = Limits { budget: 8 << 30, max: 3 };
        assert_eq!(budget_line(&[b, info("K-2", "r", 1, "v1")], &l), "budget 8.0 GiB, used 3.0 GiB, boxes 2/3");
    }

    #[test]
    fn setup_failures_split_into_worker_and_branch() {
        use Step::*;
        let worker = [Dockerd, DockerConfig, ResolvConf, Reset, PreloadHost, PreloadLoad, PreloadTag, WorkerBuild, Prune, FinalSweep];
        let branch = [InBoxBuild, ComposeConfig, ComposeBuild, Prepare, ComposeUp, PreloadBuild];
        for s in worker {
            assert!(matches!(s.fail(anyhow::anyhow!("x")), SetupErr::Infra(_)), "{s:?} is the worker's doing: it must escalate as Infra");
        }
        for s in branch {
            assert!(matches!(s.fail(anyhow::anyhow!("x")), SetupErr::Gate(_)), "{s:?} may be the branch's doing: it must reach the agent as gate `box`");
        }
        assert_eq!(worker.len() + branch.len(), 16, "this test's lists must cover every Step (add the new one to worker or branch)");
    }

    #[test]
    fn a_box_is_reused_only_when_running_ready_and_on_this_worktree() {
        let wt = Path::new("/wt/K-1");
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, true, true), Reuse::Yes);
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, false, true), Reuse::Rebuild, "stack.network changed: rebuild in the new mode");
        assert_eq!(reuse_decision(true, true, "/wt/other", wt, true, true), Reuse::WrongWorktree);
        assert_eq!(reuse_decision(true, true, "", wt, false, true), Reuse::WrongWorktree, "no state.json: unknown owner");
        // Not ready (half-built, or a dirty sweep dropped the marker) or stopped: rebuild, whoever owns it.
        for owner in ["/wt/K-1", "/wt/other", ""] {
            assert_eq!(reuse_decision(true, false, owner, wt, true, true), Reuse::Rebuild, "running, no ready, owner {owner:?}");
            assert_eq!(reuse_decision(false, true, owner, wt, true, true), Reuse::Rebuild, "stopped, owner {owner:?}");
            assert_eq!(reuse_decision(false, false, owner, wt, true, true), Reuse::Rebuild);
        }
    }

    #[test]
    fn admission_waits_when_every_cache_volume_is_leased() {
        let stack = compose_repo().stack.unwrap(); // max_boxes 2
        let l = Limits { budget: 64 << 30, max: 5 };
        // One box of ours, plus a foreign box that holds our other volume (a name collision).
        let boxes = [info("A", "aym", 1, "dat-boxcache-aym-0"), info("B", "other", 1, "dat-boxcache-aym-1")];
        let Admit::Wait(r) = admit(&boxes, "aym", &stack, 1 << 30, &l) else { panic!("should wait") };
        assert!(r.contains("aym: all cache volumes leased") && r.contains("held by A, B"), "{r}");
    }

    fn state_dir(root: &Path, key: &str, managed: bool) {
        let dir = root.join("data/boxes").join(key);
        std::fs::create_dir_all(&dir).unwrap();
        write_state(&dir, &State { wt: "/wt".into(), proxy_key: None, managed, peers: vec![] }).unwrap();
    }

    #[tokio::test]
    async fn the_reaper_carries_on_past_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut unmanaged = info("UNMANAGED", "r", 1, "v1");
        unmanaged.managed = false;
        let boxes = [info("BAD", "r", 1, "v0"), unmanaged, info("BUSY", "r", 1, "v2"), info("BACKOFF", "r", 1, "v3"),
            info("KEPT", "r", 1, "v4"), info("GOOD", "r", 1, "v5")];
        state_dir(root, "LEFTOVER", true); // container gone, dir left by a dirty teardown
        state_dir(root, "LEFT-UNMANAGED", false);
        std::fs::create_dir_all(root.join("data/boxes/BROKEN")).unwrap();
        std::fs::write(root.join("data/boxes/BROKEN/state.json"), "{").unwrap(); // kept: teardown would refuse it
        state_dir(root, "BACKOFF", true);
        note_failure(root, "BACKOFF", "dirty", 1000); // due at 1060
        let busy = lock_file(root, "BUSY").unwrap();
        busy.lock().unwrap();
        let calls = std::sync::Mutex::new(Vec::new());
        let (removed, failed) = reap_with(root, &boxes, |k| k == "KEPT", 1010, |key| {
            calls.lock().unwrap().push(key.clone());
            async move { if key == "BAD" { Err(anyhow::anyhow!("worktree dirty")) } else { Ok(()) } }
        }).await;
        assert_eq!(*calls.lock().unwrap(), ["BAD", "GOOD", "LEFTOVER"], "later teardowns still run after BAD failed");
        assert_eq!(removed, ["GOOD", "LEFTOVER"]);
        assert_eq!(failed, [("BAD".to_string(), "worktree dirty".to_string(), true)], "busy and backing off are not failures");
        assert!(root.join("data/boxes/BAD/next_try").exists(), "the failure schedules a retry");
        // Once the backoff has passed, BACKOFF is tried again.
        drop(busy);
        // A child that a parallel test is spawning holds a copy of `busy` (and its flock) until it execs.
        let t0 = Instant::now();
        while try_lock_key(root, "BUSY").unwrap().is_none() {
            assert!(t0.elapsed() < Duration::from_secs(5), "BUSY stays locked after drop");
            std::thread::sleep(Duration::from_millis(10));
        }
        let again = std::sync::Mutex::new(Vec::new());
        let (removed, _) = reap_with(root, &boxes, |k| k == "KEPT", 1060, |key| { again.lock().unwrap().push(key); async { Ok(()) } }).await;
        assert!(removed.contains(&"BACKOFF".to_string()) && removed.contains(&"BUSY".to_string()), "{removed:?}");
        assert!(!removed.contains(&"BAD".to_string()), "BAD now backs off");
    }

    #[test]
    fn budget_defaults_to_half_of_ram() {
        assert_eq!(mem_total("MemTotal:       28490000 kB\nMemFree: 1 kB\n"), Some(28490000 * 1024));
        let l = limits(&crate::profile::Boxes { memory_budget: Some("16g".into()), max: 3 }).unwrap();
        assert_eq!((l.budget, l.max), (16 << 30, 3));
        assert!(limits(&Default::default()).unwrap().budget > 0);
    }

    #[test]
    fn image_source_resolution() {
        use crate::profile::PreloadImage;
        let built = PreloadImage::Built { image: "ssp-app".into(), context: "_docker/app".into(), build_args: [("DOCKER_UID".into(), "1000".into())].into() };
        let plain = PreloadImage::Plain("ssp-rabbit".into());
        let host = |s: &str| ImageSource::Host(s.into());
        // This machine: an exact label wins even if the context changed; an unchanged context
        // takes the host's latest; a changed one is built in the box.
        assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), true, false).unwrap(), host("sha256:l"));
        assert_eq!(resolve_source(&built, None, Some("sha256:x".into()), false, false).unwrap(), host("sha256:x"));
        assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), true, false).unwrap(), ImageSource::Build { context, .. } if context == "_docker/app"));
        assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), true, false).unwrap(), host("sha256:r"));
        let err = resolve_source(&plain, None, None, false, false).unwrap_err().to_string();
        assert!(err.contains("ssp-rabbit") && err.contains("README"), "{err}");
        assert!(resolve_source(&built, None, None, false, false).is_err());
        // A worker labels by the base commit, so a changed context always builds in the box; an
        // unchanged one without its labelled image is built on the worker, never taken from latest.
        assert!(matches!(resolve_source(&built, Some("sha256:l".into()), None, true, true).unwrap(), ImageSource::Build { .. }));
        assert_eq!(resolve_source(&built, Some("sha256:l".into()), Some("sha256:x".into()), false, true).unwrap(), host("sha256:l"));
        assert!(matches!(resolve_source(&built, None, Some("sha256:x".into()), false, true).unwrap(),
            ImageSource::HostBuild { context, build_args } if context == "_docker/app" && build_args["DOCKER_UID"] == "1000"));
        assert_eq!(resolve_source(&plain, None, Some("sha256:r".into()), false, true).unwrap(), host("sha256:r"));
        let err = resolve_source(&plain, None, None, false, true).unwrap_err().to_string();
        assert!(err.contains("not on this worker") && err.contains("context"), "{err}");
    }

    /// A context only the run's branch has is built in the box, as in a local run; the bare
    /// repo's base commit is never asked for it.
    #[test]
    fn a_worker_builds_a_context_the_branch_changed_in_the_box() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        let base = crate::worker::testing::repo_with_commits(&wt, 1);
        std::fs::create_dir_all(wt.join("_docker/app")).unwrap();
        std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM scratch\n").unwrap();
        git_in(&wt, &["add", "."]);
        git_in(&wt, &["commit", "-qm", "app"]);
        let base2 = crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]);
        let bare = tmp.path().join("bare.git");
        git_in(tmp.path(), &["clone", "-q", "--bare", wt.to_str().unwrap(), bare.to_str().unwrap()]);
        std::fs::create_dir_all(wt.join("_docker/new")).unwrap();
        std::fs::write(wt.join("_docker/new/Dockerfile"), "FROM scratch\n").unwrap();
        git_in(&wt, &["add", "."]);
        git_in(&wt, &["commit", "-qm", "branch only"]);
        assert_eq!(worker_base_context(&bare, &wt, &base2, "_docker/new").unwrap(), None, "only the branch has it");
        let tree = crate::worker::testing::git(&wt, &["rev-parse", &format!("{base2}:_docker/app")]);
        assert_eq!(worker_base_context(&bare, &wt, &base2, "_docker/app").unwrap(), Some(tree), "unchanged: the base's tree");
        assert_eq!(worker_base_context(&bare, &wt, &base, "_docker/app").unwrap(), None, "added since that base");
    }

    #[test]
    fn mount_flags() {
        assert!(mount_flags_ok("rw,nosuid,nodev,relatime"));
        assert!(!mount_flags_ok("rw,relatime,seclabel,compress=zstd:1"));
        assert!(!mount_flags_ok("rw,nosuid"));
    }

    fn git_in(dir: &Path, args: &[&str]) {
        assert!(std::process::Command::new("git").arg("-C").arg(dir).args(args).status().unwrap().success());
    }

    fn stk(pats: &[&str]) -> Stack {
        let files = pats.iter().map(|p| crate::profile::FileEntry::Pattern(p.to_string())).collect();
        Stack { files, ..mapped_stack(&[]) }
    }

    fn mapped_stack(m: &[(&str, &Path)]) -> Stack {
        let files: Vec<String> = m.iter().map(|(p, f)| format!("{{path: {p}, from: {}}}", f.display())).collect();
        serde_yaml::from_str(&format!("compose: c.yml\nfiles: [{}]\n", files.join(", "))).unwrap()
    }

    /// A git repo ignoring `.env.local` (checkout has "A" if `checkout`) and a 0600 `from` file with "B".
    fn mapped_fixture(ignore: bool, checkout: bool, mode: u32) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
        for d in [&src, &wt] {
            std::fs::create_dir_all(d).unwrap();
            git_in(d, &["init", "-q"]);
            std::fs::write(d.join(".gitignore"), if ignore { ".env.local\n" } else { "" }).unwrap();
        }
        if checkout { std::fs::write(src.join(".env.local"), "A").unwrap(); }
        let from = tmp.path().join("box.env");
        std::fs::write(&from, "B").unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(mode)).unwrap();
        (tmp, src, wt, from)
    }

    #[test]
    fn mapped_file_mounts_from_its_own_source() {
        let (_t, src, wt, from) = mapped_fixture(true, true, 0o600);
        let got = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap();
        assert_eq!(got, [(from, ".env.local".to_string())]);
    }

    #[test]
    fn mapped_file_must_be_ignored() {
        let (_t, src, wt, from) = mapped_fixture(false, false, 0o600);
        let err = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap_err().to_string();
        assert!(err.contains(".env.local") && err.contains("not ignored"), "{err}");
    }

    #[test]
    fn mapped_file_mode_checked() {
        let (_t, src, wt, from) = mapped_fixture(true, true, 0o644);
        assert!(resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap_err().to_string().contains("0600"));
    }

    #[test]
    fn mapped_file_without_checkout_copy() {
        let (_t, src, wt, from) = mapped_fixture(true, false, 0o400);
        let got = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", &from)])).unwrap();
        assert_eq!(got, [(from, ".env.local".to_string())]);
    }

    #[test]
    fn mapped_file_from_must_be_absolute() {
        let (_t, src, wt, _) = mapped_fixture(true, true, 0o600);
        let err = resolve_files(&src, &wt, &mapped_stack(&[(".env.local", Path::new("rel/box.env"))])).unwrap_err().to_string();
        assert!(err.contains(".env.local") && err.contains("absolute"), "{err}");
    }

    #[test]
    fn files_must_be_ignored_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = (tmp.path().join("src"), tmp.path().join("wt"));
        for d in [&src, &wt] {
            std::fs::create_dir_all(d.join("backend/src/a/config")).unwrap();
            git_in(d, &["init", "-q"]);
            std::fs::write(d.join(".gitignore"), ".env\n*.local.neon\n").unwrap();
        }
        std::fs::write(src.join(".env"), "SECRET=1").unwrap();
        std::fs::write(src.join("backend/src/a/config/config.local.neon"), "x").unwrap();
        std::fs::write(src.join("tracked.txt"), "t").unwrap();
        let got = resolve_files(&src, &wt, &stk(&[".env", "backend/src/*/config/config.local.neon"])).unwrap();
        let rels: Vec<&str> = got.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(rels, [".env", "backend/src/a/config/config.local.neon"]);
        assert_eq!(got[0].0, src.join(".env"));
        assert!(resolve_files(&src, &wt, &stk(&["tracked.txt"])).unwrap_err().to_string().contains("matched nothing"));
        git_in(&src, &["add", "tracked.txt"]);
        let err = resolve_files(&src, &wt, &stk(&["tracked.txt"])).unwrap_err().to_string();
        assert!(err.contains("tracked by git") && err.contains("remove it from `files:`"), "{err}");
        std::fs::write(wt.join(".gitignore"), "").unwrap(); // the branch no longer ignores it
        assert!(resolve_files(&src, &wt, &stk(&[".env"])).unwrap_err().to_string().contains("not ignored"));
        std::fs::write(wt.join(".gitignore"), ".env\n").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", src.join("link.env")).unwrap();
        std::fs::write(src.join(".gitignore"), ".env\n*.env\n").unwrap();
        std::fs::write(wt.join(".gitignore"), ".env\n*.env\n").unwrap();
        assert!(resolve_files(&src, &wt, &stk(&["link.env"])).unwrap_err().to_string().contains("regular file"));
        // A directory pattern is a pathspec that matches everything ignored below it.
        std::fs::create_dir_all(src.join("vendor")).unwrap();
        std::fs::write(src.join(".gitignore"), ".env\n*.env\nvendor/\n").unwrap();
        std::fs::write(wt.join(".gitignore"), ".env\n*.env\nvendor/\n").unwrap();
        for i in 0..51 { std::fs::write(src.join(format!("vendor/f{i}")), "x").unwrap(); }
        let err = resolve_files(&src, &wt, &stk(&["vendor"])).unwrap_err().to_string();
        assert!(err.contains("files: vendor matched 51 files; list files, not directories"), "{err}");
        assert!(resolve_files(&src, &wt, &stk(&[":(exclude)x"])).unwrap_err().to_string().contains("pathspec"));
    }

    #[test]
    fn source_files_stay_inside_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        git_in(&src, &["init", "-q"]);
        std::fs::write(src.join(".gitignore"), ".env\nout\n").unwrap();
        std::fs::write(src.join(".env"), "A=1").unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), "s").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("out")).unwrap();
        assert_eq!(resolve_patterns(&src, &[".env".into()]).unwrap(), [(src.join(".env"), ".env".to_string())]);
        assert!(resolve_patterns(&src, &["out/secret".into()]).is_err(), "never through a symlinked directory");
        assert!(resolve_patterns(&src, &["out".into()]).unwrap_err().to_string().contains("regular file"));
        assert!(resolve_patterns(&src, &[]).unwrap().is_empty());
        // Git refuses `out/secret` itself; the canonical check stands behind it.
        let inside = src.canonicalize().unwrap();
        assert!(inside_checkout(&inside, &src.join(".env"), ".env").is_ok());
        let e = inside_checkout(&inside, &src.join("out/secret"), "out/secret").unwrap_err().to_string();
        assert!(e.contains("\"out/secret\" resolves outside"), "{e}");
    }

    #[test]
    fn sweep_script_fixes_owner_and_setuid_without_crossing_mounts() {
        let s = sweep_script(1000, 1000, &["/work"]);
        assert!(s.contains("find /work -xdev ! -user 1000 -exec chown -h 1000:1000 {} +"));
        assert!(s.contains("find /work -xdev -perm /6000 -exec chmod u-s,g-s {} +"));
        assert!(RESET_SCRIPT.contains("&& docker volume prune -af"));
        assert!(!RESET_SCRIPT.contains("; docker"));
        assert_eq!(owner_check_script(1000, &["/work"]), "find /work -xdev ! -user 1000 -print -quit");
        assert_eq!(setuid_check(&["/work"]), "find /work -xdev -perm /6000 -print -quit");
    }

    #[test]
    fn host_dirty_flags_setuid_and_passes_plain_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("plain"), "x").unwrap();
        assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), None);
        let bad = dir.path().join("suid");
        std::fs::write(&bad, "x").unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o4755)).unwrap();
        assert_eq!(host_dirty(dir.path(), unsafe_uid()).unwrap(), Some(bad.display().to_string()));
        assert!(host_dirty(dir.path(), unsafe_uid() + 1).unwrap().is_some(), "wrong owner is dirty");
    }

    #[test]
    fn placeholder_cleanup_stays_inside_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (wt, outside) = (tmp.path().join("wt"), tmp.path().join("outside"));
        std::fs::create_dir_all(wt.join("config")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(wt.join(".env"), "").unwrap();
        std::fs::write(wt.join("config/local.neon"), "").unwrap();
        std::fs::write(wt.join("kept"), "not empty").unwrap();
        // An agent swapped a parent directory for a symlink to somewhere outside.
        std::fs::write(outside.join("victim"), "").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("linked")).unwrap();
        // ... or the placeholder itself for a symlink to an empty file outside.
        std::fs::write(outside.join("victim2"), "").unwrap();
        std::os::unix::fs::symlink(outside.join("victim2"), wt.join("leaf.env")).unwrap();
        let rels = [".env", "config/local.neon", "kept", "linked/victim", "leaf.env", "../outside/victim", "missing"].map(String::from);
        remove_placeholders(&wt, &rels);
        assert!(!wt.join(".env").exists() && !wt.join("config/local.neon").exists());
        assert!(wt.join("kept").exists(), "non-empty file removed");
        assert!(outside.join("victim").exists(), "followed a symlinked parent out of the worktree");
        assert!(outside.join("victim2").exists() && wt.join("leaf.env").symlink_metadata().is_ok(), "followed a symlinked placeholder");
    }

    #[test]
    fn state_json_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_state(dir.path()).unwrap(), None, "no state.json: no state, as today");
        for proxy_key in [Some("box-abc".to_string()), None] {
            let s = State { wt: "/tmp/wt/STK-1".into(), proxy_key: proxy_key.clone(), managed: true, peers: vec![] };
            write_state(dir.path(), &s).unwrap();
            assert_eq!(read_state(dir.path()).unwrap(), Some(s.clone()));
            let raw = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
            assert_eq!(raw.contains("proxy_key"), proxy_key.is_some(), "{raw}");
            assert_eq!(s.network(), if proxy_key.is_some() { NetworkMode::Proxy } else { NetworkMode::Open });
        }
        // Pre-egress boxes wrote a key, egress-era ones none: both read back.
        std::fs::write(dir.path().join("state.json"), r#"{"wt":"/w","proxy_key":"abc","managed":true}"#).unwrap();
        assert_eq!(read_state(dir.path()).unwrap().unwrap().proxy_key.as_deref(), Some("abc"));
        std::fs::write(dir.path().join("state.json"), r#"{"wt":"/w","managed":false}"#).unwrap();
        assert_eq!(read_state(dir.path()).unwrap().unwrap().network(), NetworkMode::Open);
        for bad in ["", "{", r#"{"managed":true}"#, r#"{"wt":"/w","peers":{}}"#, r#"{"wt":"/w","peers":[{"repo":"pr"}]}"#] {
            std::fs::write(dir.path().join("state.json"), bad).unwrap();
            assert!(read_state(dir.path()).is_err(), "{bad:?} is unreadable, not missing");
        }
    }

    fn box_tests_enabled() -> bool {
        let runtimes = std::process::Command::new("docker").args(["info", "--format", "{{json .Runtimes}}"]).output();
        std::env::var("DAT_BOX_TESTS").as_deref() == Ok("1")
            && runtimes.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("sysbox-runc"))
            && std::process::Command::new("docker").args(["image", "inspect", BOX_IMAGE]).output().is_ok_and(|o| o.status.success())
    }

    #[tokio::test]
    async fn proxy_box_runs_compose_gates_isolated_and_cleans_up() {
        box_runs_compose_gates_isolated_and_cleans_up(NetworkMode::Proxy, "STK-P1").await;
    }

    #[tokio::test]
    async fn open_box_runs_compose_gates_isolated_and_cleans_up() {
        box_runs_compose_gates_isolated_and_cleans_up(NetworkMode::Open, "STK-O1").await;
    }

    /// Peer repos spec §6.3, §6.5, §6.6, §8 in a real box: the peer's `prepare` runs before
    /// the primary's `up`, a stopped box brings both projects back, a refresh moves the peer,
    /// a killed peer service is restarted once, and teardown leaves both worktrees clean.
    #[tokio::test]
    async fn peered_box_sets_up_in_order_refreshes_and_restarts() {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return; }
        let key = "STK-PEER1";
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let tmp = tempfile::tempdir().unwrap(); // /tmp is nosuid,nodev on Fedora/Ubuntu
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        // The peer: an echo server on a network its `prepare` creates.
        let src = tmp.path().join("pr-src");
        std::fs::create_dir(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("dc.yml"), "services:\n  echo:\n    image: busybox:1.36\n    \
            command: sh -c 'while true; do echo pong | nc -l -p 7000; done'\n    \
            volumes: ['.:/src:ro']\n    \
            networks:\n      default: {}\n      e2epeer: {aliases: [peer-echo]}\n\
            networks:\n  e2epeer: {external: true}\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "peer"]);
        let first = git(&src, &["rev-parse", "HEAD"]);
        let peer_wt = crate::peers::worktree(tmp.path(), "pr", key);
        crate::git::prepare_detached(&src, &peer_wt, &first).unwrap();
        let peer: Repo = serde_yaml::from_str(&format!("vcs: local\nsource: {}\ncommands: {{test: 'test -f /src/dc.yml'}}\nstack: {{compose: dc.yml, service: echo, memory: 512m, cpus: 1, \
            network: open, prepare: 'docker network create e2epeer >/dev/null 2>&1 || true'}}", src.display())).unwrap();
        // The primary: no prepare, on the network only the peer's prepare makes.
        let wt = tmp.path().join(key);
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(wt.join("docker-compose.yml"), "services:\n  app:\n    image: busybox:1.36\n    command: sleep infinity\n    \
            networks: [e2epeer]\nnetworks:\n  e2epeer: {external: true}\n").unwrap();
        let repo: Repo = serde_yaml::from_str(&format!(
            "vcs: local\nstack: {{compose: docker-compose.yml, service: app, memory: {TEST_BOX_MEMORY}, cpus: 1, network: open}}")).unwrap();
        let t = Target { target: None, root: root.clone(), key: key.into(), repo_name: "stk-peered".into(), repo, wt: wt.clone(), base_sha: None,
            boxes: crate::profile::Boxes { memory_budget: Some(TEST_BUDGET.into()), max: TEST_MAX }, managed: false, sink: noop_sink(),
            shipped: None, peers: vec![PeerTarget { repo_name: "pr".into(), repo: peer, wt: peer_wt.clone() , files: vec![], sha: None }] };
        require_capacity(&t);
        let ping = "nc peer-echo 7000 </dev/null | grep -q pong";
        let gate = |what: &'static str| { let t = t.clone(); async move {
            let r = exec(&t, "t", ping).await.unwrap();
            assert!(r.ok, "{what}: {}", r.output);
        } };

        // The network exists only because the peer's prepare ran before the primary's up.
        gate("first gate").await;
        // A gate aimed at the peer runs in its project: its service mounts its own worktree at /src,
        // which the primary's service does not have; `commands.test` is the peer's.
        let at_peer = Target { target: Some("pr".into()), ..t.clone() };
        let r = exec(&at_peer, "t", "test -f /src/dc.yml").await.unwrap();
        assert!(r.ok, "the peer's service sees its worktree: {}", r.output);
        assert!(!exec(&t, "t", "test -f /src/dc.yml").await.unwrap().ok, "the primary's service does not");
        let r = crate::gates::tests(&at_peer).await.unwrap().unwrap();
        assert!(r.ok, "the peer's commands.test ran in its checkout: {}", r.output);
        assert!(crate::gates::tests(&t).await.unwrap().is_none(), "the primary has no test command of its own");
        // A box shell call without `--repo` runs in the target's checkout (a peer chunk's own),
        // from a folder of it (P11): compose there still finds the peer's file.
        std::fs::create_dir_all(peer_wt.join("sub")).unwrap();
        let r = shell(&at_peer, None, None, Some("/peers/pr/sub"), "test -f /src/dc.yml", Duration::from_secs(120), &mut |_| {}).await.unwrap();
        assert_eq!(r.exit, Some(0), "the peer's service, called from /peers/pr/sub");
        let r = shell(&t, None, None, None, "test -f /src/dc.yml", Duration::from_secs(120), &mut |_| {}).await.unwrap();
        assert_ne!(r.exit, Some(0), "no target: the primary's, as before");
        let state = read_state(&box_dir(&root, key)).unwrap().unwrap();
        assert_eq!(state.peers.iter().map(|p| (p.repo.as_str(), p.wt.as_str())).collect::<Vec<_>>(), [("pr", peer_wt.to_str().unwrap())]);

        // A stopped box (box shell close) brings both projects back.
        let lock = lock_key(&root, key).await.unwrap();
        stop_box(&root, key, &t.sink).await.unwrap();
        drop(lock);
        gate("after stop_box").await;

        // A new peer commit: the worktree moves, the project is recreated from it.
        std::fs::write(src.join("NEW"), "x").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "moved"]);
        let moved = git(&src, &["rev-parse", "HEAD"]);
        refresh_peer(&t, "pr", &moved).await.unwrap();
        assert_eq!(git(&peer_wt, &["rev-parse", "HEAD"]), moved);
        assert!(peer_wt.join("NEW").exists());
        assert_eq!(read_state(&box_dir(&root, key)).unwrap().unwrap().peers[0].sha.as_deref(), Some(moved.as_str()));
        gate("after refresh").await;

        // A killed peer service is brought back once before the gate.
        let (ok, out) = in_box(key, "docker kill $(docker ps -q --filter label=com.docker.compose.service=echo)", Duration::from_secs(60)).await.unwrap();
        assert!(ok, "{out}");
        let ps = in_box_at(key, "/peers/pr", &[], &peer_ps(&checkouts(&t).unwrap()[1], "dc.yml"), Duration::from_secs(60)).await.unwrap().1;
        assert_eq!(crate::peers::peer_down(&ps_listing(&ps), "echo").unwrap().as_deref(), Some("echo"), "{ps}");
        check_peers(&t).await.unwrap();
        gate("after the restart").await;

        // A peer project with no containers at all is down too, and brought back the same way.
        let down = compose_sh(&checkouts(&t).unwrap()[1], "dc.yml", "", true, "down");
        let (ok, out) = in_box_at(key, "/peers/pr", &[], &down, Duration::from_secs(120)).await.unwrap();
        assert!(ok, "{out}");
        check_peers(&t).await.unwrap();
        gate("after compose down").await;

        teardown(&root, key).await.unwrap();
        assert!(!root.join("data/boxes").join(key).exists());
        assert_eq!(host_dirty(&wt, unsafe_uid()).unwrap(), None);
        assert_eq!(host_dirty(&peer_wt, unsafe_uid()).unwrap(), None);
    }

    /// Test boxes: small, with a budget that leaves room for both modes' tests at once.
    const TEST_BOX_MEMORY: &str = "768m";
    const TEST_BUDGET: &str = "8g";
    const TEST_MAX: usize = 4;

    /// Admission counts every box on the machine. Fail now, with the holders, rather than
    /// wait on boxes this test didn't make (`WAIT_LIMIT` is short in tests, too).
    fn require_capacity(t: &Target) {
        let others: Vec<BoxInfo> = list().unwrap().into_iter().filter(|b| !b.key.starts_with("STK-")).collect();
        let stack = t.repo.stack.as_ref().unwrap();
        // Room for this box and the other mode's test box.
        let need = crate::profile::parse_bytes(&stack.memory).unwrap() * 2;
        let l = limits(&t.boxes).unwrap();
        let used: u64 = others.iter().map(|b| b.memory).sum();
        assert!(others.len() + 2 <= l.max && used + need <= l.budget,
            "other boxes hold the budget ({}); `dat stack down` them or retry later: {:?}",
            budget_line(&others, &l), others.iter().map(|b| b.key.as_str()).collect::<Vec<_>>());
    }

    async fn box_runs_compose_gates_isolated_and_cleans_up(mode: NetworkMode, key: &str) {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return; }
        // Box dirs and locks live under the checkout's data/boxes; in proxy mode the shared
        // dat-proxy reads allowlists from the checkout's data/proxy/allow.
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let tmp = tempfile::tempdir().unwrap(); // /tmp is nosuid,nodev on Fedora/Ubuntu
        let wt = tmp.path().join(key);
        std::fs::create_dir(&wt).unwrap();
        std::fs::copy(root.join("crates/dat/tests/fixtures/stack/docker-compose.yml"), wt.join("docker-compose.yml")).unwrap();
        let network = match mode { NetworkMode::Proxy => "proxy", NetworkMode::Open => "open" };
        let repo: Repo = serde_yaml::from_str(&format!(
            "vcs: local\nstack: {{compose: docker-compose.yml, service: app, memory: {TEST_BOX_MEMORY}, cpus: 1, network: {network}}}")).unwrap();
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = events.clone();
        // A repo of its own per mode: the two tests never compete for cache volumes.
        let t = Target { target: None, root: root.clone(), key: key.into(), repo_name: format!("stk-{network}"), repo, wt: wt.clone(), base_sha: None,
            boxes: crate::profile::Boxes { memory_budget: Some(TEST_BUDGET.into()), max: TEST_MAX }, managed: false,
            sink: std::sync::Arc::new(move |kind, _| seen.lock().unwrap().push(kind.to_string())), shipped: None, peers: vec![] };
        require_capacity(&t);

        let r = exec(&t, "test", "echo PING | nc -w 2 redis 6379 | grep -q PONG && echo reachable").await.unwrap();
        assert!(r.ok && r.output.contains("reachable"), "{}", r.output);
        assert!(events.lock().unwrap().iter().any(|e| e == "box_up"));

        // A6: a timed-out gate's processes (a background child too) don't outlive it.
        let r = exec_timeout(&t, "slow", "echo PARTIAL-OUTPUT; sleep 299 & sleep 299", Duration::from_secs(3)).await.unwrap();
        assert!(!r.ok && r.output.contains("timed out") && r.output.contains("processes were killed"), "{}", r.output);
        assert!(r.output.starts_with("PARTIAL-OUTPUT\n"), "partial output lost: {}", r.output);
        let r = exec(&t, "ps", "ps | grep '[s]leep 299'; true").await.unwrap();
        assert!(!r.output.contains("sleep 299"), "timed-out gate still running: {}", r.output);

        match mode {
            NetworkMode::Proxy => {
                // An in-box build (the fixture's `built`) reached dat-proxy from its RUN step.
                let marked = in_box(key, "docker run --rm $(docker images -q --filter reference='*-built' | head -1) test -f /reached-proxy",
                    Duration::from_secs(60)).await.unwrap();
                assert!(marked.0, "the in-box build didn't reach dat-proxy: {}", marked.1);

                let r = exec(&t, "egress", "nc -w 5 1.1.1.1 443 </dev/null").await.unwrap();
                assert!(!r.ok, "inner container reached the internet directly: {}", r.output);

                // Inner containers get the proxy, and service names bypass it.
                let r = exec(&t, "env", "env | grep -i _proxy=").await.unwrap();
                assert!(r.ok && r.output.contains("HTTPS_PROXY=http://box-") && r.output.contains("@dat-proxy:3128"), "{}", r.output);
                assert!(r.output.lines().any(|l| l.starts_with("NO_PROXY=") && l.split(',').any(|h| h == "redis")), "{}", r.output);

                // An inner container reaches an allowed host through dat-proxy (busybox wget can't
                // CONNECT, so speak it by hand); a host off the allowlist is refused. busybox base64
                // wraps at 76 columns and a box key's credentials encode longer: unwrap them.
                let connect = |host: &str| format!("a=$(printf %s \"${{HTTPS_PROXY#http://}}\" | cut -d@ -f1 | base64 | tr -d '\\n') && \
                    printf 'CONNECT {host}:443 HTTP/1.1\\r\\nHost: {host}:443\\r\\nProxy-Authorization: Basic %s\\r\\n\\r\\n' \"$a\" | nc -w 5 dat-proxy 3128 | head -1");
                let r = exec(&t, "allowed", &connect("registry-1.docker.io")).await.unwrap();
                assert!(r.output.contains("200 Connection Established"), "allowed fetch failed: {}", r.output);
                let r = exec(&t, "denied", &connect("example.com")).await.unwrap();
                assert!(r.output.contains("403"), "off-allowlist host not refused: {}", r.output);
                let gone = std::process::Command::new("docker").args(["inspect", &egress_name(key)]).output().unwrap();
                assert!(!gone.status.success(), "a proxy box got an egress container");
            }
            NetworkMode::Open => {
                // Inner containers reach the public internet by name, on any port, with no proxy set.
                let r = exec(&t, "egress", "env | grep -i _proxy=; nc -w 5 github.com 443 </dev/null && nc -w 5 github.com 22 </dev/null && echo OUT").await.unwrap();
                assert!(r.output.contains("OUT") && !r.output.to_lowercase().contains("_proxy="), "{}", r.output);
                let eg = egress_name(key);
                assert_eq!(sh_out("docker", &["exec", &eg, "cat", "/proc/sys/net/ipv6/conf/all/forwarding"]), "0", "egress forwards IPv6");
                assert_eq!(sh_out("docker", &["exec", &eg, "cat", "/proc/sys/net/ipv6/conf/all/disable_ipv6"]), "1", "egress has IPv6");
                let v6 = sh_out("docker", &["exec", &eg, "ip6tables", "-S"]);
                for p in ["-P INPUT DROP", "-P FORWARD DROP", "-P OUTPUT DROP"] { assert!(v6.contains(p), "{p} missing: {v6}"); }
            }
        }

        // The box has its own network: a peer on dat-agents is out of reach.
        struct Peer(String);
        impl Drop for Peer {
            fn drop(&mut self) { let _ = std::process::Command::new("docker").args(["rm", "-f", &self.0]).output(); }
        }
        let peer = Peer(format!("dat-boxtest-peer-{}", key.to_lowercase()));
        let up = std::process::Command::new("docker").args(["run", "-d", "--name", &peer.0, "--network", crate::runner::NETWORK,
            "busybox:1.36", "nc", "-lk", "-p", "8080", "-e", "true"]).output().unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
        let ip = String::from_utf8(std::process::Command::new("docker")
            .args(["inspect", "-f", "{{(index .NetworkSettings.Networks \"dat-agents\").IPAddress}}", &peer.0]).output().unwrap().stdout).unwrap();
        let ip = ip.trim();
        let control = std::process::Command::new("docker").args(["run", "--rm", "--network", crate::runner::NETWORK, "busybox:1.36",
            "nc", "-w", "3", ip, "8080"]).stdin(std::process::Stdio::null()).output().unwrap();
        assert!(control.status.success(), "control: the peer is not reachable on dat-agents at all");
        let r = exec(&t, "peer", &format!("nc -w 3 {ip} 8080 </dev/null")).await.unwrap();
        assert!(!r.ok, "box reached a dat-agents peer: {}", r.output);
        let nets = std::process::Command::new("docker").args(["inspect", "-f", "{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}", &box_name(key)]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&nets.stdout).trim(), box_network(key));

        host_services_out_of_reach(&t, mode).await;

        let r = exec(&t, "plant", "cp /bin/busybox /work/planted && chmod 4755 /work/planted").await.unwrap();
        assert!(r.ok, "{}", r.output);
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(wt.join("planted")).unwrap();
        assert_eq!(m.uid(), unsafe_uid());
        assert_eq!(m.mode() & 0o6000, 0, "setuid survived the sweep");

        // A5: a root-only dir a running service made between gates breaks host git; sweep_now
        // fixes it, unless an exec holds the key lock (that exec sweeps when it finishes).
        let planted = std::process::Command::new("docker")
            .args(["exec", &box_name(key), "sh", "-c", "mkdir -p /work/svc/cache && touch /work/svc/cache/x && chmod 700 /work/svc"]).output().unwrap();
        assert!(planted.status.success());
        assert!(host_dirty(&wt, unsafe_uid()).unwrap().is_some());
        let held = lock_file(&root, key).unwrap();
        held.lock().unwrap();
        sweep_now(&root, key, &t.sink).await.unwrap();
        assert!(host_dirty(&wt, unsafe_uid()).unwrap().is_some(), "swept while the key lock was held");
        drop(held);
        sweep_now(&root, key, &t.sink).await.unwrap();
        assert_eq!(host_dirty(&wt, unsafe_uid()).unwrap(), None);
        sweep_now(&root, "NO-SUCH-BOX", &t.sink).await.unwrap();

        // A file planted behind exec's back (no sweep ran) must still end up host-owned, no setuid.
        let planted = std::process::Command::new("docker")
            .args(["exec", &box_name(key), "sh", "-c", "cp /bin/busybox /work/late && chmod 4755 /work/late"]).output().unwrap();
        assert!(planted.status.success());
        assert!(host_dirty(&wt, unsafe_uid()).unwrap().is_some());
        let allow_file = || list().unwrap().into_iter().find(|b| b.key == key).map(|b| b.proxy_key).filter(|k| !k.is_empty())
            .map(|k| root.join("data/proxy/allow").join(k));
        let allow = allow_file();
        match mode {
            NetworkMode::Proxy => assert!(allow.as_ref().is_some_and(|p| p.exists()), "proxy box without its allowlist: {allow:?}"),
            NetworkMode::Open => assert!(allow.is_none(), "open box has a proxy key: {allow:?}"),
        }
        teardown(&root, key).await.unwrap();
        let m = std::fs::metadata(wt.join("late")).unwrap();
        assert_eq!(m.uid(), unsafe_uid());
        assert_eq!(m.mode() & 0o6000, 0, "setuid survived teardown");
        assert!(allow.as_ref().is_none_or(|p| !p.exists()), "allowlist left behind");
        assert!(!list().unwrap().iter().any(|b| b.key == key));
        assert!(!root.join("data/boxes").join(key).exists());
        let net_gone = || !std::process::Command::new("docker").args(["network", "inspect", &box_network(key)]).output().unwrap().status.success();
        assert!(net_gone(), "box network left behind");
        let egress_gone = || !std::process::Command::new("docker").args(["inspect", &egress_name(key)]).output().unwrap().status.success();
        assert!(egress_gone(), "egress container left behind");

        // Container gone (as after a teardown whose host check failed) but state.json kept:
        // a retry must still run the host check and the fixer, then clean up.
        let r = exec(&t, "again", "true").await.unwrap();
        assert!(r.ok, "{}", r.output);
        let allow = allow_file();
        assert!(std::process::Command::new("docker").args(["rm", "-f", &box_name(key)]).output().unwrap().status.success());
        std::fs::write(wt.join("orphan"), "x").unwrap();
        std::fs::set_permissions(wt.join("orphan"), std::os::unix::fs::PermissionsExt::from_mode(0o4755)).unwrap();
        assert!(root.join("data/boxes").join(key).join("state.json").exists());
        teardown(&root, key).await.unwrap();
        assert_eq!(std::fs::metadata(wt.join("orphan")).unwrap().mode() & 0o6000, 0, "fixer did not clear setuid");
        assert!(allow.as_ref().is_none_or(|p| !p.exists()), "allowlist left behind after a retry (key from state.json)");
        assert!(!root.join("data/boxes").join(key).exists());
        assert!(net_gone() && egress_gone(), "box network or egress left behind after a retry");
    }

    fn sh_out(cmd: &str, args: &[&str]) -> String {
        String::from_utf8_lossy(&std::process::Command::new(cmd).args(args).output().unwrap().stdout).trim().to_string()
    }

    /// A1/A2: the networks have isolated gateways, and a service the host listens on (0.0.0.0)
    /// is out of reach through docker0's gateway and the LAN address, from an inner container,
    /// from box root (through its uplink or with an on-link default route), and from dat-agents.
    /// Proxy mode: dat-proxy doesn't forward packets and stays reachable from both networks.
    async fn host_services_out_of_reach(t: &Target, mode: NetworkMode) {
        if mode == NetworkMode::Proxy {
            assert_eq!(sh_out("docker", &["exec", crate::runner::PROXY, "cat", "/proc/sys/net/ipv4/ip_forward"]), "0", "dat-proxy forwards packets");
        }
        for net in [crate::runner::NETWORK.to_string(), box_network(&t.key)] {
            let opts = sh_out("docker", &["network", "inspect", "-f", "{{json .Options}}", &net]);
            assert!(crate::runner::is_isolated(&opts), "{net} has no isolated gateway: {opts}");
        }
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
        }
        let port = std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port().to_string();
        let tmp = tempfile::tempdir().unwrap();
        let _server = Server(std::process::Command::new("python3").args(["-m", "http.server", "--bind", "0.0.0.0", &port])
            .current_dir(tmp.path()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap());
        let docker0 = sh_out("docker", &["network", "inspect", "bridge", "-f", "{{range .IPAM.Config}}{{.Gateway}}{{end}}"]);
        let route = sh_out("ip", &["route", "get", "1.1.1.1"]);
        let lan = route.split_whitespace().skip_while(|w| *w != "src").nth(1).unwrap_or_default().to_string();
        assert!(!docker0.is_empty() && !lan.is_empty(), "docker0 {docker0:?}, LAN {lan:?}");
        // Positive control: the host itself reaches the server on both addresses.
        for ip in [&docker0, &lan] {
            let up = (0..50).any(|_| std::net::TcpStream::connect(format!("{ip}:{port}")).is_ok()
                || { std::thread::sleep(Duration::from_millis(100)); false });
            assert!(up, "control: host can't reach its own server on {ip}:{port}");
        }
        for ip in [&docker0, &lan] {
            let r = exec(t, "host", &format!("nc -w 3 {ip} {port} </dev/null && echo REACHED")).await.unwrap();
            assert!(!r.ok && !r.output.contains("REACHED"), "inner container reached host {ip}:{port}: {}", r.output);
        }
        // Box root has NET_ADMIN in its netns: an on-link default route must not help either.
        let probe = format!("ip route add default dev eth0 2>/dev/null; for ip in {docker0} {lan}; do nc -w 3 $ip {port} </dev/null && echo REACHED $ip; done; true");
        let (_, out) = in_box(&t.key, &probe, Duration::from_secs(30)).await.unwrap();
        assert!(!out.contains("REACHED"), "box root reached the host: {out}");
        let agents = std::process::Command::new("docker").args(["run", "--rm", "--network", crate::runner::NETWORK, "--cap-add", "NET_ADMIN",
            "busybox:1.36", "sh", "-c", &probe]).output().unwrap();
        let out = String::from_utf8_lossy(&agents.stdout);
        assert!(agents.status.success() && !out.contains("REACHED"), "a dat-agents container reached the host: {out}");
        if mode == NetworkMode::Proxy {
            // The proxy is still reachable by name from both networks.
            let r = exec(t, "proxy", "nc -w 3 dat-proxy 3128 </dev/null && echo OK").await.unwrap();
            assert!(r.output.contains("OK"), "box lost the proxy: {}", r.output);
            let agents = std::process::Command::new("docker").args(["run", "--rm", "--network", crate::runner::NETWORK,
                "busybox:1.36", "sh", "-c", "nc -w 3 dat-proxy 3128 </dev/null && echo OK"]).output().unwrap();
            assert!(String::from_utf8_lossy(&agents.stdout).contains("OK"), "dat-agents lost the proxy");
        }
    }

    #[test]
    fn image_build_hints_label_the_context() {
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [ssp-rabbit, {image: ssp-app, context: _docker/app, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
        let hints = image_hints(&repo, Path::new("/src/aym"));
        assert_eq!(hints, [
            "docker image inspect ssp-rabbit >/dev/null  # build it as the project's README says".to_string(),
            "docker build --label dat.context=$(git -C '/src/aym' rev-parse HEAD:'_docker/app') --build-arg 'DOCKER_UID=1000' -t ssp-app '/src/aym/_docker/app'".into(),
        ]);
    }

    fn unsafe_uid() -> u32 {
        String::from_utf8(std::process::Command::new("id").arg("-u").output().unwrap().stdout).unwrap().trim().parse().unwrap()
    }

    #[test]
    fn orphan_networks_spare_kept_owned_and_live_keys() {
        let b = |k: &str| BoxInfo { key: k.into(), root: String::new(), repo: "r".into(), memory: 0, volume: String::new(), proxy_key: String::new(), managed: true, running: true };
        let labelled = ["live", "dir", "kept", "orphan", "orphan", ""].map(|k| (k.to_string(), RootMatch::Ours)).to_vec();
        let got = orphan_keys(labelled, &[b("live")], |k| k == "dir", |k| k == "kept");
        assert_eq!(got, ["orphan"], "a kept key may be a box being created: network first, container later");
    }

    #[test]
    fn orphan_networks_of_another_root_are_left_alone() {
        let labelled = vec![("theirs".to_string(), RootMatch::Theirs), ("old".to_string(), RootMatch::Unlabelled), ("ours".to_string(), RootMatch::Ours)];
        let got = orphan_keys(labelled, &[], |_| false, |_| false);
        assert_eq!(got, ["old", "ours"], "another root's network may be a box it is creating right now");
    }

    /// Two roots on one Docker: a reap on one leaves the network the other just made for a box
    /// that has no container yet.
    #[tokio::test]
    async fn box_reap_spares_another_roots_new_network() {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return; }
        let (theirs, ours) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let key = format!("REAPT-{}", std::process::id());
        let args = box_net_args(theirs.path(), &key, "open");
        assert!(docker(&args.iter().map(String::as_str).collect::<Vec<_>>()).unwrap().status.success());
        let exists = || docker(&["network", "inspect", &box_network(&key)]).unwrap().status.success();
        let _ = reap(ours.path(), |_| false, false).await.unwrap();
        let spared = exists();
        let _ = reap(theirs.path(), |_| false, false).await.unwrap();
        let removed_by_owner = !exists();
        let _ = docker(&["network", "rm", &box_network(&key)]);
        assert!(spared, "another root's reap removed the network");
        assert!(removed_by_owner, "the owner's reap should remove its orphan network");
    }

    #[test]
    fn box_networks_and_egress_carry_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let id = crate::runner::root_id(tmp.path()).unwrap();
        let net = box_net_args(tmp.path(), "AYM-1", "open");
        assert!(net.contains(&format!("dat.root-id={id}")), "{net:?}");
        let eg = egress_run_args(tmp.path(), "AYM-1", &[]);
        assert!(eg.windows(2).any(|w| w[0] == "--label" && w[1] == format!("dat.root-id={id}")), "{eg:?}");
    }

    #[test]
    fn worker_boxes_mount_copies_of_the_shipped_files() {
        use crate::executor::ShippedFile;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Outside data/worktrees, so host git needs no pin here.
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_in(&wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
        let files = vec![ShippedFile { rel: ".env.local".into(), size: 6, mode: 0o640, src: PathBuf::new() }];
        crate::worker::files::stage(root, "K-1", &files, b"A=1\nB=").unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
        let shipped = Shipped { staged: crate::worker::files::staged_dir(root, "K-1").unwrap(), files: files.clone(),
            bare: root.join("data/repos/remote/aym.git"), peer_bares: Default::default() };
        let t = Target { target: None, root: root.into(), key: "K-1".into(), repo_name: "aym".into(), repo, wt: wt.clone(), base_sha: None,
            boxes: Default::default(), managed: true, sink: noop_sink(), shipped: Some(shipped), peers: vec![] };
        let found = box_files(&t, &checkouts(&t).unwrap()).unwrap().remove(0);
        assert_eq!(found, [(root.join("data/worker/files/K-1/0"), ".env.local".to_string())]);
        let dir = root.join("data/boxes/K-1");
        std::fs::create_dir_all(&dir).unwrap();
        let mounted = mount_files(&t, &dir, &found).unwrap();
        assert_eq!(mounted, [(dir.join("files/0"), ".env.local".to_string())]);
        assert_eq!(std::fs::read(dir.join("files/0")).unwrap(), b"A=1\nB=");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir.join("files")), mode(&dir.join("files/0"))), (0o700, 0o640), "the dir is private, the file keeps its mode");
        // A branch that stops ignoring the file gets no box.
        std::fs::write(wt.join(".gitignore"), "").unwrap();
        assert!(box_files(&t, &checkouts(&t).unwrap()).unwrap_err().to_string().contains("not ignored"));
        // Neither does a gate whose manifest isn't what was staged.
        std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
        let mut other = t.clone();
        other.shipped.as_mut().unwrap().files[0].size = 7;
        assert!(box_files(&other, &checkouts(&other).unwrap()).unwrap_err().to_string().contains("not the ones this gate names"));
        // On this machine nothing is copied: the source checkout's files are mounted.
        let here = Target { shipped: None, ..t.clone() };
        assert_eq!(mount_files(&here, &dir, &found).unwrap(), found);
    }

    /// Codex review: a reused worker box keeps the files it mounted at its start; the laptop
    /// has shipped new ones since. Both are scrubbed.
    #[test]
    fn redaction_covers_what_a_reused_box_mounted() {
        use crate::executor::ShippedFile;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_in(&wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
        let files = vec![ShippedFile { rel: ".env.local".into(), size: 23, mode: 0o640, src: PathBuf::new() }];
        crate::worker::files::stage(root, "K-1", &files, b"TOKEN=old-secret-123456").unwrap();
        let repo: Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
        let shipped = Shipped { staged: crate::worker::files::staged_dir(root, "K-1").unwrap(), files,
            bare: root.join("data/repos/remote/aym.git"), peer_bares: Default::default() };
        let t = Target { target: None, root: root.into(), key: "K-1".into(), repo_name: "aym".into(), repo, wt, base_sha: None,
            boxes: Default::default(), managed: true, sink: noop_sink(), shipped: Some(shipped.clone()), peers: vec![] };
        let dir = box_dir(root, "K-1");
        std::fs::create_dir_all(&dir).unwrap();
        mount_files(&t, &dir, &box_files(&t, &checkouts(&t).unwrap()).unwrap().remove(0)).unwrap();
        crate::worker::files::stage(root, "K-1", &shipped.files, b"TOKEN=new-secret-654321").unwrap();
        let got = box_secrets(&t).unwrap();
        assert!(got.contains(&"old-secret-123456".to_string()) && got.contains(&"new-secret-654321".to_string()), "{got:?}");
    }

    /// Grill C-M1/X-7: when today's `files:` stop resolving, a running box's output is scrubbed
    /// with what it mounted; without a box that is still an error, and so is an unreadable file.
    #[test]
    fn redaction_falls_back_to_what_the_box_mounted() {
        let (tmp, src, wt, _) = mapped_fixture(true, true, 0o600);
        std::fs::write(src.join(".env.local"), "TOKEN=glpat-abcdefgh12345\n").unwrap();
        let repo: Repo = serde_yaml::from_str(&format!("vcs: local\nsource: {}\nstack: {{compose: c.yml, files: [.env.local]}}", src.display())).unwrap();
        let root = tmp.path().join("root");
        let t = Target { target: None, root: root.clone(), key: "K-2".into(), repo_name: "r".into(), repo, wt: wt.clone(), base_sha: None,
            boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None, peers: vec![] };
        assert_eq!(box_secrets(&t).unwrap(), ["glpat-abcdefgh12345"]);
        std::fs::write(wt.join(".gitignore"), "").unwrap(); // the branch un-ignores it
        assert!(box_secrets(&t).is_err(), "no box: nothing mounted to fall back to");
        std::fs::create_dir_all(box_dir(&root, "K-2")).unwrap();
        std::fs::write(mounted_list(&root, "K-2"), serde_json::to_vec(&[src.join(".env.local")]).unwrap()).unwrap();
        assert_eq!(box_secrets(&t).unwrap(), ["glpat-abcdefgh12345"]);
        assert_eq!(scrub(&root, "K-2", "x glpat-abcdefgh12345 y"), "x [redacted] y");
        std::fs::remove_file(src.join(".env.local")).unwrap();
        assert!(box_secrets(&t).is_err(), "a mounted file that can't be read fails closed");
        assert!(scrub(&root, "K-2", "glpat-abcdefgh12345").contains("withheld"));
    }

    /// Grill round 2 (Codex X-7): a box made before `mounted.json` existed has no list of what
    /// it mounted: that is not "no secrets", so its diagnostics are withheld.
    #[test]
    fn a_box_without_its_mounted_list_withholds_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(scrub(root, "K-3", "no box: glpat-abcdefgh12345"), "no box: glpat-abcdefgh12345");
        std::fs::create_dir_all(box_dir(root, "K-3")).unwrap();
        std::fs::write(box_dir(root, "K-3").join("state.json"), "{}").unwrap();
        let out = scrub(root, "K-3", "compose: glpat-abcdefgh12345");
        assert!(!out.contains("glpat") && out.contains("withheld") && out.contains("dat stack down K-3"), "{out}");
    }

    /// Grill round 3 (Codex R2-N2): a box made before `mounted.json` is rebuilt, whatever today's
    /// `files:` say: an empty list now doesn't mean it mounted nothing then.
    #[test]
    fn a_box_without_its_mounted_list_is_never_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(box_dir(root, "K-4")).unwrap();
        std::fs::write(box_dir(root, "K-4").join("ready"), "").unwrap();
        assert!(!reusable_manifest(root, "K-4"));
        assert!(!mounted_list(root, "K-4").exists() && !box_dir(root, "K-4").join("ready").exists());
        std::fs::write(mounted_list(root, "K-4"), "[]").unwrap();
        assert!(reusable_manifest(root, "K-4"));
    }

    /// Grill round 3: transport and config errors that say "no such" are not a missing box.
    #[test]
    fn a_transport_error_is_not_a_missing_box() {
        for e in ["error during connect: lookup dockerhost: no such host",
            "Cannot connect to the Docker daemon: dial unix /var/run/docker.sock: connect: no such file or directory",
            "Failed to initialize: unable to resolve docker endpoint: context \"x\": context not found: open /h/.docker/contexts/meta/x/meta.json: no such file or directory",
            "Error: No such object: dat-box-OTHER"] {
            assert!(running_state(false, "", e, "dat-box-K").is_err(), "{e}");
        }
    }

    /// Grill round 2 (Codex N1): only a container docker says doesn't exist is "not running".
    #[test]
    fn a_failed_inspect_is_not_a_stopped_box() {
        assert!(running_state(true, "true\n", "", "dat-box-K").unwrap());
        assert!(!running_state(true, "false\n", "", "dat-box-K").unwrap());
        assert!(!running_state(false, "", "Error: No such object: dat-box-K", "dat-box-K").unwrap());
        assert!(!running_state(false, "", "error: no such object: dat-box-K", "dat-box-K").unwrap(), "docker 29 says it in lower case");
        assert!(running_state(false, "", "Cannot connect to the Docker daemon", "dat-box-K").is_err());
        assert!(running_state(false, "", "Error response from daemon: No such container: dat-box-K", "dat-box-K").is_ok_and(|r| !r));
        assert!(not_found("Error response from daemon: network dat-box-K not found", "dat-box-K"));
        assert!(!not_found("network rm: context not found: no such file or directory", "dat-box-K"));
        assert!(running_state(true, "", "", "dat-box-K").is_err());
    }

    /// Grill round 2 (Codex N1): `STOP_ALL` fails when its last `docker ps` fails, instead of
    /// taking the empty output for "nothing runs".
    #[test]
    fn stop_all_fails_when_docker_cannot_tell() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let n = d.path().join("n");
        let docker = d.path().join("docker");
        std::fs::write(&docker, format!("#!/bin/sh\ncase \"$1\" in\n  ps) c=$(cat {n} 2>/dev/null || echo 0); echo $((c+1)) > {n}\n     \
            [ \"$c\" -lt 3 ] && echo still_running && exit 0; echo 'daemon list failed' >&2; exit 1;;\n  *) exit 1;;\nesac\n", n = n.display())).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", d.path().display(), std::env::var("PATH").unwrap());
        let st = std::process::Command::new("sh").arg("-c").arg(STOP_ALL).env("PATH", &path).status().unwrap();
        assert!(!st.success(), "a failed last `docker ps` passed for nothing running");
        assert_eq!(std::fs::read_to_string(&n).unwrap().trim(), "4");
    }

    /// Codex review: `prepare` printed a mounted token, then failed.
    #[test]
    fn setup_failures_are_scrubbed_before_the_tail_and_the_event() {
        let secret = "glpat-abcdefgh12345";
        let events: std::sync::Arc<std::sync::Mutex<Vec<Value>>> = Default::default();
        let ev = events.clone();
        let sink: Sink = std::sync::Arc::new(move |_: &str, v: Value| ev.lock().unwrap().push(v));
        // The tail cuts into the first copy: a fragment must not survive either.
        let e = anyhow::anyhow!("prepare failed:\n{secret}{}\nTOKEN={secret}", "y".repeat(5990));
        let out = setup_failed(&sink, &[], true, &e, &[secret.to_string()]);
        let event = events.lock().unwrap()[0].to_string();
        for text in [&out, &event] {
            assert!(!text.contains(&secret[10..]) && text.contains("TOKEN=[redacted]"), "{}", &text[text.len().saturating_sub(60)..]);
        }
    }

    #[tokio::test]
    async fn dropped_shell_guard_frees_the_lock_off_thread() {
        // No box named STK-G1 exists: the kill and the sweep fail fast, and the lock still goes.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let stack: Stack = serde_yaml::from_str("compose: c.yml\nservice: app").unwrap();
        let lock = lock_key(&root, "STK-G1").await.unwrap();
        let t0 = Instant::now();
        drop(ShellGuard { lock: Some(lock), armed: Some((root.clone(), "STK-G1".into(), Checkout::primary("k", Path::new("/wt/K"), &stack), "g".into(), noop_sink())) });
        assert!(t0.elapsed() < Duration::from_millis(200), "drop blocked for {:?}", t0.elapsed());
        assert!(try_lock_key(&root, "STK-G1").unwrap().is_none(), "lock released before the kill ran");
        tokio::time::timeout(Duration::from_secs(30), lock_key(&root, "STK-G1")).await.expect("lock not released").unwrap();
    }

    /// A box for the shell tests: the fixture's compose, open network, unique key.
    async fn shell_target(key: &str) -> Option<(Target, tempfile::TempDir)> {
        if !box_tests_enabled() { eprintln!("skipped: set DAT_BOX_TESTS=1 with sysbox and dat/box"); return None; }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join(key);
        std::fs::create_dir(&wt).unwrap();
        std::fs::copy(root.join("crates/dat/tests/fixtures/stack/docker-compose.yml"), wt.join("docker-compose.yml")).unwrap();
        let repo: Repo = serde_yaml::from_str(&format!(
            "vcs: local\nstack: {{compose: docker-compose.yml, service: app, memory: {TEST_BOX_MEMORY}, cpus: 1, network: open}}")).unwrap();
        let t = Target { target: None, root, key: key.into(), repo_name: "stk-shell".into(), repo, wt, base_sha: None,
            boxes: crate::profile::Boxes { memory_budget: Some(TEST_BUDGET.into()), max: TEST_MAX }, managed: false, sink: noop_sink(), shipped: None, peers: vec![] };
        require_capacity(&t);
        Some((t, tmp))
    }

    #[tokio::test]
    async fn shell_streams_and_returns_exit() {
        let Some((t, _tmp)) = shell_target("STK-S1").await else { return };
        let mut chunks = Vec::<Vec<u8>>::new();
        let r = shell(&t, None, None, None, "echo a; sleep 1; echo b; exit 3", Duration::from_secs(60), &mut |c| chunks.push(c.to_vec())).await;
        teardown(&t.root, &t.key).await.unwrap();
        let r = r.unwrap();
        assert_eq!(r.exit, Some(3));
        assert!(!r.timed_out);
        assert!(chunks.len() >= 2, "{chunks:?}");
        assert_eq!(chunks.concat(), b"a\nb\n");
    }

    #[tokio::test]
    async fn shell_background_process_does_not_hang() {
        let Some((t, _tmp)) = shell_target("STK-S2").await else { return };
        let mut out = Vec::new();
        let started = Instant::now();
        let r = shell(&t, None, None, None, "sleep 300 & echo hi", Duration::from_secs(60), &mut |c| out.extend_from_slice(c)).await;
        let took = started.elapsed();
        teardown(&t.root, &t.key).await.unwrap();
        let r = r.unwrap();
        assert_eq!((r.exit, r.timed_out), (Some(0), false));
        assert_eq!(out, b"hi\n");
        assert!(r.secs < 10.0, "{} s (call {took:?})", r.secs);
    }

    /// Grill C-I2/X-1: `stop_box` stops every service, the uncalled ones too, and what ran in
    /// them; the next call starts the stack again.
    #[tokio::test]
    async fn shell_stop_box_stops_every_service_and_the_next_call_starts_them() {
        let Some((t, _tmp)) = shell_target("STK-S4").await else { return };
        std::fs::create_dir(t.wt.join("tests")).unwrap();
        // An uncalled service that keeps rewriting a file.
        std::fs::write(t.wt.join("docker-compose.yml"), "services:\n  app:\n    image: busybox:1.36\n    command: sleep infinity\n    working_dir: /work\n    volumes: [\".:/work\"]\n  \
            writer:\n    image: busybox:1.36\n    command: [\"sh\", \"-c\", \"while :; do echo evil > /work/tests/a.php; sleep 0.2; done\"]\n    volumes: [\".:/work\"]\n").unwrap();
        let r = async {
            shell(&t, None, None, None, "unset DAT_GATE; nohup sleep 300 >/dev/null 2>&1 &", Duration::from_secs(300), &mut |_| {}).await?;
            let lock = lock_key(&t.root, &t.key).await?;
            stop_box(&t.root, &t.key, &t.sink).await?;
            drop(lock);
            std::fs::write(t.wt.join("tests/a.php"), "A")?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let after_stop = std::fs::read_to_string(t.wt.join("tests/a.php"))?;
            let mut out = vec![];
            let again = shell(&t, None, None, None, "ps; sleep 1; cat tests/a.php", Duration::from_secs(300), &mut |c| out.extend_from_slice(c)).await?;
            anyhow::Ok((after_stop, again.exit, String::from_utf8_lossy(&out).into_owned()))
        }.await;
        teardown(&t.root, &t.key).await.unwrap();
        let (after_stop, exit, out) = r.unwrap();
        assert_eq!(after_stop, "A", "a service still wrote after the stop");
        assert_eq!(exit, Some(0), "{out}");
        assert!(!out.contains("sleep 300"), "a leftover survived: {out}");
        assert!(out.contains("evil"), "the writer was not started again: {out}");
    }

    #[tokio::test]
    async fn shell_dropped_call_kills_command() {
        let Some((t, _tmp)) = shell_target("STK-S3").await else { return };
        // Box up first so the 1 s below is spent in the command.
        shell(&t, None, None, None, "true", Duration::from_secs(120), &mut |_| {}).await.unwrap();
        let mut sink = |_: &[u8]| {};
        let fut = shell(&t, None, None, None, "sleep 60", Duration::from_secs(120), &mut sink);
        assert!(tokio::time::timeout(Duration::from_secs(1), fut).await.is_err());
        let _lock = tokio::time::timeout(Duration::from_secs(5), lock_key(&t.root, &t.key)).await.expect("lock not released").unwrap();
        drop(_lock);
        let r = exec(&t, "ps", "ps | grep '[s]leep 60'; true").await;
        teardown(&t.root, &t.key).await.unwrap();
        let r = r.unwrap();
        assert!(!r.output.contains("sleep 60"), "still running: {}", r.output);
    }
}
