use super::*;

use dat_remote::endpoint::{Endpoints, Via, DIRECT_TIMEOUT};
use dat_remote::remote::{Backoff, Remote, Status};

fn quick() -> Backoff {
    Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    }
}

fn relay_url(r: SocketAddr) -> String {
    format!("ws://{r}")
}

/// A local address nothing listens on: dialing it is refused at once.
fn dead_addr() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

/// A paired phone (paired through the relay, so the host's control socket is up).
async fn paired(t: &TestHost, r: SocketAddr, h: &Hosted) -> Keypair {
    let phone = Keypair::generate();
    let reply = pair_via(t, r, h, &phone).await;
    assert!(matches!(reply, Msg::Paired { .. }), "{reply:?}");
    phone
}

async fn connected(r: &Remote) -> Via {
    let mut st = r.status();
    let s = tokio::time::timeout(Duration::from_secs(15), st.wait_for(Status::is_connected))
        .await
        .unwrap_or_else(|_| panic!("never connected: {:?}", r.status().borrow()))
        .unwrap()
        .clone();
    match s {
        Status::Connected(via) => via,
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn an_unreachable_direct_address_falls_back_to_the_relay() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = paired(&t, r, &h).await;
    let eps = Endpoints {
        direct: Some(dead_addr()),
        relay: Some((relay_url(r), h.room.clone())),
    };
    let remote = Remote::start_with(eps, phone, h.key.clone(), quick(), ClientOptions::default());
    assert_eq!(connected(&remote).await, Via::Relay);
    assert_eq!(remote.via(), Some(Via::Relay));
    assert_eq!(remote.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_direct_address_that_hangs_gives_way_to_the_relay_after_3_s() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = paired(&t, r, &h).await;
    // Takes the TCP connection and never answers the upgrade.
    let hole = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hole_addr = hole.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut held = vec![];
        while let Ok((c, _)) = hole.accept().await {
            held.push(c);
        }
    });
    let eps = Endpoints {
        direct: Some(hole_addr),
        relay: Some((relay_url(r), h.room.clone())),
    };
    let start = std::time::Instant::now();
    let remote = Remote::start_with(eps, phone, h.key.clone(), quick(), ClientOptions::default());
    assert_eq!(connected(&remote).await, Via::Relay);
    let took = start.elapsed();
    assert!(
        took >= DIRECT_TIMEOUT && took < DIRECT_TIMEOUT + Duration::from_secs(5),
        "{took:?}"
    );
}

/// A WebSocket server on /v1 that isn't our host: it takes the upgrade, then closes.
fn not_our_host() -> String {
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(c).await {
                    let _ = ws.close(None).await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn a_direct_address_that_is_another_machine_falls_back_to_the_relay() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = paired(&t, r, &h).await;
    let eps = Endpoints {
        direct: Some(not_our_host()),
        relay: Some((relay_url(r), h.room.clone())),
    };
    let remote = Remote::start_with(eps, phone, h.key.clone(), quick(), ClientOptions::default());
    assert_eq!(connected(&remote).await, Via::Relay);
    assert_eq!(remote.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_pairing_falls_back_to_the_relay_when_the_direct_handshake_fails() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    logged(&t, "relay connected").await;
    let mut code = store::open_pairing(
        &remote_dir(&t.host.root),
        &not_our_host(),
        &h.key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap();
    code.relay = Some(relay_url(r));
    code.room = Some(h.room.clone());
    let res = dat_remote::client::pair(&code, &Keypair::generate(), "pixel")
        .await
        .unwrap();
    assert_eq!(res.device_name, "pixel");
}

#[tokio::test]
async fn when_both_paths_fail_the_error_names_both() {
    let eps = Endpoints {
        direct: Some(not_our_host()),
        relay: Some((relay_url(dead_addr().parse().unwrap()), "A".repeat(22))),
    };
    let err = Client::connect_endpoints(&eps, &Keypair::generate(), &[7; 32], ClientOptions::default())
        .await
        .err()
        .expect("neither path works");
    let msg = format!("{err:#}");
    assert!(msg.contains("direct: ") && msg.contains("closed during handshake"), "{msg}");
    assert!(msg.contains("relay") && msg.to_lowercase().contains("refused"), "{msg}");
}

#[tokio::test]
async fn with_both_reachable_the_phone_goes_direct() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    let phone = paired(&t, r, &h).await;
    let eps = Endpoints {
        direct: Some(h.addr.clone()),
        relay: Some((relay_url(r), h.room.clone())),
    };
    let remote = Remote::start_with(eps, phone, h.key.clone(), quick(), ClientOptions::default());
    assert_eq!(connected(&remote).await, Via::Direct);
    assert_eq!(remote.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_relay_only_pairing_code_pairs_and_connects() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    logged(&t, "relay connected").await;
    let mut code = store::open_pairing(
        &remote_dir(&t.host.root),
        "",
        &h.key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap();
    code.relay = Some(relay_url(r));
    code.room = Some(h.room.clone());
    let code = dat_remote::pair::PairCode::decode(&code.encode()).unwrap();
    assert_eq!(code.endpoints().direct, None);
    let phone = Keypair::generate();
    let res = dat_remote::client::pair(&code, &phone, "pixel")
        .await
        .unwrap();
    assert_eq!(res.device_name, "pixel");
    let remote = Remote::start_with(
        code.endpoints(),
        phone,
        h.key.clone(),
        quick(),
        ClientOptions::default(),
    );
    assert_eq!(connected(&remote).await, Via::Relay);
}

/// Every status the Remote reports within `d`.
async fn statuses(r: &Remote, d: Duration) -> Vec<Status> {
    let mut st = r.status();
    let mut seen = vec![st.borrow_and_update().clone()];
    let _ = tokio::time::timeout(d, async {
        while st.changed().await.is_ok() {
            seen.push(st.borrow_and_update().clone());
        }
    })
    .await;
    seen
}

/// The relay's refusals are a retry with a reason, never Refused.
async fn retried_because(r: &Remote, why: &str) {
    let seen = statuses(r, Duration::from_millis(1500)).await;
    assert!(
        !seen
            .iter()
            .any(|s| matches!(s, Status::Refused(_) | Status::Incompatible(_))),
        "{seen:?}"
    );
    let because = seen
        .iter()
        .filter(|s| matches!(s, Status::Reconnecting { why: Some(w), .. } if w == why))
        .count();
    assert!(because >= 2, "retried with {why:?}: {seen:?}");
}

/// A host control socket that never dials in for its phones.
async fn silent_host(r: SocketAddr, secret: &str) -> Raw {
    let mut ws = ws::dial_url(
        &format!("ws://{r}/v1/host"),
        &[(dat_remote::RELAY_SECRET_HEADER, secret)],
    )
    .await
    .unwrap();
    // The relay pings once the room is registered.
    loop {
        match ws.next().await {
            Some(Ok(Message::Ping(_))) => return ws,
            Some(Ok(_)) => {}
            other => panic!("control socket: {other:?}"),
        }
    }
}

fn relay_only(r: SocketAddr, room: &str) -> Endpoints {
    Endpoints {
        direct: None,
        relay: Some((relay_url(r), room.to_string())),
    }
}

#[tokio::test]
async fn host_offline_on_the_relay_is_retried() {
    let (r, _relay) = relay(Limits::default());
    let room = room_of_secret(&secret()).unwrap();
    let remote = Remote::start_with(
        relay_only(r, &room),
        Keypair::generate(),
        vec![7; 32],
        quick(),
        ClientOptions::default(),
    );
    retried_because(&remote, "host offline").await;
}

#[tokio::test]
async fn a_busy_relay_is_retried() {
    let (r, _relay) = relay(Limits {
        max_pending: 0,
        ..Limits::default()
    });
    let s = secret();
    let mut host = silent_host(r, &s).await;
    tokio::spawn(async move { while let Some(Ok(_)) = host.next().await {} });
    let remote = Remote::start_with(
        relay_only(r, &room_of_secret(&s).unwrap()),
        Keypair::generate(),
        vec![7; 32],
        quick(),
        ClientOptions::default(),
    );
    retried_because(&remote, "relay busy").await;
}

#[tokio::test]
async fn a_host_that_never_dials_in_is_retried() {
    let (r, _relay) = relay(Limits {
        splice_timeout: Duration::from_millis(100),
        ..Limits::default()
    });
    let s = secret();
    let mut host = silent_host(r, &s).await;
    // Keeps reading (so pings are answered) without ever dialing in.
    tokio::spawn(async move { while let Some(Ok(_)) = host.next().await {} });
    let remote = Remote::start_with(
        relay_only(r, &room_of_secret(&s).unwrap()),
        Keypair::generate(),
        vec![7; 32],
        quick(),
        ClientOptions::default(),
    );
    retried_because(&remote, "relay timed out").await;
}

#[tokio::test]
async fn the_host_refusal_through_the_relay_stays_refused() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s).await;
    logged(&t, "relay connected").await;
    let remote = Remote::start_with(
        relay_only(r, &h.room),
        Keypair::generate(),
        h.key.clone(),
        quick(),
        ClientOptions::default(),
    );
    let mut st = remote.status();
    let s = tokio::time::timeout(
        Duration::from_secs(10),
        st.wait_for(|s| matches!(s, Status::Refused(_))),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    assert_eq!(s, Status::Refused("unknown device".into()));
}

// --- Liveness is end to end: a relay that answers WS pings can't hide a dead host ----------

/// A TCP forwarder to `to` whose connections after the first (the control socket) stop moving
/// bytes either way, while staying open, once the switch is set: a frozen host data leg.
fn freezing_proxy(to: SocketAddr) -> (SocketAddr, tokio::sync::watch::Sender<bool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn copy(
        mut r: tokio::net::tcp::OwnedReadHalf,
        mut w: tokio::net::tcp::OwnedWriteHalf,
        mut frozen: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = tokio::select! {
                _ = frozen.wait_for(|f| *f) => break,
                n = r.read(&mut buf) => n,
            };
            match n {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if w.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            }
        }
        // Frozen: hold both halves open and move nothing.
        let _held = (r, w);
        std::future::pending::<()>().await;
    }
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap();
    let (freeze, frozen) = tokio::sync::watch::channel(false);
    // Never set: the control socket keeps working, only data legs freeze.
    let (keep, unfrozen) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        let _keep = keep;
        let mut first = true;
        while let Ok((a, _)) = l.accept().await {
            let f = if first {
                unfrozen.clone()
            } else {
                frozen.clone()
            };
            first = false;
            tokio::spawn(async move {
                let Ok(b) = TcpStream::connect(to).await else {
                    return;
                };
                let ((ar, aw), (br, bw)) = (a.into_split(), b.into_split());
                tokio::join!(copy(ar, bw, f.clone()), copy(br, aw, f));
            });
        }
    });
    (addr, freeze)
}

/// A relay with idle time `relay_idle` (it pings each leg every third of it), a host behind a
/// freezing proxy, a paired phone connected through the relay with `opts`, and the switch that
/// freezes the host's data leg.
async fn frozen_host_setup(
    t: &TestHost,
    relay_idle: Duration,
    opts: ClientOptions,
) -> (Remote, tokio::sync::watch::Sender<bool>, JoinHandle<()>) {
    let (r, relay) = relay(Limits {
        idle: relay_idle,
        ..Limits::default()
    });
    let (p, freeze) = freezing_proxy(r);
    let h = serve(t, p, |s| s).await;
    logged(t, "relay connected").await;
    let phone = paired(t, r, &h).await;
    let remote = Remote::start_with(relay_only(r, &h.room), phone, h.key.clone(), quick(), opts);
    assert_eq!(connected(&remote).await, Via::Relay);
    assert_eq!(remote.call("inbox", json!({})).await.unwrap(), json!([]));
    (remote, freeze, relay)
}

/// How long until the Remote leaves Connected (15 s at most).
async fn left_connected(remote: &Remote) -> Duration {
    let start = std::time::Instant::now();
    let mut st = remote.status();
    tokio::time::timeout(Duration::from_secs(15), st.wait_for(|s| !s.is_connected()))
        .await
        .expect("still connected")
        .unwrap();
    start.elapsed()
}

#[tokio::test]
async fn a_frozen_host_leg_drops_the_phone_within_its_idle_time() {
    let t = TestHost::new();
    // The relay pings the phone every 1.4 s (more often than the phone's idle time) and would
    // close the pair only after 4.2 s: the phone must not take those pongs for the host.
    let (remote, freeze, _relay) = frozen_host_setup(
        &t,
        Duration::from_millis(4200),
        ClientOptions {
            idle: Duration::from_millis(1500),
            ..ClientOptions::default()
        },
    )
    .await;
    freeze.send_replace(true);
    let took = left_connected(&remote).await;
    assert!(took < Duration::from_millis(3500), "{took:?}");
}

#[tokio::test]
async fn a_kick_probe_fails_fast_when_the_host_leg_is_frozen() {
    let t = TestHost::new();
    let (remote, freeze, _relay) =
        frozen_host_setup(&t, Duration::from_secs(60), ClientOptions::default()).await;
    freeze.send_replace(true);
    remote.kick();
    let took = left_connected(&remote).await;
    assert!(took < Duration::from_secs(4), "{took:?}");
}
