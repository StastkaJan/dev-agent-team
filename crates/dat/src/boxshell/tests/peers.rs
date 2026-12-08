use super::*;

#[tokio::test]
async fn a_call_can_name_a_peer_repo() {
    let wt = repo();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let run = runner(move |c| { s.lock().unwrap().push(c.repo.clone()); Box::pin(async { ok(0) }) });
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    for bad in ["-x", "a b", "", "a/b"] {
        let lines = call(&sock, json!({"command": "id", "repo": bad})).await;
        assert!(lines[0]["error"].as_str().unwrap().contains("bad repo name"), "{bad}: {lines:?}");
    }
    call(&sock, json!({"command": "id"})).await;
    call(&sock, json!({"command": "id", "repo": "pr"})).await;
    assert_eq!(*seen.lock().unwrap(), [None, Some("pr".to_string())]);
    assert_eq!(box_exec(&events).last().unwrap()["repo"], "pr");
}

/// A gateway whose target is peer `pr` (a chunk in a peer), beside the primary `r` and a
/// read-only peer `lib`: (gateway, socket, events, primary, pr, lib, socket dir).
async fn peer_chunk(run: Runner) -> (Gateway, PathBuf, Events, Wt, Wt, Wt, tempfile::TempDir) {
    let (wt, pr, lib) = (repo(), repo(), repo());
    let (mut t, events) = target(wt.path(), "");
    let peer = |n: &str, w: &Wt| crate::stack::PeerTarget { repo_name: n.into(), repo: t.repo.clone(), wt: w.path().into(), files: vec![], sha: None };
    t.peers = vec![peer("pr", &pr), peer("lib", &lib)];
    t.target = Some("pr".into());
    let mut sp = spec(&t, &["tests"]);
    (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let gw = Gateway::start_with(&sock, "job-1".into(), t, sp, run, no_stop()).await.unwrap();
    (gw, sock, events, wt, pr, lib, dir)
}

/// Everything a call could do to a checkout: change and remove tracked files, add an
/// untracked one.
fn scribble(wt: &Path) {
    std::fs::write(wt.join("src/b.php"), "changed").unwrap();
    std::fs::remove_file(wt.join("tests/a.php")).unwrap();
    std::fs::write(wt.join("new.txt"), "n").unwrap();
}

fn pristine(wt: &Path) -> bool {
    std::fs::read_to_string(wt.join("src/b.php")).unwrap() == "B" && wt.join("tests/a.php").exists() && !wt.join("new.txt").exists()
}

/// The box mounts every checkout of the run read-write, and a call can reach any of them
/// (`--repo`, or a path): only the target's may change in a job. The others go back whole
/// after each call, and at the close for a writer that outlived its call.
#[tokio::test]
async fn a_call_cannot_change_another_checkout() {
    let paths: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let p = paths.clone();
    let run = runner(move |_| { let p = p.lock().unwrap().clone(); Box::pin(async move {
        for w in &p { scribble(w); }
        // The target's own work, outside its read-only paths.
        std::fs::write(p[1].join("src/b.php"), "mine").unwrap();
        ok(0)
    }) });
    let (gw, sock, events, wt, pr, lib, _d) = peer_chunk(run).await;
    *paths.lock().unwrap() = vec![wt.path().into(), pr.path().into(), lib.path().into()];
    assert!(shell_marker(wt.path()).exists() && shell_marker(lib.path()).exists(), "a crash leaves every guarded checkout marked");
    let last = call(&sock, json!({"command": "edit", "repo": "r"})).await.pop().unwrap();
    assert!(pristine(wt.path()) && pristine(lib.path()), "the primary and the other peer are as they were");
    assert_eq!(std::fs::read_to_string(pr.path().join("src/b.php")).unwrap(), "mine", "the target's edit stays");
    assert!(pr.path().join("new.txt").exists(), "and its new file");
    assert!(pr.path().join("tests/a.php").exists(), "its read-only paths are still guarded");
    let reverted: Vec<&str> = last["reverted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    for want in ["tests/a.php", "r:src/b.php", "r:new.txt", "r:tests/a.php", "lib:src/b.php"] {
        assert!(reverted.contains(&want), "{want}: {reverted:?}");
    }
    assert_eq!(box_exec(&events)[0]["reverted"], last["reverted"]);
    // A writer that outlived its call: the close puts the checkout back too.
    scribble(wt.path());
    let closed = gw.shutdown().await.unwrap();
    assert!(pristine(wt.path()), "restored at the close");
    assert!(closed.reverted.iter().any(|r| r == "r:src/b.php"), "{:?}", closed.reverted);
    assert_eq!(closed.put_back, 1, "only the target's read-only path counts for the role");
    assert_eq!(std::fs::read_to_string(pr.path().join("src/b.php")).unwrap(), "mine");
    for w in [wt.path(), pr.path(), lib.path()] { assert!(!shell_marker(w).exists(), "{}", w.display()); }
}

/// A box shell that never closed (dat died) may have changed any checkout it guarded, and
/// left it marked: the next one on the run stops the box and resets each marked checkout
/// before it records it.
#[tokio::test]
async fn a_crashed_shell_leaves_no_change_in_another_checkout() {
    let stops = Arc::new(Mutex::new(0));
    let n = stops.clone();
    let stop: Stopper = Arc::new(move |_| { *n.lock().unwrap() += 1; Box::pin(async { Ok(()) }) });
    let (wt, pr, lib) = (repo(), repo(), repo());
    // What a dead gateway targeting `lib` left: its markers, and a change in the primary.
    for w in [wt.path(), lib.path()] { std::fs::write(shell_marker(w), b"").unwrap(); }
    scribble(wt.path());
    let (mut t, _ev) = target(wt.path(), "");
    let peer = |n: &str, w: &Wt| crate::stack::PeerTarget { repo_name: n.into(), repo: t.repo.clone(), wt: w.path().into(), files: vec![], sha: None };
    t.peers = vec![peer("pr", &pr), peer("lib", &lib)];
    t.target = Some("pr".into());
    let mut sp = spec(&t, &[]);
    (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
    let dir = tempfile::tempdir().unwrap();
    let gw = Gateway::start_with(&dir.path().join("box.sock"), "job-2".into(), t, sp, runner(|_| Box::pin(async { ok(0) })), stop).await.unwrap();
    assert!(pristine(wt.path()), "the crashed shell's change in another checkout is gone before anything uses it");
    assert_eq!(*stops.lock().unwrap(), 1, "the box is stopped once");
    gw.shutdown().await.unwrap();
    for w in [wt.path(), pr.path(), lib.path()] { assert!(!shell_marker(w).exists(), "{}", w.display()); }
}

/// P11: `dat-box` sends its folder; `/work/<rel>` runs from that folder of the call's
/// checkout (a peer chunk's target is its peer); any other folder, or an old client
/// without one, runs from the checkout's mount as before.
#[tokio::test]
async fn dat_box_maps_work_paths_into_the_checkout() {
    let (wt, peer) = (repo(), repo());
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let run = runner(move |c| { s.lock().unwrap().push(c.workdir.clone()); Box::pin(async { ok(0) }) });
    let (mut t, _events) = target(wt.path(), "");
    t.peers = vec![crate::stack::PeerTarget { repo_name: "pr".into(), repo: t.repo.clone(), wt: peer.path().into(), files: vec![], sha: None }];
    t.target = Some("pr".into());
    let mut sp = spec(&t, &[]);
    (sp.gate.peers, sp.gate.target) = (t.peers.clone(), t.target.clone());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let _gw = Gateway::start_with(&sock, "job-1".into(), t, sp, run, no_stop()).await.unwrap();
    call(&sock, json!({"command": "ls", "cwd": "/work/src"})).await;
    call(&sock, json!({"command": "ls", "cwd": "/work"})).await;
    call(&sock, json!({"command": "ls"})).await;
    call(&sock, json!({"command": "ls", "cwd": "/work/src", "repo": "r"})).await;
    // Outside /work: from the mount, as an old client (never refused).
    for other in ["/etc", "/workx", "/work/../etc", "work/src"] {
        let lines = call(&sock, json!({"command": "ls", "cwd": other})).await;
        assert_eq!(lines.last().unwrap()["error"], Value::Null, "{other}");
    }
    let at = |w: &str| Some(w.to_string());
    assert_eq!(*seen.lock().unwrap(), [at("/peers/pr/src"), at("/peers/pr"), at("/peers/pr"), at("/work/src"),
        at("/peers/pr"), at("/peers/pr"), at("/peers/pr"), at("/peers/pr")]);
    // The folder is where compose runs in the box; its file then goes by its full path.
    let stack: crate::profile::Stack = serde_yaml::from_str("{compose: c.yml, service: app}").unwrap();
    let c = crate::stack::Checkout::peer("pr", peer.path(), &stack);
    let a = crate::stack::exec_args("K", &c, "ls", "g", None, Some("/peers/pr/src"));
    assert_eq!(a[..10], ["exec", "-w", "/peers/pr/src", "dat-box-K", "docker", "compose", "-p", "pr", "-f", "/peers/pr/c.yml"]);
    assert_eq!(crate::stack::exec_args("K", &c, "ls", "g", None, Some("/peers/pr")), crate::stack::exec_args("K", &c, "ls", "g", None, None));
}
