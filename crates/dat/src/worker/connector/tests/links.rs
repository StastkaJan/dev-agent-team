use super::*;

#[tokio::test]
async fn a_paired_laptop_runs_an_op_through_the_relay_and_the_daemon_knows_its_key() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let o = w.open(&laptop, &w.endpoints(false, true)).await.unwrap();
    assert_eq!(o.via, Via::Relay);
    assert_eq!(o.welcome.proto, proto::VERSION);
    let mut c = LineClient::hello(o, "laptop-a:/a").await;
    let out = c.run("op1", "agent_job", serde_json::to_value(fake_job(&["l0", "l1"], 0)).unwrap()).await.unwrap();
    assert_eq!(out["output"], json!({"status": "done"}));
    assert_eq!(w.daemon.daemon.ops.meta("op1").unwrap().owner, Some(proto::key_principal(&laptop.public)));
    let c = Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap();
    assert!(c[0].last_seen.is_some(), "the connection was recorded");
}

#[tokio::test]
async fn the_direct_listener_takes_the_same_handshake_and_only_its_path() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let o = w.open(&laptop, &w.endpoints(true, false)).await.unwrap();
    assert_eq!(o.via, Via::Direct);
    LineClient::hello(o, "x").await;
    let e = dat_remote::ws::dial_path(&w.direct, "/v1").await.err().unwrap();
    assert!(dat_remote::endpoint::upgrade_required(&e));
}

#[tokio::test]
async fn a_wrong_machine_at_the_direct_address_falls_back_to_the_relay() {
    let w = PairedWorker::start(true).await;
    let other = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let eps = Endpoints { direct: Some(other.direct.clone()), ..w.endpoints(false, true) };
    let o = w.open(&laptop, &eps).await.unwrap();
    assert_eq!(o.via, Via::Relay);
    assert!(o.direct_failed);
    assert_eq!(other.daemon.daemon.sessions_opened(), 0, "the other worker's daemon saw nothing");
}

#[tokio::test]
async fn an_unpaired_laptop_is_refused_before_any_byte_reaches_the_daemon() {
    let w = PairedWorker::start(true).await;
    let stranger = Keypair::generate();
    let e = w.open(&stranger, &w.endpoints(false, true)).await.err().unwrap();
    assert!(e.chain().any(|c| c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
    assert_eq!(w.daemon.daemon.sessions_opened(), 0);
}

#[tokio::test]
async fn a_relay_that_splices_to_another_connector_is_a_key_mismatch() {
    let (a, b) = (PairedWorker::start(true).await, PairedWorker::start(true).await);
    let laptop = Keypair::generate();
    a.admit(&laptop, "laptop").await;
    b.admit(&laptop, "laptop").await;
    // a's pin, b's room: what a relay that connects the laptop to another machine does.
    let e = link::open_client(&b.endpoints(false, true), &worker_key(&a), &laptop, &Hello { proto: proto::VERSION, ..Default::default() })
        .await
        .err()
        .unwrap();
    let mismatch = e.chain().any(|c| {
        c.downcast_ref::<dat_remote::noise::KeyMismatch>().is_some()
            || c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "key mismatch")
    });
    assert!(mismatch, "{e:#}");
    assert_eq!(b.daemon.daemon.sessions_opened(), 0, "no RPC byte was sent");
}

#[tokio::test]
async fn another_protocol_is_refused_at_the_connector_hello() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = link::open_client(&w.endpoints(true, false), &worker_key(&w), &laptop, &Hello { proto: 2, ..Default::default() })
        .await
        .err()
        .unwrap();
    let r = e.downcast_ref::<link::Refusal>().expect("a typed refusal");
    assert_eq!(r.0.kind, "no_updater");
    assert_eq!(w.daemon.daemon.sessions_opened(), 0);
}

#[tokio::test]
async fn a_connector_restart_drops_connections_but_not_ops() {
    let mut w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "long".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
    c.recv().await;
    w.stop_connector().await;
    assert!(c.recv_eventually_none().await, "the laptop's connection ended");
    w.start_connector().await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Follow { id: "long".into(), from_seq: 0 }).await;
    assert!(c.follow_to_end("long").await.1.is_ok(), "the op ran on and is followed again");
}

#[tokio::test]
async fn large_lines_pass_both_ways() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    let mut job = fake_job(&["x"], 0);
    job.input["pad"] = json!("p".repeat(3_500_000)); // one start line of about 3.5 MiB, under LINE_MAX
    let out = c.run("big", "agent_job", serde_json::to_value(job).unwrap()).await.unwrap();
    assert_eq!(out["output"]["pad_len"], json!(3_500_000));
}

/// Only admission is bounded by `tuning.handshake` (2 s in the fixture): a connection lives on.
#[tokio::test]
async fn a_connection_outlives_the_handshake_limit() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    c.send(&Msg::Ping(9)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(9)));
}

#[tokio::test]
async fn a_connector_with_neither_relay_nor_listener_says_so() {
    let d = tempfile::tempdir().unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), serve(d.path(), Listen::FromProfile, Tuning::default())).await.unwrap().unwrap_err();
    assert!(e.to_string().starts_with("nothing to serve"), "{e:#}");
}

/// Decision 9: a hand-edited relay.json with a token on a non-wss URL starts no relay loop; with no
/// direct listener either, the connector fails as one with nothing to serve.
#[tokio::test]
async fn a_refused_token_url_without_direct_listeners_fails() {
    let d = tempfile::tempdir().unwrap();
    let secret = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, dat_remote::noise::random32());
    let cfg = files::RelayCfg { url: "ws://relay.example".into(), secret, token: Some(dat_org::token::new_token("oaaaaaaaaaaaa")),
                                token_id: None, token_expires_at: None, token_set_at: None };
    files::write_relay(d.path(), &cfg).unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), serve(d.path(), Listen::FromProfile, Tuning::default())).await.unwrap().unwrap_err();
    assert!(e.to_string().starts_with("nothing to serve"), "{e:#}");
    assert!(!format!("{e:#}").contains(cfg.token.as_deref().unwrap()));
}

/// A revocation's entry point (Tasks 5-6): the key's pumps close with 4401, and `sever`
/// returns once the daemon ended the key's sessions, long before its drain limit.
#[tokio::test]
async fn a_revoked_key_is_cut_off_from_the_daemon() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
    c.recv().await;
    assert_eq!(w.ctx().sever(b"not a controller").await, 0);
    files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
    w.ctx().refresh().unwrap();
    let t0 = std::time::Instant::now();
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), w.ctx().sever(&laptop.public)).await.unwrap(), 1);
    assert!(t0.elapsed() < DRAIN_LIMIT - Duration::from_secs(2), "the daemon closed its side: {:?}", t0.elapsed());
    assert!(c.recv_eventually_none().await, "the laptop's connection ended");
    assert_eq!(w.ctx().sever(&laptop.public).await, 0, "nothing of the key is left");
}

/// Another worker at the direct address and no owner on the room: the relay leg decides, and
/// nothing in the error says "key mismatch" or 4401 (spec §8: direct wrong machine → none).
#[tokio::test]
async fn a_wrong_direct_machine_never_decides_the_outcome() {
    let (w, other) = (PairedWorker::start(true).await, PairedWorker::start(false).await);
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let eps = Endpoints { direct: Some(other.direct.clone()), relay: Some((w.relay.clone().unwrap().0, "AAAAAAAAAAAAAAAAAAAAAA".into())) };
    let e = link::open_client(&eps, &worker_key(&w), &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.err().unwrap();
    assert!(!e.chain().any(|c| c.is::<dat_remote::ws::Refused>() || c.is::<dat_remote::noise::KeyMismatch>()), "{e:#}");
    // A context layer is found by downcasting the error itself, not its `chain()` items.
    assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "the direct failure is reported");
}

/// A stale direct address that now answers 426 (it serves something else) is no verdict:
/// the laptop still reaches its worker through the relay.
#[tokio::test]
async fn a_direct_426_still_falls_back_to_the_relay() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let other = tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let _ = dat_remote::ws::accept_path(s, "/v1").await;
        }
    });
    let o = w.open(&laptop, &Endpoints { direct: Some(addr), ..w.endpoints(false, true) }).await.unwrap();
    assert_eq!(o.via, Via::Relay);
    assert!(o.direct_failed);
    other.abort();
    let _ = other.await;
}

/// A hello refusal through the relay after a failed direct leg keeps its type and says
/// the direct leg failed (R1c remembers the dead path across refusals).
#[tokio::test]
async fn a_refusal_after_a_failed_direct_leg_keeps_both() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let eps = Endpoints { direct: Some(dead), ..w.endpoints(false, true) };
    let e = link::open_client(&eps, &worker_key(&w), &laptop, &Hello { proto: 2, ..Default::default() }).await.err().unwrap();
    assert_eq!(e.downcast_ref::<link::Refusal>().map(|r| r.0.kind.as_str()), Some("no_updater"), "{e:#}");
    assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "{e:#}");
}
