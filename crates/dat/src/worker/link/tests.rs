use super::*;
use dat_remote::noise::{Keypair, Purpose};
use dat_remote::wire::Frame;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// (laptop end, worker end) of one worker-purpose IK channel over a loopback WebSocket. The
/// pumps take `Secure<WsLink<S>>`; `dat` doesn't depend on tokio-tungstenite, so the
/// stream types stay `impl`.
async fn secure_pair() -> (
    Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>,
    Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>,
) {
    let (worker, laptop) = (Keypair::generate(), Keypair::generate());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let wk = worker.clone();
    let srv = tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
        match dat_remote::noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await.unwrap() {
            dat_remote::noise::Accepted::Device(s, _) => s,
            _ => panic!("a device handshake"),
        }
    });
    let link = dat_remote::ws::dial_path(&addr, "/v1/worker").await.unwrap();
    let cl = dat_remote::noise::connect_ik(link, &laptop, &worker.public, Purpose::Worker).await.unwrap();
    (cl, srv.await.unwrap())
}

const T: Duration = Duration::from_secs(5);

/// The next pong, past the connector's own pings.
pub(crate) async fn pong<L: Link>(s: &mut Secure<L>) -> u64 {
    loop {
        match recv_ctl(s).await.unwrap() {
            Some(Ctl::Ping(_)) => continue,
            Some(Ctl::Pong(n)) => return n,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn connector_messages_have_fixed_spellings() {
    let j = |m: &Ctl| serde_json::to_value(m).unwrap();
    assert_eq!(
        j(&Ctl::Hello(Hello { proto: 4, release: Some("0.1.0-alpha.6".into()), images: [("dat/agent-base".into(), "sha".into())].into(), arch: None, ..Default::default() })),
        json!({"hello": {"proto": 4, "release": "0.1.0-alpha.6", "images": {"dat/agent-base": "sha"}}})
    );
    let with_arch = json!({"hello": {"proto": 4, "release": "0.2.0", "images": {"dat/box": "b"}, "arch": "x86_64"}});
    let h: Ctl = serde_json::from_value(with_arch.clone()).unwrap();
    assert!(matches!(&h, Ctl::Hello(h) if h.arch.as_deref() == Some("x86_64")));
    assert_eq!(j(&h), with_arch, "arch round-trips");
    let r1: Ctl = serde_json::from_value(json!({"hello": {"proto": 4, "release": "0.1.0", "images": {}}})).unwrap();
    assert!(matches!(r1, Ctl::Hello(Hello { arch: None, .. })), "an R1 laptop's hello has no arch");
    assert_eq!(j(&Ctl::Welcome(Welcome { worker: "desk-pc".into(), release: None, proto: 4, update: None, relay_token: None })), json!({"welcome": {"worker": "desk-pc", "release": null, "proto": 4}}));
    let r: Ctl = serde_json::from_value(json!({"refuse": {"kind": "updating", "detail": "", "to": "0.1.0-alpha.7", "waiting_for": 2}})).unwrap();
    let Ctl::Refuse(r) = r else { panic!() };
    assert_eq!((r.kind.as_str(), r.extra["waiting_for"].as_u64()), ("updating", Some(2)));
    assert_eq!(j(&Ctl::Eof(true)), json!({"eof": true}));
    assert_eq!(j(&Ctl::Pair { controller: "laptop".into() }), json!({"pair": {"controller": "laptop"}}));
    assert_eq!(j(&Ctl::Unpair {}), json!({"unpair": {}}));
    assert_eq!(j(&Ctl::Ping(4)), json!({"ping": 4}));
}

#[tokio::test]
async fn bytes_cross_both_pumps_in_order_with_eof_both_ways() {
    let (laptop, worker) = secure_pair().await;
    let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
    let (near, far) = tokio::io::duplex(DUPLEX);
    let heard = Arc::new(AtomicU64::new(0));
    let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock_conn, std::future::pending()).await, Ended::Closed) });
    let cp = tokio::spawn(client_pump(laptop, far, heard.clone()));
    let (mut nr, mut nw) = tokio::io::split(near);
    let (mut dr, mut dw) = sock_daemon.into_split();
    let up: Vec<u8> = (0..(4u32 << 20) + 17).map(|i| (i % 251) as u8).collect(); // a 4 MiB RPC line spans ~64 parts
    let up2 = up.clone();
    let writer = tokio::spawn(async move {
        nw.write_all(&up2).await.unwrap();
        nw.shutdown().await.unwrap();
    });
    let mut got = vec![];
    // 4 MiB through two Noise pumps in a debug build, maybe beside other test processes.
    const T: Duration = Duration::from_secs(20);
    tokio::time::timeout(T, dr.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, up, "laptop → daemon, then the laptop's EOF as the socket's");
    dw.write_all(b"pong\n").await.unwrap();
    dw.shutdown().await.unwrap();
    let mut back = vec![];
    tokio::time::timeout(T, nr.read_to_end(&mut back)).await.unwrap().unwrap();
    assert_eq!(back, b"pong\n");
    writer.await.unwrap();
    assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
    tokio::time::timeout(T, cp).await.unwrap().unwrap();
    assert!(heard.load(Ordering::SeqCst) > 0, "decrypted messages were noted");
}

#[tokio::test]
async fn the_worker_layer_refuses_terminal_frames_and_big_json() {
    for bad in [Frame::Term { session: 1, data: vec![1] }, Frame::Json(json!({"unpair": {"pad": "x".repeat(70_000)}}))] {
        let (mut laptop, worker) = secure_pair().await;
        let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
        let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, std::future::pending()).await, Ended::Closed) });
        laptop.send(&bad).await.unwrap();
        assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap(), "{bad:?} ends the connection");
    }
}

#[tokio::test]
async fn a_revoked_connection_is_closed_with_4401() {
    let (mut laptop, worker) = secure_pair().await;
    let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let wp = tokio::spawn(async move {
        matches!(
            worker_pump(worker, sock, async {
                let _ = rx.await;
            })
            .await,
            Ended::Revoked
        )
    });
    tx.send(()).unwrap();
    assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
    let e = tokio::time::timeout(T, laptop.recv()).await.unwrap().unwrap_err();
    assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
}

#[tokio::test]
async fn pings_are_answered_beside_the_stream() {
    let (mut laptop, worker) = secure_pair().await;
    let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
    let wp = tokio::spawn(worker_pump(worker, sock, std::future::pending()));
    send_ctl(&mut laptop, &Ctl::Ping(7)).await.unwrap();
    assert_eq!(tokio::time::timeout(T, pong(&mut laptop)).await.unwrap(), 7);
    wp.abort();
    let _ = wp.await;
}

/// Spec §4.2 step 6, both ways: the connector pings the laptop every `PING_EVERY` on its
/// own, also while the laptop's bytes (and pings) wait behind a full queue toward a daemon
/// that doesn't read: the laptop still hears the worker (R1c G9).
#[tokio::test]
async fn the_connector_pings_while_its_up_queue_is_full() {
    let (laptop, worker) = secure_pair().await;
    let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
    let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
    let (mut tx, mut rx) = laptop.split();
    let sent = Arc::new(AtomicU64::new(0));
    let s2 = sent.clone();
    let up = tokio::spawn(async move {
        loop {
            if tx.send(&Frame::Stream(vec![1u8; 32 << 10])).await.is_err() {
                return;
            }
            s2.fetch_add(32 << 10, Ordering::SeqCst);
        }
    });
    // The queue (8 MiB) and every buffer on the way are full: the laptop's sends stall.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let before = sent.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(500)).await;
        if before > QUEUE_MAX as u64 && sent.load(Ordering::SeqCst) == before {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the laptop's sends never stalled");
    }
    let mut pings = vec![];
    while pings.len() < 3 {
        match tokio::time::timeout(T, rx.recv()).await.expect("a ping within 5 s").unwrap() {
            Some(Frame::Json(v)) => match parse(v).unwrap() {
                Ctl::Ping(n) => pings.push(n),
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }
    assert!(pings.windows(2).all(|w| w[0] < w[1]), "{pings:?}");
    let stalled = sent.load(Ordering::SeqCst);
    assert!(stalled > QUEUE_MAX as u64, "still stalled: {stalled}");
    drop(sock_daemon);
    for h in [wp.abort_handle(), up.abort_handle()] {
        h.abort();
    }
    let _ = wp.await;
    let _ = up.await;
}

#[tokio::test]
async fn the_queue_toward_the_daemon_is_bounded() {
    let q = ByteQueue::new(QUEUE_MAX);
    q.push(vec![0; QUEUE_MAX - 10]).await;
    let full = tokio::time::timeout(Duration::from_millis(200), q.push(vec![0; 11])).await;
    assert!(full.is_err(), "the pump stops reading the relay leg once 8 MiB wait");
    assert_eq!(q.pop().await.map(|b| b.len()), Some(QUEUE_MAX - 10));
    tokio::time::timeout(T, q.push(vec![0; 11])).await.unwrap();
}

/// A full queue toward a daemon that doesn't read must not stop the daemon → laptop direction.
#[tokio::test]
async fn a_full_up_queue_still_carries_bytes_down() {
    let (laptop, worker) = secure_pair().await;
    let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
    let (near, far) = tokio::io::duplex(DUPLEX);
    let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
    let cp = tokio::spawn(client_pump(laptop, far, Arc::new(AtomicU64::new(0))));
    let (mut nr, mut nw) = tokio::io::split(near);
    let (_dr, mut dw) = sock_daemon.into_split(); // the "daemon" never reads up
    // Far more than the queue plus every socket and duplex buffer on the way can hold.
    let up = tokio::spawn(async move {
        let _ = nw.write_all(&vec![1u8; QUEUE_MAX + (64 << 20)]).await;
        nw
    });
    let down: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect();
    let d2 = down.clone();
    let writer = tokio::spawn(async move {
        dw.write_all(&d2).await.unwrap();
        dw
    });
    let mut got = vec![0u8; down.len()];
    // Debug-build crypto on one thread: the down bytes finish only after the up queue filled.
    tokio::time::timeout(Duration::from_secs(30), nr.read_exact(&mut got)).await.expect("down bytes arrive while the up queue is full").unwrap();
    assert_eq!(got, down);
    for h in [wp.abort_handle(), cp.abort_handle(), up.abort_handle(), writer.abort_handle()] {
        h.abort()
    }
    let _ = wp.await;
    let _ = cp.await;
    let _ = up.await;
    let _ = writer.await;
}

/// While the 4401 waits behind a down send the laptop doesn't read, nothing more it sends
/// reaches the daemon.
#[tokio::test]
async fn after_a_revoke_no_laptop_bytes_reach_the_daemon() {
    let (mut laptop, worker) = secure_pair().await;
    let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
    let (mut dr, mut dw) = sock_daemon.into_split();
    let (fire, rx) = tokio::sync::oneshot::channel::<()>();
    let wp = tokio::spawn(async move {
        matches!(
            worker_pump(worker, sock_conn, async {
                let _ = rx.await;
            })
            .await,
            Ended::Revoked
        )
    });
    // The laptop never reads, so the down task ends up stuck in its send.
    let flood = tokio::spawn(async move {
        let _ = dw.write_all(&vec![2u8; 64 << 20]).await;
        dw
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    fire.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    laptop.send(&Frame::Stream(b"{\"start\":{}}\n".to_vec())).await.unwrap();
    let mut buf = [0u8; 64];
    // EOF, or a reset once the connector drops the socket with the flood unread.
    if let Ok(n) = tokio::time::timeout(T, dr.read(&mut buf)).await.expect("the socket closes at once") {
        assert_eq!(n, 0, "got {:?} after the revoke", String::from_utf8_lossy(&buf[..n]));
    }
    assert!(tokio::time::timeout(Duration::from_secs(10), wp).await.unwrap().unwrap());
    flood.abort();
    let _ = flood.await;
}

#[tokio::test]
async fn client_hello_takes_a_welcome_a_refusal_or_times_out() {
    let (mut laptop, mut worker) = secure_pair().await;
    let hello = Hello { proto: 4, ..Default::default() };
    let w = Welcome { worker: "desk-pc".into(), release: None, proto: 4, update: None, relay_token: None };
    let answer = Ctl::Welcome(w.clone());
    let srv = tokio::spawn(async move {
        assert_eq!(recv_ctl(&mut worker).await.unwrap(), Some(Ctl::Hello(Hello { proto: 4, ..Default::default() })));
        send_ctl(&mut worker, &answer).await.unwrap();
        worker
    });
    assert_eq!(tokio::time::timeout(T, client_hello(&mut laptop, &hello)).await.unwrap().unwrap(), w);
    drop(srv.await.unwrap());

    let (mut laptop, mut worker) = secure_pair().await;
    let srv = tokio::spawn(async move {
        recv_ctl(&mut worker).await.unwrap();
        let r = serde_json::from_value(json!({"refuse": {"kind": "no_updater", "detail": "update dat on desk-pc"}})).unwrap();
        send_ctl(&mut worker, &r).await.unwrap();
        worker
    });
    let e = tokio::time::timeout(T, client_hello(&mut laptop, &hello)).await.unwrap().unwrap_err();
    let r = e.downcast_ref::<Refusal>().expect("a typed refusal");
    assert_eq!((r.0.kind.as_str(), e.to_string()), ("no_updater", "worker refused: no_updater: update dat on desk-pc".to_string()));
    drop(srv.await.unwrap());

    let (mut laptop, _worker) = secure_pair().await;
    // The worker never answers (HELLO_LIMIT itself is 10 s).
    let e = tokio::time::timeout(T, hello_by(&mut laptop, &hello, tokio::time::Instant::now() + Duration::from_millis(300))).await.unwrap().unwrap_err();
    assert!(e.to_string().contains("didn't answer the connector hello"), "{e:#}");
}

#[tokio::test]
async fn an_unpair_hands_back_a_usable_sender() {
    let (mut laptop, worker) = secure_pair().await;
    let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
    let wp = tokio::spawn(worker_pump(worker, sock, std::future::pending()));
    send_ctl(&mut laptop, &Ctl::Unpair {}).await.unwrap();
    let Ended::Unpair(mut tx) = tokio::time::timeout(T, wp).await.unwrap().unwrap() else { panic!("not an unpair") };
    tx.send(&frame(&Ctl::Unpaired(true))).await.unwrap();
    assert_eq!(tokio::time::timeout(T, recv_ctl(&mut laptop)).await.unwrap().unwrap(), Some(Ctl::Unpaired(true)));
}

/// A connector that stops (its task aborted) ends both legs: the pump's own tasks go with it.
#[tokio::test]
async fn dropping_a_pump_ends_both_legs() {
    let (laptop, worker) = secure_pair().await;
    let (mut sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
    let (near, far) = tokio::io::duplex(DUPLEX);
    let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
    let cp = tokio::spawn(client_pump(laptop, far, Arc::new(AtomicU64::new(0))));
    tokio::time::sleep(Duration::from_millis(100)).await;
    wp.abort();
    let _ = wp.await;
    let mut buf = vec![];
    tokio::time::timeout(T, sock_daemon.read_to_end(&mut buf)).await.expect("the daemon's socket closes").unwrap();
    let (mut nr, _nw) = tokio::io::split(near);
    tokio::time::timeout(T, nr.read_to_end(&mut buf)).await.expect("the laptop's connection ends").unwrap();
    cp.abort();
    let _ = cp.await;
}

type WorkerEnd = Secure<WsLink<tokio::net::TcpStream>>;

/// A worker's direct listener on 127.0.0.1 for one connection: IK under `worker`, then
/// `then` with the channel.
async fn fake_worker<F, Fut>(worker: &Keypair, then: F) -> (Endpoints, tokio::task::JoinHandle<()>)
where
    F: FnOnce(WorkerEnd) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let eps = Endpoints::from(l.local_addr().unwrap().to_string());
    let wk = worker.clone();
    let h = tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
        let Ok(dat_remote::noise::Accepted::Device(s, _)) = dat_remote::noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await else {
            panic!("a device handshake")
        };
        then(s).await
    });
    (eps, h)
}

async fn welcome(s: &mut WorkerEnd) {
    assert!(matches!(recv_ctl(s).await.unwrap(), Some(Ctl::Hello(_))));
    send_ctl(s, &Ctl::Welcome(Welcome { worker: "w".into(), release: None, proto: 4, update: None, relay_token: None })).await.unwrap();
}

/// Reads (pings, EOFs, bytes) until the laptop's side is gone.
async fn until_closed(s: &mut WorkerEnd) {
    while let Ok(Some(_)) = s.recv().await {}
}

fn pin(k: &Keypair) -> [u8; 32] {
    k.public.clone().try_into().unwrap()
}

fn hello3() -> Hello {
    Hello { proto: 4, ..Default::default() }
}

/// Dropping both halves ends the connection even when the worker never sends its EOF.
#[tokio::test]
async fn dropping_an_opened_connection_ends_it_whatever_the_worker_does() {
    let (worker, laptop) = (Keypair::generate(), Keypair::generate());
    let (eps, srv) = fake_worker(&worker, |mut s| async move {
        welcome(&mut s).await;
        until_closed(&mut s).await;
    })
    .await;
    let o = open_within(&eps, &pin(&worker), &laptop, &hello3(), T).await.unwrap();
    drop(o);
    tokio::time::timeout(T, srv).await.expect("dropping both halves closed the link").unwrap();
}

/// The laptop's EOF is a half-close: what the worker sends after it still arrives.
#[tokio::test]
async fn a_half_closed_opened_connection_still_reads() {
    let (worker, laptop) = (Keypair::generate(), Keypair::generate());
    let (eps, srv) = fake_worker(&worker, |mut s| async move {
        welcome(&mut s).await;
        loop {
            match s.recv().await.unwrap() {
                Some(Frame::Json(v)) if v == json!({"eof": true}) => break,
                Some(_) => {}
                None => panic!("closed before the laptop's EOF"),
            }
        }
        s.send(&Frame::Stream(b"late".to_vec())).await.unwrap();
        send_ctl(&mut s, &Ctl::Eof(true)).await.unwrap();
        until_closed(&mut s).await;
    })
    .await;
    let mut o = open_within(&eps, &pin(&worker), &laptop, &hello3(), T).await.unwrap();
    o.w.shutdown().await.unwrap();
    let mut got = vec![];
    tokio::time::timeout(T, o.r.read_to_end(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, b"late");
    drop(o);
    tokio::time::timeout(T, srv).await.expect("the link closed").unwrap();
}

/// A WebSocket server for one connection on `path` that never answers; says when the
/// laptop let go of the socket.
async fn silent(path: &'static str) -> (String, tokio::sync::oneshot::Receiver<()>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        let mut link = dat_remote::ws::accept_path(s, path).await.unwrap();
        while let Ok(Some(_)) = dat_remote::noise::Link::recv(&mut link).await {}
        let _ = tx.send(());
    });
    (addr, rx)
}

const ROOM: &str = "AAAAAAAAAAAAAAAAAAAAAA";

/// Dial, Noise and the whole hello (its send too) end by the deadline, and the socket is let go.
#[tokio::test]
async fn a_silent_worker_is_given_up_on_in_time() {
    let (worker, laptop) = (Keypair::generate(), Keypair::generate());
    let limit = Duration::from_millis(500);
    let (direct, direct_closed) = silent("/v1/worker").await;
    let (relay, relay_closed) = silent("/v1/dial/AAAAAAAAAAAAAAAAAAAAAA").await;
    let relay_only = Endpoints { direct: None, relay: Some((format!("ws://{relay}"), ROOM.into())) };
    for (eps, closed) in [(Endpoints::from(direct), direct_closed), (relay_only, relay_closed)] {
        let t0 = std::time::Instant::now();
        let r = tokio::time::timeout(T, open_within(&eps, &pin(&worker), &laptop, &hello3(), limit)).await.expect("the open ends by its deadline");
        assert!(r.is_err() && t0.elapsed() < Duration::from_secs(3), "{eps:?}: {:?}", t0.elapsed());
        tokio::time::timeout(T, closed).await.expect("the socket was let go").unwrap();
    }
    // A worker that completes Noise, then never reads: the hello's send stalls.
    let (go, gone) = tokio::sync::oneshot::channel::<()>();
    let (eps, srv) = fake_worker(&worker, |mut s| async move {
        let _ = gone.await;
        until_closed(&mut s).await;
    })
    .await;
    let big = Hello { proto: 4, images: [("pad".to_string(), "x".repeat(24 << 20))].into(), ..Default::default() };
    let t0 = std::time::Instant::now();
    let r = tokio::time::timeout(T, open_within(&eps, &pin(&worker), &laptop, &big, limit)).await.expect("a stalled hello send ends by the deadline");
    assert!(r.is_err() && t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    go.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(30), srv).await.expect("the socket was let go").unwrap();
}

#[tokio::test]
async fn a_silent_laptop_is_closed_after_worker_silence() {
    let (_laptop, worker) = secure_pair().await;
    let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
    let t0 = std::time::Instant::now();
    let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, std::future::pending()).await, Ended::Closed) });
    assert!(tokio::time::timeout(WORKER_SILENCE + T, wp).await.unwrap().unwrap());
    assert!(t0.elapsed() >= WORKER_SILENCE, "closed after {:?}", t0.elapsed());
}
