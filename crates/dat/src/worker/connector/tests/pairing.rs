use super::*;

#[tokio::test]
async fn pairing_needs_the_owners_yes_and_then_ik_works() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    let (code, owner) = owner(w.root.path(), false, vec![true]).await;
    let reply = pair(&code, &laptop, "my-laptop").await.unwrap();
    assert_eq!(reply["proto"], json!(proto::VERSION));
    assert_eq!(reply["root"], json!(w.root.path().display().to_string()));
    let seen = seen(owner).await;
    assert_eq!(seen[0], CtlMsg::PairPending { attempt: 1, controller: "my-laptop".into(), fingerprint: dat_remote::noise::fingerprint(&laptop.public) });
    assert_eq!(reply["worker"], json!(cli::code_name(&hostname())));
    assert!(!files::dir(w.root.path()).join("pairing.json").exists(), "the code is consumed at the commit");
    w.open(&laptop, &w.endpoints(false, true)).await.expect("the laptop is a controller now");
}

#[tokio::test]
async fn a_declined_attempt_leaves_the_code_for_the_right_laptop() {
    let w = PairedWorker::start(true).await;
    let (thief, laptop) = (Keypair::generate(), Keypair::generate());
    let (code, owner) = owner(w.root.path(), false, vec![false, true]).await;
    let e = pair(&code, &thief, "thief").await.unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
    pair(&code, &laptop, "laptop").await.unwrap();
    assert_eq!(seen(owner).await.iter().filter(|m| matches!(m, CtlMsg::PairPending { .. })).count(), 2);
    assert!(w.open(&thief, &w.endpoints(false, true)).await.is_err());
}

#[tokio::test]
async fn a_lost_reply_is_answered_again_for_the_same_key_only() {
    let w = PairedWorker::start(true).await;
    let (laptop, other) = (Keypair::generate(), Keypair::generate());
    let (code, owner) = owner(w.root.path(), false, vec![true]).await;
    let first = pair(&code, &laptop, "laptop").await.unwrap();
    seen(owner).await;
    // The reply was lost (or the laptop crashed before saving): the same code again, no prompt.
    assert_eq!(pair(&code, &laptop, "laptop").await.unwrap(), first);
    let e = pair(&code, &other, "other").await.unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("code used")), "{e:#}");
}

#[tokio::test]
async fn nobody_confirming_refuses_and_pair_deletes_its_file() {
    let w = PairedWorker::start(true).await;
    let code = cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap();
    let e = pair(&code, &Keypair::generate(), "laptop").await.unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("nobody is confirming")), "{e:#}");
    // `dat worker pair` ends (here: its code expires at once) and removes pairing.json.
    tokio::time::timeout(Duration::from_secs(10), cli::pair_until(w.root.path(), opts(false), crate::db::now())).await.unwrap().unwrap_err();
    assert!(!files::dir(w.root.path()).join("pairing.json").exists());
}

#[tokio::test]
async fn a_second_controller_needs_replace_and_replace_revokes_the_old_one() {
    let w = PairedWorker::start(true).await;
    let (old, new) = (Keypair::generate(), Keypair::generate());
    w.admit(&old, "old").await;
    assert!(cli::make_code(w.root.path(), &opts(false), crate::db::now()).unwrap_err().to_string().contains("--replace"));
    let mut c = LineClient::hello(w.open(&old, &w.endpoints(false, true)).await.unwrap(), "x").await;
    c.send(&Msg::Start { id: "o1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
    c.recv().await;
    let (code, h) = owner(w.root.path(), true, vec![true]).await;
    pair(&code, &new, "new").await.unwrap();
    seen(h).await;
    assert!(c.recv_eventually_none().await, "the old controller's connection was closed");
    eventually(|| w.daemon.daemon.ops.status("o1").unwrap() == Some(Status::Cancelled)).await;
    assert!(w.open(&old, &w.endpoints(false, true)).await.is_err());
    w.open(&new, &w.endpoints(false, true)).await.unwrap();
    // The same laptop re-pairing with --replace revokes nothing.
    let mut c = LineClient::hello(w.open(&new, &w.endpoints(false, true)).await.unwrap(), "x").await;
    // job-1 belongs to the old key.
    let job = JobSpec { id: "job-new".into(), ..fake_job(&["x"; 50], 100) };
    c.send(&Msg::Start { id: "n1".into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
    c.recv().await;
    let (code, h) = owner(w.root.path(), true, vec![true]).await;
    pair(&code, &new, "new").await.unwrap();
    seen(h).await;
    assert_eq!(w.daemon.daemon.ops.status("n1").unwrap(), Some(Status::Running));
    c.send(&Msg::Ping(1)).await;
    assert_eq!(c.recv().await, Some(Msg::Pong(1)), "its connection lives on");
}

/// A laptop revoked a moment ago pairs again: the daemon's tombstone refuses its first
/// session, and the laptop hears why instead of a dropped link.
#[tokio::test]
async fn a_laptop_paired_again_at_once_hears_it_was_just_revoked() {
    let w = PairedWorker::start(true).await;
    let (a, b) = (Keypair::generate(), Keypair::generate());
    w.admit(&a, "a").await;
    let (code, h) = owner(w.root.path(), true, vec![true]).await;
    pair(&code, &b, "b").await.unwrap();
    seen(h).await;
    let (code, h) = owner(w.root.path(), true, vec![true]).await;
    pair(&code, &a, "a").await.unwrap();
    let told = format!("{:?}", seen(h).await.last());
    assert!(told.contains("removed a moment ago"), "the owner hears it too: {told}");
    let o = w.open(&a, &w.endpoints(false, true)).await.unwrap();
    let mut c = LineClient { r: BufReader::new(o.r), w: o.w };
    c.send(&Msg::hello("x")).await;
    match c.recv().await {
        Some(Msg::Error(e)) => assert!(e.contains("was just revoked") && e.contains("try again in a minute"), "{e}"),
        other => panic!("expected the tombstone's refusal, got {other:?}"),
    }
}

/// `unpaired` answers once the key is removed, before its connections are cut off from the
/// daemon and its ops cancelled (which can take the drain limit).
#[tokio::test]
async fn unpaired_answers_once_the_key_is_removed() {
    let w = PairedWorker::start(true).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    // No daemon session reads its first line meanwhile, so the daemon ends none of them.
    let hold = w.daemon.daemon.first_lines.write().await;
    let t0 = std::time::Instant::now();
    let unpaired = tokio::time::timeout(Duration::from_secs(20), link::unpair_client(&w.endpoints(false, true), &worker_key(&w), &laptop)).await.unwrap();
    assert!(unpaired.unwrap(), "answered within the laptop's 5 s");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty());
    drop(hold);
}

#[test]
fn an_endpoints_code_has_no_secret_and_is_allowed_with_a_controller() {
    let d = tempfile::tempdir().unwrap();
    cli::relay_init(d.path(), "ws://127.0.0.1:9", false, None).unwrap();
    Records { dir: &files::dir(d.path()), file: files::CONTROLLERS }.add("old", &[1; 32], 1).unwrap();
    let o = cli::PairOpts { replace: false, endpoints_only: true, direct: Some("10.0.0.2:7790".into()), json: true };
    let c = cli::make_code(d.path(), &o, 0).unwrap();
    assert!(!c.is_pairing() && c.direct.as_deref() == Some("10.0.0.2:7790"));
    assert!(!files::dir(d.path()).join("pairing.json").exists(), "nothing on the worker changes");
}

#[test]
fn a_code_takes_the_first_listen_address_a_laptop_can_dial() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("config/local/worker/profile.yaml");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\", \"[::]:7790\", \"192.168.1.20:7790\"]\n").unwrap();
    let o = cli::PairOpts { replace: false, endpoints_only: true, direct: None, json: true };
    assert_eq!(cli::make_code(d.path(), &o, 0).unwrap().direct.as_deref(), Some("192.168.1.20:7790"));
    std::fs::write(&p, "connector:\n  listen: [\"0.0.0.0:7790\"]\n").unwrap();
    let e = cli::make_code(d.path(), &o, 0).unwrap_err().to_string();
    assert!(e.contains("relay init") && e.contains("--direct"), "{e}");
}

#[tokio::test]
async fn a_second_pair_wait_is_refused_while_one_is_open() {
    let w = PairedWorker::start(false).await;
    let _first = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().err().unwrap();
    assert!(e.to_string().contains("another dat worker pair is waiting"), "{e:#}");
    let none = tempfile::tempdir().unwrap();
    let e = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(none.path(), false)).await.unwrap().err().unwrap();
    assert!(e.to_string().contains("systemctl --user start dat-worker-connector"), "{e:#}");
}

/// A `y` meant for a laptop that left never confirms the next one: each answer names its attempt.
#[tokio::test]
async fn a_stale_yes_never_approves_another_laptop() {
    let w = PairedWorker::start(true).await;
    let (mut s, code) = session(&w, 300).await;
    let a = attempt(&code, "a");
    let CtlMsg::PairPending { attempt: first, controller, .. } = next(&mut s).await else { panic!("a pending attempt") };
    assert_eq!(controller, "a");
    a.abort();
    let _ = a.await;
    assert_eq!(next(&mut s).await, CtlMsg::PairWithdrawn { attempt: first }, "the CLI hears the laptop left");
    let b = attempt(&code, "b");
    let CtlMsg::PairPending { attempt: second, controller, .. } = next(&mut s).await else { panic!("a pending attempt") };
    assert_eq!(controller, "b");
    assert_ne!(first, second);
    s.confirm(first, true).await.unwrap(); // the owner's late answer to a's prompt
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty(), "b was not committed");
    assert!(!b.is_finished(), "b still waits for its own answer");
    s.confirm(second, false).await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), b).await.unwrap().unwrap().unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
}

#[tokio::test]
async fn one_laptop_is_confirmed_at_a_time() {
    let w = PairedWorker::start(true).await;
    let (mut s, code) = session(&w, 300).await;
    let a = attempt(&code, "a");
    let CtlMsg::PairPending { attempt: first, .. } = next(&mut s).await else { panic!("a pending attempt") };
    let e = pair(&code, &Keypair::generate(), "b").await.unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("another laptop is being confirmed")), "{e:#}");
    s.confirm(first, true).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap();
    assert!(matches!(next(&mut s).await, CtlMsg::Paired { .. }));
}

#[tokio::test]
async fn a_code_that_expires_while_asked_is_refused_and_withdrawn() {
    let w = PairedWorker::start(true).await;
    let (mut s, code) = session(&w, 2).await;
    let a = attempt(&code, "a");
    let CtlMsg::PairPending { attempt: first, .. } = next(&mut s).await else { panic!("a pending attempt") };
    let e = tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("the code expired")), "{e:#}");
    assert_eq!(next(&mut s).await, CtlMsg::PairWithdrawn { attempt: first });
}

#[tokio::test]
async fn a_second_connector_leaves_the_first_ones_ctl_socket_alone() {
    let w = PairedWorker::start(false).await;
    let e = bind_ctl(w.root.path()).unwrap_err();
    assert!(e.to_string().contains("another connector is serving this root"), "{e:#}");
    tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().expect("the first connector still answers");
    // A dead socket file (a connector that crashed) is replaced.
    let d = tempfile::tempdir().unwrap();
    store::ensure_dir(&files::dir(d.path())).unwrap();
    drop(std::os::unix::net::UnixListener::bind(files::ctl_path(d.path())).unwrap());
    assert!(files::ctl_path(d.path()).exists());
    let _l = bind_ctl(d.path()).unwrap();
    // A connector starting at the same moment (it holds the lock, its socket isn't bound
    // yet) is never unlinked.
    let d = tempfile::tempdir().unwrap();
    store::ensure_dir(&files::dir(d.path())).unwrap();
    let held = bind_ctl(d.path()).unwrap();
    std::fs::remove_file(files::ctl_path(d.path())).unwrap();
    let e = bind_ctl(d.path()).unwrap_err();
    assert!(e.to_string().contains("another connector is serving this root"), "{e:#}");
    drop(held);
    // A process another test forks right now holds a copy of the lock's fd until it execs.
    let t0 = std::time::Instant::now();
    let _l = loop {
        match bind_ctl(d.path()) {
            Ok(l) => break l,
            Err(e) if t0.elapsed() < Duration::from_secs(2) && e.to_string().contains("is held") => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(e) => panic!("{e:#}"),
        }
    };
}

/// A laptop names itself; only the fingerprint is the worker's own. A name that holds a fake
/// fingerprint can't put it where the owner looks for the real one.
#[test]
fn a_laptops_name_cannot_pose_as_its_fingerprint() {
    let (real, fake) = ("9f9f-9f9f-9f9f-9f9f", "1a2b-3c4d-5e6f-7a8b");
    let name = controller_name(&format!("alice laptop key {fake}"), real);
    assert!(!name.contains(' '), "{name:?}");
    assert!(crate::worker::ops::valid_id(&name), "{name:?}");
    let p = cli::confirm_prompt(&name, real);
    assert!(p.starts_with(&format!("laptop key {real} (calls itself \"")), "{p}");
    assert!(p.ends_with("\"): pair it? [y/N] "), "{p}");
    assert_eq!(controller_name("Jiří's laptop", real), "Jiri-s-laptop");
    assert_eq!(controller_name("  ", real), real);
}

#[test]
fn a_dotted_hostname_makes_a_valid_code_name() {
    assert_eq!(cli::code_name("desk.lan"), "desk-lan");
    assert_eq!(cli::code_name("My Box.example.com"), "My-Box-example-com");
    assert_eq!(cli::code_name("desk-pc"), "desk-pc");
    assert_eq!(cli::code_name("..."), "worker");
    assert_eq!(cli::code_name(&"a".repeat(200)).len(), 128);
    for h in ["desk.lan", "x y", "...", "-a-"] {
        assert!(crate::worker::ops::valid_id(&cli::code_name(h)), "{h}");
    }
}

/// `dat worker pair` with its answers fed by hand: a line typed before the prompt answers nothing.
#[tokio::test]
async fn a_line_typed_before_the_prompt_answers_nothing() {
    let w = PairedWorker::start(true).await;
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tx.send("y".to_string()).await.unwrap();
    let root = w.root.path().to_path_buf();
    let p = tokio::spawn(async move { cli::pair_with(&root, opts(false), crate::db::now() + 300, cli::Answers::from_channel(rx)).await });
    let pending = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(p) = files::pending(w.root.path(), crate::db::now()) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pair writes its code");
    let (url, room) = w.relay.clone().unwrap();
    let code = WorkerCode {
        worker_pubkey: B64.encode(&w.key.public),
        secret: Some(pending.secret),
        exp: Some(pending.exp),
        relay: Some(url),
        room: Some(room),
        direct: None,
        name: cli::code_name(&hostname()),
    };
    let a = attempt(&code, "a");
    eventually(|| ctl::confirming(w.ctx())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(files::controllers(&files::dir(w.root.path())).list().unwrap().is_empty(), "the early y confirmed nothing");
    tx.send("n".to_string()).await.unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), a).await.unwrap().unwrap().unwrap_err();
    assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
    p.abort();
    let _ = p.await;
}

#[tokio::test]
async fn the_welcome_names_the_worker_as_its_code_does() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    assert_eq!(w.open(&laptop, &w.endpoints(true, false)).await.unwrap().welcome.worker, cli::code_name(&hostname()));
}

/// A code holder that completes XX and never sends `pair` holds a pairing slot, not a
/// pre-auth one: at most 4 at once per origin, and ordinary connections are still served.
#[tokio::test]
async fn withheld_pair_requests_are_bounded_and_block_nobody_else() {
    let w = PairedWorker::start(false).await;
    let (_s, code) = session(&w, 300).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let secret = code.secret_bytes().unwrap();
    let mut held = vec![];
    for _ in 0..8 {
        let link = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
        let s = dat_remote::noise::connect_pair_keys(link, &Keypair::generate(), &worker_key(&w), &secret, Purpose::Worker).await.unwrap();
        held.push(s);
    }
    let mut refused = 0;
    for s in held.iter_mut() {
        if let Ok(Ok(Some(Ctl::Refused { why }))) = tokio::time::timeout(Duration::from_secs(1), link::recv_ctl(s)).await {
            assert!(why.contains("too many pairing attempts"), "{why}");
            refused += 1;
        }
    }
    assert_eq!(refused, 4, "4 wait for their pair request, the others are turned away");
    w.open(&laptop, &w.endpoints(true, false)).await.expect("an ordinary connection is served meanwhile");
}
