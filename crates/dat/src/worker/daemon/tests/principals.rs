use super::*;

#[tokio::test]
async fn a_preamble_is_taken_only_first_and_only_on_connector_sock() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let (ssh, conn) = (socket_path(tmp.path()), connector_socket_path(tmp.path()));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&conn).unwrap().permissions().mode() & 0o777, 0o600);
    let mut c = Client::via(&conn, &key(1)).await;
    c.send(&Msg::Ping(1)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(1)), "via, then hello: a paired session");
    for first in [Msg::Via { principal: key(1), controller: "x".into() }, Msg::Admin(json!({"cancel_principal": key(1)}))] {
        let mut s = Client::connect(&ssh).await;
        s.send(&first).await;
        assert!(refused(&mut s).await.starts_with("forbidden:"), "{first:?} on daemon.sock");
    }
    for second in [Msg::Via { principal: key(2), controller: "y".into() }, Msg::Admin(json!({})),
                   Msg::Pipe { id: "t".into(), git_protocol: String::new() }] {
        let mut c = Client::connect(&conn).await;
        c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
        c.send(&second).await;
        assert!(refused(&mut c).await.contains("expected hello"), "{second:?} after a preamble");
    }
    let mut c = Client::connect(&conn).await;
    c.send(&Msg::hello("t")).await;
    assert!(refused(&mut c).await.contains("via or admin"), "no bare hello on connector.sock");
    let mut c = Client::connect(&conn).await;
    c.send(&Msg::Via { principal: "key:short".into(), controller: "x".into() }).await;
    assert!(refused(&mut c).await.starts_with("forbidden:"), "a malformed principal");
}

#[tokio::test]
async fn an_ssh_hello_cannot_name_a_paired_principal() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut s = Client::connect(&socket_path(tmp.path())).await;
    s.send(&Msg::hello(key(1))).await;
    assert!(refused(&mut s).await.starts_with("forbidden:"));
    // A laptop whose hostname is `key` is an ordinary SSH client.
    let mut ok = Client::hello_as(&socket_path(tmp.path()), "key:/home/alice/dat").await;
    ok.send(&Msg::Ping(2)).await;
    assert_eq!(ok.recv().await, Some(Msg::Pong(2)));
}

#[tokio::test]
async fn a_paired_session_is_its_principal_whatever_its_hello_says() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::via_as(&connector_socket_path(tmp.path()), &key(1), "laptop-a:/home/a/dat").await;
    c.run("g1", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await.unwrap();
    assert_eq!(std::fs::read_to_string(tmp.path().join("data/worker/owners/K-A")).unwrap(), key(1));
}

#[tokio::test]
async fn a_preamble_without_hello_is_dropped_like_any_silent_session() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::connect(&connector_socket_path(tmp.path())).await;
    c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
    assert_eq!(c.recv().await, None, "closed after HELLO_TIMEOUT (1 s in tests)");
}

#[tokio::test]
async fn a_preamble_after_hello_changes_no_principal() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let ssh = Client::hello_as(&socket_path(tmp.path()), "laptop-a:/a").await;
    let paired = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    for (mut c, wt, principal) in [(ssh, "K-S", "laptop-a:/a".to_string()), (paired, "K-P", key(1))] {
        for late in [Msg::Via { principal: key(2), controller: "y".into() }, Msg::Admin(json!({"cancel_principal": key(1)}))] {
            c.send(&late).await;
            assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("unexpected message")), "{late:?} after hello");
        }
        c.run(&format!("g-{wt}"), "gate", gate_args(tmp.path(), wt, wt, "vcs: local")).await.unwrap();
        let owner = std::fs::read_to_string(tmp.path().join("data/worker/owners").join(wt)).unwrap();
        assert_eq!(owner, principal, "the session is still who its first lines said");
    }
}

#[test]
fn op_access_follows_the_table() {
    let (a, b) = (key(1), key(2));
    assert!(op_access(None, "laptop-a:/a", false), "ssh vs ssh: anyone, as before v4");
    assert!(op_access(Some(&a), &a, true), "key vs key: the same key");
    assert!(!op_access(Some(&a), &b, true), "key vs key: another key");
    assert!(!op_access(Some(&a), "laptop-a:/a", false), "a key's op vs an ssh session");
    assert!(!op_access(None, &a, true), "an ssh op vs a key session");
}

#[tokio::test]
async fn a_paired_principal_owns_its_ops_and_nobody_else_steers_them() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
    let mut ssh = Client::hello(&socket_path(tmp.path())).await;
    let job = serde_json::to_value(fake_job(&["x"; 40], 100)).unwrap();
    a.send(&start("k1", "agent_job", job.clone())).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    assert_eq!(d.daemon.ops.meta("k1").unwrap().owner.as_deref(), Some(key(1).as_str()));
    for (who, c) in [("another key", &mut b), ("an ssh session", &mut ssh)] {
        c.send(&start("k1", "agent_job", job.clone())).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: forbidden:")), "{who}: start");
        c.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
        assert!(matches!(c.recv().await, Some(Msg::Result { id, err: Some(e), .. }) if id == "k1" && e.starts_with("forbidden:")), "{who}: follow");
        c.send(&Msg::Cancel { id: "k1".into() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("forbidden:")), "{who}: cancel");
        let e = c.run(&format!("bg-{}", who.len()), "blob_get", json!({"op": "k1"})).await.unwrap_err();
        assert!(e.starts_with("forbidden:"), "{who}: blob_get: {e}");
    }
    assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Running), "nobody else cancelled it");
    a.send(&Msg::Cancel { id: "k1".into() }).await;
    a.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
    assert_eq!(a.follow_to_end("k1").await.1, Err("cancelled".into()), "its owner still can");
}

/// The owner check runs on the op `follow` streams, once it exists: an op created after
/// the follow was asked for can't slip past it (review M4).
#[tokio::test]
async fn follow_checks_the_owner_of_the_op_it_streams() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut a = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    a.send(&start("k1", "agent_job", serde_json::to_value(fake_job(&["x"; 5], 50)).unwrap())).await;
    a.recv().await;
    for (who, client, paired) in [("another key", key(2), true), ("an ssh session", "laptop-a:/a".to_string(), false)] {
        let (tx, mut rx) = mpsc::channel(OUT_CAP);
        d.daemon.clone().follow("k1".into(), 0, tx, &client, paired).await;
        let got = rx.recv().await;
        assert!(matches!(&got, Some(Msg::Result { id, ok: None, err: Some(e) }) if id == "k1" && e.starts_with("forbidden:")), "{who}: {got:?}");
        assert_eq!(rx.recv().await, None, "{who}: nothing streamed");
    }
    let (tx, mut rx) = mpsc::channel(OUT_CAP);
    d.daemon.clone().follow("k1".into(), 0, tx, &key(1), true).await;
    assert!(matches!(rx.recv().await, Some(Msg::Event { .. })), "its owner follows it");
}

/// Spec §5.3's rows the other way round: an SSH session's op, and a `key:` session.
#[tokio::test]
async fn a_paired_principal_cannot_steer_an_ssh_op() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut ssh = Client::hello_as(&socket_path(tmp.path()), "laptop-a:/a").await;
    let mut k = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    let job = serde_json::to_value(fake_job(&["x"; 40], 100)).unwrap();
    ssh.send(&start("s1", "agent_job", job.clone())).await;
    assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    assert_eq!(d.daemon.ops.meta("s1").unwrap().owner, None, "an SSH op has no owner, as in v2");
    k.send(&start("s1", "agent_job", job)).await;
    assert!(matches!(k.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: forbidden:")), "start");
    k.send(&Msg::Cancel { id: "s1".into() }).await;
    assert!(matches!(k.recv().await, Some(Msg::Error(e)) if e.contains("forbidden:")), "cancel");
    let e = k.run("bg1", "blob_get", json!({"op": "s1"})).await.unwrap_err();
    assert!(e.starts_with("forbidden:"), "blob_get: {e}");
    assert_eq!(d.daemon.ops.status("s1").unwrap(), Some(Status::Running), "the key cancelled nothing");
    ssh.send(&Msg::Cancel { id: "s1".into() }).await;
    ssh.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
    assert_eq!(ssh.follow_to_end("s1").await.1, Err("cancelled".into()), "its SSH laptop still can");
}

#[tokio::test]
async fn a_paired_blob_belongs_to_its_key() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut a = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    let r = crate::worker::proto::BlobRef::of("blobk", b"abc");
    a.send(&start("p1", "blob_put", serde_json::to_value(&r).unwrap())).await;
    files_asked_for(&mut a, "p1", "blob").await;
    a.send(&Msg::chunk("p1", 0, b"abc")).await;
    a.send(&Msg::chunk_eof("p1", 1)).await;
    assert!(a.follow_to_end("p1").await.1.is_ok());
    let meta: Value = serde_json::from_str(&std::fs::read_to_string(crate::worker::blobs::dir(tmp.path()).join("blobk.meta")).unwrap()).unwrap();
    assert_eq!(meta["owner"], json!(key(1)), "the key, not the hello's client");
}

#[tokio::test]
async fn status_counts_a_paired_principals_own_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let mut a = Client::via(&conn, &key(1)).await;
    let job = serde_json::to_value(JobSpec { id: "job-a".into(), ..fake_job(&["x"; 40], 100) }).unwrap();
    a.send(&start("k1", "agent_job", job)).await;
    assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
    let b = Client::via(&conn, &key(2)).await;
    // Same hello.client as key 1's session: only the principal counts.
    let ssh = Client::hello_as(&socket_path(tmp.path()), "test").await;
    for (who, mut c, mine) in [("its own key", a, 1), ("another key", b, 0), ("an ssh session", ssh, 0)] {
        c.send(&Msg::Status(json!({"id": 1}))).await;
        let v = loop {
            match c.recv().await {
                Some(Msg::Capacity(v)) => break v,
                Some(_) => continue,
                None => panic!("closed"),
            }
        };
        assert_eq!((v["jobs"]["running"].as_u64(), v["jobs"]["mine"].as_u64()), (Some(1), Some(mine)), "{who}: {v}");
    }
}

#[tokio::test]
async fn ssh_sessions_keep_todays_rules_between_each_other() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a:/a").await, Client::hello_as(&sock, "laptop-b:/b").await);
    let job = serde_json::to_value(fake_job(&["x"; 5], 0)).unwrap();
    a.send(&start("s1", "agent_job", job.clone())).await;
    a.recv().await;
    b.send(&start("s1", "agent_job", job)).await;
    assert!(matches!(b.recv().await, Some(Msg::Started { status, .. }) if !status.starts_with("error")), "deduplicated across ssh sessions");
    b.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
    assert!(b.follow_to_end("s1").await.1.is_ok(), "followed from another ssh session");
}

#[tokio::test]
async fn records_written_before_v3_still_match_their_ssh_laptop() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // What a v2 daemon left: a finished op without `owner`, a box and a job owned by a raw hello.client.
    let laptop = "laptop-a:/home/a/dat";
    let op = root.join("data/worker/ops/old1");
    std::fs::create_dir_all(&op).unwrap();
    std::fs::write(op.join("meta.json"), r#"{"op":"git","created":1,"job":null,"proxy_key":null}"#).unwrap();
    std::fs::write(op.join("events.jsonl"), "").unwrap();
    std::fs::write(op.join("result"), r#"{"ok":"f00d"}"#).unwrap();
    std::fs::write(op.join("status"), "done").unwrap();
    std::fs::create_dir_all(root.join("data/worker/owners")).unwrap();
    std::fs::write(root.join("data/worker/owners/K-1"), laptop).unwrap();
    std::fs::create_dir_all(root.join("data/worktrees/K-1")).unwrap();
    std::fs::create_dir_all(root.join("data/jobs/job-1")).unwrap();
    std::fs::write(root.join("data/jobs/job-1/.owner"), laptop).unwrap();
    let _d = up(root).await;
    let mut ssh = Client::hello_as(&socket_path(root), laptop).await;
    ssh.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
    assert_eq!(ssh.follow_to_end("old1").await.1, Ok(json!("f00d")));
    ssh.run("g1", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap();
    ssh.run("j1", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap();
    // A paired principal can't follow, reuse or take over any of it.
    let mut k = Client::via(&connector_socket_path(root), &key(1)).await;
    k.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
    assert!(matches!(k.recv().await, Some(Msg::Result { err: Some(e), .. }) if e.starts_with("forbidden:")));
    assert!(k.run("g2", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap_err().contains("belongs to another laptop"));
    assert!(k.run("j2", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap_err().contains("belongs to another laptop"));
}

/// Spec §5.3's `chunk` row: a tunnel takes chunks only from its op's session, and so only
/// from that op's principal (decision 6).
#[tokio::test]
async fn another_principal_cannot_feed_a_paired_tunnel() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let conn = connector_socket_path(tmp.path());
    let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
    let r = crate::worker::proto::BlobRef::of("blobk", b"abc");
    a.send(&start("p1", "blob_put", serde_json::to_value(&r).unwrap())).await;
    files_asked_for(&mut a, "p1", "blob").await;
    b.send(&Msg::chunk("p1", 0, b"xyz")).await;
    assert!(matches!(b.recv().await, Some(Msg::Chunk { eof: true, .. })), "not b's tunnel: told to stop");
    a.send(&Msg::chunk("p1", 0, b"abc")).await;
    a.send(&Msg::chunk_eof("p1", 1)).await;
    assert!(a.follow_to_end("p1").await.1.is_ok(), "a's own bytes went through, b's never did");
}
