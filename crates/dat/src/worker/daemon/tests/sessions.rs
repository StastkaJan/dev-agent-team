use super::*;

#[tokio::test]
async fn handshake_and_ping() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::connect(&socket_path(tmp.path())).await;
    c.send(&Msg::hello("t")).await;
    let Some(Msg::Ok(reply)) = c.recv().await else { panic!("no hello reply") };
    assert_eq!((&reply["version"], &reply["worker"], &reply["release"]),
        (&json!(proto::VERSION), &json!("test-worker"), &json!(crate::worker::link::release())), "{reply}");
    c.send(&Msg::Ping(3)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(3)));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(socket_path(tmp.path())).unwrap().permissions().mode() & 0o777, 0o600);
}

/// SSH-only workers are unchanged by v4: a connector.sock that can't bind costs paired use only.
#[tokio::test]
async fn a_connector_sock_that_cannot_bind_leaves_daemon_sock_serving() {
    let tmp = tempfile::tempdir().unwrap();
    // The MCP forwarder's fwd.sock (which the daemon needs) just fits the 107 bytes of
    // `sun_path`, daemon.sock is 1 byte shorter; connector.sock is 2 bytes longer.
    let root_len = 107 - "/data/worker/mcp/fwd.sock".len();
    let base = tmp.path().as_os_str().len();
    assert!(base + 2 <= root_len, "the temp dir's path is too long for this test");
    let root = tmp.path().join("r".repeat(root_len - base - 1));
    assert_eq!(crate::worker::mcp_fwd::socket_path(&root).as_os_str().len(), 107);
    assert_eq!(socket_path(&root).as_os_str().len(), 106);
    assert!(connector_socket_path(&root).as_os_str().len() > 107);
    let _d = up(&root).await;
    let mut c = Client::hello(&socket_path(&root)).await;
    c.send(&Msg::Ping(1)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(1)));
    assert!(!connector_socket_path(&root).exists(), "nothing half set up");
}

#[tokio::test]
async fn another_version_gets_this_version_and_a_closed_connection() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::connect(&socket_path(tmp.path())).await;
    c.send(&Msg::Hello { protocol: proto::Range::exact(99), caps: vec![], client: "t".into() }).await;
    let want = json!({"version": proto::VERSION, "protocol": proto::SUPPORTED, "caps": [], "worker": "test-worker", "release": crate::worker::link::release()});
    assert_eq!(c.recv().await, Some(Msg::Ok(want)));
    assert_eq!(c.recv().await, None);
}

/// ADR 0017, the daemon's half: a laptop whose range reaches into ours is served at the
/// highest common version (here a laptop at N+1 that still speaks N); one past it is
/// answered and closed.
#[tokio::test]
async fn a_laptop_range_that_overlaps_is_served_at_the_common_version() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let newer = proto::Range { min: proto::VERSION, max: proto::VERSION + 1 };
    let mut c = Client::connect(&socket_path(tmp.path())).await;
    c.send(&Msg::Hello { protocol: newer, caps: vec!["later".into()], client: "t".into() }).await;
    let reply = c.recv().await.unwrap();
    assert_eq!(proto::check_hello_reply("w", &reply).unwrap().version, proto::VERSION);
    assert!(matches!(&reply, Msg::Ok(v) if v["version"] == proto::VERSION));
    c.send(&Msg::Ping(1)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(1)));
    let mut c = Client::connect(&socket_path(tmp.path())).await;
    c.send(&Msg::Hello { protocol: proto::Range { min: proto::VERSION + 1, max: proto::VERSION + 2 }, caps: vec![], client: "t".into() }).await;
    assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
    assert_eq!(c.recv().await, None);
}

#[tokio::test]
async fn start_is_idempotent_and_follow_resumes_from_a_seq() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let args = serde_json::to_value(fake_job(&["l0", "l1", "l2", "l3", "l4"], 0)).unwrap();
    c.send(&start("a1", "agent_job", args.clone())).await;
    assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running" || status == "done"));
    c.send(&Msg::Follow { id: "a1".into(), from_seq: 0 }).await;
    let (events, result) = c.follow_to_end("a1").await;
    assert_eq!(events, (0..5).map(|i| (i, json!({"line": format!("l{i}")}))).collect::<Vec<_>>());
    assert_eq!(result.unwrap()["output"], json!({"status": "done"}));
    c.send(&start("a1", "agent_job", args)).await;
    assert_eq!(c.recv().await, Some(Msg::Started { id: "a1".into(), status: "done".into(), seq: 5 }));
    c.send(&Msg::Follow { id: "a1".into(), from_seq: 3 }).await;
    let (events, _) = c.follow_to_end("a1").await;
    assert_eq!(events.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [3, 4]);
}

#[tokio::test]
async fn a_detached_prepare_takes_only_a_commit_id() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let ok = c.run("d1", "prepare_worktree", json!({"key": "calc-pr1", "repo_name": "calc", "branch": "", "start": "a".repeat(40), "detached": true})).await;
    assert!(ok.is_ok(), "{ok:?}");
    let e = c.run("d2", "prepare_worktree", json!({"key": "calc-pr2", "repo_name": "calc", "branch": "", "start": "main", "detached": true})).await.unwrap_err();
    assert!(e.contains("commit id"), "{e}");
    let e = c.run("d3", "prepare_worktree", json!({"key": "calc-pr3", "repo_name": "calc", "branch": "x", "start": "a".repeat(40), "detached": true})).await.unwrap_err();
    assert!(e.contains("detached"), "{e}");
}

#[tokio::test]
async fn cancel_stops_a_running_op() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("a2", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 200)).unwrap())).await;
    c.recv().await;
    c.send(&Msg::Cancel { id: "a2".into() }).await;
    c.send(&Msg::Follow { id: "a2".into(), from_seq: 0 }).await;
    let (_, result) = c.follow_to_end("a2").await;
    assert_eq!(result, Err("cancelled".into()));
    assert_eq!(d.daemon.ops.status("a2").unwrap(), Some(Status::Cancelled));
}

#[tokio::test]
async fn an_over_long_line_ends_only_its_own_session() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut other = Client::hello(&sock).await;
    let mut c = Client::hello(&sock).await;
    let mut huge = vec![b'x'; proto::LINE_MAX + 1];
    huge.push(b'\n');
    c.send_raw(&huge).await;
    assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("longer than")));
    assert_eq!(c.recv().await, None, "the session is closed");
    // A hello that is too long: refused before any session starts.
    let mut h = Client::connect(&sock).await;
    h.send_raw(&huge).await;
    assert!(matches!(h.recv().await, Some(Msg::Error(e)) if e.contains("longer than")));
    assert_eq!(h.recv().await, None);
    // The daemon and its other sessions carry on.
    other.send(&Msg::Ping(1)).await;
    assert_eq!(other.recv().await, Some(Msg::Pong(1)));
    let mut c = Client::hello(&sock).await;
    c.send(&Msg::Ping(2)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(2)));
}

#[tokio::test]
async fn a_panicking_op_fails_without_its_panic_message() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut job = fake_job(&[], 0);
    job.input["panic_with_token"] = json!(true);
    let e = c.run("p1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err();
    assert!(e.contains("panicked") && !e.contains("sekrit-token"), "{e}");
    assert_eq!(d.daemon.ops.status("p1").unwrap(), Some(Status::Failed));
    assert!(!d.daemon.live.lock().unwrap().contains_key("p1"), "no longer live");
    c.run("p2", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap();
}

#[tokio::test]
async fn a_connection_without_hello_is_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::connect(&socket_path(tmp.path())).await;
    let t = std::time::Instant::now();
    assert_eq!(c.recv().await, None);
    assert!(t.elapsed() >= HELLO_TIMEOUT);
}

#[tokio::test]
async fn tunnels_take_chunks_from_their_own_session_only_and_die_with_it() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut a = Client::hello_as(&sock, "laptop-a").await;
    let mut b = Client::hello_as(&sock, "laptop-b").await;
    let sa = 1u64; // sessions are numbered in connection order: `a` is the first
    let (tx, mut rx) = mpsc::channel(4);
    d.daemon.tunnels.lock().unwrap().insert("t1".into(), Tunnel { to_local: tx, from_local: None, owner: Some(sa), op_session: sa, seq_in: SeqGate::new(0), op: "op".into(), budget: None });
    b.send(&Msg::chunk("t1", 0, b"evil")).await;
    assert_eq!(b.recv().await, Some(Msg::chunk_eof("t1", 0)), "another session's tunnel is unknown to it");
    assert!(rx.try_recv().is_err());
    a.send(&Msg::chunk("t1", 0, b"ok")).await;
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap(), Some(Some(b"ok".to_vec())));
    // A bad chunk fails the tunnel, not the session.
    a.send(&Msg::Chunk { id: "t1".into(), seq: 1, b64: "!!".into(), eof: false }).await;
    a.send(&Msg::Ping(1)).await;
    assert_eq!(a.recv().await, Some(Msg::Pong(1)));
    assert!(!d.daemon.tunnels.lock().unwrap().contains_key("t1"));
    // Pipe ids are good once, and only while their session lives.
    let (tx, _rx) = mpsc::channel(4);
    d.daemon.tunnels.lock().unwrap().insert("t2".into(), Tunnel { to_local: tx, from_local: None, owner: None, op_session: sa, seq_in: SeqGate::new(0), op: "op".into(), budget: None });
    d.daemon.pipes.lock().unwrap().insert("t3".into(), ("op".into(), sa));
    drop(a);
    for _ in 0..100 {
        if d.daemon.tunnels.lock().unwrap().is_empty() && d.daemon.pipes.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(d.daemon.tunnels.lock().unwrap().is_empty(), "the tunnel died with its session");
    assert!(d.daemon.pipes.lock().unwrap().is_empty(), "and so did its pending pipe");
    let mut pipe = Client::connect(&sock).await;
    pipe.send(&Msg::Pipe { id: "t3".into(), git_protocol: String::new() }).await;
    assert_eq!(pipe.recv().await, None, "an unknown pipe is hung up on");
}

#[tokio::test]
async fn a_stalled_tunnel_fails_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let sid = 1u64;
    // The tunnel's op: an agent job that runs a while.
    c.send(&start("j1", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap())).await;
    assert!(matches!(c.recv().await, Some(Msg::Started { .. })));
    let (tx, _never_read) = mpsc::channel(1);
    let (ok_tx, mut ok_rx) = mpsc::channel(4);
    let tunnel = |to_local| Tunnel { to_local, from_local: None, owner: Some(sid), op_session: sid, seq_in: SeqGate::new(0), op: "j1".into(), budget: None };
    d.daemon.tunnels.lock().unwrap().insert("stuck".into(), tunnel(tx));
    d.daemon.tunnels.lock().unwrap().insert("fine".into(), tunnel(ok_tx));
    let started = std::time::Instant::now();
    for seq in 0..3 {
        c.send(&Msg::chunk("stuck", seq, b"data")).await;
    }
    c.send(&Msg::chunk("fine", 0, b"hi")).await;
    c.send(&Msg::Ping(7)).await;
    loop {
        match c.recv().await {
            Some(Msg::Pong(7)) => break,
            Some(Msg::Chunk { id, eof: true, .. }) => assert_eq!(id, "stuck", "a later chunk finds the stuck tunnel gone"),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(started.elapsed() < TUNNEL_STALL * 4, "the session goes on after one bounded wait: {:?}", started.elapsed());
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), ok_rx.recv()).await.unwrap(), Some(Some(b"hi".to_vec())), "the other tunnel works");
    assert!(!d.daemon.tunnels.lock().unwrap().contains_key("stuck"));
    assert!(d.daemon.tunnels.lock().unwrap().contains_key("fine"));
    assert_eq!(c.run("r1", "reap", json!({"keep": []})).await.unwrap()["removed"], json!([]), "and other ops too");
    let events = d.daemon.ops.reader("j1").unwrap().read_new().unwrap();
    assert!(events.iter().any(|(_, e)| e["tunnel_error"]["id"] == "stuck"), "the tunnel's op hears why: {events:?}");
}

#[tokio::test]
async fn follows_per_connection_are_capped() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("f1", "agent_job", serde_json::to_value(fake_job(&["x"; 50], 200)).unwrap())).await;
    c.recv().await;
    for _ in 0..=MAX_FOLLOWS {
        c.send(&Msg::Follow { id: "f1".into(), from_seq: 0 }).await;
    }
    loop {
        match c.recv().await {
            Some(Msg::Result { id, err: Some(e), .. }) => {
                assert_eq!(id, "f1");
                assert!(e.starts_with("follow refused") && e.contains("follows"), "{e}");
                break;
            }
            Some(_) => {}
            None => panic!("closed"),
        }
    }
    c.send(&Msg::Cancel { id: "f1".into() }).await;
    c.send(&Msg::Ping(9)).await;
    loop {
        if c.recv().await == Some(Msg::Pong(9)) {
            break;
        }
    }
}
