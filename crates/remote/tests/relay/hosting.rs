use super::*;

#[tokio::test]
async fn a_phone_pairs_calls_and_hears_events_through_the_relay() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = Keypair::generate();
    let reply = pair_via(&t, r, &h, &phone).await;
    let Msg::Paired { paired } = reply else {
        panic!("not paired: {reply:?}")
    };
    assert_eq!(paired.device_name, "pixel");
    let cl = connect(r, &h, &phone).await;
    let mut events = cl.events();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
    assert_eq!(
        cl.call("settings", json!({})).await.unwrap_err(),
        "not allowed remotely"
    );
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    loop {
        let e = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("an event through the relay")
            .unwrap();
        if e == ("inbox-changed".to_string(), json!(1)) {
            break;
        }
    }
    let dev = &store::devices(&remote_dir(&t.host.root)).unwrap()[0];
    assert!(dev.last_seen.is_some());
    // The secret never reaches the log.
    let log = logged(&t, "relay connected").await;
    assert!(!log.contains(&h.secret), "{log}");
}

#[tokio::test]
async fn an_unpaired_phone_is_refused_through_the_relay() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    logged(&t, "relay connected").await;
    let err = Client::connect_with(
        &r.to_string(),
        &Keypair::generate(),
        &h.key,
        via_relay(&h.room),
    )
    .await
    .err()
    .expect("refused");
    assert!(
        err.downcast_ref::<ws::Refused>().is_some(),
        "the host's 4401 crosses the relay: {err:#}"
    );
}

#[tokio::test]
async fn revoking_a_relayed_phone_cuts_it_off() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = Keypair::generate();
    pair_via(&t, r, &h, &phone).await;
    let cl = connect(r, &h, &phone).await;
    assert!(store::remove_device(&remote_dir(&t.host.root), "pixel").unwrap());
    tokio::time::timeout(Duration::from_secs(5), cl.closed())
        .await
        .expect("closed after revoke");
    assert!(
        Client::connect_with(&r.to_string(), &phone, &h.key, via_relay(&h.room))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_host_reconnects_after_a_relay_restart() {
    let t = TestHost::new();
    let (r, relay1) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = Keypair::generate();
    pair_via(&t, r, &h, &phone).await;
    let cl = connect(r, &h, &phone).await;
    relay1.abort();
    let _ = relay1.await;
    tokio::time::timeout(Duration::from_secs(5), cl.closed())
        .await
        .expect("the relayed phone drops with the relay");
    logged(&t, "relay lost").await;
    let (r2, _relay2) = relay_on(r, Limits::default());
    assert_eq!(r2, r);
    let cl = connect(r, &h, &phone).await;
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn the_control_socket_answers_the_relay_pings() {
    let t = TestHost::new();
    // The relay pings every 333 ms and reaps a control socket silent for 1 s; the host's own
    // keepalive (30 s) is far off, so only its pongs keep the room.
    let (r, _relay) = relay(Limits {
        idle: Duration::from_secs(1),
        ..Limits::default()
    });
    let _h = serve(&t, r, |s| s).await;
    logged(&t, "relay connected").await;
    // A negative check needs a wait: several idle periods.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let log = std::fs::read_to_string(remote_dir(&t.host.root).join("remote.log")).unwrap();
    assert!(!log.contains("relay lost"), "{log}");
    assert_eq!(log.matches("relay connected").count(), 1, "{log}");
}

async fn raw_phone(relay: SocketAddr, room: &str) -> Raw {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{relay}{}", phone_path(room)))
        .await
        .unwrap();
    ws
}

/// The close code the socket ends with; None for an abrupt end.
async fn close_code(ws: &mut Raw, within: Duration) -> Option<u16> {
    loop {
        let m = tokio::time::timeout(within, ws.next())
            .await
            .expect("the socket stayed open");
        match m {
            Some(Ok(Message::Close(f))) => return f.map(|f| u16::from(f.code)),
            Some(Ok(_)) => continue,
            _ => return None,
        }
    }
}

#[tokio::test]
async fn relayed_handshakes_are_capped_per_room() {
    let t = TestHost::new();
    // The relay lets more phones wait than the host takes, and times a refused one out fast.
    let (r, _relay) = relay(Limits {
        max_pending: 32,
        splice_timeout: Duration::from_secs(1),
        ..Limits::default()
    });
    let h = serve(&t, r, |s| s).await;
    let phone = Keypair::generate();
    pair_via(&t, r, &h, &phone).await;
    // Eight phones that never handshake: each holds one of the room's pre-auth slots. They are
    // offered to the host in order, so the host has taken all eight before the ninth's turn.
    let mut idle = vec![];
    for _ in 0..8 {
        idle.push(raw_phone(r, &h.room).await);
    }
    let mut ninth = raw_phone(r, &h.room).await;
    assert_eq!(
        close_code(&mut ninth, Duration::from_secs(5)).await,
        Some(dat_relay::CLOSE_TIMEOUT),
        "the host never dials in for the ninth"
    );
    logged(&t, "refused relay phone: too many handshakes").await;
    // Direct connections have their own per-IP slots.
    let direct = Client::connect(&h.addr, &phone, &h.key).await.unwrap();
    assert_eq!(direct.call("inbox", json!({})).await.unwrap(), json!([]));
    direct.close();
    // A waiting phone that leaves frees its slot.
    drop(idle.pop());
    let cl = connect(r, &h, &phone).await;
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}


#[test]
fn the_secret_header_matches_the_relay() {
    assert!(dat_remote::RELAY_SECRET_HEADER.eq_ignore_ascii_case(dat_relay::SECRET_HEADER));
}
