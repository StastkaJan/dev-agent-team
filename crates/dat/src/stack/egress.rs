use super::*;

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
pub(super) fn allowlist_path(root: &Path, proxy_key: &str) -> PathBuf {
    root.join("data/proxy/allow").join(proxy_key)
}

/// This root's box proxy keys start with this: `box-<root id>-`. Several roots on one Docker
/// share dat-proxy's allowlist dir, and each reaps only its own.
pub(super) fn own_proxy_prefix(root: &Path) -> Result<String> {
    Ok(format!("{BOX_PROXY_KEY}{}-", crate::runner::root_id(root)?))
}

/// A new box's proxy key (and allowlist file name).
pub(super) fn new_proxy_key(root: &Path) -> Result<String> {
    Ok(format!("{}{}", own_proxy_prefix(root)?, crate::runner::random_key()?))
}

/// Box allowlist files (names in data/proxy/allow) of this root (`own`: `own_proxy_prefix`)
/// that no box claims any more. `live`: the proxy keys of existing boxes and box dirs. Agent
/// job allowlists, other roots' and untagged (older) box allowlists are never touched.
pub(super) fn orphan_allowlists(files: &[String], live: &[String], own: &str) -> Vec<String> {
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
pub(super) fn docker_host_addrs() -> Result<Vec<String>> {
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
pub(super) const ADDRS_TTL: Duration = Duration::from_secs(60);

/// `docker_host_addrs`, reused for `ADDRS_TTL`.
fn docker_host_addrs_cached() -> Result<Vec<String>> {
    static CACHE: std::sync::Mutex<Option<(Instant, Vec<String>)>> = std::sync::Mutex::new(None);
    cached_addrs(&CACHE, ADDRS_TTL, docker_host_addrs)
}

/// A fresh list in `cache`, or a new one from `list`. Only a non-empty list is kept: an error or
/// an empty list fails this start, and the next one lists again.
pub(super) fn cached_addrs(cache: &std::sync::Mutex<Option<(Instant, Vec<String>)>>, ttl: Duration,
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
pub(super) fn required_addrs(ip_addr: &str) -> Result<Vec<String>> {
    let addrs = host_addrs(ip_addr);
    anyhow::ensure!(!addrs.is_empty(),
        "no IPv4 address in `ip -o -4 addr show` output ({} bytes); refusing to start an egress that drops none of the host's addresses", ip_addr.len());
    Ok(addrs)
}

/// A box's way out of its network (`box_net_up`).
pub(super) enum Uplink {
    /// `proxy`: dat-proxy at this URL (with the box's key).
    Proxy(String),
    /// `open`: the egress container at this address, the box's default route.
    Egress(String),
}

impl Uplink {
    pub(super) fn network(&self) -> NetworkMode {
        match self { Uplink::Proxy(_) => NetworkMode::Proxy, Uplink::Egress(_) => NetworkMode::Open }
    }
}

/// `dat-box-<key>`, internal with an isolated gateway (no host address on the bridge), with
/// the box's uplink on it: dat-proxy when the box has a proxy key, else its egress container.
/// Both reused if they exist; the proxy is reconnected, as `ensure_network` may have
/// recreated it.
/// `docker network create` of the box network, labelled with the box, its mode and the root
/// (`reap` on another root leaves it alone).
pub(super) fn box_net_args(root: &Path, key: &str, mode: &str) -> Vec<String> {
    let mut labels = vec![format!("dat.box={key}"), format!("dat.network={mode}")];
    labels.extend(crate::runner::root_labels(root).into_iter().filter(|a| a != "--label"));
    crate::runner::internal_network_args(&box_network(key), &labels)
}

pub(super) fn box_net_up(root: &Path, key: &str, proxy_key: Option<&str>) -> Result<Uplink> {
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
pub(super) async fn route_box(key: &str, egress_ip: &str) -> Result<()> {
    let (ok, out) = in_box(key, &route_script(egress_ip), Duration::from_secs(30)).await?;
    anyhow::ensure!(ok, "route via egress in {}: {}", box_name(key), out.trim());
    Ok(())
}

/// Removes the box network and whichever uplink the box had (either mode, either version).
pub(super) fn box_net_down(key: &str) -> Result<()> {
    let net = box_network(key);
    // Best effort: `network rm` below fails (active endpoints) if the proxy is still on it.
    let _ = docker(&["network", "disconnect", "-f", &net, crate::runner::PROXY]);
    let out = docker(&["rm", "-f", &egress_name(key)])?;
    anyhow::ensure!(out.status.success() || not_found(&stderr(&out), &egress_name(key)), "rm {}: {}", egress_name(key), stderr(&out));
    let out = docker(&["network", "rm", &net])?;
    anyhow::ensure!(out.status.success() || not_found(&stderr(&out), &net), "network rm {net}: {}", stderr(&out));
    Ok(())
}
