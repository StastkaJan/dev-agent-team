use super::*;

#[tokio::test]
async fn a_probe_waits_for_a_siblings_connect_instead_of_failing() {
    let (_laptop, _worker, _d, r) = pair().await;
    let r = Arc::new(r);
    // A sibling run is mid-connect: it holds the connect turn, then publishes a connection.
    let turn = r.connecting.lock().await;
    let probe = tokio::spawn({
        let r = r.clone();
        async move { r.probe(Duration::from_secs(5)).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!probe.is_finished(), "the probe waits for the sibling's connect");
    let c = r.open().await.unwrap();
    *r.current.lock().unwrap() = Some(c);
    drop(turn);
    probe.await.unwrap().expect("a healthy worker the sibling reached answers the probe");
    // A connect that never ends still bounds the probe by its limit.
    r.drop_connection();
    let _turn = r.connecting.lock().await;
    let t = Instant::now();
    assert!(r.probe(Duration::from_millis(300)).await.is_err());
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn stream_lines_arrive_once_across_a_dropped_connection() {
    let (laptop, _worker, _d, r) = pair().await;
    let lines = lines(10);
    let spec = job(&lines, 100);
    let mut seen = vec![];
    let exec: &dyn Executor = &r;
    let mut on_line = |line: &str, _: &Signal| {
        seen.push(line.to_string());
        if seen.len() == 3 {
            r.drop_connection(); // the pipe dies mid-job
        }
    };
    let out = exec.agent_job(spec, "op-drop", &mut on_line, crate::stack::noop_sink()).await.unwrap();
    assert_eq!(seen, lines, "every line once, in order");
    let transcript = std::fs::read_to_string(laptop.path().join("data/jobs/job-1/stream.jsonl")).unwrap();
    assert_eq!(transcript, lines.iter().map(|l| format!("{l}\n")).collect::<String>());
    assert_eq!(out.output, Some(json!({"status": "done"})));
    let seq = laptop.path().join("data/workers/ops/op-drop.seq");
    assert!(seq.exists(), "the result stays until the caller acks it");
    exec.ack("op-drop").unwrap();
    assert!(!seq.exists());
}

#[tokio::test]
async fn a_restarted_daemon_is_a_typed_error() {
    let (_laptop, worker, d, r) = pair().await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let mut tx = Some(tx);
    let exec: &dyn Executor = &r;
    let mut on_line = |_: &str, _: &Signal| {
        if let Some(tx) = tx.take() {
            let _ = tx.send(());
        }
    };
    let job = exec.agent_job(fake_job(&["a"; 30], 200), "op-restart", &mut on_line, crate::stack::noop_sink());
    let root = worker.path().to_path_buf();
    let restart = async move {
        rx.await.unwrap();
        d.kill();
        daemon::spawn(&root, "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap()
    };
    let (out, _d2) = tokio::join!(job, restart);
    let e = out.unwrap_err();
    assert!(e.downcast_ref::<WorkerRestarted>().is_some(), "{e:#}");
    assert!(crate::worker::settled_err(&e), "a restart is a verdict: the op is gone");
}

#[tokio::test]
async fn a_version_mismatch_is_not_retried() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let _ = BufReader::new(r).lines().next_line().await;
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": 99, "worker": "old"}))).await.unwrap();
        }
    });
    let r = RemoteExecutor::new("old", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let exec: &dyn Executor = &r;
    let started = Instant::now();
    let e = exec.head(Path::new("/w")).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::VersionMismatch>().is_some(), "{e:#}");
    assert!(e.to_string().starts_with("update dat on old"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!crate::worker::settled_err(&e));
}

/// A worker still on protocol 4 would drop the peers unseen: its hello is refused, naming 6.
#[tokio::test]
async fn an_old_worker_is_refused_a_peered_run() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("old.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let _ = BufReader::new(r).lines().next_line().await;
            proto::write_msg(&mut w, &Msg::Ok(json!({"version": 4, "worker": "old"}))).await.unwrap();
        }
    });
    let r = RemoteExecutor::new("old", tmp.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast());
    let exec: &dyn Executor = &r;
    let spec = crate::executor::PeerWorktreeSpec { key: "K-1".into(), keep: vec![],
        peers: vec![crate::executor::PeerCheckout { repo: "pr".into(), sha: "a".repeat(40), branch: None, reset: false }] };
    let e = exec.prepare_peer_worktrees(&spec).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::VersionMismatch>().is_some(), "{e:#}");
    assert_eq!(e.to_string(), "update dat on old: it speaks protocol 4, this dat speaks 6");
}

#[tokio::test]
async fn an_unreachable_worker_is_lost_after_the_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let r = unreachable(tmp.path(), 300);
    let exec: &dyn Executor = &r;
    let e = exec.head(Path::new("/w")).await.unwrap_err();
    assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
    assert!(!crate::worker::settled_err(&e), "the op may still run: keep it");
}

#[tokio::test]
async fn waiting_callers_share_the_give_up_clock() {
    let tmp = tempfile::tempdir().unwrap();
    let r = unreachable(tmp.path(), 300);
    let exec: &dyn Executor = &r;
    let started = Instant::now();
    let (a, b, c) = tokio::join!(exec.head(Path::new("/w")), exec.head(Path::new("/w")), exec.head(Path::new("/w")));
    for e in [a, b, c] {
        let e = e.unwrap_err();
        assert!(e.downcast_ref::<WorkerLost>().is_some(), "{e:#}");
    }
    assert!(started.elapsed() < Duration::from_millis(700), "not one give_up per caller: {:?}", started.elapsed());
}

#[tokio::test]
async fn a_link_that_keeps_dropping_is_not_lost() {
    let (_laptop, _worker, _d, r) = pair().await;
    for _ in 0..40 {
        r.conn().await.unwrap(); // only `give_up` without any connection loses a worker
        r.drop_connection();
    }
    r.conn().await.unwrap();
}
