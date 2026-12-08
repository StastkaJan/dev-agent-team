use super::*;

#[test]
fn a_worker_can_only_send_box_event_kinds_stack_emits() {
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| s.lock().unwrap().push((kind.to_string(), data)));
    for kind in ["box_up", "job_finished", "box_failed", "", "box_down2"] {
        forward_box(&sink, &json!({"box": kind, "data": {"k": kind}}));
    }
    forward_box(&sink, &json!({"line": "x"}));
    let kinds: Vec<String> = seen.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(kinds, ["box_up", "box_failed"]);
    assert_eq!(seen.lock().unwrap()[1].1, json!({"k": "box_failed"}));
}

/// Peer worktrees on a worker: made from its bare clones, moved in place, and dropped with their peer.
#[tokio::test]
async fn a_worker_prepares_peer_worktrees_and_moves_them() {
    use crate::executor::{LocalExecutor, PeerCheckout, PeerWorktreeSpec};
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    let dat = test_dat_exe();
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (a, b) = (laptop.path().join("a"), laptop.path().join("b"));
    let a1 = repo_with_commits(&a, 2);
    let b1 = repo_with_commits(&b, 2);
    std::fs::write(a.join("f"), "next").unwrap();
    git(&a, &["add", "f"]);
    git(&a, &["commit", "-qm", "next"]);
    let a2 = git(&a, &["rev-parse", "HEAD"]);
    let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
    let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    for (repo, src, want) in [("pa", &a, &a2), ("pb", &b, &b1)] {
        exec.sync_code(&SyncSpec { repo: repo.into(), wants: vec![want.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
    }
    let peers = |sha: &str, both: bool| {
        let mut v = vec![PeerCheckout { repo: "pa".into(), sha: sha.into(), branch: None, reset: false }];
        if both { v.push(PeerCheckout { repo: "pb".into(), sha: b1.clone(), branch: None, reset: false }); }
        PeerWorktreeSpec { key: "K-1".into(), peers: v, keep: vec![] }
    };
    let got = exec.prepare_peer_worktrees(&peers(&a1, true)).await.unwrap();
    let (wa, wb) = (worker.path().join("data/worktrees/peers/pa/K-1"), worker.path().join("data/worktrees/peers/pb/K-1"));
    assert_eq!(got, [("pa".to_string(), wa.clone()), ("pb".to_string(), wb.clone())]);
    assert_eq!(git(&wa, &["rev-parse", "HEAD"]), a1);
    let again = exec.prepare_peer_worktrees(&peers(&a2, false)).await.unwrap();
    assert_eq!(again, [("pa".to_string(), wa.clone())], "the same path");
    assert_eq!(git(&wa, &["rev-parse", "HEAD"]), a2);
    assert!(!wb.exists(), "a dropped peer's worktree is removed");
    // A writable peer's switch puts its run branch at the commit, checked out.
    let branched = |sha: &str, reset: bool| PeerWorktreeSpec { key: "K-1".into(), keep: vec![],
        peers: vec![PeerCheckout { repo: "pa".into(), sha: sha.into(), branch: Some("feat/K-1".into()), reset }] };
    exec.prepare_peer_worktrees(&branched(&a1, true)).await.unwrap();
    assert_eq!(git(&wa, &["symbolic-ref", "--short", "HEAD"]), "feat/K-1", "on the branch, not detached");
    assert_eq!(git(&wa, &["rev-parse", "HEAD"]), a1);
    // A run commit: a later re-prepare keeps it, wherever `sha` says.
    std::fs::write(wa.join("run.txt"), "run").unwrap();
    git(&wa, &["add", "run.txt"]);
    git(&wa, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "run"]);
    let run = git(&wa, &["rev-parse", "HEAD"]);
    exec.prepare_peer_worktrees(&branched(&a1, false)).await.unwrap();
    assert_eq!((git(&wa, &["symbolic-ref", "--short", "HEAD"]), git(&wa, &["rev-parse", "HEAD"])), ("feat/K-1".into(), run.clone()));
    // A bad branch name is refused before anything moves.
    let mut bad = branched(&a2, true);
    bad.peers[0].branch = Some("-x".into());
    assert!(exec.prepare_peer_worktrees(&bad).await.is_err());
    assert_eq!(git(&wa, &["rev-parse", "HEAD"]), run);
    // A later run of the key: the worker's stale, diverged branch is only a cache, and the
    // switch puts it at the new base.
    exec.prepare_peer_worktrees(&branched(&a2, true)).await.unwrap();
    assert_eq!((git(&wa, &["symbolic-ref", "--short", "HEAD"]), git(&wa, &["rev-parse", "HEAD"])), ("feat/K-1".into(), a2.clone()));
    // Bad names and ids never reach git.
    let bad = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "../x".into(), sha: a1.clone(), branch: None, reset: false }], keep: vec![] };
    assert!(exec.prepare_peer_worktrees(&bad).await.is_err());
    let bad = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "pa".into(), sha: "--output=x".into(), branch: None, reset: false }], keep: vec![] };
    assert!(exec.prepare_peer_worktrees(&bad).await.unwrap_err().to_string().contains("not a commit id"));
    let never = PeerWorktreeSpec { key: "K-1".into(), peers: vec![PeerCheckout { repo: "nope".into(), sha: a1, branch: None, reset: false }], keep: vec![] };
    assert!(exec.prepare_peer_worktrees(&never).await.unwrap_err().to_string().contains("never synced"));
}

#[tokio::test]
async fn gates_git_and_reap_go_through_the_worker() {
    let (_laptop, worker, _d, r) = pair().await;
    let events = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap(); // the daemon only touches a real worktree dir
    let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "calc".into(), repo: serde_yaml::from_str("vcs: local").unwrap(),
        wt: wt.clone(), base_sha: None, managed: true, files: vec![], peers: vec![] };
    let exec: &dyn Executor = &r;
    let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
    assert_eq!(results, vec![GateResult { name: "tests".into(), ok: true, output: String::new() }]);
    assert_eq!(*events.lock().unwrap(), vec![("box_up".to_string(), json!({"waited_secs": 0}))]);
    assert_eq!(exec.head(&wt).await.unwrap(), "f00d");
    assert_eq!(exec.commit_all(&wt, "m").await.unwrap().as_deref(), Some("c0ffee"));
    assert_eq!(exec.reap(vec!["K-1".into()]).await.unwrap().removed, ["K-1"]);
    assert_eq!(exec.worker(), Some("w"));
}

/// `dat --root <worker> worker rpc` behind `env PATH=<fake docker>:…`: the daemon it starts
/// must not touch the host's Docker.
fn rpc_argv(fake_bin: &Path, worker: &Path) -> Vec<String> {
    let path = crate::worker::testing::fake_docker_path(fake_bin);
    let dat = crate::worker::testing::test_dat_exe();
    vec!["env".into(), format!("PATH={path}"), dat.display().to_string(), "--root".into(), worker.display().to_string(), "worker".into(), "rpc".into()]
}

#[tokio::test]
async fn the_command_transport_runs_dat_worker_rpc() {
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _stop = crate::worker::testing::StopDaemon(worker.path().to_path_buf());
    let argv = rpc_argv(bin.path(), worker.path());
    let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast());
    let exec: &dyn Executor = &r;
    // The worker's own git runs and fails: the worktree dir holds no checkout dat made.
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let e = exec.head(&wt).await.unwrap_err();
    assert!(format!("{e:#}").contains("worktree K-1 has an untrusted .git"), "{e:#}");
    let pid: u32 = std::fs::read_to_string(laptop.path().join("data/workers/loop/rpc.pid")).unwrap().trim().parse().unwrap();
    assert!(pid > 0);
    assert!(worker.path().join("data/worker/daemon.pid").exists(), "rpc started the daemon");
}

/// The loopback path for real: a `dat worker rpc` child per connection, piping to a daemon
/// (in this process, with the fake executor). Killing the pipe mid-job costs nothing.
#[tokio::test]
async fn the_command_transport_resumes_after_its_pipe_is_killed() {
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(rpc_argv(bin.path(), worker.path())), 1)
        .unwrap().with_timing(fast());
    let exec: &dyn Executor = &r;
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    assert_eq!(exec.head(&wt).await.unwrap(), "f00d", "a plain op runs to its result");
    let pid_file = laptop.path().join("data/workers/loop/rpc.pid");
    let first = std::fs::read_to_string(&pid_file).unwrap();
    assert!(alive(&first), "rpc.pid names the live pipe");

    let lines = lines(10);
    let mut seen = vec![];
    let mut on_line = |line: &str, _: &Signal| {
        seen.push(line.to_string());
        if seen.len() == 3 {
            let pid = std::fs::read_to_string(&pid_file).unwrap();
            std::process::Command::new("kill").args(["-9", pid.trim()]).status().unwrap();
        }
    };
    let out = exec.agent_job(job(&lines, 100), "op-pipe", &mut on_line, crate::stack::noop_sink()).await.unwrap();
    assert_eq!(seen, lines, "every line once, in order");
    let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
    assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
    assert_eq!(out.output, Some(json!({"status": "done"})));
    exec.ack("op-pipe").unwrap();

    let second = std::fs::read_to_string(&pid_file).unwrap();
    assert_ne!(second, first, "a new pipe after the kill");
    assert!(!alive(&first) && alive(&second));
    drop(r);
    assert!(!pid_file.exists(), "rpc.pid goes with the connection");
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(&second) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(&second), "the pipe dies with the connection");
    assert!(!worker.path().join("data/worker/daemon.pid").exists(), "the in-process daemon served every pipe");
}
