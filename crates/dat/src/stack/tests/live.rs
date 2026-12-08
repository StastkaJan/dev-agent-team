use super::*;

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
