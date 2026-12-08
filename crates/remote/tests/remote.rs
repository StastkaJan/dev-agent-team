use dat_api::testing::TestHost;
use dat_remote::msg::{Msg, PairRequest};
use dat_remote::noise::{self, Secure};
use dat_remote::wire::Frame;
use dat_remote::ws::{self, WsLink};
use dat_remote::{
    client::{pair, Client},
    noise::Keypair,
    server::{remote_dir, store, Server},
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::net::TcpStream;
use tokio_tungstenite::MaybeTlsStream;

async fn start(t: &TestHost) -> (String, Vec<u8>) {
    start_with(t, |s| s).await
}

async fn start_with(t: &TestHost, tune: impl FnOnce(Server) -> Server) -> (String, Vec<u8>) {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100));
    let s = tune(s);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    (addr, key)
}

/// A phone at the protocol level: we decide when it reads.
async fn raw(addr: &str, me: &Keypair, key: &[u8]) -> Secure<WsLink<MaybeTlsStream<TcpStream>>> {
    noise::connect_ik(ws::dial(addr).await.unwrap(), me, key, noise::Purpose::Phone)
        .await
        .unwrap()
}

/// Wait (bounded) until remote.log has a line containing `want`.
async fn logged(t: &TestHost, want: &str, within: Duration) {
    let path = remote_dir(&t.host.root).join("remote.log");
    let found = tokio::time::timeout(within, async {
        while !std::fs::read_to_string(&path)
            .unwrap_or_default()
            .contains(want)
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        found.is_ok(),
        "no {want:?} in remote.log:\n{}",
        std::fs::read_to_string(&path).unwrap_or_default()
    );
}

fn code(t: &TestHost, addr: &str, key: &[u8]) -> dat_remote::pair::PairCode {
    store::open_pairing(
        &remote_dir(&t.host.root),
        addr,
        key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap()
}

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

#[tokio::test(flavor = "multi_thread")]
async fn a_kick_at_the_moment_of_the_drop_is_not_lost() {
    use dat_remote::remote::{Backoff, Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let fw = Forwarder::start(addr).await;
    let front = fw.addr.clone();
    let long = Duration::from_secs(30);
    let r = Arc::new(Remote::start_with(
        front,
        phone,
        key,
        Backoff {
            first: long,
            max: long,
        },
        Default::default(),
    ));
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    // Kick the instant the status flips to Reconnecting.
    let kicker = tokio::spawn({
        let (r, mut st) = (r.clone(), r.status());
        async move {
            st.wait_for(|s| matches!(s, Status::Reconnecting { .. }))
                .await
                .unwrap();
            r.kick();
        }
    });
    fw.cut();
    kicker.await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(1),
        st.wait_for(|s| *s == Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    r.stop();
}

/// A TCP forwarder in front of the host: it can cut its connections or blackhole them
/// (swallow every byte both ways, never close). New connections always pass.
struct Forwarder {
    addr: String,
    conns: Arc<std::sync::Mutex<Vec<Conn>>>,
}

/// A forwarded connection: its task, and whether it is blackholed.
type Conn = (tokio::task::AbortHandle, Arc<std::sync::atomic::AtomicBool>);

impl Forwarder {
    async fn start(to: String) -> Forwarder {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let conns = Arc::new(std::sync::Mutex::new(vec![]));
        tokio::spawn({
            let conns = conns.clone();
            async move {
                loop {
                    let Ok((a, _)) = l.accept().await else { return };
                    let to = to.clone();
                    let hole = Arc::new(AtomicBool::new(false));
                    let h = tokio::spawn({
                        let hole = hole.clone();
                        async move {
                            let Ok(b) = TcpStream::connect(to).await else {
                                return;
                            };
                            let ((ar, aw), (br, bw)) = (a.into_split(), b.into_split());
                            let pump =
                                |mut r: tokio::net::tcp::OwnedReadHalf,
                                 mut w: tokio::net::tcp::OwnedWriteHalf,
                                 hole: Arc<AtomicBool>| async move {
                                    let mut buf = vec![0u8; 1 << 16];
                                    loop {
                                        let n = match r.read(&mut buf).await {
                                            Ok(0) | Err(_) => return,
                                            Ok(n) => n,
                                        };
                                        if !hole.load(Ordering::SeqCst)
                                            && w.write_all(&buf[..n]).await.is_err()
                                        {
                                            return;
                                        }
                                    }
                                };
                            let _ = tokio::join!(pump(ar, bw, hole.clone()), pump(br, aw, hole));
                        }
                    });
                    conns.lock().unwrap().push((h.abort_handle(), hole));
                }
            }
        });
        Forwarder { addr, conns }
    }

    /// Close every current connection.
    fn cut(&self) {
        for (h, _) in self.conns.lock().unwrap().drain(..) {
            h.abort();
        }
    }

    /// Swallow all traffic on every current connection, keeping them open.
    fn blackhole(&self) {
        for (_, hole) in self.conns.lock().unwrap().iter() {
            hole.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blackholed_link_is_noticed_by_the_phone() {
    use dat_remote::client::ClientOptions;
    use dat_remote::remote::{Backoff, Remote, Status};
    let t = TestHost::new();
    // The host pings often, so a healthy link is never idle for 1 s.
    let (addr, key) = start_with(&t, |s| {
        s.keepalive(Duration::from_millis(200), Duration::from_secs(90))
    })
    .await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let fw = Forwarder::start(addr).await;
    let long = Duration::from_secs(30);
    let opts = ClientOptions {
        idle: Duration::from_secs(1),
        ..Default::default()
    };
    let r = Arc::new(Remote::start_with(
        fw.addr.clone(),
        phone,
        key,
        Backoff {
            first: long,
            max: long,
        },
        opts,
    ));
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        *st.borrow(),
        Status::Connected(dat_remote::endpoint::Via::Direct),
        "a healthy link stays up past the idle limit"
    );
    fw.blackhole();
    let call = tokio::spawn({
        let r = r.clone();
        async move { r.call("inbox", json!({})).await }
    });
    tokio::time::timeout(
        Duration::from_secs(3),
        st.wait_for(|s| *s != Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .expect("left Connected")
    .unwrap();
    let e = tokio::time::timeout(Duration::from_secs(3), call)
        .await
        .expect("the call ended")
        .unwrap()
        .unwrap_err();
    assert!(e == "disconnected" || e == "call timed out", "{e}");
    r.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kick_probes_a_blackholed_link_and_reconnects() {
    use dat_remote::client::ClientOptions;
    use dat_remote::remote::{Backoff, Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let fw = Forwarder::start(addr).await;
    let long = Duration::from_secs(30);
    let opts = ClientOptions {
        call_timeout: Duration::from_millis(500),
        ..Default::default()
    };
    let r = Remote::start_with(
        fw.addr.clone(),
        phone,
        key,
        Backoff {
            first: long,
            max: long,
        },
        opts,
    );
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    // A kick on a live link keeps it.
    r.kick();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(*st.borrow(), Status::Connected(dat_remote::endpoint::Via::Direct));
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    fw.blackhole();
    let e = tokio::time::timeout(Duration::from_secs(2), r.call("inbox", json!({})))
        .await
        .expect("no hang")
        .unwrap_err();
    assert_eq!(e, "call timed out");
    // New connections through the forwarder pass again; only the probe can notice the old one is dead.
    r.kick();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s != Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .expect("probe failed the link")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        st.wait_for(|s| *s == Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .expect("reconnected at once")
    .unwrap();
    assert_eq!(r.call("inbox", json!({})).await.unwrap(), json!([]));
    r.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_handshakes_from_one_address_cannot_lock_out_the_phone() {
    use tokio::io::AsyncReadExt;
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let mut idle = vec![];
    for _ in 0..8 {
        idle.push(TcpStream::connect(&addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut ninth = TcpStream::connect(&addr).await.unwrap();
    let mut b = [0u8; 1];
    let r = tokio::time::timeout(Duration::from_secs(1), ninth.read(&mut b))
        .await
        .expect("the 9th is closed at once");
    assert!(matches!(r, Ok(0) | Err(_)), "{r:?}");
    drop(idle);
    let cl = tokio::time::timeout(Duration::from_secs(2), Client::connect(&addr, &phone, &key))
        .await
        .expect("connects in time")
        .unwrap();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn the_host_names_the_phone_and_says_so() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let first = pair(&code(&t, &addr, &key), &Keypair::generate(), "Mášův Pixel")
        .await
        .unwrap();
    assert_eq!(first.device_name, "Masuv Pixel");
    let second = pair(&code(&t, &addr, &key), &Keypair::generate(), "Mášův Pixel")
        .await
        .unwrap();
    assert_eq!(second.device_name, "Masuv Pixel 2");
    let names: Vec<_> = store::devices(&remote_dir(&t.host.root))
        .unwrap()
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(names, ["Masuv Pixel", "Masuv Pixel 2"]);
}

/// Records what the phone sends, so a test can replay it.
struct Tap<L>(L, Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

impl<L: noise::Link> noise::Link for Tap<L> {
    async fn send(&mut self, m: Vec<u8>) -> anyhow::Result<()> {
        self.1.lock().unwrap().push(m.clone());
        self.0.send(m).await
    }
    async fn recv(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.0.recv().await
    }
}

#[tokio::test]
async fn a_replayed_handshake_is_refused() {
    use dat_remote::noise::Link;
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let sent = Arc::new(std::sync::Mutex::new(vec![]));
    let first = noise::connect_ik(
        Tap(ws::dial(&addr).await.unwrap(), sent.clone()),
        &phone,
        &key,
        noise::Purpose::Phone,
    )
    .await
    .unwrap();
    drop(first);
    let msg1 = sent.lock().unwrap()[0].clone();
    let mut replay = ws::dial(&addr).await.unwrap();
    replay.send(msg1).await.unwrap();
    let e = replay.recv().await.unwrap_err();
    assert_eq!(
        e.downcast_ref::<ws::Refused>().map(|r| r.0.as_str()),
        Some("replayed handshake")
    );
    logged(&t, "replayed handshake", Duration::from_secs(2)).await;
    // The first connection writes its stamp off the handshake path; give it time to land.
    let persisted = tokio::time::timeout(Duration::from_secs(2), async {
        while store::devices(&remote_dir(&t.host.root)).unwrap()[0].last_hs.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(persisted.is_ok(), "the stamp is persisted");
    // The phone itself still gets in.
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert_eq!(cl.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn a_replayed_handshake_shows_as_refused() {
    use dat_remote::remote::{Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    // A stamp far in the future: the phone's own later handshakes look like replays.
    let future = dat_remote::noise::stamp_now().map(|_| 0xff);
    drop(
        noise::connect_ik_at(ws::dial(&addr).await.unwrap(), &phone, &key, future, noise::Purpose::Phone)
            .await
            .unwrap(),
    );
    let r = Remote::start(addr, phone, key);
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Refused("replayed handshake".into())),
    )
    .await
    .unwrap()
    .unwrap();
    r.stop();
}

#[tokio::test]
async fn a_newer_connection_from_the_same_phone_replaces_the_old() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let old = Client::connect(&addr, &phone, &key).await.unwrap();
    let new = Client::connect(&addr, &phone, &key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), old.closed())
        .await
        .expect("the old connection is closed");
    logged(
        &t,
        &format!(
            "closed {}: replaced by a newer connection",
            noise::fingerprint(&phone.public)
        ),
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(new.call("inbox", json!({})).await.unwrap(), json!([]));
}

#[tokio::test]
async fn an_app_speaking_another_version_is_told_to_update() {
    use dat_remote::client::ClientOptions;
    use dat_remote::remote::{Backoff, Remote, Status};
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let opts = ClientOptions {
        path: "/v2".into(),
        ..Default::default()
    };
    let r = Remote::start_with(addr, phone, key, Backoff::default(), opts);
    let mut st = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        st.wait_for(|s| *s == Status::Incompatible("update the app".into())),
    )
    .await
    .unwrap()
    .unwrap();
    r.stop();
}

#[tokio::test]
async fn an_unknown_message_is_skipped_not_fatal() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let mut s = raw(&addr, &phone, &key).await;
    s.send(&Frame::Json(json!({"from_a_newer_app": 1})))
        .await
        .unwrap();
    s.send(&Frame::Json(json!({"id": 1, "call": "inbox", "args": {}})))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), s.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, Some(Frame::Json(json!({"id": 1, "ok": []}))));
    logged(&t, "skipped a message from", Duration::from_secs(2)).await;
}

#[tokio::test]
async fn a_stream_frame_ends_only_that_phone_connection() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let (a, b) = (Keypair::generate(), Keypair::generate());
    pair(&code(&t, &addr, &key), &a, "pixel").await.unwrap();
    pair(&code(&t, &addr, &key), &b, "tablet").await.unwrap();
    let mut sa = raw(&addr, &a, &key).await;
    let mut sb = raw(&addr, &b, &key).await;
    sa.send(&Frame::Stream(vec![1])).await.unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), sa.recv())
        .await
        .expect("the host must end the connection, not hang");
    assert!(matches!(next, Ok(None) | Err(_)), "{next:?}");
    logged(&t, "unexpected stream frame", Duration::from_secs(2)).await;
    sb.send(&Frame::Json(json!({"id": 1, "call": "inbox", "args": {}})))
        .await
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), sb.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, Some(Frame::Json(json!({"id": 1, "ok": []}))));
}

fn local_host(t: &TestHost) -> Arc<dat_api::Host> {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ))
}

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

// ---- host terminals ----

use dat_remote::client::TermStream;
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tmux server on its own socket, stopped (and its socket file removed) on drop.
struct TmuxGuard {
    socket: String,
}

impl TmuxGuard {
    fn new() -> TmuxGuard {
        static N: AtomicU32 = AtomicU32::new(0);
        TmuxGuard {
            socket: format!(
                "dat-test-e2e-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ),
        }
    }

    fn tmux(&self, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn cfg(&self, root: &std::path::Path, max: usize) -> TermConfig {
        TermConfig {
            socket: self.socket.clone(),
            roots: TermRoots::new([root.to_path_buf()]),
            max,
            agent: None,
        }
    }
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self
            .tmux(&["display-message", "-p", "#{socket_path}"])
            .map(std::path::PathBuf::from);
        self.tmux(&["kill-server"]);
        // tmux may leave the file behind when its server exits on its own.
        let usual = std::fs::metadata("/proc/self").ok().map(|m| {
            std::path::PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
                .join(format!("tmux-{}", m.uid()))
                .join(&self.socket)
        });
        for p in asked.into_iter().chain(usual) {
            if p.file_name().is_some_and(|n| *n == *self.socket) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

macro_rules! need_tmux {
    () => {
        if !Tmux::available() {
            eprintln!("skipping: tmux not available");
            return;
        }
    };
}

/// Output until it contains `want` (10 s at most); the text so far.
async fn read_until(s: &mut TermStream, want: &str) -> String {
    let mut acc = String::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !acc.contains(want) {
        match tokio::time::timeout_at(end, s.output.recv()).await {
            Ok(Some(d)) => acc.push_str(&String::from_utf8_lossy(&d)),
            Ok(None) => panic!("stream ended before {want:?}: {acc:?}"),
            Err(_) => panic!("no {want:?} within 10 s: {acc:?}"),
        }
    }
    acc
}

/// Waits (5 s at most) for the stream to end.
async fn ends(s: &mut TermStream) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.output.recv().await.is_some() {}
    })
    .await
    .is_ok()
}

/// term_list, polled until `pred` holds (5 s at most).
async fn list_until(cl: &Client, pred: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if pred(&l) {
            return l;
        }
        assert!(tokio::time::Instant::now() < end, "{l}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn new_term(cl: &Client, cwd: &std::path::Path) -> String {
    let r = cl
        .call("term_new", json!({"cwd": cwd.to_str().unwrap()}))
        .await
        .unwrap();
    r["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_phone_attaches_types_and_reattaches_after_a_reconnect() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let canon = std::fs::canonicalize(root.path()).unwrap();
    assert_eq!(
        cl.call("term_roots", json!(null)).await.unwrap(),
        json!([canon.to_str().unwrap()])
    );
    let id = new_term(&cl, root.path()).await;
    assert_eq!(id, "dat-1");
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
    let l = list_until(&cl, |l| l[0]["attached"] == 1).await;
    assert_eq!(l[0]["cwd"], canon.to_str().unwrap());
    assert_eq!(
        cl.call(
            "term_resize",
            json!({"session": st.session, "cols": 5000, "rows": 0})
        )
        .await
        .unwrap(),
        json!(null)
    );
    cl.close();
    cl.closed().await;
    assert!(ends(&mut st).await, "the stream ends with the connection");
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    list_until(&cl, |l| {
        l.as_array().unwrap().len() == 1 && l[0]["attached"] == 0
    })
    .await;
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    read_until(&mut st, "ok-5").await;
    cl.term_detach(st.session).await.unwrap();
    assert!(ends(&mut st).await, "a detach ends the stream");
    list_until(&cl, |l| l[0]["attached"] == 0).await;
    assert_eq!(
        cl.term_attach("dat-9", 80, 24).await.err().unwrap(),
        "unknown terminal"
    );
}

#[tokio::test]
async fn two_phones_on_one_terminal_see_the_same_output() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let (a, b) = (Keypair::generate(), Keypair::generate());
    pair(&code(&t, &addr, &key), &a, "a").await.unwrap();
    pair(&code(&t, &addr, &key), &b, "b").await.unwrap();
    let ca = Client::connect(&addr, &a, &key).await.unwrap();
    let cb = Client::connect(&addr, &b, &key).await.unwrap();
    let id = new_term(&ca, root.path()).await;
    let mut sa = ca.term_attach(&id, 80, 24).await.unwrap();
    let mut sb = cb.term_attach(&id, 80, 24).await.unwrap();
    // Session numbers are unique per server run, not per connection.
    assert_ne!(sa.session, sb.session);
    list_until(&ca, |l| l[0]["attached"] == 2).await;
    ca.term_input(sa.session, b"echo both-$((3*3))\n".to_vec())
        .unwrap();
    read_until(&mut sa, "both-9").await;
    read_until(&mut sb, "both-9").await;
}

#[tokio::test]
async fn killing_an_attached_terminal_ends_its_stream() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    list_until(&cl, |l| l[0]["attached"] == 1).await;
    assert_eq!(
        cl.call("term_kill", json!({"id": id})).await.unwrap(),
        json!(null)
    );
    let ev = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (name, payload) = events.recv().await.unwrap();
            if name == "term-detached" {
                return payload;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ev, json!({"session": st.session, "reason": "exited"}));
    assert!(ends(&mut st).await, "the stream ends");
    assert_eq!(cl.call("term_list", json!(null)).await.unwrap(), json!([]));
    assert_eq!(
        cl.call("term_kill", json!({"id": id})).await.unwrap_err(),
        "unknown terminal"
    );
}

#[tokio::test]
async fn terminal_limits_and_folders_are_enforced() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 1);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert_eq!(
        cl.call("term_new", json!({"cwd": "/"})).await.unwrap_err(),
        "cwd is outside the allowed folders"
    );
    new_term(&cl, root.path()).await;
    assert_eq!(
        cl.call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
            .await
            .unwrap_err(),
        "too many terminals (max 1)"
    );
}

#[tokio::test]
async fn a_host_without_terminals_says_so() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    for c in dat_remote::TERM_COMMANDS {
        assert_eq!(
            cl.call(c, json!({})).await.unwrap_err(),
            "terminals are not enabled on this host",
            "{c}"
        );
    }
    assert_eq!(
        cl.term_attach("dat-1", 80, 24).await.err().unwrap(),
        "terminals are not enabled on this host"
    );
    assert!(dat_remote::allowed("term_new") && dat_remote::allowed("inbox"));
    assert!(!dat_remote::allowed("settings"));
}

#[tokio::test]
async fn the_desktop_attaches_over_the_local_socket() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .terminals(g.cfg(root.path(), 8))
        .local_socket(&sock)
        .unwrap();
    tokio::spawn(s.run());
    let cl = Client::connect_local(&sock).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 100, 30).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
    list_until(&cl, |l| l[0]["attached"] == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flooding_terminal_does_not_starve_calls_or_events() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 200, 60).await.unwrap();
    cl.term_input(
        st.session,
        // Unthrottled: faster than the link; backpressure slows it instead of detaching.
        b"while :; do printf '%0800d\\n' 0; done\n".to_vec(),
    )
    .unwrap();
    read_until(&mut st, "00000000000000000000").await;
    let flood_start = tokio::time::Instant::now();
    let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let drain = tokio::spawn({
        let got = got.clone();
        async move {
            while let Some(d) = st.output.recv().await {
                got.fetch_add(d.len(), Ordering::SeqCst);
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let within = |d| tokio::time::timeout(Duration::from_secs(2), d);
    let l = within(cl.call("term_list", json!(null)))
        .await
        .expect("term_list answers during the flood")
        .unwrap();
    assert_eq!(
        l[0]["attached"],
        1,
        "detached after {} bytes",
        got.load(Ordering::SeqCst)
    );
    assert_eq!(
        within(cl.call("inbox", json!({})))
            .await
            .expect("inbox answers during the flood")
            .unwrap(),
        json!([])
    );
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (name, payload) = events.recv().await.unwrap();
            assert_ne!(name, "term-detached", "{payload}");
            if name == "inbox-changed" && payload == json!(1) {
                return;
            }
        }
    })
    .await
    .expect("the event arrives during the flood");
    tokio::time::sleep_until(flood_start + Duration::from_secs(3)).await;
    let l = within(cl.call("term_list", json!(null)))
        .await
        .expect("term_list answers after 3 s of flood")
        .unwrap();
    assert_eq!(l[0]["attached"], 1, "still attached after 3 s");
    while let Ok((name, payload)) = events.try_recv() {
        assert_ne!(name, "term-detached", "{payload}");
    }
    // Still flowing. tmux may pause a backed-up client for a moment, so allow up to 3 s.
    let before = got.load(Ordering::SeqCst);
    let flowing = tokio::time::timeout(Duration::from_secs(3), async {
        while got.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(flowing.is_ok(), "the flood stalled for good");
    drain.abort();
}

#[tokio::test]
async fn an_attach_whose_caller_left_is_detached() {
    use futures_util::FutureExt;
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    // Polled once: the call is sent, then the caller gives up before the answer.
    assert!(cl.term_attach(&id, 80, 24).now_or_never().is_none());
    // The attach lands (attached = 1) unless it was undone before a list saw it.
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < end {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < end, "still attached: {l}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A live attach on the same connection still works.
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
}

#[tokio::test]
async fn after_a_reconnect_an_old_session_number_reaches_nothing() {
    use dat_remote::remote::{Backoff, Remote};
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    let r = Remote::start_with(
        addr.clone(),
        phone.clone(),
        key.clone(),
        backoff,
        dat_remote::client::ClientOptions::default(),
    );
    let mut status = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|s| *s == dat_remote::remote::Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    let id = r
        .call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut old = r.term_attach(&id, 80, 24).await.unwrap();
    r.term_input(old.session, b"echo first-$((1+1))\n".to_vec())
        .unwrap();
    read_until(&mut old, "first-2").await;
    // The same phone connecting again replaces the Remote's connection; the Remote then
    // reconnects (and replaces this one in turn).
    let other = Client::connect(&addr, &phone, &key).await.unwrap();
    assert!(ends(&mut old).await, "the old stream ends with its connection");
    let gone = |e: Result<(), String>| assert_eq!(e.unwrap_err(), "disconnected");
    gone(r.term_input(old.session, b"echo stale-1\n".to_vec()));
    // Wait until the Remote has a new connection that answers.
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut new = loop {
        if let Ok(s) = r.term_attach(&id, 80, 24).await {
            break s;
        }
        assert!(tokio::time::Instant::now() < end, "no reconnect");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    other.closed().await;
    assert_ne!(new.session, old.session);
    gone(r.term_input(old.session, b"echo stale-$((2+2))\n".to_vec()));
    gone(r.term_resize(old.session, 100, 30).await);
    gone(r.term_detach(old.session).await);
    r.term_input(new.session, b"echo fresh-$((3+3))\n".to_vec())
        .unwrap();
    let seen = read_until(&mut new, "fresh-6").await;
    assert!(!seen.contains("stale-4"), "{seen}");
    r.stop();
}

#[tokio::test]
async fn a_connection_holds_at_most_twice_max_attachments() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 1);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let a = cl.term_attach(&id, 80, 24).await.unwrap();
    let _b = cl.term_attach(&id, 80, 24).await.unwrap();
    assert_eq!(
        cl.term_attach(&id, 80, 24).await.err().unwrap(),
        "too many attached terminals"
    );
    cl.term_detach(a.session).await.unwrap();
    cl.term_attach(&id, 80, 24).await.unwrap();
}

#[tokio::test]
async fn a_dropped_stream_is_detached_by_the_client() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .terminals(g.cfg(root.path(), 8))
        .local_socket(&sock)
        .unwrap();
    tokio::spawn(s.run());
    let cl = Client::connect_local(&sock).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let st = cl.term_attach(&id, 80, 24).await.unwrap();
    list_until(&cl, |l| l[0]["attached"] == 1).await;
    let session = st.session;
    // Nobody reads the output any more, and nobody calls term_detach.
    drop(st);
    cl.term_input(session, b"echo more\n".to_vec()).unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "still attached after 2 s: {l}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(cl.term_input(session, b"x".to_vec()).unwrap_err(), "disconnected");
}
