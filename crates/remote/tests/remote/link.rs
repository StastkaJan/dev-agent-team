use super::*;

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
