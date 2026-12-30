use super::*;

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
    for k in ["ATLAS-1", "calcstack-1", "a_b.c", "K1"] { assert!(valid_key(k), "{k}"); }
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
    let boxes = [info("A", "atlas", 1, "dat-boxcache-atlas-0"), info("B", "other", 1, "dat-boxcache-atlas-1")];
    let Admit::Wait(r) = admit(&boxes, "atlas", &stack, 1 << 30, &l) else { panic!("should wait") };
    assert!(r.contains("atlas: all cache volumes leased") && r.contains("held by A, B"), "{r}");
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
