use super::*;

#[tokio::test]
async fn the_local_socket_serves_the_desktop_without_a_key() {
    use std::os::unix::fs::PermissionsExt;
    let t = TestHost::new();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100))
        .local_socket(&sock)
        .unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sock), 0o600);
    assert_eq!(mode(sock.parent().unwrap()), 0o700);
    tokio::spawn(s.run());
    let cl = Client::connect_local(&sock).await.unwrap();
    let mut events = cl.events();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
    assert_eq!(
        cl.call("settings", json!({})).await.unwrap_err(),
        "not allowed remotely"
    );
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    let (name, payload) = loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap();
        if e.1 == json!(1) {
            break e;
        }
    };
    assert_eq!((name.as_str(), payload), ("inbox-changed", json!(1)));
    assert!(
        store::devices(&remote_dir(&t.host.root))
            .unwrap()
            .is_empty(),
        "no device record for the desktop"
    );
}

#[tokio::test]
async fn a_second_bind_replaces_the_stale_socket() {
    let t = TestHost::new();
    let host = local_host(&t);
    let sock = remote_dir(&t.host.root).join("local.sock");
    let first = tokio::spawn(
        Server::bind(host.clone(), &[])
            .await
            .unwrap()
            .local_socket(&sock)
            .unwrap()
            .run(),
    );
    Client::connect_local(&sock).await.unwrap();
    first.abort();
    let _ = first.await;
    assert!(sock.exists(), "the stale socket is left behind");
    // The aborted server's listener goes when its tasks unwind, not at once on a busy runner.
    let t0 = std::time::Instant::now();
    while Client::connect_local(&sock).await.is_ok() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "the aborted server still accepts");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::spawn(
        Server::bind(host, &[])
            .await
            .unwrap()
            .local_socket(&sock)
            .unwrap()
            .run(),
    );
    let cl = Client::connect_local(&sock).await.unwrap();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_socket_another_server_answers_on_is_left_alone() {
    let t = TestHost::new();
    let host = local_host(&t);
    let sock = remote_dir(&t.host.root).join("local.sock");
    tokio::spawn(
        Server::bind(host.clone(), &[])
            .await
            .unwrap()
            .local_socket(&sock)
            .unwrap()
            .run(),
    );
    let err = Server::bind(host, &[])
        .await
        .unwrap()
        .local_socket(&sock)
        .err()
        .unwrap();
    assert_eq!(
        format!("{err:#}"),
        format!("another dat remote serve is running on {}", sock.display())
    );
    let cl = Client::connect_local(&sock).await.unwrap();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_local_client_that_stops_reading_is_dropped_within_the_write_timeout() {
    use dat_remote::frames::{FrameIo, Plain};
    let t = TestHost::new();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .write_timeout(Duration::from_millis(300))
        .local_socket(&sock)
        .unwrap();
    tokio::spawn(s.run());
    let cache = t
        .host
        .root
        .join("data/cache")
        .join(t.host.active_profile())
        .join("tickets.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, json!({"x": "y".repeat(1 << 20)}).to_string()).unwrap();
    let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let mut s = Plain::new(dat_remote::local::UnixLink::new(stream));
    // 32 MiB of answers this client never reads.
    for id in 0..32 {
        s.send(&Frame::Json(
            json!({"id": id, "call": "cached", "args": {"name": "tickets"}}),
        ))
        .await
        .unwrap();
    }
    logged(
        &t,
        "closed local: peer stopped reading",
        Duration::from_secs(3),
    )
    .await;
    drop(s);
}

#[tokio::test]
async fn the_33rd_concurrent_call_is_busy_and_reading_goes_on() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    t.fake_dat("sleep 2; echo '[]'");
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let mut s = raw(&addr, &phone, &key).await;
    for id in 1..=33 {
        s.send(&Frame::Json(json!({"id": id, "call": "packages"})))
            .await
            .unwrap();
    }
    let first = tokio::time::timeout(Duration::from_secs(1), s.recv())
        .await
        .expect("busy is immediate")
        .unwrap();
    assert_eq!(first, Some(Frame::Json(json!({"id": 33, "err": "busy"}))));
    let mut ok = 0;
    while ok < 32 {
        match tokio::time::timeout(Duration::from_secs(10), s.recv())
            .await
            .unwrap()
            .unwrap()
        {
            Some(Frame::Json(v)) if v.get("ok").is_some() => ok += 1,
            Some(Frame::Json(v)) if v.get("event").is_some() => {}
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn a_malformed_message_with_an_id_is_answered() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let mut s = raw(&addr, &phone, &key).await;
    s.send(&Frame::Json(json!({"id": 9, "call": 5})))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), s.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reply,
        Some(Frame::Json(json!({"id": 9, "err": "bad message"})))
    );
}
