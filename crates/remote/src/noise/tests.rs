use super::*;
use crate::testlink::{pipe, Mem};
use crate::wire::Frame;
use serde_json::json;

/// A check that admits only `pk`, at any stamp.
fn only(pk: Vec<u8>) -> impl FnOnce(&[u8], &Stamp) -> Result<(), &'static str> {
    move |k, _| {
        if k == pk {
            Ok(())
        } else {
            Err("unknown device")
        }
    }
}
fn nobody(_: &[u8], _: &Stamp) -> Result<(), &'static str> {
    Err("unknown device")
}

const T: std::time::Duration = std::time::Duration::from_secs(5);

#[test]
fn purposes_have_fixed_prologues() {
    assert_eq!(Purpose::Phone.prologue(), b"");
    assert_eq!(Purpose::Worker.prologue(), b"dat-worker/1");
}

#[tokio::test]
async fn ik_never_completes_across_purposes() {
    for (client, server) in [
        (Purpose::Phone, Purpose::Worker),
        (Purpose::Worker, Purpose::Phone),
    ] {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = phone.public.clone();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, server, only(pk), || None).await.is_err() }
        });
        let cl = tokio::time::timeout(T, connect_ik(c, &phone, &host.public, client))
            .await
            .unwrap();
        assert!(
            cl.is_err(),
            "{client:?} client vs {server:?} host: client must fail"
        );
        assert!(
            tokio::time::timeout(T, srv).await.unwrap().unwrap(),
            "{client:?} vs {server:?}: host must fail"
        );
    }
}

#[tokio::test]
async fn pairing_never_completes_across_purposes() {
    for (client, server) in [
        (Purpose::Phone, Purpose::Worker),
        (Purpose::Worker, Purpose::Phone),
    ] {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let secret = random32();
        let (c, s) = pipe();
        let srv = tokio::spawn({
            let host = host.clone();
            async move {
                accept(s, &host, server, nobody, || Some(secret))
                    .await
                    .is_err()
            }
        });
        let key: [u8; 32] = host.public.clone().try_into().unwrap();
        let cl = tokio::time::timeout(T, connect_pair_keys(c, &laptop, &key, &secret, client))
            .await
            .unwrap();
        assert!(cl.is_err(), "{client:?} vs {server:?}");
        assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
    }
}

#[tokio::test]
async fn worker_purpose_ik_and_pairing_work_end_to_end() {
    let (host, laptop) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let pk = laptop.public.clone();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Worker, only(pk), || None).await }
    });
    let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker)
        .await
        .unwrap();
    let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else {
        panic!("device")
    };
    cl.send(&Frame::Json(json!({"hi": 1}))).await.unwrap();
    assert_eq!(
        sv.recv().await.unwrap(),
        Some(Frame::Json(json!({"hi": 1})))
    );

    let secret = random32();
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await }
    });
    let key: [u8; 32] = host.public.clone().try_into().unwrap();
    connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker)
        .await
        .unwrap();
    assert!(matches!(srv.await.unwrap().unwrap(), Accepted::Pairing(_)));
}

#[tokio::test]
async fn a_known_device_gets_a_secure_channel_both_ways() {
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let pk = phone.public.clone();
    let server = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Phone, only(pk), || None).await }
    });
    let mut client = connect_ik_at(c, &phone, &host.public, [3; 12], Purpose::Phone)
        .await
        .unwrap();
    let Accepted::Device(mut srv, stamp) = server.await.unwrap().unwrap() else {
        panic!("not a device")
    };
    assert_eq!(stamp, [3; 12]);
    assert_eq!(srv.remote_key(), phone.public.as_slice());
    let big = Frame::Json(json!({"x": "y".repeat(150_000)}));
    client.send(&big).await.unwrap();
    assert_eq!(srv.recv().await.unwrap(), Some(big));
    srv.send(&Frame::Term {
        session: 3,
        data: b"ok".to_vec(),
    })
    .await
    .unwrap();
    assert_eq!(
        client.recv().await.unwrap(),
        Some(Frame::Term {
            session: 3,
            data: b"ok".to_vec()
        })
    );
}

#[tokio::test]
async fn an_unknown_device_is_refused() {
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let server = tokio::spawn({
        let host = host.clone();
        async move {
            accept(s, &host, Purpose::Phone, nobody, || None)
                .await
                .err()
                .unwrap()
                .to_string()
        }
    });
    let client = tokio::spawn(async move {
        connect_ik(c, &phone, &host.public, Purpose::Phone)
            .await
            .is_err()
    });
    assert_eq!(server.await.unwrap(), "unknown device");
    assert!(client.await.unwrap());
}

#[tokio::test]
async fn pairing_needs_the_secret_and_the_right_host() {
    use base64::Engine;
    let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    let secret = random32();
    let code = crate::pair::PairCode {
        addr: "x".into(),
        host_pubkey: b64(&host.public),
        secret: b64(&secret),
        exp: 0,
        relay: None,
        room: None,
    };
    // right secret
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Phone, nobody, || Some(secret)).await }
    });
    let mut cl = connect_pair(c, &phone, &code).await.unwrap();
    let Accepted::Pairing(mut sv) = srv.await.unwrap().unwrap() else {
        panic!()
    };
    assert_eq!(sv.remote_key(), phone.public.as_slice());
    cl.send(&Frame::Json(json!(1))).await.unwrap();
    assert_eq!(sv.recv().await.unwrap(), Some(Frame::Json(json!(1))));
    // wrong secret: the host can't decrypt msg3
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move {
            accept(s, &host, Purpose::Phone, nobody, || Some([9; 32]))
                .await
                .is_err()
        }
    });
    let _ = connect_pair(c, &phone, &code).await;
    assert!(srv.await.unwrap());
    // no pairing open
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move {
            accept(s, &host, Purpose::Phone, nobody, || None)
                .await
                .err()
                .unwrap()
                .to_string()
        }
    });
    let _ = connect_pair(c, &phone, &code).await;
    assert_eq!(srv.await.unwrap(), "no pairing open");
    // a different host answering
    let other = Keypair::generate();
    let (c, s) = pipe();
    tokio::spawn(async move {
        let _ = accept(s, &other, Purpose::Phone, nobody, || Some(secret)).await;
    });
    assert_eq!(
        connect_pair(c, &phone, &code)
            .await
            .err()
            .unwrap()
            .to_string(),
        "host key differs from the pairing code"
    );
}

#[test]
fn keys_persist_private() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("remote/host.key");
    let a = Keypair::load_or_create(&p).unwrap();
    let b = Keypair::load_or_create(&p).unwrap();
    assert_eq!((a.public.len(), a.public.clone()), (32, b.public));
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fingerprint(&[0xab; 32]), "abab-abab-abab-abab");
}

#[test]
fn racing_creators_agree_on_one_key() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("remote/host.key");
    let hs: Vec<_> = (0..8)
        .map(|_| {
            let p = p.clone();
            std::thread::spawn(move || Keypair::load_or_create(&p).unwrap().public)
        })
        .collect();
    let keys: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    let disk = Keypair::load_or_create(&p).unwrap().public;
    assert!(keys.iter().all(|k| *k == disk));
    let left: Vec<_> = std::fs::read_dir(p.parent().unwrap()).unwrap().collect();
    assert_eq!(left.len(), 1, "temp files left behind");
}

#[test]
fn an_inconsistent_key_file_is_refused() {
    use base64::Engine;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("host.key");
    let (a, b) = (Keypair::generate(), Keypair::generate());
    let e = base64::engine::general_purpose::STANDARD;
    std::fs::write(
        &p,
        json!({"private": e.encode(&a.private), "public": e.encode(&b.public)}).to_string(),
    )
    .unwrap();
    assert_eq!(
        Keypair::load_or_create(&p).unwrap_err().to_string(),
        "host.key is inconsistent"
    );
}

#[tokio::test]
async fn a_link_closing_mid_handshake_is_an_error() {
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    drop(c);
    assert_eq!(
        accept(s, &host, Purpose::Phone, |_, _| Ok(()), || None)
            .await
            .err()
            .unwrap()
            .to_string(),
        "closed during handshake"
    );
    let (c, s) = pipe();
    drop(s);
    assert_eq!(
        connect_ik(c, &phone, &host.public, Purpose::Phone)
            .await
            .err()
            .unwrap()
            .to_string(),
        "closed"
    );
}

#[tokio::test]
async fn bad_first_messages_are_refused() {
    let host = Keypair::generate();
    for first in [vec![], vec![b'Z', 1, 2, 3]] {
        let (mut c, s) = pipe();
        c.send(first).await.unwrap();
        assert!(
            accept(s, &host, Purpose::Phone, |_, _| Ok(()), || Some([1; 32]))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn a_tampered_message_kills_the_channel() {
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let pk = phone.public.clone();
    let server = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Phone, only(pk), || None).await }
    });
    let mut client = connect_ik(c, &phone, &host.public, Purpose::Phone)
        .await
        .unwrap();
    let Accepted::Device(mut srv, _) = server.await.unwrap().unwrap() else {
        panic!()
    };
    srv.link.tx.send(vec![7u8; 40]).unwrap(); // not a valid ciphertext
    assert!(client.recv().await.is_err());
    srv.send(&Frame::Json(json!(1))).await.unwrap(); // a good message afterwards
    let e = client.recv().await.unwrap_err().to_string();
    assert_eq!(e, "secure channel is closed after an error");
    assert!(client.send(&Frame::Json(json!(2))).await.is_err());
}

#[tokio::test]
async fn an_undecoded_code_is_an_error_not_a_panic() {
    let (c, _s) = pipe();
    let code = crate::pair::PairCode {
        addr: "x".into(),
        host_pubkey: "!".into(),
        secret: "SECRETVALUE".into(),
        exp: 0,
        relay: None,
        room: None,
    };
    let e = connect_pair(c, &Keypair::generate(), &code)
        .await
        .err()
        .unwrap();
    assert_eq!(e.to_string(), "bad pairing code");
    let dbg = format!("{code:?}");
    assert!(!dbg.contains("SECRETVALUE") && dbg.contains("<redacted>"));
}

/// Records what the phone sends, so a test can replay it.
struct Tap(Mem, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);
impl Link for Tap {
    async fn send(&mut self, m: Vec<u8>) -> anyhow::Result<()> {
        self.1.lock().unwrap().push(m.clone());
        self.0.send(m).await
    }
    async fn recv(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
        self.0.recv().await
    }
}

#[tokio::test]
async fn a_replayed_first_message_carries_the_old_stamp_and_is_refused() {
    let (host, phone) = (Keypair::generate(), Keypair::generate());
    // The host's rule: a stamp must be newer than the last one it accepted.
    let last = std::sync::Arc::new(std::sync::Mutex::new([0u8; 12]));
    let fresh = |last: std::sync::Arc<std::sync::Mutex<Stamp>>| {
        move |_: &[u8], s: &Stamp| {
            let mut l = last.lock().unwrap();
            if *s <= *l {
                return Err("replayed handshake");
            }
            *l = *s;
            Ok(())
        }
    };
    let sent = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let (host, f) = (host.clone(), fresh(last.clone()));
        async move { accept(s, &host, Purpose::Phone, f, || None).await.is_ok() }
    });
    let before = stamp_now();
    connect_ik(Tap(c, sent.clone()), &phone, &host.public, Purpose::Phone)
        .await
        .unwrap();
    assert!(srv.await.unwrap());
    assert!(
        *last.lock().unwrap() >= before,
        "the stamp is the phone's clock"
    );
    // Replay msg1 on a new link.
    let (mut c, s) = pipe();
    let msg1 = sent.lock().unwrap()[0].clone();
    c.send(msg1).await.unwrap();
    let e = accept(s, &host, Purpose::Phone, fresh(last.clone()), || None)
        .await
        .err()
        .unwrap()
        .to_string();
    assert_eq!(e, "replayed handshake");
    // A fresh handshake from the same phone still gets in.
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let (host, f) = (host.clone(), fresh(last.clone()));
        async move { accept(s, &host, Purpose::Phone, f, || None).await.is_ok() }
    });
    connect_ik(c, &phone, &host.public, Purpose::Phone)
        .await
        .unwrap();
    assert!(srv.await.unwrap());
}

#[test]
fn stamps_sort_by_time() {
    let a = stamp_now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    assert!(stamp_now() > a);
    assert_eq!(
        u64::from_be_bytes(a[..8].try_into().unwrap()) as i64 / 10,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            / 10
    );
}

struct Telling(Mem, std::sync::Arc<std::sync::Mutex<Option<String>>>);
impl Link for Telling {
    async fn send(&mut self, m: Vec<u8>) -> Result<()> {
        self.0.send(m).await
    }
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        self.0.recv().await
    }
    async fn refuse(&mut self, reason: &str) {
        *self.1.lock().unwrap() = Some(reason.into())
    }
}

#[tokio::test]
async fn a_worker_says_key_mismatch_to_a_laptop_that_pinned_another_key() {
    for (purpose, told, told_pair) in [
        (
            Purpose::Worker,
            Some("key mismatch".to_string()),
            Some("no pairing open".to_string()),
        ),
        (Purpose::Phone, None, None),
    ] {
        let (host, other, laptop) =
            (Keypair::generate(), Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let said = std::sync::Arc::new(std::sync::Mutex::new(None));
        let srv = tokio::spawn({
            let (host, said) = (host.clone(), said.clone());
            async move {
                accept(Telling(s, said), &host, purpose, |_, _| Ok(()), || None)
                    .await
                    .is_err()
            }
        });
        let cl = tokio::time::timeout(T, connect_ik(c, &laptop, &other.public, purpose))
            .await
            .unwrap();
        assert!(cl.is_err());
        assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
        assert_eq!(*said.lock().unwrap(), told, "{purpose:?}");

        // A pairing attempt while none is open.
        let (c, s) = pipe();
        let said = std::sync::Arc::new(std::sync::Mutex::new(None));
        let srv = tokio::spawn({
            let (host, said) = (host.clone(), said.clone());
            async move {
                accept(Telling(s, said), &host, purpose, |_, _| Ok(()), || None)
                    .await
                    .is_err()
            }
        });
        let key: [u8; 32] = host.public.clone().try_into().unwrap();
        let cl = tokio::time::timeout(
            T,
            connect_pair_keys(c, &laptop, &key, &random32(), purpose),
        )
        .await
        .unwrap();
        assert!(cl.is_err());
        assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
        assert_eq!(*said.lock().unwrap(), told_pair, "pair {purpose:?}");
    }
}

/// XXpsk3 mixes the PSK in at msg3: a laptop with another code's secret gets through msg2,
/// and a worker tells it why msg3 failed; a phone host just drops the link.
#[tokio::test]
async fn a_worker_refuses_a_pairing_under_another_secret() {
    for (purpose, told) in [
        (Purpose::Worker, Some("code used or expired".to_string())),
        (Purpose::Phone, None),
    ] {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let said = std::sync::Arc::new(std::sync::Mutex::new(None));
        let srv = tokio::spawn({
            let (host, said) = (host.clone(), said.clone());
            async move {
                accept(Telling(s, said), &host, purpose, nobody, || Some(random32()))
                    .await
                    .is_err()
            }
        });
        let key: [u8; 32] = host.public.clone().try_into().unwrap();
        let _ = tokio::time::timeout(
            T,
            connect_pair_keys(c, &laptop, &key, &random32(), purpose),
        )
        .await
        .unwrap();
        assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
        assert_eq!(*said.lock().unwrap(), told, "{purpose:?}");
    }
}

#[tokio::test]
async fn a_reply_that_does_not_decrypt_is_a_key_mismatch() {
    // A responder that answers msg1 with garbage stands in for "another machine".
    let (laptop, pinned) = (Keypair::generate(), Keypair::generate());
    let (c, mut s) = pipe();
    let srv = tokio::spawn(async move {
        let _ = s.recv().await;
        s.send(vec![7; 96]).await.unwrap();
    });
    let e = tokio::time::timeout(T, connect_ik(c, &laptop, &pinned.public, Purpose::Worker))
        .await
        .unwrap()
        .err()
        .expect("the reply is garbage");
    assert!(e.downcast_ref::<KeyMismatch>().is_some(), "{e:#}");
    srv.await.unwrap();
    let secret = random32();
    let (host, wrong) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move {
            let _ = accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await;
        }
    });
    let key: [u8; 32] = wrong.public.clone().try_into().unwrap();
    let e = connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker)
        .await
        .err()
        .expect("another host key");
    assert!(
        e.downcast_ref::<KeyMismatch>().is_some()
            && e.to_string() == "host key differs from the pairing code"
    );
    srv.abort();
    let _ = srv.await;
}

#[tokio::test]
async fn a_capped_secure_channel_refuses_a_big_json_message() {
    let (host, laptop) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let pk = laptop.public.clone();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Worker, only(pk), || None).await }
    });
    let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker)
        .await
        .unwrap();
    let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else {
        panic!("device")
    };
    sv.cap_json(64 << 10);
    cl.send(&Frame::Json(json!({"a": "x".repeat(70_000)})))
        .await
        .unwrap();
    assert!(sv.recv().await.is_err());
}

#[tokio::test]
async fn split_halves_never_wait_on_each_other() {
    let (host, laptop) = (Keypair::generate(), Keypair::generate());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let pk = laptop.public.clone();
    let srv = tokio::spawn({
        let host = host.clone();
        async move {
            let (s, _) = l.accept().await.unwrap();
            let link = crate::ws::accept_path(s, "/v1/worker").await.unwrap();
            match accept(link, &host, Purpose::Worker, only(pk), || None).await {
                Ok(Accepted::Device(sec, _)) => sec,
                _ => panic!("device"),
            }
        }
    });
    let link = crate::ws::dial_path(&addr, "/v1/worker").await.unwrap();
    let cl = connect_ik(link, &laptop, &host.public, Purpose::Worker)
        .await
        .unwrap();
    let sv = srv.await.unwrap();
    const N: usize = 8 << 20;
    // Each side sends N bytes, and reads nothing until its own send is done.
    async fn side(sec: Secure<crate::ws::WsLink<impl AsyncRw>>) {
        let (mut tx, mut rx) = sec.split();
        let sender = tokio::spawn(async move {
            let chunk = vec![5u8; 1 << 20];
            for _ in 0..N / chunk.len() {
                tx.send(&Frame::Stream(chunk.clone())).await.unwrap();
            }
            tx
        });
        let mut got = 0;
        while got < N {
            match rx.recv().await.unwrap() {
                Some(Frame::Stream(b)) => got += b.len(),
                other => panic!("{other:?}"),
            }
        }
        let _tx = sender.await.unwrap();
    }
    trait AsyncRw: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {}
    impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> AsyncRw
        for T
    {
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        futures_util::future::join(side(cl), side(sv)),
    )
    .await
    .expect("both directions complete");
}
