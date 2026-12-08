use super::*;

#[tokio::test]
async fn cancel_principal_cancels_only_that_principals_running_ops() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    // One job id per principal: `fake_job` always says "job-1", and a job id belongs to the
    // laptop that used it first (`claim_job`), so a shared id would fail the others at once.
    let long = |job: &str| serde_json::to_value(JobSpec { id: job.into(), ..fake_job(&["x"; 50], 100) }).unwrap();
    let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    for (c, id, job) in [(&mut a, "k1", "job-a"), (&mut b, "k2", "job-b"), (&mut ssh, "s1", "job-s")] {
        c.send(&start(id, "agent_job", long(job))).await;
        c.recv().await;
    }
    let mut admin = Client::admin(&conn, json!({"cancel_principal": key(1)})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"cancelled": 1}))));
    assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Cancelled));
    assert_eq!(d.daemon.ops.status("k2").unwrap(), Some(Status::Running));
    assert_eq!(d.daemon.ops.status("s1").unwrap(), Some(Status::Running));
    // The revoked principal's session was ended too: a start it still sends creates nothing.
    // `send` unwraps its write, and the daemon closed this socket: write without unwrapping.
    a.send_raw(format!("{}\n", proto::encode(&start("k1-late", "agent_job", long("job-a2")))).as_bytes()).await;
    assert_eq!(a.recv().await, None, "its session is closed");
    assert!(!tmp.path().join("data/worker/ops/k1-late").exists());
    admin.send(&Msg::Admin(json!({"cancel_principal": "laptop-a"}))).await;
    assert!(matches!(admin.recv().await, Some(Msg::Error(e)) if e.contains("key:")), "only key principals are cancelled this way");
}

#[tokio::test]
async fn cancel_principal_ends_a_session_between_its_via_and_its_hello() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::connect(&conn).await;
    a.send(&Msg::Via { principal: key(1), controller: "test-laptop".into() }).await;
    // The daemon registers the principal right before it waits for the hello.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !d.daemon.principals.lock().unwrap().values().any(|p| *p == key(1)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the daemon read the preamble within 5 s");
    let mut admin = Client::admin(&conn, json!({"cancel_principal": key(1)})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"cancelled": 0}))));
    let hello = Msg::hello("test");
    let job = serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap();
    a.send_raw(format!("{}\n{}\n", proto::encode(&hello), proto::encode(&start("late", "agent_job", job))).as_bytes()).await;
    assert_eq!(a.recv().await, None, "the session was ended before its hello");
    assert!(!tmp.path().join("data/worker/ops/late").exists(), "no op for the revoked key");
}

/// Lines a connector wrote before the key was removed may wait unread in the socket while
/// `cancel_principal` runs: the tombstone refuses their `via` once the daemon reads it.
#[tokio::test]
async fn cancel_principal_refuses_a_preamble_it_had_not_read_yet() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let hold = d.daemon.first_lines.write().await;
    let mut a = Client::connect(&conn).await;
    let via = Msg::Via { principal: key(1), controller: "test-laptop".into() };
    let hello = Msg::hello("test");
    let job = serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap();
    let lines = [via, hello, start("late", "agent_job", job)].iter().map(|m| format!("{}\n", proto::encode(m))).collect::<String>();
    a.send_raw(lines.as_bytes()).await;
    assert_eq!(d.daemon.cancel_principal(&key(1)), 0, "nothing of key 1 runs or is known yet");
    drop(hold);
    let e = refused(&mut a).await;
    assert!(e.starts_with("forbidden:") && e.contains("was just revoked"), "{e}");
    assert!(!tmp.path().join("data/worker/ops/late").exists(), "no op for the revoked key");
}

#[tokio::test]
async fn a_revoked_key_is_taken_again_after_the_tombstone_window() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    d.daemon.cancel_principal(&key(1));
    let mut c = Client::connect(&conn).await;
    c.send(&Msg::Via { principal: key(1), controller: "test-laptop".into() }).await;
    assert!(refused(&mut c).await.contains("was just revoked"));
    let mut other = Client::via(&conn, &key(2)).await;
    other.send(&Msg::Ping(1)).await;
    assert_eq!(other.recv().await, Some(Msg::Pong(1)), "only the revoked key is refused");
    tokio::time::sleep(REVOKED_FOR + Duration::from_millis(200)).await;
    let mut again = Client::via(&conn, &key(1)).await;
    again.send(&Msg::Ping(2)).await;
    assert_eq!(again.recv().await, Some(Msg::Pong(2)), "no deny list: the same key pairs again");
    assert!(d.daemon.revoked.lock().unwrap().is_empty(), "the expired entry was pruned when read");
}

#[tokio::test]
async fn a_drain_refuses_new_starts_with_updating_and_lifts_with_its_session() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::via(&conn, &key(1)).await;
    a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
    a.recv().await;
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))), "the request's own reply comes first");
    assert_eq!(admin.recv().await, Some(Msg::Drained(true)), "the needed mode sets its flag at once");
    assert_eq!(admin.recv().await, Some(Msg::Running(1)));
    let want = Msg::Started { id: "new1".into(), status: "error: updating: 0.1.0-alpha.7, waiting for 1 job".into(), seq: 0 };
    a.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert_eq!(a.recv().await, Some(want.clone()));
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert_eq!(ssh.recv().await, Some(want), "every session kind");
    assert!(!tmp.path().join("data/worker/ops/new1").exists(), "refused before the op exists: a retry with this id is safe");
    // The running op: a start of its own id is a dedupe, and it is followed to its end.
    a.send(&start("run1", "agent_job", Value::Null)).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    a.send(&Msg::Follow { id: "run1".into(), from_seq: 0 }).await;
    assert!(a.follow_to_end("run1").await.1.is_ok());
    assert_eq!(admin.recv().await, Some(Msg::Running(0)));
    // The drain lasts as long as the session that set it.
    drop(admin);
    let mut n = 0;
    loop {
        n += 1;
        ssh.send(&start(&format!("after{n}"), "git", json!({"wt": "/x", "op": "head"}))).await;
        match ssh.recv().await {
            Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
            Some(Msg::Started { status, .. }) => { assert!(!status.contains("updating:"), "{status}"); break }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn an_if_idle_drain_is_granted_the_moment_the_last_op_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::via(&conn, &key(1)).await;
    a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 100)).unwrap())).await;
    a.recv().await;
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7", "if_idle": true}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "waiting"}))), "accepted, not granted");
    assert_eq!(admin.recv().await, Some(Msg::Running(1)), "busy: no grant yet");
    a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "optional mode: normal until granted");
    // run2's start and end push counts too, and a watch may coalesce them: read to the grant.
    let mut seen = vec![];
    while seen.last() != Some(&Msg::Drained(true)) {
        seen.push(admin.recv().await.expect("the admin session stays open"));
    }
    assert_eq!(&seen[seen.len() - 2..], &[Msg::Running(0), Msg::Drained(true)], "{seen:?}");
    assert_eq!(d.daemon.ops.status("run1").unwrap(), Some(Status::Done), "granted only once run1 ended");
    a.send(&start("run3", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating: 0.1.0-alpha.7, waiting for 0 jobs")));
}

#[tokio::test]
async fn a_panicking_admin_session_leaves_no_drain_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
    while admin.recv().await != Some(Msg::Drained(true)) {}
    admin.send(&Msg::Admin(json!({"panic_for_test": true}))).await;
    let mut cleared = false;
    for _ in 0..100 {
        let gone = d.daemon.drain.lock().unwrap().held.is_none() && d.daemon.sessions.lock().unwrap().is_empty();
        if gone {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(cleared, "the drain and the session entry went with the panicked task");
    while let Some(m) = admin.recv().await {
        assert_eq!(m, Msg::Running(0), "only pushes, then the close");
    }
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    ssh.send(&start("after", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
}

/// An admin session's replies to its requests, in order, without the drain's pushes.
async fn admin_replies(c: &mut Client, n: usize) -> Vec<Msg> {
    let mut got = vec![];
    while got.len() < n {
        match c.recv().await.expect("the admin session stays open") {
            Msg::Running(_) | Msg::Drained(_) => {}
            m => got.push(m),
        }
    }
    got
}

#[tokio::test]
async fn every_admin_request_gets_one_reply_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::via(&conn, &key(1)).await;
    a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
    a.recv().await;
    // Pipelined on one session: an accepted if_idle drain is answered before the next reply.
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9", "if_idle": true}})).await;
    admin.send(&Msg::Admin(json!({"cancel_principal": key(9)}))).await;
    admin.send(&Msg::Admin(json!({"drain": {"to": "v9"}}))).await;
    admin.send(&Msg::Admin(json!({"bogus": 1}))).await;
    let got = admin_replies(&mut admin, 4).await;
    assert_eq!(got[0], Msg::Ok(json!({"drain": "waiting"})));
    assert_eq!(got[1], Msg::Ok(json!({"cancelled": 0})));
    assert!(matches!(&got[2], Msg::Error(e) if e.contains("this session already holds a drain")), "the double drain: {:?}", got[2]);
    assert!(matches!(&got[3], Msg::Error(e) if e.contains("unknown request")), "{:?}", got[3]);
}

#[tokio::test]
async fn a_drain_names_a_version_of_1_to_64_printable_characters() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut admin = Client::admin(&conn, json!({"drain": {"to": ""}})).await;
    for bad in ["x".repeat(65), "0.1\n0".into(), "a\u{7}b".into()] {
        admin.send(&Msg::Admin(json!({"drain": {"to": bad}}))).await;
    }
    for (i, m) in admin_replies(&mut admin, 4).await.into_iter().enumerate() {
        assert!(matches!(&m, Msg::Error(e) if e.contains("1 to 64 printable")), "#{i}: {m:?}");
    }
    assert!(d.daemon.drain.lock().unwrap().held.is_none() && d.daemon.drain.lock().unwrap().waiting.is_none());
    admin.send(&Msg::Admin(json!({"drain": {"to": "y".repeat(64)}}))).await;
    assert_eq!(admin_replies(&mut admin, 1).await, [Msg::Ok(json!({"drain": "held"}))], "64 is still fine");
}

#[tokio::test]
async fn an_if_idle_drain_whose_session_ends_before_the_grant_holds_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::via(&conn, &key(1)).await;
    a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 5], 100)).unwrap())).await;
    a.recv().await;
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9", "if_idle": true}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "waiting"}))));
    drop(admin);
    a.send(&Msg::Follow { id: "run1".into(), from_seq: 0 }).await;
    assert!(a.follow_to_end("run1").await.1.is_ok());
    // The ended session's watcher is gone: run1's end grants nothing.
    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let g = d.daemon.drain.lock().unwrap();
        assert!(g.held.is_none() && g.waiting.is_none());
    }
    a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "later starts are admitted");
}

#[tokio::test]
async fn an_over_long_admin_line_is_answered_and_lifts_the_drain() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut admin = Client::admin(&conn, json!({"drain": {"to": "v9"}})).await;
    while admin.recv().await != Some(Msg::Drained(true)) {}
    let mut huge = vec![b'x'; proto::LINE_MAX + 1];
    huge.push(b'\n');
    admin.send_raw(&huge).await;
    let mut too_long = false;
    while let Some(m) = admin.recv().await {
        match m {
            Msg::Running(_) => {}
            Msg::Error(e) if e.contains("longer than") => too_long = true,
            other => panic!("{other:?}"),
        }
    }
    assert!(too_long, "the error was written before the session closed");
    // The write side closes first; the session ends after a brief drain of the input.
    for _ in 0..150 {
        if d.daemon.drain.lock().unwrap().held.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(d.daemon.drain.lock().unwrap().held.is_none(), "the drain went with its session");
}

#[tokio::test]
async fn one_drain_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut first = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
    assert_eq!(first.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
    assert_eq!(first.recv().await, Some(Msg::Drained(true)));
    let mut second = Client::admin(&conn, json!({"drain": {"to": "y"}})).await;
    assert!(matches!(second.recv().await, Some(Msg::Error(e)) if e.contains("another admin session")));
}
