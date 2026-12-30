use super::*;

#[test]
fn a_single_repo_target_has_one_checkout_at_work() {
    let tmp = tempfile::tempdir().unwrap();
    let t = Target { target: None, root: tmp.path().into(), key: "K-1".into(), repo_name: "atlas".into(), repo: compose_repo(),
        wt: PathBuf::from("/wt/K-1"), base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None, peers: vec![] };
    let cs = checkouts(&t).unwrap();
    assert_eq!(cs.len(), 1);
    assert_eq!((cs[0].repo.as_str(), cs[0].wt.as_path(), cs[0].mount.as_str(), cs[0].project.as_deref()),
        ("atlas", Path::new("/wt/K-1"), "/work", None));
    assert_eq!(sweep_roots(tmp.path(), "K-1").unwrap(), ["/work"]);
    assert_eq!(box_files(&t, &cs).unwrap(), vec![Vec::<(PathBuf, String)>::new()]);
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
    assert_eq!(exec_args("ATLAS-1", p, "ls", "g", None, None)[..12],
        ["exec", "-w", "/peers/pr", "dat-box-ATLAS-1", "docker", "compose", "-p", "pr", "-f", "dc.yml", "-f", "/dat/override-pr.yml"]);
    assert_eq!(restart_args("ATLAS-1", p).unwrap().last().unwrap(), "worker");
    let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Open, &p.stack.cache, &p.cache_root(), &["worker".into()], None)).unwrap();
    assert_eq!(y["services"]["worker"]["volumes"][0], "/var/lib/docker/dat-cache/pr/worker/0:/root/.npm");
    assert_eq!(in_box_args("ATLAS-1", "/peers/pr", &[("DAT_CACHE".into(), p.cache_root())], "true"),
        ["exec", "-e", "DAT_CACHE=/var/lib/docker/dat-cache/pr", "-w", "/peers/pr", "dat-box-ATLAS-1", "sh", "-c", "true"]);
    assert_eq!(sweep_script(1, 2, &["/work", "/peers/pr"]),
        "find /work /peers/pr -xdev ! -user 1 -exec chown -h 1:2 {} + ; find /work /peers/pr -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
    // The primary keeps today's names; compose_in_box names only a peer's project.
    assert_eq!((cs[0].mount.as_str(), cs[0].override_path().as_str(), cs[0].cache_root().as_str()),
        ("/work", "/dat/override.yml", "/var/lib/docker/dat-cache"));
    assert_eq!(compose_in_box("ATLAS-1", p, "dc.yml"),
        ["exec", "-w", "/peers/pr", "dat-box-ATLAS-1", "docker", "compose", "-p", "pr", "-f", "dc.yml", "-f", "/dat/override-pr.yml"]);
    assert_eq!(compose_in_box("ATLAS-1", &cs[0], "dc.yml"),
        ["exec", "-w", "/work", "dat-box-ATLAS-1", "docker", "compose", "-f", "dc.yml", "-f", "/dat/override.yml"]);
}

#[test]
fn the_shell_runs_in_the_named_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let t = peered_target(tmp.path());
    assert_eq!(shell_checkout(&t, None).unwrap().mount, "/work");
    assert_eq!(shell_checkout(&t, Some("pr")).unwrap().mount, "/peers/pr");
    assert_eq!(shell_checkout(&t, Some("atlas")).unwrap().mount, "/work", "the primary by name");
    let e = shell_checkout(&t, Some("nope")).unwrap_err().to_string();
    assert!(e.contains("nope is not a peer of this run"), "{e}");
}

#[test]
fn job_wt_is_the_target_checkouts_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let t = peered_target(tmp.path());
    assert_eq!(t.job_wt().unwrap(), Path::new("/wt/ATLAS-1"));
    let own = Target { target: Some("atlas".into()), ..t.clone() };
    assert_eq!(own.job_wt().unwrap(), Path::new("/wt/ATLAS-1"), "the primary by name");
    let peer = Target { target: Some("pr".into()), ..t.clone() };
    assert_eq!(peer.job_wt().unwrap(), Path::new("/r/data/worktrees/peers/pr/ATLAS-1"));
    assert_eq!(peer.wt, Path::new("/wt/ATLAS-1"), "wt stays the primary's");
    let spec = crate::executor::GateSpec { key: "ATLAS-1".into(), repo_name: "atlas".into(), repo: t.repo.clone(), wt: t.wt.clone(), base_sha: None,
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
    assert_eq!(exec_args("ATLAS-1", &c, "npm test", "g", None, None)[..8],
        ["exec", "-w", "/peers/pr", "dat-box-ATLAS-1", "docker", "compose", "-p", "pr"]);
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
    let e = refresh_peer(&peered_target(tmp.path()), "atlas", "abc").await.unwrap_err();
    assert_eq!(e.to_string(), "peer atlas: not part of this run");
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
    let spec = BoxSpec { key: "ATLAS-1", repo_name: "atlas", memory: 1 << 30, cpus: 8.0, checkouts: &cs,
        volume: "dat-boxcache-atlas-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/ATLAS-1"), files: &files, managed: true, storage_driver: None };
    let a = box_run_args(&spec).join(" ");
    let at = |s: &str| a.find(s).unwrap_or_else(|| panic!("missing {s:?} in {a}"));
    assert!(at("-v /wt/ATLAS-1:/work ") < at("-v dat-boxcache-atlas-0:/var/lib/docker ") && at("-v /src/.env:/work/.env:ro") < at("-v /r/data/worktrees/peers/pr/ATLAS-1:/peers/pr ")
        && at("-v /r/data/worktrees/peers/pr/ATLAS-1:/peers/pr ") < at("-v /psrc/.env:/peers/pr/.env:ro") && at("-v /psrc/.env:/peers/pr/.env:ro") < at("-v /root/data/boxes/ATLAS-1:/dat:ro"), "{a}");
}

#[test]
fn a_failing_peer_step_is_a_box_failure_naming_the_peer() {
    let c = Checkout::peer("pr", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
    let e = peer_setup_err(&c, Step::ComposeUp.fail(anyhow::anyhow!("compose up failed:\nport is already allocated")));
    let SetupErr::Infra(e) = e else { panic!("a peer's failure escalates, never reaches the implementer") };
    assert_eq!(format!("{e:#}"), "peer pr: compose up failed:\nport is already allocated");
    let primary = Checkout::primary("atlas", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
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
        "preload image app-base: atlas and peer pr both preload it, and the box holds one app-base:latest; rename one");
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
    let json = r#"{"services":{"rabbit":{"container_name":"atlas-rabbit","networks":{"intranet":{"aliases":["mq"]},"default":null}},"app":{"build":{}}}}"#;
    let i = compose_services(json).unwrap();
    assert_eq!(i.services, ["app", "rabbit"]);
    assert_eq!(i.built, ["app"]);
    assert_eq!(i.names, ["app", "rabbit", "atlas-rabbit", "mq"]);
    let names = vec!["app".to_string(), "rabbit".into(), "atlas-rabbit".into(), "worker".into()];
    let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Proxy, &BTreeMap::new(), CACHE_DIR, &names, None)).unwrap();
    assert_eq!(y["services"]["worker"]["environment"]["NO_PROXY"], "localhost,127.0.0.1,app,rabbit,atlas-rabbit,worker");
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
    let s = |peers| State { wt: "/wt/ATLAS-1".into(), proxy_key: None, managed: true, peers };
    assert!(same_peers(&s(vec![peer("pr", "/r/data/worktrees/peers/pr/ATLAS-1")]), &t.peers), "a moved sha is refresh's, not a rebuild");
    assert!(!same_peers(&s(vec![]), &t.peers), "a peer added");
    assert!(!same_peers(&s(vec![peer("pr", "/r/data/worktrees/peers/pr/ATLAS-1")]), &[]), "a peer removed");
    assert!(!same_peers(&s(vec![peer("pr", "/elsewhere")]), &t.peers), "another worktree");
    assert!(same_peers(&s(vec![]), &[]), "no peers either side");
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
