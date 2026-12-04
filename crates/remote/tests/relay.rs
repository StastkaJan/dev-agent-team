//! The host's relay path end to end: an in-process dat-relay, the server dialing it and phones
//! reaching the server through it.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64U, Engine};
use dat_api::testing::TestHost;
use dat_relay::{room_of_secret, Limits};
use dat_remote::client::{Client, ClientOptions};
use dat_remote::msg::{Msg, PairRequest};
use dat_remote::noise::{self, Keypair};
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use dat_remote::server::{remote_dir, store, Server};
use dat_remote::wire::Frame;
use dat_remote::ws;
use futures_util::StreamExt;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

fn secret() -> String {
    B64U.encode(noise::random32())
}

fn listen(addr: SocketAddr) -> tokio::net::TcpListener {
    let s = TcpSocket::new_v4().unwrap();
    s.set_reuseaddr(true).unwrap();
    s.bind(addr).unwrap();
    s.listen(128).unwrap()
}

/// A relay on `addr` (port 0: any); the handle stops it when aborted.
fn relay_on(addr: SocketAddr, limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    let l = listen(addr);
    let addr = l.local_addr().unwrap();
    let h = tokio::spawn(async move {
        let _ = dat_relay::run(vec![l], limits).await;
    });
    (addr, h)
}

fn relay(limits: Limits) -> (SocketAddr, JoinHandle<()>) {
    relay_on("127.0.0.1:0".parse().unwrap(), limits)
}

struct Hosted {
    /// The server's direct TCP address.
    addr: String,
    key: Vec<u8>,
    secret: String,
    room: String,
}

async fn serve(t: &TestHost, relay: SocketAddr, tune: impl FnOnce(Server) -> Server) -> Hosted {
    serve_secret(t, relay, secret(), tune).await
}

async fn serve_secret(
    t: &TestHost,
    relay: SocketAddr,
    secret: String,
    tune: impl FnOnce(Server) -> Server,
) -> Hosted {
    t.fake_dat(r#"echo '{"coding":true,"reviews":true}'"#);
    let host = Arc::new(dat_api::Host::with_bin(
        t.host.root.clone(),
        t.host.bin.clone(),
    ));
    let room = room_of_secret(&secret).unwrap_or_default();
    let s = Server::bind(host, &["127.0.0.1:0".to_string()])
        .await
        .unwrap()
        .poll_every(Duration::from_millis(100))
        .relay(format!("ws://{relay}/"), secret.clone());
    let s = tune(s);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());
    Hosted {
        addr,
        key,
        secret,
        room,
    }
}

fn phone_path(room: &str) -> String {
    format!("/v1/phone/{room}")
}

fn via_relay(room: &str) -> ClientOptions {
    ClientOptions {
        path: phone_path(room),
        ..ClientOptions::default()
    }
}

/// Retry `f` until it succeeds (10 s at most): the host's control socket comes up on its own time.
async fn eventually<T, F, Fut>(what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match f().await {
            Ok(v) => return v,
            Err(_) if tokio::time::Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("{what}: {e:#}"),
        }
    }
}

async fn connect(relay: SocketAddr, h: &Hosted, phone: &Keypair) -> Client {
    let addr = relay.to_string();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect_with(&addr, phone, &h.key, via_relay(&h.room)).await {
            Ok(c) => return c,
            Err(_) if tokio::time::Instant::now() < end => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(e) => panic!("connect through the relay: {e:#}"),
        }
    }
}

/// Pair through the relay with a fresh code (what `pair` does, on the relay path).
async fn pair_via(t: &TestHost, relay: SocketAddr, h: &Hosted, phone: &Keypair) -> Msg {
    let code = store::open_pairing(
        &remote_dir(&t.host.root),
        &h.addr,
        &h.key,
        dat_api::now(),
        store::PAIRING_TTL,
    )
    .unwrap();
    eventually("pair through the relay", || async {
        let link = ws::dial_path(&relay.to_string(), &phone_path(&h.room)).await?;
        let mut s = noise::connect_pair(link, phone, &code).await?;
        let req = Msg::Pair {
            pair: PairRequest {
                device_name: "pixel".into(),
            },
        };
        s.send(&Frame::Json(serde_json::to_value(req)?)).await?;
        match s.recv().await? {
            Some(Frame::Json(v)) => Ok(serde_json::from_value::<Msg>(v)?),
            other => anyhow::bail!("no pairing reply: {other:?}"),
        }
    })
    .await
}

/// Wait (bounded) until remote.log has a line containing `want`.
async fn logged(t: &TestHost, want: &str) -> String {
    let path = remote_dir(&t.host.root).join("remote.log");
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let s = std::fs::read_to_string(&path).unwrap_or_default();
            if s.contains(want) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| {
        panic!(
            "no {want:?} in remote.log:\n{}",
            std::fs::read_to_string(&path).unwrap_or_default()
        )
    })
}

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

type Raw = WebSocketStream<MaybeTlsStream<TcpStream>>;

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

// ---- a terminal through the relay ----

/// A tmux server on its own socket, stopped (and its socket file removed) on drop.
struct TmuxGuard {
    socket: String,
}

impl TmuxGuard {
    fn new() -> TmuxGuard {
        static N: AtomicU32 = AtomicU32::new(0);
        TmuxGuard {
            socket: format!(
                "dat-test-relay-{}-{}",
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
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self
            .tmux(&["display-message", "-p", "#{socket_path}"])
            .map(std::path::PathBuf::from);
        self.tmux(&["kill-server"]);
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

#[tokio::test]
async fn a_relayed_phone_attaches_to_a_terminal() {
    if !Tmux::available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let t = TestHost::new();
    let g = TmuxGuard::new();
    assert_ne!(g.socket, "dat");
    let root = tempfile::tempdir().unwrap();
    let cfg = TermConfig {
        socket: g.socket.clone(),
        roots: TermRoots::new([root.path().to_path_buf()]),
        max: 4,
        agent: None,
    };
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair_via(&t, r, &h, &phone).await;
    let cl = connect(r, &h, &phone).await;
    let id = cl
        .call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo relay-$((4+3))\n".to_vec())
        .unwrap();
    let mut acc = String::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !acc.contains("relay-7") {
        match tokio::time::timeout_at(end, st.output.recv()).await {
            Ok(Some(d)) => acc.push_str(&String::from_utf8_lossy(&d)),
            other => panic!("no output through the relay ({other:?}): {acc:?}"),
        }
    }
    cl.term_detach(st.session).await.unwrap();
}

#[test]
fn the_secret_header_matches_the_relay() {
    assert!(dat_remote::RELAY_SECRET_HEADER.eq_ignore_ascii_case(dat_relay::SECRET_HEADER));
}

// ---- the control socket's backoff ----

type Arrivals = Arc<std::sync::Mutex<Vec<std::time::Instant>>>;

/// A TCP forwarder to `to` that notes when each connection arrives.
fn counting_proxy(to: SocketAddr) -> (SocketAddr, Arrivals) {
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap();
    let seen = Arrivals::default();
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut a, _)) = l.accept().await {
            s.lock().unwrap().push(std::time::Instant::now());
            tokio::spawn(async move {
                if let Ok(mut b) = TcpStream::connect(to).await {
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        }
    });
    (addr, seen)
}

/// A relay that takes the control socket, pings once (as on registration) and drops it 200 ms
/// later; notes when each connection arrives.
fn flaky_relay() -> (SocketAddr, Arrivals) {
    let l = listen("127.0.0.1:0".parse().unwrap());
    let addr = l.local_addr().unwrap();
    let seen = Arrivals::default();
    let s = seen.clone();
    tokio::spawn(async move {
        while let Ok((a, _)) = l.accept().await {
            s.lock().unwrap().push(std::time::Instant::now());
            tokio::spawn(async move {
                use futures_util::SinkExt;
                let Ok(mut ws) = tokio_tungstenite::accept_async(a).await else {
                    return;
                };
                let _ = ws.send(Message::Ping(Default::default())).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            });
        }
    });
    (addr, seen)
}

/// The first `n` connection times (15 s at most).
async fn arrivals(seen: &Arrivals, n: usize) -> Vec<std::time::Instant> {
    let end = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let v = seen.lock().unwrap().clone();
        if v.len() >= n {
            return v[..n].to_vec();
        }
        assert!(
            tokio::time::Instant::now() < end,
            "only {} attempts",
            v.len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The pauses between attempts grow: the second is clearly longer than the first.
fn grows(at: &[std::time::Instant]) {
    let (a, b) = (at[1] - at[0], at[2] - at[1]);
    assert!(
        a >= Duration::from_millis(800) && b >= a + Duration::from_millis(600),
        "pauses {a:?} then {b:?}"
    );
}

fn log_of(t: &TestHost) -> String {
    std::fs::read_to_string(remote_dir(&t.host.root).join("remote.log")).unwrap_or_default()
}

#[tokio::test]
async fn a_relay_that_refuses_the_room_is_retried_ever_more_slowly() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits {
        max_rooms: 0,
        ..Limits::default()
    });
    let (p, seen) = counting_proxy(r);
    let _h = serve(&t, p, |s| s).await;
    let at = arrivals(&seen, 3).await;
    grows(&at);
    let log = log_of(&t);
    assert_eq!(log.matches("relay refused: 4429 busy").count(), 1, "{log}");
    assert!(!log.contains("relay connected"), "{log}");
}

#[tokio::test]
async fn a_refused_secret_is_retried_at_the_slowest_pace_with_a_hint() {
    let t = TestHost::new();
    let (r, _relay) = relay(Limits::default());
    let (p, seen) = counting_proxy(r);
    let _h = serve_secret(&t, p, "not-a-secret".into(), |s| s).await;
    arrivals(&seen, 1).await;
    logged(
        &t,
        "relay refused the host secret: run dat remote relay init again?",
    )
    .await;
    // The normal first pause is 1 s; a refused secret waits 30 s.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    let log = log_of(&t);
    assert!(!log.contains("relay connected"), "{log}");
    assert!(!log.contains("not-a-secret"), "{log}");
}

#[tokio::test]
async fn a_room_the_relay_does_not_allow_is_retried_at_the_slowest_pace_with_a_hint() {
    let t = TestHost::new();
    let room = room_of_secret(&secret()).unwrap();
    let (r, _relay) = relay(Limits {
        admission: dat_relay::Admission::Rooms(dat_relay::AllowList::new([room])),
        ..Limits::default()
    });
    let (p, seen) = counting_proxy(r);
    let _h = serve(&t, p, |s| s).await;
    arrivals(&seen, 1).await;
    logged(
        &t,
        "the relay doesn't allow this room: add --allow-room <room> on the relay",
    )
    .await;
    // The normal first pause is 1 s; a room the relay doesn't allow waits 30 s.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(seen.lock().unwrap().len(), 1);
    let log = log_of(&t);
    assert_eq!(log.matches("allow-room").count(), 1, "{log}");
    assert!(!log.contains("relay connected"), "{log}");
}

#[tokio::test]
async fn a_relay_that_drops_the_room_at_once_does_not_reset_the_backoff() {
    let t = TestHost::new();
    let (r, seen) = flaky_relay();
    let _h = serve(&t, r, |s| s).await;
    let at = arrivals(&seen, 3).await;
    grows(&at);
    logged(&t, "relay connected").await;
}

// --- The phone's endpoints: direct first, then the relay ---------------------------------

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
