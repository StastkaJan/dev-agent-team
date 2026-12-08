use super::*;

#[tokio::test]
async fn a_paired_phone_calls_the_host_and_hears_the_inbox() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    assert!(
        Client::connect(&addr, &phone, &key).await.is_err(),
        "unpaired phones are refused"
    );
    let c = code(&t, &addr, &key);
    let paired = pair(&c, &phone, "pixel").await.unwrap();
    assert_eq!(
        (paired.host_name, paired.device_name.as_str()),
        (dat_remote::server::host_name(), "pixel")
    );
    assert!(
        pair(&c, &Keypair::generate(), "again").await.is_err(),
        "a code works once"
    );
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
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
    assert_eq!(
        cl.call("answer", json!({"id": "q1", "text": "go"}))
            .await
            .unwrap(),
        json!(null)
    );
    let dev = &store::devices(&remote_dir(&t.host.root)).unwrap()[0];
    assert_eq!(dev.name, "pixel");
    assert!(dev.last_seen.is_some());
}

#[tokio::test]
async fn revoking_a_phone_cuts_it_off() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    tokio::time::timeout(Duration::from_secs(5), cl.closed())
        .await
        .expect("closed after revoke");
    assert_eq!(
        cl.call("inbox", json!({})).await.unwrap_err(),
        "disconnected"
    );
    assert!(Client::connect(&addr, &phone, &key).await.is_err());
}

#[tokio::test]
async fn an_expired_code_and_a_wrong_path_are_refused() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let c = store::open_pairing(
        &remote_dir(&t.host.root),
        &addr,
        &key,
        dat_api::now() - 1000,
        store::PAIRING_TTL,
    )
    .unwrap();
    assert!(pair(&c, &Keypair::generate(), "late").await.is_err());
    let r = tokio_tungstenite::connect_async(format!("ws://{addr}/v2")).await;
    assert!(r.is_err());
    let Err(tokio_tungstenite::tungstenite::Error::Http(resp)) = r else {
        panic!("not an HTTP refusal")
    };
    assert_eq!(resp.status(), 426);
    assert_eq!(
        resp.headers().get("upgrade").map(|v| v.as_bytes()),
        Some(b"websocket".as_slice())
    );
    assert_eq!(resp.body().as_deref(), Some(b"update the app".as_slice()));
}

#[tokio::test]
async fn stopping_the_server_drops_its_connections() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap();
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    let run = tokio::spawn(s.run());
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    run.abort();
    tokio::time::timeout(Duration::from_secs(5), cl.closed())
        .await
        .expect("closed when the server stops");
    assert_eq!(
        cl.call("inbox", json!({})).await.unwrap_err(),
        "disconnected"
    );
}

#[tokio::test]
async fn a_phone_that_stops_reading_is_dropped_within_the_write_timeout() {
    let t = TestHost::new();
    // Revocation is only noticed by the 5 s device poll, so only the write timeout can close it in time.
    let (addr, key) = start_with(&t, |s| {
        s.poll_every(Duration::from_secs(5))
            .write_timeout(Duration::from_millis(300))
    })
    .await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cache = t
        .host
        .root
        .join("data/cache")
        .join(t.host.active_profile())
        .join("tickets.json");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, json!({"x": "y".repeat(1 << 20)}).to_string()).unwrap();
    let mut s = raw(&addr, &phone, &key).await;
    // 32 MiB of answers this phone never reads.
    for id in 0..32 {
        s.send(&Frame::Json(
            json!({"id": id, "call": "cached", "args": {"name": "tickets"}}),
        ))
        .await
        .unwrap();
    }
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    let fp = noise::fingerprint(&phone.public);
    logged(
        &t,
        &format!("closed {fp}: peer stopped reading"),
        Duration::from_secs(3),
    )
    .await;
    drop(s);
}

#[tokio::test]
async fn a_silent_phone_is_closed_but_a_live_one_stays() {
    let t = TestHost::new();
    let (addr, key) = start_with(&t, |s| {
        s.keepalive(Duration::from_millis(100), Duration::from_millis(500))
    })
    .await;
    let (live, silent) = (Keypair::generate(), Keypair::generate());
    pair(&code(&t, &addr, &key), &live, "live").await.unwrap();
    pair(&code(&t, &addr, &key), &silent, "silent")
        .await
        .unwrap();
    let cl = Client::connect(&addr, &live, &key).await.unwrap();
    let s = raw(&addr, &silent, &key).await;
    logged(
        &t,
        &format!("closed {}: idle", noise::fingerprint(&silent.public)),
        Duration::from_secs(3),
    )
    .await;
    // The live phone has been connected longer than the idle limit; its pongs kept it open.
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
    drop(s);
}

#[tokio::test]
async fn two_handshakes_on_one_code_pair_one_device() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let c = code(&t, &addr, &key);
    let (a, b) = (Keypair::generate(), Keypair::generate());
    let (sa, sb) = tokio::join!(
        async {
            noise::connect_pair(ws::dial(&addr).await.unwrap(), &a, &c)
                .await
                .unwrap()
        },
        async {
            noise::connect_pair(ws::dial(&addr).await.unwrap(), &b, &c)
                .await
                .unwrap()
        },
    );
    async fn finish(mut s: Secure<WsLink<MaybeTlsStream<TcpStream>>>, name: &str) -> bool {
        let req = Msg::Pair {
            pair: PairRequest {
                device_name: name.into(),
            },
        };
        s.send(&Frame::Json(serde_json::to_value(req).unwrap()))
            .await
            .unwrap();
        match s.recv().await {
            Ok(Some(Frame::Json(v))) => matches!(serde_json::from_value(v), Ok(Msg::Paired { .. })),
            _ => false,
        }
    }
    let (ra, rb) = tokio::join!(finish(sa, "a"), finish(sb, "b"));
    assert!(ra ^ rb, "exactly one pairs: {ra} {rb}");
    assert_eq!(store::devices(&remote_dir(&t.host.root)).unwrap().len(), 1);
}

#[tokio::test]
async fn remote_comes_back_after_the_host_restarts() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let s = Server::bind(host.clone(), &["127.0.0.1:0".to_string()])
        .await
        .unwrap();
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    let phone = Keypair::generate();
    let run = tokio::spawn(s.run());
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let r = dat_remote::remote::Remote::start(addr.clone(), phone, key);
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == dat_remote::remote::Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    run.abort();
    let _ = run.await;
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s != dat_remote::remote::Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        r.call("inbox", json!({})).await.unwrap_err(),
        "disconnected"
    );
    let s = Server::bind(host, std::slice::from_ref(&addr)).await.unwrap();
    tokio::spawn(s.run());
    r.kick();
    tokio::time::timeout(
        Duration::from_secs(10),
        st.wait_for(|s| *s == dat_remote::remote::Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    r.stop();
}

#[tokio::test]
async fn an_unpaired_phone_is_refused_with_an_explicit_close() {
    use dat_remote::remote::{Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let err = Client::connect(&addr, &Keypair::generate(), &key)
        .await
        .err()
        .unwrap();
    assert!(format!("{err:#}").contains("unknown device"), "{err:#}");
    let r = Remote::start(addr, Keypair::generate(), key);
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Refused("unknown device".into())),
    )
    .await
    .unwrap()
    .unwrap();
    r.stop();
}

#[tokio::test]
async fn a_host_that_hangs_up_is_reconnecting_not_refused() {
    use dat_remote::remote::{Remote, Status};
    // Accepts TCP and drops it at once: the link is lost, the device is not refused.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let _ = l.accept().await;
        }
    });
    let r = Remote::start(addr, Keypair::generate(), vec![7; 32]);
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| matches!(s, Status::Reconnecting { .. })),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        matches!(*st.borrow(), Status::Reconnecting { .. }),
        "{:?}",
        *st.borrow()
    );
    r.stop();
}

#[tokio::test]
async fn status_read_after_connecting_is_connected() {
    use dat_remote::remote::{Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let r = Remote::start(addr, phone, key);
    // Nobody subscribed while it connected.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*r.status().borrow(), Status::Connected(dat_remote::endpoint::Via::Direct));
    r.stop();
}
