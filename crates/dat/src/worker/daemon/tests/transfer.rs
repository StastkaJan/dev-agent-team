use super::*;

#[tokio::test]
async fn box_files_take_exactly_the_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("f1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 10, "mode": 420}]}))).await;
    c.send(&Msg::Follow { id: "f1".into(), from_seq: 0 }).await;
    loop {
        match c.recv().await {
            Some(Msg::Event { data, .. }) if data == json!({"files": "send"}) => break,
            Some(_) => {}
            None => panic!("the daemon hung up before asking for the files"),
        }
    }
    c.send(&Msg::chunk("f1", 0, b"short")).await;
    c.send(&Msg::chunk_eof("f1", 1)).await;
    let (_, r) = c.follow_to_end("f1").await;
    let e = r.unwrap_err();
    assert!(e.contains("5 bytes arrived"), "{e}");
    assert!(!tmp.path().join("data/worker/files/K-1").exists());
    // Paths that leave the worktree, or sizes over the caps: refused before any byte moves.
    let big = crate::worker::files::MAX_FILE_BYTES + 1;
    for (id, files) in [("f2", json!([{"rel": "../x", "size": 1, "mode": 420}])), ("f3", json!([{"rel": "a", "size": big, "mode": 420}])),
        ("f4", json!([{"rel": "a:b", "size": 1, "mode": 420}]))] {
        let e = c.run(id, "box_files", json!({"key": "K-1", "files": files})).await.unwrap_err();
        assert!(e.contains("files:"), "{id}: {e}");
    }
    assert!(c.run("f5", "box_files", json!({"key": "../K", "files": []})).await.unwrap_err().contains("invalid box key"));
}

#[tokio::test]
async fn blob_put_checks_the_digest_and_a_dropped_session_leaves_no_part() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut c = Client::hello(&sock).await;
    let bad = crate::worker::proto::BlobRef { sha256: "0".repeat(64), ..crate::worker::proto::BlobRef::of("blob1", b"abc") };
    c.send(&start("p1", "blob_put", serde_json::to_value(&bad).unwrap())).await;
    files_asked_for(&mut c, "p1", "blob").await;
    c.send(&Msg::chunk("p1", 0, b"abc")).await;
    c.send(&Msg::chunk_eof("p1", 1)).await;
    let (_, res) = c.follow_to_end("p1").await;
    assert!(res.unwrap_err().contains("digest"));
    // A second upload stops halfway when its connection drops.
    let good = crate::worker::proto::BlobRef::of("blob2", b"abcdef");
    let mut c2 = Client::hello(&sock).await;
    c2.send(&start("p2", "blob_put", serde_json::to_value(&good).unwrap())).await;
    files_asked_for(&mut c2, "p2", "blob").await;
    c2.send(&Msg::chunk("p2", 0, b"abc")).await;
    drop(c2);
    let blobs = tmp.path().join("data/worker/blobs");
    for _ in 0..100 {
        if std::fs::read_dir(&blobs).map_or(0, |d| d.count()) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(std::fs::read_dir(&blobs).map_or(0, |d| d.count()), 0, "nothing is left of either upload");
    let mut c3 = Client::hello(&sock).await;
    let huge = crate::worker::proto::BlobRef { size: crate::worker::proto::BLOB_MAX + 1, ..good };
    assert!(c3.run("p3", "blob_put", serde_json::to_value(&huge).unwrap()).await.unwrap_err().contains("256 MiB"));
}

#[tokio::test]
async fn box_files_are_capped_as_chunks_arrive_and_fed_by_their_session_only() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut a = Client::hello(&sock).await;
    let mut b = Client::hello(&sock).await;
    // A laptop that declares 4 bytes and sends more: the chunk is refused before it is queued.
    a.send(&start("g1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 4, "mode": 420}]}))).await;
    files_asked_for(&mut a, "g1", "files").await;
    a.send(&Msg::chunk("g1", 0, b"CANARY-overflow-sekrit")).await;
    let (events, r) = a.follow_to_end("g1").await;
    let e = r.unwrap_err();
    assert!(e.contains("stopped after 0 of 4 bytes"), "{e}");
    assert!(events.iter().any(|(_, v)| v["tunnel_error"]["error"] == "more bytes than its manifest declares"), "{events:?}");
    assert!(!tmp.path().join("data/worker/files/K-1").exists());
    // Another session's chunks are no chunks of this op.
    a.send(&start("g2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 4, "mode": 420}]}))).await;
    files_asked_for(&mut a, "g2", "files").await;
    b.send(&Msg::chunk("g2", 0, b"EVIL")).await;
    assert_eq!(b.recv().await, Some(Msg::chunk_eof("g2", 0)), "the op is unknown to another session");
    a.send(&Msg::chunk("g2", 0, b"A=1\n")).await;
    a.send(&Msg::chunk_eof("g2", 1)).await;
    let (_, r) = a.follow_to_end("g2").await;
    assert_eq!(r.unwrap(), json!({"files": 1, "bytes": 4}));
    assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1\n");
    // A key of another laptop is refused before anything is asked for.
    let mut other = Client::hello_as(&sock, "laptop-b").await;
    let e = other.run("g3", "box_files", json!({"key": "K-1", "files": []})).await.unwrap_err();
    assert!(e.contains("another laptop"), "{e}");
    // Contents never reach the op store: events, results, errors.
    for f in files_under(&tmp.path().join("data/worker/ops")) {
        let text = String::from_utf8_lossy(&std::fs::read(&f).unwrap()).into_owned();
        assert!(!text.contains("CANARY") && !text.contains("EVIL") && !text.contains("A=1"), "{} holds contents", f.display());
    }
}

#[tokio::test]
async fn the_daemon_builds_no_laptop_shipped_images() {
    // Setup builds over the owner's shell (`dat worker setup-image`), never over the RPC:
    // a laptop-shipped dat/egress would run on the worker host (spec §11a).
    let tmp = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    crate::worker::testing::fake_docker_path(bin.path());
    let docker = bin.path().join("docker");
    let _d = spawn_with_docker(tmp.path(), Arc::new(FakeExecutor), docker.to_str().unwrap()).await.unwrap();
    let (r, w) = tokio::net::UnixStream::connect(socket_path(tmp.path())).await.unwrap().into_split();
    let mut c = crate::worker::client::ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap();
    let tar = Arc::new(crate::worker::setup::ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]));
    let args = json!({"image": "dat/egress", "size": tar.len(), "digest": crate::worker::digest(&tar)});
    let e = c.call("setup_image", args, Some(tar), |_| {}).await.unwrap_err().to_string();
    assert!(e.contains("unknown op setup_image"), "{e}");
    let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap_or_default();
    assert!(!log.lines().any(|l| l.starts_with("build ")), "{log}");
}

#[tokio::test]
async fn staging_takes_the_keys_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    // A gate of K-1 holds its turn: the shipment waits until it is over.
    let turn = d.daemon.turn("K-1").await;
    c.send(&start("h1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
    files_asked_for(&mut c, "h1", "files").await;
    c.send(&Msg::chunk("h1", 0, b"A=1")).await;
    c.send(&Msg::chunk_eof("h1", 1)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.daemon.ops.status("h1").unwrap(), Some(Status::Running));
    assert!(!tmp.path().join("data/worker/files/K-1").exists(), "nothing staged during another's turn");
    drop(turn);
    assert_eq!(c.follow_to_end("h1").await.1.unwrap(), json!({"files": 1, "bytes": 3}));
    assert!(tmp.path().join("data/worker/files/K-1/0").is_file());
    // A key that stays busy: the shipment gives up after its deadline, its buffer with it.
    let turn = d.daemon.turn("K-1").await;
    c.send(&start("h2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
    files_asked_for(&mut c, "h2", "files").await;
    c.send(&Msg::chunk("h2", 0, b"B=2")).await;
    c.send(&Msg::chunk_eof("h2", 1)).await;
    let e = c.follow_to_end("h2").await.1.unwrap_err();
    assert!(e.contains("stayed busy"), "{e}");
    drop(turn);
    assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1");
    assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE, "every slot is back");
}

#[tokio::test]
async fn a_worker_box_copies_under_the_daemons_staging_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    // `stack::ensure` locks by the executor's staging dir; the daemon by key. One lock.
    let staged = crate::worker::files::staged_dir(tmp.path(), "K-1").unwrap();
    let held = d.daemon.staging_lock("K-1").await;
    let wait = tokio::time::timeout(Duration::from_millis(200), crate::worker::files::staging_lock(&staged));
    assert!(wait.await.is_err(), "a box copy waits for a removal or shipment in progress");
    drop(held);
    let copy = crate::worker::files::staging_lock(&staged).await;
    assert!(tokio::time::timeout(Duration::from_millis(200), d.daemon.drop_staged("K-1")).await.is_err(), "and vice versa");
    drop(copy);
    let other = crate::worker::files::staging_lock(&crate::worker::files::staged_dir(tmp.path(), "K-2").unwrap()).await;
    d.daemon.drop_staged("K-1").await;
    drop(other);
}

#[tokio::test]
async fn shipments_at_once_are_capped_worker_wide() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    // Four shipments in flight (any laptops'): a fifth waits for a slot, without asking for bytes.
    let busy = d.daemon.files_slots.sem.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
    c.send(&start("s1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
    c.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(d.daemon.ops.next_seq("s1").unwrap(), 0, "no bytes are asked for while every slot is taken");
    drop(busy);
    loop {
        match c.recv().await {
            Some(Msg::Event { data, .. }) if data == json!({"files": "send"}) => break,
            Some(_) => {}
            None => panic!("hung up"),
        }
    }
    c.send(&Msg::chunk("s1", 0, b"A=1")).await;
    c.send(&Msg::chunk_eof("s1", 1)).await;
    assert!(c.follow_to_end("s1").await.1.is_ok());
    // And one that never gets a slot fails after `FILES_WAIT`, saying why.
    let busy = d.daemon.files_slots.sem.clone().acquire_many_owned(FILES_AT_ONCE as u32).await.unwrap();
    let t = std::time::Instant::now();
    let e = c.run("s2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]})).await.unwrap_err();
    assert!(e.contains("4 shipments at once"), "{e}");
    assert!(t.elapsed() >= FILES_WAIT);
    drop(busy);
    // Real shipments take slots: five at once, the fifth waits for one to end.
    let mut ids = vec![];
    for i in 0..FILES_AT_ONCE {
        let id = format!("p{i}");
        c.send(&start(&id, "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
        files_asked_for(&mut c, &id, "files").await;
        ids.push(id);
    }
    assert_eq!(d.daemon.files_slots.sem.available_permits(), 0);
    c.send(&start("p9", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(d.daemon.ops.next_seq("p9").unwrap(), 0, "the fifth waits");
    for id in &ids {
        c.send(&Msg::chunk(id, 0, b"A=1")).await;
        c.send(&Msg::chunk_eof(id, 1)).await;
        assert!(c.follow_to_end(id).await.1.is_ok());
    }
    c.send(&start("p9", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 3, "mode": 420}]}))).await;
    files_asked_for(&mut c, "p9", "files").await;
    c.send(&Msg::chunk("p9", 0, b"A=1")).await;
    c.send(&Msg::chunk_eof("p9", 1)).await;
    assert!(c.follow_to_end("p9").await.1.is_ok());
    assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE);
}

#[test]
fn transfer_deadlines_scale_with_size_on_paired_sessions() {
    let rate = 64 << 10;
    let (blob, files) = (Duration::from_secs(600), Duration::from_secs(120));
    assert_eq!(scaled_by(blob, 1 << 20, rate), blob, "a 1 MiB blob keeps the LAN deadline");
    assert_eq!(scaled_by(blob, 256 << 20, rate).as_secs(), 5462, "a 256 MiB blob gets about 91 minutes");
    assert_eq!(scaled_by(files, 8 << 20, rate).as_secs(), 171, "an 8 MiB files: shipment");
    assert_eq!(slot_lifetime(blob, false), FILES_WAIT + blob + FINISH_MARGIN);
    assert_eq!(slot_lifetime(files, true), FILES_WAIT + files + FILES_DEADLINE + FINISH_MARGIN);
}

#[tokio::test]
async fn a_paired_upload_waits_for_the_latest_holder_and_an_ssh_one_does_not() {
    let slots = Slots::new(1);
    let held = slots.acquire(false, Duration::from_secs(10)).await.ok().unwrap();
    let t = tokio::time::Instant::now();
    assert_eq!(slots.acquire(false, Duration::from_secs(1)).await.err(), Some(FILES_WAIT), "ssh: FILES_WAIT, then try again later");
    assert!(t.elapsed() >= FILES_WAIT && t.elapsed() < FILES_WAIT + Duration::from_secs(1));
    let s = slots.clone();
    let waiter = tokio::spawn(async move { s.acquire(true, Duration::from_secs(1)).await.is_ok() });
    tokio::time::sleep(FILES_WAIT + Duration::from_millis(500)).await; // past the ssh bound
    drop(held);
    assert!(waiter.await.unwrap(), "the paired upload got the slot after FILES_WAIT");
}

#[tokio::test]
async fn a_paired_wait_that_runs_out_says_how_long_it_was() {
    let slots = Slots::new(1);
    let _held = slots.acquire(false, FILES_WAIT + Duration::from_secs(2)).await.ok().unwrap();
    let wait = slots.acquire(true, Duration::from_secs(1)).await.err().unwrap();
    assert!(wait > FILES_WAIT && wait <= FILES_WAIT + Duration::from_secs(2), "until the holder's end: {wait:?}");
}

#[tokio::test]
async fn a_dropped_slot_guard_removes_its_holder() {
    let slots = Slots::new(2);
    let a = slots.acquire(false, Duration::from_secs(10)).await.ok().unwrap();
    let b = slots.acquire(true, Duration::from_secs(20)).await.ok().unwrap();
    assert_eq!(slots.holders.lock().unwrap().len(), 2);
    drop(a);
    assert_eq!(slots.holders.lock().unwrap().len(), 1);
    drop(b);
    assert!(slots.holders.lock().unwrap().is_empty(), "no entry inflates a later paired wait");
    assert_eq!(slots.sem.available_permits(), 2);
}

#[tokio::test]
async fn a_slow_paired_upload_outlives_the_lan_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let data: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect(); // 2 MiB: 10.7 s at 256 KiB/s
    let send_slowly = |mut c: Client, id: &'static str, blob: &'static str| {
        let data = data.clone();
        async move {
            let r = crate::worker::proto::BlobRef::of(blob, &data);
            c.send(&start(id, "blob_put", serde_json::to_value(&r).unwrap())).await;
            files_asked_for(&mut c, id, "blob").await;
            for (seq, piece) in data.chunks(256 << 10).enumerate() {
                c.send(&Msg::chunk(id, seq as u64, piece)).await;
                tokio::time::sleep(Duration::from_millis(800)).await; // 6.4 s in all, past BLOB_DEADLINE (5 s)
            }
            c.send(&Msg::chunk_eof(id, 8)).await;
            c.follow_to_end(id).await.1
        }
    };
    let paired = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
    let ssh = Client::hello(&socket_path(tmp.path())).await;
    let (p, s) = tokio::join!(send_slowly(paired, "up1", "blob-p"), send_slowly(ssh, "up2", "blob-s"));
    assert!(p.is_ok(), "{p:?}");
    assert!(s.unwrap_err().contains("within 5 s"), "an SSH session keeps today's deadline");
}

#[tokio::test]
async fn a_trickling_shipment_fails_at_its_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("t1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 100, "mode": 420}]}))).await;
    files_asked_for(&mut c, "t1", "files").await;
    let t = std::time::Instant::now();
    // A byte every 400 ms: each well inside `FILES_WAIT`, the whole far past `FILES_DEADLINE`.
    let mut seq = 0;
    let r = loop {
        c.send(&Msg::chunk("t1", seq, b"x")).await;
        seq += 1;
        if let Some(s) = d.daemon.ops.status("t1").unwrap().filter(|s| s.terminal()) {
            break s;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    };
    assert_eq!(r, Status::Failed);
    // Generous: a loaded test machine may be slow to notice, never early.
    assert!(t.elapsed() >= FILES_DEADLINE && t.elapsed() < FILES_DEADLINE + Duration::from_secs(20), "{:?}", t.elapsed());
    let e = c.follow_to_end("t1").await.1.unwrap_err();
    assert!(e.contains("arrived within 2 s"), "{e}");
    assert!(!tmp.path().join("data/worker/files/K-1").exists());
    assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE, "its slot is back");
}

#[tokio::test]
async fn a_dropped_connection_fails_its_shipment_and_a_retry_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut c = Client::hello(&sock).await;
    c.send(&start("d1", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 6, "mode": 420}]}))).await;
    files_asked_for(&mut c, "d1", "files").await;
    c.send(&Msg::chunk("d1", 0, b"A=1")).await;
    drop(c);
    let mut status = None;
    // Up to 15 s on a loaded machine; done as soon as the op ends.
    for _ in 0..750 {
        status = d.daemon.ops.status("d1").unwrap().filter(|s| s.terminal());
        if status.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status, Some(Status::Failed));
    let mut c = Client::hello(&sock).await;
    c.send(&Msg::Follow { id: "d1".into(), from_seq: 0 }).await;
    let e = c.follow_to_end("d1").await.1.unwrap_err();
    assert!(e.contains("stopped after 3 of 6 bytes"), "{e}");
    assert!(!tmp.path().join("data/worker/files/K-1").exists());
    let incoming = tmp.path().join("data/worker/files-incoming");
    assert!(!incoming.exists() || std::fs::read_dir(&incoming).unwrap().count() == 0, "nothing half-staged");
    // The laptop's retry is a new op on a new connection.
    c.send(&start("d2", "box_files", json!({"key": "K-1", "files": [{"rel": ".env", "size": 6, "mode": 420}]}))).await;
    files_asked_for(&mut c, "d2", "files").await;
    c.send(&Msg::chunk("d2", 0, b"A=1")).await;
    c.send(&Msg::chunk("d2", 1, b"B=2")).await;
    c.send(&Msg::chunk_eof("d2", 2)).await;
    assert_eq!(c.follow_to_end("d2").await.1.unwrap(), json!({"files": 1, "bytes": 6}));
    assert_eq!(std::fs::read(tmp.path().join("data/worker/files/K-1/0")).unwrap(), b"A=1B=2");
    assert_eq!(d.daemon.files_slots.sem.available_permits(), FILES_AT_ONCE);
}

#[tokio::test]
async fn reaps_drop_stale_staged_files_of_keys_without_a_box() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
    let staged = |k: &str| tmp.path().join("data/worker/files").join(k);
    let age = |k: &str, secs: u64| {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs);
        std::fs::File::open(staged(k)).unwrap().set_modified(t).unwrap();
    };
    for k in ["K-old", "K-new", "K-box"] {
        crate::worker::files::stage(tmp.path(), k, &f, b"A=1").unwrap();
    }
    age("K-old", 2 * 3600);
    age("K-box", 2 * 3600);
    std::fs::create_dir_all(tmp.path().join("data/boxes/K-box")).unwrap();
    c.run("r1", "reap", json!({"keep": []})).await.unwrap();
    assert!(!staged("K-old").exists(), "an hour old, no box: gone");
    assert!(staged("K-new").exists(), "a fresh shipment stays for its gate");
    assert!(staged("K-box").exists(), "a box's files stay while it lives");
}

#[tokio::test]
async fn stale_peer_staging_is_swept() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
    let peers = |k: &str| tmp.path().join("data/worker/files-peers").join(k);
    let age = |p: &Path, secs: u64| {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs);
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    };
    // Peer files alone (no primary staging) count too; a box's peer copies go when old.
    for k in ["K-old", "K-new", "K-box", "K-torn"] {
        crate::worker::files::stage_peer(tmp.path(), k, "pr", &f, b"A=1").unwrap();
    }
    crate::worker::files::stage(tmp.path(), "K-torn", &f, b"A=1").unwrap();
    age(&peers("K-old"), 2 * 3600);
    age(&peers("K-box"), 2 * 3600);
    age(&peers("K-torn"), 2 * 3600); // the primary's staging is fresh: the key stays
    std::fs::create_dir_all(tmp.path().join("data/boxes/K-box")).unwrap();
    c.run("r1", "reap", json!({"keep": []})).await.unwrap();
    assert!(!peers("K-old").exists(), "peer staging an hour old, no box: gone");
    assert!(peers("K-new").exists() && peers("K-box").exists() && peers("K-torn").exists());
    // Teardown drops the whole key dir; a day-old box copy of a peer goes with the orphans.
    d.daemon.drop_staged("K-new").await;
    assert!(!peers("K-new").exists());
    let copies = tmp.path().join("data/boxes/K-box/files-peers/pr");
    std::fs::create_dir_all(&copies).unwrap();
    age(&tmp.path().join("data/boxes/K-box/files-peers"), 25 * 3600);
    age(&peers("K-box"), 25 * 3600);
    d.daemon.drop_orphaned_files(&[]).await;
    assert!(!copies.exists() && !peers("K-box").exists());
}

/// A laptop that never comes back sends no reap, and the others' reaps keep its keys: the
/// hourly cleanup drops day-old staging and box copies of keys without a box container.
#[tokio::test]
async fn day_old_files_of_keys_without_a_box_go_whoever_owns_them() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let f = [crate::executor::ShippedFile { rel: ".env".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
    let staged = |k: &str| tmp.path().join("data/worker/files").join(k);
    let copies = |k: &str| tmp.path().join("data/boxes").join(k).join("files");
    let age = |p: &Path, secs: u64| {
        let t = std::time::SystemTime::now() - Duration::from_secs(secs);
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    };
    for k in ["K-gone", "K-new", "K-live", "K-busy"] {
        crate::worker::files::stage(tmp.path(), k, &f, b"A=1").unwrap();
        std::fs::create_dir_all(copies(k)).unwrap();
        std::fs::write(copies(k).join("0"), "A=1").unwrap();
        if k != "K-new" {
            age(&staged(k), 25 * 3600);
            age(&copies(k), 25 * 3600);
        }
    }
    d.daemon.claim("K-gone", "laptop-that-left").await.unwrap();
    let busy = d.daemon.turn("K-busy").await;
    d.daemon.drop_orphaned_files(&["K-live".to_string()]).await;
    assert!(!staged("K-gone").exists() && !copies("K-gone").exists(), "a day old, no box: gone, though a laptop owns it");
    assert!(tmp.path().join("data/boxes/K-gone").is_dir(), "only the copies go; the box dir is the stack's");
    assert!(staged("K-new").exists() && copies("K-new").exists(), "fresh ones stay");
    assert!(staged("K-live").exists() && copies("K-live").exists(), "a live box keeps its files");
    assert!(staged("K-busy").exists() && copies("K-busy").exists(), "a key whose job, gate or shipment runs keeps them");
    drop(busy);
    d.daemon.drop_orphaned_files(&[]).await;
    assert!(!staged("K-busy").exists() && !copies("K-busy").exists());
}
