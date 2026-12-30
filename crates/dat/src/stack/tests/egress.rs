use super::*;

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
    let a = egress_run_args(tmp.path(), "ATLAS-1", &["203.0.113.7".into()]);
    let joined = a.join(" ");
    for want in ["--name dat-egress-ATLAS-1", "--label dat.egress=ATLAS-1", "--network bridge", "--read-only", "--cap-drop ALL",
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
    let ip = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n3: wlp1s0    inet 192.168.1.15/24 brd 192.168.1.255 scope global\n";
    assert_eq!(host_addrs(ip), ["127.0.0.1", "192.168.1.15"]);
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
    let net = box_net_args(tmp.path(), "ATLAS-1", "open");
    assert!(net.contains(&format!("dat.root-id={id}")), "{net:?}");
    let eg = egress_run_args(tmp.path(), "ATLAS-1", &[]);
    assert!(eg.windows(2).any(|w| w[0] == "--label" && w[1] == format!("dat.root-id={id}")), "{eg:?}");
}
