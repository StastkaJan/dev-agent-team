use super::*;

#[test]
fn docker_28_or_newer_is_supported() {
    for v in ["28.0.0", "29.8.1", "29.0.0-rc.1", "30.1.0\n"] { assert!(docker_supported(v), "{v}"); }
    for v in ["27.5.1", "20.10.24", "", "garbage"] { assert!(!docker_supported(v), "{v}"); }
}

#[test]
fn a_docker_that_is_missing_silent_or_old_is_named() {
    use std::os::unix::process::ExitStatusExt;
    let said = |code: i32, out: &str, err: &str| Ok(std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8), stdout: out.into(), stderr: err.into() });
    let problem = |out| check_docker_version(out).unwrap_err().to_string();

    check_docker_version(said(0, "28.0.0\n", "")).unwrap();
    let missing = problem(Err(std::io::ErrorKind::NotFound.into()));
    assert!(missing.contains("Docker is not installed"), "{missing}");
    let silent = problem(said(1, "", "permission denied on docker.sock\n"));
    assert!(silent.contains("doesn't answer") && silent.contains("permission denied on docker.sock"), "{silent}");
    let old = problem(said(0, "27.5.1\n", ""));
    assert!(old.contains("28 or newer") && old.contains("27.5.1"), "{old}");
}

#[test]
fn internal_networks_isolate_the_gateway() {
    let a = internal_network_args("dat-box-K", &["dat.box=K".into()]).join(" ");
    assert_eq!(a, "network create --internal -o com.docker.network.bridge.gateway_mode_ipv4=isolated \
        -o com.docker.network.bridge.gateway_mode_ipv6=isolated --label dat.box=K dat-box-K");
    assert!(is_isolated(r#"{"com.docker.network.bridge.gateway_mode_ipv4":"isolated","com.docker.network.bridge.gateway_mode_ipv6":"isolated"}"#));
    assert!(!is_isolated("{}\n"));
    assert!(!is_isolated(r#"{"com.docker.network.bridge.gateway_mode_ipv4":"isolated"}"#));
    assert!(!is_isolated("null"));
    assert_eq!(docker_major("29.8.1\n"), Some(29));
    assert_eq!(docker_major("27.5.1"), Some(27));
    assert_eq!(docker_major(""), None);
}

#[test]
fn proxy_does_not_forward() {
    let a = proxy_run_args(Path::new("/d/proxy/allow")).join(" ");
    assert!(a.contains("--sysctl net.ipv4.ip_forward=0 --sysctl net.ipv6.conf.all.forwarding=0"), "{a}");
    assert!(a.contains("--cap-drop ALL") && a.ends_with("-v /d/proxy/allow:/allow:ro dat/proxy"), "{a}");
    assert!(!proxy_needs_recreate("true 0\n"));
    // No sysctl configured (an old proxy), stopped, or missing (inspect prints nothing).
    assert!(proxy_needs_recreate("true <no value>\n") && proxy_needs_recreate("true \n"));
    assert!(proxy_needs_recreate("false 0") && proxy_needs_recreate("") && proxy_needs_recreate("true 1"));
    assert_eq!(others_on_network("dat-proxy \n"), Vec::<&str>::new());
    assert_eq!(others_on_network("dat-j1 dat-proxy dat-boxtest-peer "), ["dat-j1", "dat-boxtest-peer"]);
}

#[test]
fn a_running_proxy_must_read_this_roots_allowlists() {
    let tmp = tempfile::tempdir().unwrap();
    let (ours_root, other_root, shared_root) = (tmp.path().join("ours"), tmp.path().join("other"), tmp.path().join("shared"));
    let ours = ours_root.join("data/proxy/allow");
    let other = other_root.join("data/proxy/allow");
    std::fs::create_dir_all(&ours).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    assert_eq!(proxy_allow_problem(&ours, &ours.display().to_string()), None);
    assert_eq!(proxy_allow_problem(&ours, &format!("{}/data/../data/proxy/allow", ours_root.display())), None);
    // Another root's: refused, naming that root and what to share.
    let e = proxy_allow_problem(&ours, &other.display().to_string()).unwrap();
    assert!(e.contains(&format!("dat root at {}", other_root.display())), "{e}");
    assert!(e.contains(&format!("make {} a symlink to", ours_root.join("data/proxy").display())), "{e}");
    assert!(e.contains(&other_root.join("data/proxy").display().to_string()), "{e}");
    assert!(proxy_allow_problem(&ours, "").unwrap().contains("no allowlist dir"));
    assert!(proxy_allow_problem(&ours, "/nonexistent/data/proxy/allow").is_some());
    // A root whose data/proxy is a link to the owner's shares its allowlists: fine.
    std::fs::create_dir_all(shared_root.join("data")).unwrap();
    std::os::unix::fs::symlink(other_root.join("data/proxy"), shared_root.join("data/proxy")).unwrap();
    assert_eq!(proxy_allow_problem(&shared_root.join("data/proxy/allow"), &other.display().to_string()), None);
    assert_eq!(proxy_allow_problem(&other, &shared_root.join("data/proxy/allow").display().to_string()), None);
    // What ensure_network does: only a missing proxy, or this root's, is (re)created.
    let (o, t) = (ours.display().to_string(), other.display().to_string());
    assert_eq!(proxy_action(&ours, false, "", ""), ProxyAction::Create, "no container");
    assert_eq!(proxy_action(&ours, true, "false 0", &o), ProxyAction::Create, "ours, stopped");
    assert_eq!(proxy_action(&ours, true, "true <no value>", &o), ProxyAction::Create, "ours, an old proxy");
    assert_eq!(proxy_action(&ours, true, "true 0", &o), ProxyAction::Keep);
    for state in ["false 0", "true <no value>", "true 0"] {
        assert!(matches!(proxy_action(&ours, true, state, &t), ProxyAction::Refuse(e) if e.contains("symlink")), "theirs, {state}");
        assert!(matches!(proxy_action(&ours, true, state, ""), ProxyAction::Refuse(_)), "no /allow, {state}");
    }
}
