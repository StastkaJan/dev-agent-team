use super::*;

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
