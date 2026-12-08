use super::*;

#[tokio::test]
async fn controllers_rm_closes_the_connection_with_4401_and_cancels_the_op() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", false)).await.unwrap().unwrap();
    assert!(out.contains("cancelled 1"), "{out}");
    assert!(out.contains("the connector closed its connections"), "{out}");
    assert!(c.recv_eventually_none().await);
    assert_eq!(w.daemon.daemon.ops.status("r1").unwrap(), Some(Status::Cancelled));
    let e = w.open(&laptop, &w.endpoints(false, true)).await.err().unwrap();
    assert!(e.chain().any(|x| x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
    let e = cli::controllers_rm(w.root.path(), "laptop", false).await.unwrap_err();
    assert!(e.to_string().contains("no controller laptop"), "{e:#}");
}

#[tokio::test]
async fn keep_ops_leaves_the_op_running() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "r2".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", true)).await.unwrap().unwrap();
    assert!(out.contains("its ops run on"), "{out}");
    assert!(c.recv_eventually_none().await);
    assert_eq!(w.daemon.daemon.ops.status("r2").unwrap(), Some(Status::Running));
}

#[tokio::test]
async fn with_the_connector_stopped_rm_still_cancels_and_the_key_stays_out() {
    let mut w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "r3".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    w.stop_connector().await;
    let out = tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", false)).await.unwrap().unwrap();
    assert!(out.contains("the connector isn't running"), "{out}");
    assert_eq!(w.daemon.daemon.ops.status("r3").unwrap(), Some(Status::Cancelled));
    w.start_connector().await;
    assert!(w.open(&laptop, &w.endpoints(false, true)).await.is_err());
}

#[tokio::test]
async fn a_laptops_unpair_removes_it_and_cancels_its_ops() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "u1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    let key: [u8; 32] = w.key.public.clone().try_into().unwrap();
    let unpaired = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&w.endpoints(false, true), &key, &laptop)).await.unwrap();
    assert!(unpaired.unwrap());
    assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
    eventually(|| w.daemon.daemon.ops.status("u1").unwrap() == Some(Status::Cancelled)).await;
    assert!(c.recv_eventually_none().await, "its other connection was closed");
    assert!(w.open(&laptop, &w.endpoints(false, true)).await.is_err());
}

#[tokio::test]
async fn rekey_makes_a_new_key_and_removes_every_controller() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = cli::rekey(w.root.path(), false, false).await.unwrap_err().to_string();
    assert!(e.contains("--yes") && e.contains("laptop"), "{e}");
    let before = std::fs::read(files::key_path(w.root.path())).unwrap();
    let out = tokio::time::timeout(Duration::from_secs(20), cli::rekey(w.root.path(), false, true)).await.unwrap().unwrap();
    assert!(out.contains("restart"), "{out}");
    assert_ne!(std::fs::read(files::key_path(w.root.path())).unwrap(), before);
    assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
}

/// Rekey with a live connection and a running op: the old links close with 4401, the old
/// ops are cancelled (kept with --keep-ops), and after a connector restart only the new pin
/// connects.
#[tokio::test]
async fn rekey_closes_old_links_cancels_old_ops_and_only_the_new_pin_connects() {
    let hello = Hello { proto: proto::VERSION, ..Default::default() };
    for keep_ops in [false, true] {
        let mut w = PairedWorker::start(false).await;
        let laptop = Keypair::generate();
        w.admit(&laptop, "laptop").await;
        let old_pin = worker_key(&w);
        // A raw link too, to see its close code.
        let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
        let mut raw = dat_remote::noise::connect_ik(l, &laptop, &old_pin, Purpose::Worker).await.unwrap();
        link::client_hello(&mut raw, &hello).await.unwrap();
        let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(true, false)).await.unwrap(), "x").await;
        c.send(&Msg::Start { id: "k1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
        c.recv().await;
        // The raw link was just heard from: the worker's silence limit doesn't close it first.
        link::send_ctl(&mut raw, &Ctl::Ping(1)).await.unwrap();
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), link::tests::pong(&mut raw)).await.unwrap(), 1);
        tokio::time::timeout(Duration::from_secs(20), cli::rekey(w.root.path(), keep_ops, true)).await.unwrap().unwrap();
        // A keepalive the worker sent before the close may come first.
        let e = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match raw.recv().await {
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("closed without a refusal"),
                    Err(e) => break e,
                }
            }
        }).await.expect("the old link closes");
        assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
        assert!(c.recv_eventually_none().await, "the old RPC connection closed");
        if keep_ops {
            assert_eq!(w.daemon.daemon.ops.status("k1").unwrap(), Some(Status::Running), "--keep-ops");
        } else {
            eventually(|| w.daemon.daemon.ops.status("k1").unwrap() == Some(Status::Cancelled)).await;
        }
        w.stop_connector().await;
        w.start_connector().await;
        assert_ne!(worker_key(&w), old_pin, "the restarted connector serves the new key");
        w.admit(&laptop, "laptop").await; // paired again
        let e = link::open_client(&w.endpoints(true, false), &old_pin, &laptop, &hello).await.err().unwrap();
        let mismatch = e.chain().any(|x| x.is::<dat_remote::noise::KeyMismatch>() || x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "key mismatch"));
        assert!(mismatch, "{e:#}");
        w.open(&laptop, &w.endpoints(true, false)).await.expect("the new pin connects");
    }
}

/// A laptop that stops reading while its link is full can't hold up its own revocation:
/// the `unpaired` send gives up, and its running op is still cancelled.
#[tokio::test]
async fn an_unpaired_ack_that_cannot_go_out_still_cancels_the_ops() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(true, false)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "u2".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    // The worker's end of a link whose laptop never reads, filled until a send stalls.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let wk = w.key.clone();
    let srv = tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
        match noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await.unwrap() {
            Accepted::Device(s, _) => s,
            _ => panic!("a device handshake"),
        }
    });
    let link = dat_remote::ws::dial_path(&addr, "/v1/worker").await.unwrap();
    let _laptop_end = noise::connect_ik(link, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
    let (mut tx, _rx) = srv.await.unwrap().split();
    let mut full = false;
    for _ in 0..256 {
        let chunk = dat_remote::wire::Frame::Stream(vec![0; 1 << 20]);
        if tokio::time::timeout(Duration::from_millis(500), tx.send(&chunk)).await.is_err() {
            full = true;
            break;
        }
    }
    assert!(full, "the link filled up");
    let ctx = w.ctx_arc();
    tokio::time::timeout(Duration::from_secs(20), unpair(&ctx, &laptop.public, "laptop", tx)).await.expect("unpair ends although its ack can't go out");
    assert_eq!(w.daemon.daemon.ops.status("u2").unwrap(), Some(Status::Cancelled));
    assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty());
}

/// `unpair_client`'s hello errors after a failed direct leg say so, as `open_client`'s do.
#[tokio::test]
async fn an_unpair_hello_error_after_a_failed_direct_leg_is_marked() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    std::fs::remove_file(connector_socket_path(w.root.path())).unwrap();
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let eps = Endpoints { direct: Some(dead), ..w.endpoints(false, true) };
    let e = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&eps, &worker_key(&w), &laptop)).await.unwrap().unwrap_err();
    assert!(e.downcast_ref::<link::NoWelcome>().is_some(), "{e:#}");
    assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "{e:#}");
}

/// A key removed while it shook hands hears 4401 `unknown controller` at its hello, not an
/// unexplained close.
#[tokio::test]
async fn a_key_revoked_during_its_handshake_hears_4401() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
    let mut s = dat_remote::noise::connect_ik(l, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
    files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
    w.ctx().refresh().unwrap();
    let e = link::client_hello(&mut s, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_err();
    assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
}

/// A removed laptop's retry of its used code within the 5 minutes gets no saved `paired` reply.
#[tokio::test]
async fn a_removed_laptop_cannot_replay_its_pairing() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    let (code, h) = owner(w.root.path(), false, vec![true]).await;
    pair(&code, &laptop, "laptop").await.unwrap();
    seen(h).await;
    tokio::time::timeout(Duration::from_secs(20), cli::controllers_rm(w.root.path(), "laptop", true)).await.unwrap().unwrap();
    assert!(files::used(w.root.path(), crate::db::now()).is_empty(), "its retry record went with it");
    assert!(pair(&code, &laptop, "laptop").await.is_err());
}

#[tokio::test]
async fn controllers_lists_names_and_fingerprints_without_keys() {
    let d = tempfile::tempdir().unwrap();
    assert!(cli::controllers_text(d.path(), false).unwrap().contains("dat worker pair"));
    let k = Keypair::generate();
    files::controllers(&files::dir(d.path())).add("laptop", &k.public, 1_700_000_000).unwrap();
    let text = cli::controllers_text(d.path(), false).unwrap();
    assert!(text.starts_with("laptop  ") && text.contains(&dat_remote::noise::fingerprint(&k.public)) && text.contains("last seen never"), "{text}");
    let j: Value = serde_json::from_str(&cli::controllers_text(d.path(), true).unwrap()).unwrap();
    assert_eq!(j[0]["name"], json!("laptop"));
    assert_eq!(j[0]["fingerprint"], json!(dat_remote::noise::fingerprint(&k.public)));
    assert!(j[0].get("pubkey").is_none() && j[0].get("last_hs").is_none(), "{j}");
}
