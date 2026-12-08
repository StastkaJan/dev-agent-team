use super::*;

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

pub(super) fn compose_in_box(key: &str, c: &Checkout, compose: &str) -> Vec<String> {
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
pub(super) fn refresh_steps(c: &Checkout, compose: &str) -> [String; 3] {
    [
        compose_sh(c, compose, "", true, "stop"),
        compose_sh(c, compose, "--progress plain", true, "build"),
        compose_sh(c, compose, "", true, "up -d --force-recreate"),
    ]
}

/// Every container of a peer's project, with its state and exit code (spec §8).
pub(super) fn peer_ps(c: &Checkout, compose: &str) -> String {
    compose_sh(c, compose, "", true, "ps -a --format json")
}

/// The JSON of a `compose ps` run whose stderr came along (compose prints warnings there).
pub(super) fn ps_listing(out: &str) -> String {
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
pub(super) fn kill_marked(line: &str) -> String {
    let marked = format!("tr '\\0' '\\n' < \"$p/environ\" 2>/dev/null | grep -qx '{line}'");
    format!("command -v tr >/dev/null || exit 1; for pass in 1 2; do for p in /proc/[0-9]*; do \
        [ \"${{p#/proc/}}\" = \"$$\" ] && continue; {marked} && kill -9 \"${{p#/proc/}}\" 2>/dev/null; done; done; \
        sleep 1; for p in /proc/[0-9]*; do [ -d \"$p\" ] || continue; {marked} && exit 1; done; exit 0")
}

/// Run in a box as `sh -c LEFTOVER_GATES sh <kill_marked script>`: removes every inner
/// `dat-gate-*` container (Dockerfile stacks), then kills every gate process (any `DAT_GATE=`)
/// in each running inner container (compose stacks). Exits non-zero unless all of it worked.
/// Needs no knowledge of the box's stack: a dead daemon's state says nothing about its gates.
pub(super) const LEFTOVER_GATES: &str = "fail=0; gates=$(docker ps -aq --filter name=^dat-gate-) || fail=1; \
    [ -z \"$gates\" ] || docker rm -f $gates >/dev/null || fail=1; \
    cs=$(docker ps -q) || fail=1; \
    for c in $cs; do docker exec -u 0 \"$c\" sh -c \"$1\" || fail=1; done; exit $fail";

/// `docker exec` arguments that stop every gate still running in box `key`.
pub(super) fn leftover_gates_args(key: &str) -> Vec<String> {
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

pub(super) const CACHE_DIR: &str = "/var/lib/docker/dat-cache";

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
