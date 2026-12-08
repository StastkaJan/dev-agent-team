use super::*;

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

/// Box setup failure. `Gate`: may be the branch's doing, so the agent gets it as gate `box`.
/// `Infra`: the worker's problem; escalates.
pub(super) enum SetupErr {
    Gate(anyhow::Error),
    Infra(anyhow::Error),
}

/// Every failure point of box setup. Whether the branch can cause it decides `SetupErr`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    Dockerd, DockerConfig, ResolvConf, Reset, PreloadHost, PreloadLoad, PreloadTag, PreloadBuild, WorkerBuild, Prune,
    InBoxBuild, ComposeConfig, ComposeBuild, Prepare, ComposeUp, FinalSweep,
}

impl Step {
    pub(super) fn label(self) -> &'static str {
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

    pub(super) fn fail(self, e: anyhow::Error) -> SetupErr {
        if self.branch_caused() { SetupErr::Gate(e) } else { SetupErr::Infra(e) }
    }
}

impl From<anyhow::Error> for SetupErr {
    fn from(e: anyhow::Error) -> Self { SetupErr::Infra(e) }
}

impl From<std::io::Error> for SetupErr {
    fn from(e: std::io::Error) -> Self { SetupErr::Infra(e.into()) }
}

/// Run in a box: stops every inner container, which ends every process in it: the compose
/// services (called or not), whatever ran in them, and containers a service started through
/// the inner daemon. More than one pass, as one may start another. Fails unless none runs.
pub(super) const STOP_ALL: &str = "for pass in 1 2 3; do c=$(docker ps -q) || exit 1; [ -z \"$c\" ] && exit 0; \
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
pub(super) fn reusable_manifest(root: &Path, key: &str) -> bool {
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

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reuse { Yes, Rebuild, WrongWorktree }

/// Reuse only a box whose setup finished (`ready`) and whose last sweep was clean; one that is
/// stopped or has no `ready` is torn down and rebuilt. A reusable box must serve this worktree,
/// and is rebuilt if the repo's `stack.network` changed since it was made (`same_network`) or
/// its peers did (`same_peers`: repos and worktrees; a moved peer commit is refresh's).
pub(super) fn reuse_decision(running: bool, ready: bool, owner: &str, wt: &Path, same_network: bool, same_peers: bool) -> Reuse {
    match (running && ready, Path::new(owner) == wt) {
        (false, _) => Reuse::Rebuild,
        (true, false) => Reuse::WrongWorktree,
        (true, true) if same_network && same_peers => Reuse::Yes,
        (true, true) => Reuse::Rebuild,
    }
}

/// Whether a box made with state `s` has exactly these peers, in this order (repos and worktrees).
pub(super) fn same_peers(s: &State, peers: &[PeerTarget]) -> bool {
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
pub(super) fn preload_clash(cs: &[Checkout]) -> Result<()> {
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
pub(super) fn peer_setup_err(c: &Checkout, e: SetupErr) -> SetupErr {
    if c.is_primary() { return e; }
    let (SetupErr::Gate(inner) | SetupErr::Infra(inner)) = e;
    SetupErr::Infra(anyhow::anyhow!("peer {}: {inner:#}", c.repo))
}

/// Box up and healthy. `Some(result)` is a box setup failure the branch may have caused,
/// reported as gate `box`; worker-side failures are `Err`. Caller holds the key lock.
pub(super) async fn ensure(t: &Target) -> Result<Option<GateResult>> {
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
pub(super) fn setup_failed_prefix(on_worker: bool) -> &'static str {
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
pub(super) fn setup_failed(sink: &Sink, phases: &[(String, f64)], gate: bool, e: &anyhow::Error, secrets: &[String]) -> String {
    let output = finish_output(&format!("{e:#}"), secrets);
    sink("box_failed", json!({"phases": phases, "error": output, "escalated": !gate}));
    output
}

/// The files dat mounts at /dat (override.yml, placeholders.json, and in `proxy` mode
/// docker-config.json) plus, in `proxy` mode, the box's allowlist for dat-proxy.
/// `repos`: the primary's, then each peer's (their `egress:` make one allowlist).
pub(super) fn write_box_files(root: &Path, dir: &Path, repos: &[&Repo], proxy_key: Option<&str>, cs: &[Checkout], files: &[Vec<(PathBuf, String)>]) -> Result<()> {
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
