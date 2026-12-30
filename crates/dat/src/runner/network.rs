use super::*;

/// Driver options for dat's internal networks. With an isolated gateway the host gets no
/// address on the bridge, so containers can't reach host services (anything listening on
/// 0.0.0.0) through the gateway IP. Docker 28 or newer.
pub const ISOLATED_GATEWAY: [(&str, &str); 2] = [
    ("com.docker.network.bridge.gateway_mode_ipv4", "isolated"),
    ("com.docker.network.bridge.gateway_mode_ipv6", "isolated"),
];

/// `docker network create` arguments for an internal network with an isolated gateway.
pub fn internal_network_args(name: &str, labels: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["network", "create", "--internal"].map(String::from).to_vec();
    for (k, v) in ISOLATED_GATEWAY {
        a.extend(["-o".into(), format!("{k}={v}")]);
    }
    for l in labels {
        a.extend(["--label".into(), l.clone()]);
    }
    a.push(name.into());
    a
}

/// `docker network inspect -f '{{json .Options}}'` output: true if both gateways are isolated.
pub fn is_isolated(options_json: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(options_json.trim()).unwrap_or_default();
    ISOLATED_GATEWAY.iter().all(|(k, want)| v[*k] == *want)
}

/// Major version of `docker version -f '{{.Server.Version}}'` (e.g. "29.0.1" → 29).
pub fn docker_major(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

pub const MIN_DOCKER: u32 = 28;

/// True if a `{{.Server.Version}}` is at least `MIN_DOCKER` ("29.0.0-rc.1" counts).
pub fn docker_supported(version: &str) -> bool {
    docker_major(version).is_some_and(|m| m >= MIN_DOCKER)
}

/// Fails with a clear message when Docker is missing, doesn't answer or is too old for isolated gateways.
pub(crate) fn require_isolated_gateways() -> Result<()> {
    check_docker_version(std::process::Command::new("docker").args(["version", "-f", "{{.Server.Version}}"]).output())
}

/// The result of `docker version -f '{{.Server.Version}}'`, checked.
pub(super) fn check_docker_version(out: std::io::Result<std::process::Output>) -> Result<()> {
    let out = match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
            anyhow::bail!("Docker is not installed (no `docker` command found): install Docker {MIN_DOCKER} or newer"),
        out => out.context("running `docker version`")?,
    };
    anyhow::ensure!(out.status.success(), "Docker doesn't answer: start it and make sure your user can run \
        `docker info` ({})", String::from_utf8_lossy(&out.stderr).trim());
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    anyhow::ensure!(docker_supported(&v), "Docker {MIN_DOCKER} or newer is needed (this daemon reports {v:?}): dat's \
        internal networks use gateway_mode_ipv4=isolated so containers can't reach services on the host");
    Ok(())
}

/// The allowlist dir dat-proxy mounts, by its real path: a root whose `data/proxy` links to the
/// owner's (a worktree, a test's temp root) creates the proxy on the owner's dir, so the proxy
/// outlives that root.
pub fn proxy_allow_dir(root: &Path) -> Result<PathBuf> {
    let allow = root.join("data/proxy/allow");
    std::fs::create_dir_all(&allow)?;
    Ok(std::fs::canonicalize(&allow)?)
}

/// `docker run` arguments for dat-proxy. Forwarding is off: box root has NET_ADMIN in its own
/// network namespace and could otherwise route through the proxy's addresses.
pub fn proxy_run_args(allow: &Path) -> Vec<String> {
    ["run", "-d", "--name", PROXY, "--restart", "unless-stopped", "--read-only", "--cap-drop", "ALL",
        "--sysctl", "net.ipv4.ip_forward=0", "--sysctl", "net.ipv6.conf.all.forwarding=0", "-v"]
        .map(String::from).into_iter()
        .chain([format!("{}:/allow:ro", allow.display()), "dat/proxy".into()])
        .collect()
}

/// `docker inspect -f PROXY_STATE dat-proxy`: the proxy's state and its configured sysctl.
pub const PROXY_STATE: &str = "{{.State.Running}} {{index .HostConfig.Sysctls \"net.ipv4.ip_forward\"}}";

/// `docker inspect -f PROXY_ALLOW dat-proxy`: the host directory mounted at `/allow`.
pub const PROXY_ALLOW: &str = "{{range .Mounts}}{{if eq .Destination \"/allow\"}}{{.Source}}{{end}}{{end}}";

/// Why a dat-proxy (running or not) that mounts `mounted` at `/allow` can't serve the root whose
/// allowlist dir is `ours`; `None` when it is that very directory, by path or (through a
/// symlink or bind mount) by device and inode. One dat-proxy serves a Docker host, so one dat
/// root's allowlists: every other root on the host must share its `data/proxy` (spec §11a).
pub fn proxy_allow_problem(ours: &Path, mounted: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let theirs = Path::new(mounted);
    let same = |a: &Path, b: &Path| {
        let canon = |p: &Path| std::fs::canonicalize(p).ok();
        let inode = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
        canon(a).is_some_and(|c| Some(c) == canon(b)) || inode(a).is_some_and(|i| Some(i) == inode(b))
    };
    if !mounted.is_empty() && same(ours, theirs) {
        return None;
    }
    if mounted.is_empty() {
        return Some(format!("{PROXY} exists on this Docker host but mounts no allowlist dir at /allow; it isn't dat's. \
            Remove it (`docker rm -f {PROXY}`) and dat recreates it"));
    }
    let owner = theirs.parent().and_then(Path::parent).and_then(Path::parent).unwrap_or(theirs);
    let shared = ours.parent().unwrap_or(ours);
    Some(format!("{PROXY} on this Docker host reads the allowlists of the dat root at {} ({mounted}), not this root's ({}), \
        so every agent's egress here would be denied. One dat root per Docker host owns {PROXY}: make {} a symlink to \
        (or a bind mount of) {}, or stop that root's dat and `docker rm -f {PROXY}`", owner.display(), ours.display(),
        shared.display(), theirs.parent().unwrap_or(theirs).display()))
}

/// What `ensure_network` does about dat-proxy.
#[derive(Debug, PartialEq)]
pub enum ProxyAction {
    Keep,
    /// None exists, or this root's needs recreating.
    Create,
    /// It is another root's (or not dat's): never removed or recreated from here.
    Refuse(String),
}

/// `exists`: `docker inspect dat-proxy` found a container, running or not; `state` is its
/// `PROXY_STATE`, `mounted` its `PROXY_ALLOW`. Only a proxy mounting `ours` may be recreated.
pub fn proxy_action(ours: &Path, exists: bool, state: &str, mounted: &str) -> ProxyAction {
    if !exists {
        return ProxyAction::Create;
    }
    if let Some(problem) = proxy_allow_problem(ours, mounted) {
        return ProxyAction::Refuse(problem);
    }
    if proxy_needs_recreate(state) { ProxyAction::Create } else { ProxyAction::Keep }
}

/// True if the proxy must be (re)created: not running, or not started with forwarding off.
/// Decided from static config, so a failing `docker exec` never recreates a working proxy.
pub fn proxy_needs_recreate(state: &str) -> bool {
    let f: Vec<&str> = state.split_whitespace().collect();
    f != ["true", "0"]
}

/// `docker network inspect -f '{{range .Containers}}{{.Name}} {{end}}'`: containers other than
/// dat-proxy. Any of them blocks recreating dat-agents.
pub fn others_on_network(names: &str) -> Vec<&str> {
    names.split_whitespace().filter(|n| *n != PROXY).collect()
}

fn out(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

/// dat-agents exists with an isolated gateway. An old one without it is recreated while no
/// agent or gate container uses it. Returns true when dat-proxy must be (re)connected.
fn ensure_agents_network(docker: impl Fn(&[&str]) -> Result<bool>) -> Result<bool> {
    let inspect = out(&["network", "inspect", "-f", "{{json .Options}}", NETWORK])?;
    if !inspect.status.success() {
        require_isolated_gateways()?;
        let args = internal_network_args(NETWORK, &[]);
        let created = out(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        anyhow::ensure!(created.status.success() || String::from_utf8_lossy(&created.stderr).contains("already exists"),
            "network create {NETWORK}: {}", String::from_utf8_lossy(&created.stderr).trim());
        return Ok(true);
    }
    if is_isolated(&String::from_utf8_lossy(&inspect.stdout)) {
        return Ok(false);
    }
    let attached = out(&["network", "inspect", "-f", "{{range .Containers}}{{.Name}} {{end}}", NETWORK])?;
    let attached = String::from_utf8_lossy(&attached.stdout).into_owned();
    let others = others_on_network(&attached);
    if !others.is_empty() {
        eprintln!("warning: {NETWORK} has no isolated gateway, so containers on it can reach host services; \
            it is recreated on a later job once nothing but {PROXY} is on it (now: {})", others.join(", "));
        return Ok(false);
    }
    require_isolated_gateways()?;
    let _ = docker(&["network", "disconnect", "-f", NETWORK, PROXY]);
    if !docker(&["network", "rm", NETWORK])? {
        eprintln!("warning: {NETWORK} has no isolated gateway and could not be removed (other containers on it?); \
            containers on it can reach host services");
        return Ok(true);
    }
    let args = internal_network_args(NETWORK, &[]);
    let created = out(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    anyhow::ensure!(created.status.success() || String::from_utf8_lossy(&created.stderr).contains("already exists"),
        "network create {NETWORK}: {}", String::from_utf8_lossy(&created.stderr).trim());
    eprintln!("recreated {NETWORK} with an isolated gateway");
    Ok(true)
}

/// Doctor: `None` if dat-agents is missing (created on the first job) or isolated.
pub fn agents_network_problem() -> Option<String> {
    let inspect = out(&["network", "inspect", "-f", "{{json .Options}}", NETWORK]).ok()?;
    (inspect.status.success() && !is_isolated(&String::from_utf8_lossy(&inspect.stdout))).then(|| format!(
        "{NETWORK} has no isolated gateway, so agent containers can reach services on the host; dat recreates it \
         on the next job that starts while no agent job runs (needs Docker {MIN_DOCKER}+)"))
}

/// Internal network + proxy container; idempotent, called before each job.
pub fn ensure_network(root: &Path) -> Result<()> {
    let docker = |args: &[&str]| -> Result<bool> {
        Ok(std::process::Command::new("docker")
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success())
    };
    // One caller at a time: the dat-agents migration and proxy (re)creation must not race
    // another job's ensure_network (`network rm` under it, two `docker run --name dat-proxy`).
    std::fs::create_dir_all(root.join("data"))?;
    let lock = std::fs::File::create(root.join("data/.network.lock"))?;
    lock.lock()?;
    let reconnect = ensure_agents_network(docker)?;
    let allow = proxy_allow_dir(root)?;
    let inspect = out(&["inspect", "-f", &format!("{PROXY_STATE}\t{PROXY_ALLOW}"), PROXY])?;
    let text = String::from_utf8_lossy(&inspect.stdout);
    let (state, mounted) = text.trim_end_matches(['\r', '\n']).split_once('\t').unwrap_or((&text, ""));
    let action = proxy_action(&allow, inspect.status.success(), state, mounted);
    if let ProxyAction::Refuse(problem) = action {
        anyhow::bail!(problem);
    }
    if action == ProxyAction::Create {
        docker(&["rm", "-f", PROXY])?;
        let args = proxy_run_args(&allow);
        if !docker(&args.iter().map(String::as_str).collect::<Vec<_>>())? {
            anyhow::bail!("failed to start {PROXY}");
        }
        docker(&["network", "connect", NETWORK, PROXY])?;
        // A new proxy container is on none of the box networks; running proxy-mode boxes need
        // it back. `open` boxes reach the internet through their egress container instead.
        let nets = out(&["network", "ls", "--filter", "label=dat.box", "--format", "{{.Name}}\t{{.Label \"dat.network\"}}"])?;
        for line in String::from_utf8_lossy(&nets.stdout).lines() {
            let (net, mode) = line.split_once('\t').unwrap_or((line, ""));
            let net = net.trim();
            if net.is_empty() || mode.trim() == "open" { continue; }
            // Unlabelled networks from the egress-only version: an egress container means `open`.
            let egress = net.strip_prefix("dat-box-").map(|k| format!("dat-egress-{k}"));
            if egress.is_some_and(|e| docker(&["inspect", &e]).unwrap_or(false)) { continue; }
            docker(&["network", "connect", net, PROXY])?;
        }
    } else if reconnect {
        docker(&["network", "connect", NETWORK, PROXY])?;
    }
    // Docker snapshots DNS at container start; after the laptop changes network
    // the proxy can't resolve anything until restarted.
    // Bounded: this runs under the network lock, and a wedged daemon must not stall every job.
    if !docker_within(&["exec", PROXY, "getent", "hosts", "api.anthropic.com"], DNS_PROBE_SECS)? {
        docker(&["restart", PROXY])?;
    }
    Ok(())
}

const DNS_PROBE_SECS: u64 = 15;

/// `docker <args>` succeeded within `secs`; a hung client is killed and counts as failure.
fn docker_within(args: &[&str], secs: u64) -> Result<bool> {
    let mut child = std::process::Command::new("docker").args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait()? { return Ok(status.success()); }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
