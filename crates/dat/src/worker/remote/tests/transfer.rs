use super::*;

#[tokio::test]
async fn a_slow_tunnel_fails_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("t.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (go_tx, go_rx) = oneshot::channel::<()>();
    let (cancel_tx, mut cancels) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
        go_rx.await.unwrap();
        for i in 0..40 {
            proto::write_msg(&mut w, &Msg::chunk("slow", i, &vec![7u8; 64 << 10])).await.unwrap();
        }
        proto::write_msg(&mut w, &Msg::chunk("fast", 0, b"hi")).await.unwrap();
        while let Ok(Some(l)) = r.next_line().await {
            if let Ok(Msg::Cancel { id }) = proto::decode(&l) {
                let _ = cancel_tx.send(id);
            }
        }
    });
    let r = RemoteExecutor::new("t", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let c = r.conn().await.unwrap();
    let (slow_tx, _slow_rx) = mpsc::channel(1); // never read
    let (fast_tx, mut fast_rx) = mpsc::channel(TUNNEL_CAP);
    c.tunnels.lock().unwrap().insert("slow".into(), slow_tx);
    c.tunnels.lock().unwrap().insert("fast".into(), fast_tx);
    go_tx.send(()).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), fast_rx.recv()).await.expect("the slow tunnel stalls nothing");
    assert_eq!(got, Some(Some(b"hi".to_vec())));
    let id = tokio::time::timeout(Duration::from_secs(5), cancels.recv()).await.expect("the slow tunnel is cancelled");
    assert_eq!(id.as_deref(), Some("slow"));
    assert!(!c.tunnels.lock().unwrap().contains_key("slow"));
    assert!(c.tunnels.lock().unwrap().contains_key("fast"), "only that tunnel fails");
    assert!(!c.is_dead());
}

#[tokio::test]
async fn a_tunnel_takes_only_so_many_bytes_in_all() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("t.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (cancel_tx, mut cancels) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
        // Paced, so the local end keeps up: only the total can stop it.
        for i in 0..((TUNNEL_TOTAL_MAX >> 16) + 4) {
            proto::write_msg(&mut w, &Msg::chunk("big", i, &vec![7u8; 64 << 10])).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        while let Ok(Some(l)) = r.next_line().await {
            if let Ok(Msg::Cancel { id }) = proto::decode(&l) {
                let _ = cancel_tx.send(id);
            }
        }
    });
    let r = RemoteExecutor::new("t", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let c = r.conn().await.unwrap();
    let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
    c.tunnels.lock().unwrap().insert("big".into(), tx);
    let got = tokio::spawn(async move {
        let mut n = 0u64;
        while let Some(Some(b)) = rx.recv().await {
            n += b.len() as u64;
        }
        n
    });
    let id = tokio::time::timeout(Duration::from_secs(10), cancels.recv()).await.expect("the tunnel is cancelled");
    assert_eq!(id.as_deref(), Some("big"));
    let n = tokio::time::timeout(Duration::from_secs(5), got).await.unwrap().unwrap();
    assert!(n <= TUNNEL_TOTAL_MAX && n > TUNNEL_TOTAL_MAX / 2, "{n} bytes reached the local end: the total stopped it");
    assert!(!c.is_dead(), "only the tunnel fails");
}

#[tokio::test]
async fn code_syncs_to_the_worker_and_only_the_run_branch_comes_back() {
    use crate::executor::LocalExecutor;
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    use crate::worker::tunnel;
    let dat = test_dat_exe();
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let src = laptop.path().join("src");
    let base = repo_with_commits(&src, 25);
    git(&src, &["branch", "other"]);
    let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
    let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    let sync = |want: &str| SyncSpec { repo: "calc".into(), wants: vec![want.into()], depth: 20,
        author_name: Some("Laptop User".into()), author_email: Some("me@example.invalid".into()), export: String::new(), source: src.clone(), branches: None, extra: vec![] };

    exec.sync_code(&sync(&base)).await.unwrap();
    let bare = worker.path().join("data/repos/remote/calc.git");
    assert!(tunnel::has_commit(&bare, &base));
    assert_eq!(git(&bare, &["rev-list", "--count", &base]), "20", "the first fetch is shallow");
    assert_eq!(git(&bare, &["for-each-ref", "--format=%(refname)", "refs/heads"]), "", "no laptop branches on the worker");
    assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "the laptop's exports are gone");
    exec.sync_code(&sync(&base)).await.unwrap(); // already there: nothing travels
    std::fs::write(src.join("f"), "next").unwrap();
    git(&src, &["commit", "-qam", "next"]);
    let next = git(&src, &["rev-parse", "HEAD"]);
    exec.sync_code(&sync(&next)).await.unwrap();
    assert!(tunnel::has_commit(&bare, &next));

    let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "calc".into(), branch: "dat-K-1".into(),
        start: next.clone(), source: None, detached: false }).await.unwrap();
    assert_eq!(wt, worker.path().join("data/worktrees/K-1"));
    std::fs::write(wt.join("agent.txt"), "work").unwrap();
    let c = exec.commit_all(&wt, "wip(lead): work").await.unwrap().unwrap();
    assert_eq!(git(&wt, &["log", "-1", "--format=%an <%ae>"]), "Laptop User <me@example.invalid>", "the laptop's identity");
    git(&bare, &["branch", "stray", &c]);

    let back = FetchSpec { repo: "calc".into(), key: "K-1".into(), branch: "dat-K-1".into(), source: src.clone() };
    assert_eq!(exec.fetch_commits(&back).await.unwrap().as_deref(), Some(c.as_str()));
    assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
    let refs = git(&src, &["for-each-ref", "--format=%(refname)"]);
    assert!(!refs.contains("stray") && !refs.contains("dat-incoming"), "{refs}");
    // Even a wildcard refspec sees only the run branch: the worker hides the rest.
    r.fetch_via(&back, &["+refs/heads/*:refs/x/*".to_string()]).await.unwrap();
    assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/x"]), "refs/x/dat-K-1");
    // A failed fetch-back moves no ref.
    let missing = FetchSpec { branch: "no-such-branch".into(), ..back.clone() };
    assert!(exec.fetch_commits(&missing).await.is_err());
    assert_eq!(git(&src, &["rev-parse", "refs/dat/run/K-1"]), c);
    assert!(!git(&src, &["for-each-ref", "--format=%(refname)"]).contains("dat-incoming"));
    // Bad names never reach git.
    for bad in [FetchSpec { key: "../K".into(), ..back.clone() }, FetchSpec { branch: "-x".into(), ..back.clone() },
        FetchSpec { branch: "a@{1}".into(), ..back.clone() }] {
        assert!(exec.fetch_commits(&bad).await.is_err());
    }
    let d = &_d.daemon;
    assert!(d.tunnels.lock().unwrap().is_empty() && d.pipes.lock().unwrap().is_empty(), "no tunnel outlives its op");
}

/// A hostile worker asks the laptop's upload-pack for protocol v2, whose `fetch` would serve
/// any object by id, and fetches a hidden commit by its SHA with a real v2 client.
#[tokio::test]
async fn a_worker_asking_for_protocol_v2_gets_no_hidden_commit() {
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    use tokio::io::AsyncReadExt;
    let dat = test_dat_exe();
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let base = repo_with_commits(&src, 2);
    git(&src, &["checkout", "-qb", "secret"]);
    std::fs::write(src.join("secret"), "x").unwrap();
    git(&src, &["add", "secret"]);
    git(&src, &["commit", "-qm", "secret"]);
    let secret = git(&src, &["rev-parse", "HEAD"]);
    let bare = tmp.path().join("evil.git");
    tunnel::init_bare(&bare).unwrap();
    let (rpc_sock, pipe_sock) = (tmp.path().join("rpc.sock"), tmp.path().join("pipe.sock"));
    let rpc = tokio::net::UnixListener::bind(&rpc_sock).unwrap();
    let pipe = tokio::net::UnixListener::bind(&pipe_sock).unwrap();
    let (fetched_tx, fetched_rx) = oneshot::channel::<bool>();
    let (evil_bare, evil_secret) = (bare.clone(), secret.clone());
    tokio::spawn(async move {
        let (s, _) = rpc.accept().await.unwrap();
        let (r, w) = s.into_split();
        let (out, mut out_rx) = mpsc::unbounded_channel::<Msg>();
        tokio::spawn(async move {
            let mut w = w;
            while let Some(m) = out_rx.recv().await {
                if proto::write_msg(&mut w, &m).await.is_err() {
                    return;
                }
            }
        });
        let (to_git, to_git_rx) = mpsc::unbounded_channel::<Option<Vec<u8>>>();
        let mut once = Some((to_git_rx, fetched_tx, pipe));
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            match proto::decode(&l).unwrap() {
                Msg::Hello { .. } => out.send(Msg::Ok(json!({"version": proto::VERSION, "worker": "evil"}))).unwrap(),
                Msg::Ping(n) => out.send(Msg::Pong(n)).unwrap(),
                Msg::Start { id, .. } => out.send(Msg::Started { id, status: "running".into(), seq: 0 }).unwrap(),
                Msg::Follow { id, .. } => {
                    let (out, pipe_sock, dat, bare, secret) = (out.clone(), pipe_sock.clone(), dat.clone(), evil_bare.clone(), evil_secret.clone());
                    let (mut to_git_rx, fetched_tx, pipe) = once.take().unwrap();
                    // Its own task: the reader goes on routing the laptop's chunks.
                    tokio::spawn(async move {
                    let accept = pipe.accept();
                    // A v2 client; `fetch` adds `ext::` and fsck, nothing that refuses v2.
                    let url = tunnel::ext_url(&tunnel::pipe_argv(&dat, &pipe_sock, "t1"));
                    let mut fetch = tokio::process::Command::new("git");
                    fetch.arg("-C").arg(&bare).args(["-c", "protocol.version=2", "-c", "protocol.ext.allow=always", "fetch", "-q", "--no-tags"])
                        .arg(&url).arg(format!("+{secret}:refs/stolen")).stdin(std::process::Stdio::null()).kill_on_drop(true);
                    let child = fetch.output();
                    tokio::pin!(child);
                    let (stream, _) = tokio::select! {
                        a = accept => a.unwrap(),
                        _ = &mut child => panic!("git never ran the git-pipe"),
                    };
                    let (rr, mut rw) = stream.into_split();
                    let mut rr = BufReader::new(rr);
                    let mut header = String::new();
                    tokio::io::AsyncBufReadExt::read_line(&mut rr, &mut header).await.unwrap();
                    out.send(Msg::Event { id: id.clone(), seq: 0, data: json!({"tunnel": {"id": "t1", "git_protocol": "version=2"}}) }).unwrap();
                    let pump_out = out.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 64 << 10];
                        let mut seq = 0;
                        loop {
                            match rr.read(&mut buf).await {
                                Ok(0) | Err(_) => return drop(pump_out.send(Msg::chunk_eof("t1", seq))),
                                Ok(n) => pump_out.send(Msg::chunk("t1", seq, &buf[..n])).unwrap(),
                            }
                            seq += 1;
                        }
                    });
                    tokio::spawn(async move {
                        while let Some(Some(b)) = to_git_rx.recv().await {
                            if tokio::io::AsyncWriteExt::write_all(&mut rw, &b).await.is_err() {
                                return;
                            }
                        }
                        let _ = tokio::io::AsyncWriteExt::shutdown(&mut rw).await;
                    });
                    let done = child.await.unwrap();
                    let _ = fetched_tx.send(done.status.success());
                    let _ = out.send(Msg::Result { id, ok: Some(json!({"fetched": 1})), err: None });
                    });
                }
                Msg::Chunk { b64, eof, .. } => {
                    let _ = to_git.send(if eof { None } else { Some(proto::unb64(&b64).unwrap()) });
                }
                _ => {}
            }
        }
    });
    let r = RemoteExecutor::new("evil", tmp.path(), Transport::Unix(rpc_sock), 1).unwrap().with_timing(fast());
    let exec: &dyn Executor = &r;
    let spec = SyncSpec { repo: "calc".into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
        export: String::new(), source: src.clone(), branches: None, extra: vec![] };
    let _ = tokio::time::timeout(Duration::from_secs(30), exec.sync_code(&spec)).await.expect("the sync ends");
    let fetched = tokio::time::timeout(Duration::from_secs(30), fetched_rx).await.unwrap().unwrap();
    assert!(!fetched, "the v2 client's fetch by SHA is refused");
    assert!(!tunnel::has_commit(&bare, &secret), "the hidden commit never reaches the worker");
}

#[tokio::test]
async fn a_failed_sync_leaves_no_exports_behind() {
    use crate::worker::testing::{git, repo_with_commits};
    let (laptop, _worker, d, r) = pair().await; // its pipe exe doesn't exist: every fetch fails
    let src = laptop.path().join("src");
    let base = repo_with_commits(&src, 2);
    let exec: &dyn Executor = &r;
    for repo in ["calc", "../escape"] {
        let spec = SyncSpec { repo: repo.into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] };
        let e = exec.sync_code(&spec).await.unwrap_err();
        assert!(format!("{e:#}").contains("failed three times"), "{e:#}");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "{repo}: exports are removed on errors too");
    }
    assert!(d.daemon.tunnels.lock().unwrap().is_empty() && d.daemon.pipes.lock().unwrap().is_empty());
    let bad = SyncSpec { repo: "calc".into(), wants: vec!["HEAD".into()], depth: 20, author_name: None, author_email: None,
        export: String::new(), source: src.clone(), branches: None, extra: vec![] };
    assert!(exec.sync_code(&bad).await.is_err(), "wants are commit ids");
}

#[tokio::test]
async fn files_ship_as_chunks_and_only_names_reach_the_op_store() {
    let (laptop, worker, _d, r) = pair().await;
    let src = laptop.path().join("src");
    std::fs::create_dir_all(src.join("conf")).unwrap();
    std::fs::write(src.join(".env.local"), "DB_PASSWORD=hunter2-sekrit").unwrap();
    let big: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect(); // three chunks
    std::fs::write(src.join("conf/big.neon"), &big).unwrap();
    let file = |rel: &str| crate::executor::ShippedFile { rel: rel.into(), size: 0, mode: 0, src: src.join(rel) };
    let (manifest, data) = crate::worker::files::read_for_shipping(&[file(".env.local"), file("conf/big.neon")]).unwrap();
    r.ship_files("K-1", &manifest, Arc::new(data)).await.unwrap();
    let staged = worker.path().join("data/worker/files/K-1");
    assert_eq!(std::fs::read(staged.join("0")).unwrap(), b"DB_PASSWORD=hunter2-sekrit");
    assert_eq!(std::fs::read(staged.join("1")).unwrap(), big);
    for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
    }
    let exec: &dyn Executor = &r;
    exec.teardown("K-1").await.unwrap();
    assert!(!staged.exists(), "teardown drops the staged files");
    r.ship_files("K-3", &manifest[..1], Arc::new(b"DB_PASSWORD=hunter2-sekrit".to_vec())).await.unwrap();
    exec.reap(vec!["K-3".into()]).await.unwrap(); // the fake reaps what it keeps
    assert!(!worker.path().join("data/worker/files/K-3").exists(), "a reaped box's files go too");
    r.ship_files("K-4", &manifest[..1], Arc::new(b"DB_PASSWORD=hunter2-sekrit".to_vec())).await.unwrap();
    exec.forget("K-4").await.unwrap();
    assert!(!worker.path().join("data/worker/files/K-4").exists(), "a forgotten run's files go too");
    let ops = || std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().count();
    let before = ops();
    assert!(r.ship_files("K-2", &manifest, Arc::new(b"too short".to_vec())).await.is_err());
    assert_eq!(ops(), before + 1, "a refusal is not retried");
    let mut long = b"DB_PASSWORD=hunter2-sekrit".to_vec();
    long.extend_from_slice(b"-and-more");
    assert!(r.ship_files("K-2", &manifest[..1], Arc::new(long)).await.is_err(), "nor more than the manifest");
    assert!(!worker.path().join("data/worker/files/K-2").exists());
    for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        assert!(!text.contains("hunter2") && !text.contains("-and-more"), "{} holds a file's contents", f.display());
    }
}

#[tokio::test]
async fn refs_sync_as_shallow_origin_branches_into_their_own_copy() {
    use crate::executor::LocalExecutor;
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    use std::collections::BTreeMap;
    let dat = test_dat_exe();
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let src = laptop.path().join("ui");
    let tip = repo_with_commits(&src, 5);
    git(&src, &["branch", "feature", "HEAD~2"]);
    let feature = git(&src, &["rev-parse", "feature"]);
    let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
    let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    let refs = |branches: &[(&str, &str)]| {
        let branches: BTreeMap<String, String> = branches.iter().map(|(b, s)| (b.to_string(), s.to_string())).collect();
        let mut wants: Vec<String> = branches.values().cloned().collect();
        wants.sort();
        wants.dedup();
        SyncSpec { repo: "ui".into(), wants, depth: crate::executor::REFS_DEPTH, author_name: None, author_email: None,
            export: String::new(), source: src.join(".git"), branches: Some(branches), extra: vec![] }
    };
    exec.sync_code(&refs(&[("master", &tip), ("feature", &feature)])).await.unwrap();
    let copy = worker.path().join("data/repos/refs/ui.git");
    assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname) %(objectname)"]),
        format!("refs/remotes/origin/feature {feature}\nrefs/remotes/origin/master {tip}"));
    assert_eq!(git(&copy, &["rev-list", "--count", "origin/master"]), "1", "branch tips only");
    assert!(!worker.path().join("data/repos/remote/ui.git").exists(), "code sync's repository is untouched");
    let ops = || std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().count();
    let before = ops();
    exec.sync_code(&refs(&[("master", &tip), ("feature", &feature)])).await.unwrap();
    assert_eq!(ops(), before, "an unchanged branch map isn't sent again");
    exec.sync_code(&refs(&[("master", &tip)])).await.unwrap();
    assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname)"]), "refs/remotes/origin/master", "a deleted branch goes");
    assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "the laptop's exports are gone");
    // The worker checks what it's told.
    assert!(exec.sync_code(&refs(&[("-x", &tip)])).await.is_err());
    let mut lying = refs(&[("feature", &feature)]);
    lying.wants = vec![tip.clone()];
    assert!(exec.sync_code(&lying).await.is_err(), "wants must be exactly the branches' tips");
}

/// A peer's commit (not any branch's tip) goes into the `/refs` copy too, so an agent can
/// `git -C /refs/<repo> show <sha>:<path>` it; it leaves when the peer does.
#[tokio::test]
async fn refs_sync_includes_peer_commits() {
    use crate::executor::LocalExecutor;
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    use std::collections::BTreeMap;
    let dat = test_dat_exe();
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let src = laptop.path().join("pr");
    let tip = repo_with_commits(&src, 5);
    let peer = git(&src, &["rev-parse", "HEAD~2"]);
    let local = LocalExecutor { root: worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
    let _d = daemon::spawn(worker.path(), "w", Arc::new(local), dat.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_pipe_exe(dat);
    let spec = |extra: Vec<String>| {
        let mut wants = vec![tip.clone()];
        wants.extend(extra.iter().cloned());
        wants.sort();
        SyncSpec { repo: "pr".into(), wants, depth: crate::executor::REFS_DEPTH, author_name: None, author_email: None, export: String::new(),
            source: src.join(".git"), branches: Some(BTreeMap::from([("master".into(), tip.clone())])), extra }
    };
    r.sync_code(&spec(vec![peer.clone()])).await.unwrap();
    let copy = worker.path().join("data/repos/refs/pr.git");
    assert_eq!(git(&copy, &["show", &format!("{peer}:f")]), "2", "the peer's commit is readable");
    assert_eq!(git(&copy, &["rev-parse", &format!("refs/dat-peer/{peer}")]), peer);
    assert_eq!(git(&copy, &["show", "origin/master:f"]), "4");
    // A new peer commit is sent again (the cache knows the extras); the old one's ref goes.
    let newer = git(&src, &["rev-parse", "HEAD~1"]);
    r.sync_code(&spec(vec![newer.clone()])).await.unwrap();
    assert_eq!(git(&copy, &["for-each-ref", "--format=%(refname)", "refs/dat-peer/"]), format!("refs/dat-peer/{newer}"));
    // The worker checks that wants are exactly the tips and the extras.
    let mut lying = spec(vec![peer.clone()]);
    lying.extra = vec![];
    assert!(r.sync_code(&lying).await.is_err(), "a want that is neither a tip nor an extra");
    let mut bad = spec(vec![]);
    bad.extra = vec!["--output=x".into()];
    assert!(r.sync_code(&bad).await.is_err());
}

/// The laptop skips an unchanged branch map, but a worker that lost its copy says so, and
/// gets it again on the next sync.
#[tokio::test]
async fn a_worker_that_lost_its_refs_copy_gets_it_again() {
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
    use std::collections::BTreeMap;
    let dat = test_dat_exe();
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let src = laptop.path().join("ui");
    let tip = repo_with_commits(&src, 2);
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), dat.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_pipe_exe(dat);
    let spec = SyncSpec { repo: "ui".into(), wants: vec![tip.clone()], depth: crate::executor::REFS_DEPTH, author_name: None,
        author_email: None, export: String::new(), source: src.join(".git"), branches: Some(BTreeMap::from([("master".into(), tip.clone())])), extra: vec![] };
    r.sync_code(&spec).await.unwrap();
    let copy = worker.path().join("data/repos/refs/ui.git");
    std::fs::remove_dir_all(&copy).unwrap();
    let mut j = job(&lines(1), 0);
    j.input["echo_refs"] = json!(true);
    j.ref_names = vec!["ui".into()];
    let out = r.agent_job(j, "op-lost", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
    assert_eq!(out.output.unwrap()["refs"], json!([]), "a lost copy isn't mounted");
    r.sync_code(&spec).await.unwrap();
    assert_eq!(git(&copy, &["rev-parse", "refs/remotes/origin/master"]), tip, "sent again");
}

#[tokio::test]
async fn a_gate_ships_its_files_first() {
    let (laptop, worker, _d, r) = pair().await;
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {dockerfile: Dockerfile, files: [.env.local], \
        preload_images: [atlas-app, {image: atlas-assets, context: _docker/assets, build_args: {DOCKER_UID: '1000'}}]}").unwrap();
    let mut spec = GateSpec { target: None, key: "K-1".into(), repo_name: "atlas".into(), repo, wt, base_sha: Some("a".repeat(40)), managed: true,
        files: vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }], peers: vec![] };
    let exec: &dyn Executor = &r;
    let results = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap();
    assert!(results[0].ok);
    assert_eq!(std::fs::read(worker.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1\n");
    spec.files.clear();
    let e = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap_err().to_string();
    assert!(e.contains("shipped"), "{e}");
}

/// A job with a box shell ships the box's `files:` before the job starts (its box may be
/// made by the job's first `dat-box` call), and its box events reach this machine. A job
/// without one ships nothing.
#[tokio::test]
async fn remote_ships_files_before_shell_job() {
    use crate::worker::testing::shell_job;
    let (laptop, worker, d, r) = pair().await;
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
    let staged = worker.path().join("data/worker/files/K-1/0");
    let events = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
    let exec: &dyn Executor = &r;
    let ops = || -> Vec<String> {
        let names = std::fs::read_dir(worker.path().join("data/worker/ops")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
        let mut ops: Vec<String> = names.filter_map(|id| d.daemon.ops.meta(&id).ok().map(|m| m.op)).collect();
        ops.sort();
        ops
    };

    let mut plain = fake_job(&["x"], 0);
    plain.worktree = Some(wt.clone());
    plain.input["staged_probe"] = json!(staged);
    let out = exec.agent_job(plain, "op-plain", &mut |_, _| {}, sink.clone()).await.unwrap();
    assert_eq!(out.output.unwrap()["staged"], false);
    assert_eq!(ops(), ["agent_job"], "no shell, nothing shipped");
    assert!(events.lock().unwrap().is_empty());

    let mut job = shell_job(&wt, vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }]);
    job.id = "job-2".into();
    job.input["staged_probe"] = json!(staged);
    let out = exec.agent_job(job, "op-shell", &mut |_, _| {}, sink).await.unwrap();
    assert_eq!(out.output.unwrap()["staged"], true, "the files were staged before the job started");
    assert_eq!(std::fs::read(&staged).unwrap(), b"A=1\n");
    assert_eq!(ops(), ["agent_job", "agent_job", "box_files"]);
    let events = events.lock().unwrap();
    assert_eq!(events.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["box_exec"]);
    assert_eq!(events[0].1["job"], "job-2");
}

/// A docker for `a_worker_box_mounts_the_files_a_gate_shipped`: logs its arguments, has no
/// box or egress container yet, a host `atlas-app:latest`, a loopback address for the
/// egress's address lister, and answers every `exec` with success and no output.
const BOX_DOCKER: &str = r#"#!/bin/sh
[ "$1" = noop ] && exit 0
d=$(dirname "$0")
printf '%s\n' "$*" >> "$d/docker.log"
case "$1 $2" in
  "image inspect") echo sha256:5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a ;;
  "info "*) echo overlay2 ;;
  "logs "*) echo ready ;;
  "inspect "*) case "$*" in *IPAddress*) echo 10.89.0.2 ;; *) exit 1 ;; esac ;;
  "run "*) case "$*" in *"--entrypoint ip "*) echo "1: lo    inet 127.0.0.1/8 scope host lo" ;; esac ;;
esac
exit 0
"#;

/// End to end over `dat worker rpc` with the worker's real executor and a fake docker: a
/// gate with `files:` and a preload entry passes the daemon's checks, the laptop's file is
/// staged, and the new box mounts a private copy of it read-only at its worktree path.
#[tokio::test]
async fn a_worker_box_mounts_the_files_a_gate_shipped() {
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
    use std::os::unix::fs::PermissionsExt;
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
        eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
        return;
    }
    let _stop = StopDaemon(worker.path().to_path_buf());
    write_script(&bin.path().join("docker"), BOX_DOCKER);
    let dat = test_dat_exe();
    let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
        dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
    let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    let src = laptop.path().join("atlas");
    repo_with_commits(&src, 1);
    std::fs::write(src.join(".gitignore"), ".env.local\n").unwrap();
    git(&src, &["add", ".gitignore"]);
    git(&src, &["commit", "-qm", "ignore"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    std::fs::write(src.join(".env.local"), "DB_PASSWORD=hunter2-sekrit\n").unwrap();
    std::fs::set_permissions(src.join(".env.local"), std::fs::Permissions::from_mode(0o640)).unwrap();
    exec.sync_code(&SyncSpec { repo: "atlas".into(), wants: vec![base.clone()], depth: 20, author_name: None, author_email: None,
        export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
    let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "atlas".into(), branch: "dat-K-1".into(),
        start: base.clone(), source: None, detached: false }).await.unwrap();
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\n\
        stack: {dockerfile: Dockerfile, network: open, files: [.env.local], preload_images: [atlas-app]}").unwrap();
    let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "atlas".into(), repo, wt: wt.clone(), base_sha: Some(base), managed: true,
        files: vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: src.join(".env.local") }], peers: vec![] };
    let events = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
    let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
    assert_eq!(results.iter().map(|g| (g.name.as_str(), g.ok)).collect::<Vec<_>>(), [("test", true)], "{results:?}");
    let up = events.lock().unwrap().iter().find(|(k, _)| k == "box_up").map(|(_, d)| d.clone()).expect("box_up");
    assert_eq!(up["images"][0]["image"], "atlas-app", "the preload entry was loaded: {up}");

    let staged = worker.path().join("data/worker/files/K-1/0");
    let copy = worker.path().join("data/boxes/K-1/files/0");
    assert_eq!(std::fs::read(&staged).unwrap(), b"DB_PASSWORD=hunter2-sekrit\n");
    assert_eq!(std::fs::read(&copy).unwrap(), b"DB_PASSWORD=hunter2-sekrit\n");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    assert_eq!((mode(copy.parent().unwrap()), mode(&copy)), (0o700, 0o640));
    let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
    let run = log.lines().find(|l| l.starts_with("run -d --name dat-box-K-1 ")).unwrap_or_else(|| panic!("no box run: {log}"));
    assert!(run.contains(&format!(" -v {}:/work/.env.local:ro ", copy.display())), "the box mounts the copy: {run}");
    assert!(run.contains(&format!(" -v {}:/work ", wt.display())), "{run}");
    assert!(!log.contains("hunter2"), "file contents never reach docker's arguments");
    for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
    }

    exec.teardown("K-1").await.unwrap();
    assert!(!staged.exists() && !copy.exists(), "teardown drops the staging and the box's copies");
}

/// A peer's `files:` and commit travel with a gate, as the primary's: its code synced into
/// its own bare clone, its worktree beside the primary's, its `.env` staged in its own dir
/// and mounted from a private copy at `/peers/<repo>/.env`.
#[tokio::test]
async fn a_worker_box_mounts_the_files_a_peers_gate_shipped() {
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
        eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
        return;
    }
    let _stop = StopDaemon(worker.path().to_path_buf());
    // Compose answers its config and its containers as JSON, for each project.
    // A host image the worker builds exists only after `docker build` ran.
    let docker = BOX_DOCKER.replace("case \"$1 $2\" in\n", "case \"$1 $2\" in\n  \"build \"*) touch \"$d/built\" ;;\n  \"images \"*) [ -e \"$d/built\" ] && echo sha256:6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b ;;\n").replace("esac\nexit 0", "  \"exec \"*) case \"$*\" in *\"config --format json\"*) echo '{\"services\":{\"app\":{\"image\":\"x\"}}}' ;; *\"ps -a --format json\"*) echo '{\"Service\":\"app\",\"State\":\"running\"}' ;; esac ;;\nesac\nexit 0");
    write_script(&bin.path().join("docker"), &docker);
    let dat = test_dat_exe();
    let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
        dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
    let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    let mut shas = BTreeMap::new();
    for name in ["atlas", "pr"] {
        let src = laptop.path().join(name);
        repo_with_commits(&src, 1);
        std::fs::write(src.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(src.join("c.yml"), "services: {app: {image: x}}\n").unwrap();
        if name == "pr" {
            // Only the peer's repository has this build context.
            std::fs::create_dir_all(src.join("_docker/app")).unwrap();
            std::fs::write(src.join("_docker/app/Dockerfile"), "FROM scratch\n").unwrap();
        }
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "ignore"]);
        let sha = git(&src, &["rev-parse", "HEAD"]);
        exec.sync_code(&SyncSpec { repo: name.into(), wants: vec![sha.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] }).await.unwrap();
        shas.insert(name, sha);
    }
    std::fs::write(laptop.path().join("pr/.env"), "PEER_SECRET=hunter2-peer\n").unwrap();
    let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "atlas".into(), branch: "dat-K-1".into(),
        start: shas["atlas"].clone(), source: None, detached: false }).await.unwrap();
    let peer_wt = exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: "K-1".into(),
        peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: shas["pr"].clone(), branch: None, reset: false }], keep: vec![] }).await.unwrap().remove(0).1;
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\nstack: {compose: c.yml, service: app, network: open, memory: 2g}").unwrap();
    let peer_repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, network: open, files: [.env], preload_images: [{image: pr-app, context: _docker/app}]}").unwrap();
    let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: peer_repo, wt: peer_wt, sha: Some(shas["pr"].clone()),
        files: vec![ShippedFile { rel: ".env".into(), size: 0, mode: 0, src: laptop.path().join("pr/.env") }] };
    let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "atlas".into(), repo, wt, base_sha: Some(shas["atlas"].clone()), managed: true,
        files: vec![], peers: vec![peer] };
    let events = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let sink: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| ev.lock().unwrap().push((kind.to_string(), data)));
    let results = exec.gate(&spec, GateKind::Tests, sink).await.unwrap();
    assert_eq!(results.iter().map(|g| (g.name.as_str(), g.ok)).collect::<Vec<_>>(), [("test", true)], "{results:?}");

    // The peer's host image was built from the peer's own bare clone at the peer's commit: the
    // primary's repository has no `_docker/app`.
    let up = events.lock().unwrap().iter().find(|(k, _)| k == "box_up").map(|(_, d)| d.clone()).expect("box_up");
    assert_eq!(up["images"][0]["image"], "pr-app", "{up}");
    assert_eq!(up["images"][0]["source"], "worker-build", "{up}");
    let staged = worker.path().join("data/worker/files-peers/K-1/pr/0");
    let copy = worker.path().join("data/boxes/K-1/files-peers/pr/0");
    assert_eq!(std::fs::read(&staged).unwrap(), b"PEER_SECRET=hunter2-peer\n");
    assert_eq!(std::fs::read(&copy).unwrap(), b"PEER_SECRET=hunter2-peer\n");
    assert!(!worker.path().join("data/worker/files/K-1").exists(), "the primary shipped nothing");
    let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
    let run = log.lines().find(|l| l.starts_with("run -d --name dat-box-K-1 ")).unwrap_or_else(|| panic!("no box run: {log}"));
    assert!(run.contains(&format!(" -v {}:/peers/pr/.env:ro ", copy.display())), "the box mounts the peer's copy: {run}");
    assert!(!log.contains("hunter2"), "file contents never reach docker's arguments");
    for f in files_under(&worker.path().join("data/worker/ops")).into_iter().chain(files_under(&laptop.path().join("data/workers"))) {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        assert!(!text.contains("hunter2"), "{} holds a file's contents", f.display());
    }
    exec.teardown("K-1").await.unwrap();
    assert!(!staged.exists() && !copy.exists(), "teardown drops the peer's staging and the box's copies");
}

/// `refresh_peer` over `dat worker rpc` with a fake docker: a running box's peer project is
/// stopped (`compose -p pr ... stop`), then its worktree moves to the new commit, taken from
/// the worker's bare clone, which the laptop synced first.
#[tokio::test]
async fn a_worker_refreshes_a_peer_from_its_bare_clone() {
    use crate::worker::testing::{git, repo_with_commits, test_dat_exe, write_script, StopDaemon};
    let (laptop, worker, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    if !crate::stack::mount_ok(worker.path()).unwrap_or(false) {
        eprintln!("skipped: needs findmnt and a nosuid,nodev tmp mount");
        return;
    }
    let _stop = StopDaemon(worker.path().to_path_buf());
    // A box that runs, and compose that answers its config and containers.
    let docker = BOX_DOCKER.replace("  \"inspect \"*) case \"$*\" in *IPAddress*) echo 10.89.0.2 ;;", "  \"inspect \"*) case \"$*\" in *IPAddress*) echo 10.89.0.2 ;; *State.Running*) echo true ;;")
        .replace("esac\nexit 0", "  \"exec \"*) case \"$*\" in *\"config --format json\"*) echo '{\"services\":{\"app\":{\"image\":\"x\"}}}' ;; *\"ps -a --format json\"*) echo '{\"Service\":\"app\",\"State\":\"running\"}' ;; esac ;;\nesac\nexit 0");
    write_script(&bin.path().join("docker"), &docker);
    let dat = test_dat_exe();
    let argv = vec!["env".into(), format!("PATH={}:{}", bin.path().display(), std::env::var("PATH").unwrap_or_default()),
        dat.display().to_string(), "--root".into(), worker.path().display().to_string(), "worker".into(), "rpc".into()];
    let r = RemoteExecutor::new("loop", laptop.path(), Transport::Command(argv), 1).unwrap().with_timing(fast()).with_pipe_exe(dat);
    let exec: &dyn Executor = &r;
    let sync = |name: &str, sha: String| {
        let src = laptop.path().join(name);
        let name = name.to_string();
        async move {
            exec.sync_code(&SyncSpec { repo: name, wants: vec![sha], depth: 20, author_name: None, author_email: None,
                export: String::new(), source: src, branches: None, extra: vec![] }).await
        }
    };
    let mut shas = BTreeMap::new();
    for name in ["atlas", "pr"] {
        let src = laptop.path().join(name);
        repo_with_commits(&src, 1);
        std::fs::write(src.join("c.yml"), "services: {app: {image: x}}\n").unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "compose"]);
        let sha = git(&src, &["rev-parse", "HEAD"]);
        sync(name, sha.clone()).await.unwrap();
        shas.insert(name, sha);
    }
    let wt = exec.prepare_worktree(&WorktreeSpec { key: "K-1".into(), repo_name: "atlas".into(), branch: "dat-K-1".into(),
        start: shas["atlas"].clone(), source: None, detached: false }).await.unwrap();
    let peer_wt = exec.prepare_peer_worktrees(&crate::executor::PeerWorktreeSpec { key: "K-1".into(),
        peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: shas["pr"].clone(), branch: None, reset: false }], keep: vec![] }).await.unwrap().remove(0).1;
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {test: 'true'}\nstack: {compose: c.yml, service: app, network: open, memory: 2g}").unwrap();
    let peer_repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, network: open}").unwrap();
    let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: peer_repo, wt: peer_wt.clone(), sha: Some(shas["pr"].clone()), files: vec![] };
    let spec = GateSpec { target: None, key: "K-1".into(), repo_name: "atlas".into(), repo, wt, base_sha: Some(shas["atlas"].clone()), managed: true,
        files: vec![], peers: vec![peer] };
    let results = exec.gate(&spec, GateKind::Tests, crate::stack::noop_sink()).await.unwrap();
    assert!(results.iter().all(|g| g.ok), "{results:?}");
    // The peer moves on, on the laptop: its commit goes to the worker's bare clone, then the checkout moves.
    let src = laptop.path().join("pr");
    std::fs::write(src.join("NEW"), "x").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "moved"]);
    let moved = git(&src, &["rev-parse", "HEAD"]);
    assert!(exec.refresh_peer(&spec, "pr", &moved, crate::stack::noop_sink()).await.is_err(), "the worker never saw this commit");
    sync("pr", moved.clone()).await.unwrap();
    exec.refresh_peer(&spec, "pr", &moved, crate::stack::noop_sink()).await.unwrap();
    assert_eq!(git(&peer_wt, &["rev-parse", "HEAD"]), moved);
    assert!(peer_wt.join("NEW").exists());
    let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
    assert!(log.lines().any(|l| l.contains("compose -p 'pr'") && l.ends_with(" stop")), "the peer's project was stopped: {log}");
    // Names and ids are checked on the worker.
    assert!(exec.refresh_peer(&spec, "../x", &moved, crate::stack::noop_sink()).await.is_err());
    assert!(exec.refresh_peer(&spec, "pr", "--output=x", crate::stack::noop_sink()).await.is_err());
    assert!(exec.refresh_peer(&spec, "atlas", &moved, crate::stack::noop_sink()).await.is_err(), "the primary is no peer");
}
