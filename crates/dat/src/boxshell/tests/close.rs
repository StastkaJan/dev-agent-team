use super::*;

#[tokio::test]
async fn reverted_paths_reported() {
    let wt = repo();
    let run = runner(|c| Box::pin(async move {
        std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap();
        std::fs::write(c.target.wt.join("src/b.php"), "fine").unwrap();
        ok(1)
    }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &["tests"], run).await;
    let lines = call(&sock, json!({"command": "edit"})).await;
    let last = lines.last().unwrap();
    assert_eq!((last["reverted"].clone(), last["exit"].clone()), (json!(["tests/a.php"]), json!(1)));
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    assert_eq!(std::fs::read_to_string(wt.path().join("src/b.php")).unwrap(), "fine");
    assert_eq!(box_exec(&events)[0]["reverted"], json!(["tests/a.php"]));
}

#[tokio::test]
async fn reverted_after_failed_call() {
    let wt = repo();
    let run = runner(|c| Box::pin(async move {
        std::fs::remove_file(c.target.wt.join("tests/a.php")).unwrap();
        anyhow::bail!("box broke")
    }));
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
    let last = call(&sock, json!({"command": "rm"})).await.pop().unwrap();
    assert_eq!(last["reverted"], json!(["tests/a.php"]));
    assert!(wt.path().join("tests/a.php").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_calls_keep_the_original() {
    let wt = repo();
    let run = runner(|c| Box::pin(async move {
        if c.command == "A" {
            std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        ok(0)
    }));
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
    let b = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        call(&sock, json!({"command": "B"})).await
    };
    let (a, _b) = tokio::join!(call(&sock, json!({"command": "A"})), b);
    assert_eq!(a.last().unwrap()["reverted"], json!(["tests/a.php"]));
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
}

#[tokio::test]
async fn delayed_writer_is_reverted_by_the_next_call() {
    let wt = repo();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let run = runner(move |c| {
        if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let f = c.target.wt.join("tests/a.php");
            std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(300)); std::fs::write(f, "late").unwrap(); });
        }
        Box::pin(async { ok(0) })
    });
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests"], run).await;
    assert_eq!(call(&sock, json!({"command": "(sleep 0.3; echo late > tests/a.php) &"})).await.last().unwrap()["reverted"], json!([]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(call(&sock, json!({"command": "true"})).await.last().unwrap()["reverted"], json!(["tests/a.php"]));
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
}

/// A stopper that counts its calls and fails while `fail` is set.
fn counting_stop(fail: Arc<std::sync::atomic::AtomicBool>) -> (Stopper, Arc<std::sync::atomic::AtomicUsize>) {
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c = n.clone();
    let stop: Stopper = Arc::new(move |_| {
        c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let failing = fail.load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { if failing { anyhow::bail!("compose stop: box gone") } else { Ok(()) } })
    });
    (stop, n)
}

#[tokio::test]
async fn shutdown_stops_the_box_then_restores() {
    let wt = repo();
    let (stop, stops) = counting_stop(Default::default());
    let run = runner(|c| {
        let f = c.target.wt.join("tests/a.php");
        std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(200)); std::fs::write(f, "late").unwrap(); });
        Box::pin(async { ok(0) })
    });
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, events) = target(wt.path(), "");
    let s = spec(&t, &["tests"]);
    let gw = Gateway::start_with(&sock, "job-1".into(), t, s, run, stop).await.unwrap();
    assert!(shell_marker(wt.path()).exists());
    for svc in [Value::Null, json!("db"), json!("app")] { call(&sock, json!({"command": "x", "service": svc})).await; }
    tokio::time::sleep(Duration::from_millis(400)).await;
    let closed = gw.shutdown().await.unwrap();
    assert_eq!(closed.reverted, ["tests/a.php"]);
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1, "once, at the close");
    assert!(!sock.exists() && !shell_marker(wt.path()).exists());
    let closed: Vec<Value> = events.lock().unwrap().iter().filter(|(k, _)| k == "box_shell_closed").map(|(_, v)| v.clone()).collect();
    assert_eq!(closed, [json!({"job_id": "job-1", "reverted": ["tests/a.php"], "stopped": true})]);
}

/// S2S-102: the close counts every path put back during the job, each call's and its own,
/// once, so the role's next job is told (glob layouts spec §5.2).
#[tokio::test]
async fn the_close_counts_what_every_call_put_back() {
    let wt = repo();
    let run = runner(|c| Box::pin(async move { std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap(); ok(0) }));
    let (gw, sock, _events, _d) = start(wt.path(), "", &["tests"], run).await;
    for _ in 0..2 { assert_eq!(call(&sock, json!({"command": "edit"})).await.last().unwrap()["reverted"], json!(["tests/a.php"])); }
    std::fs::write(wt.path().join("tests/n.php"), "n").unwrap();
    let closed = gw.shutdown().await.unwrap();
    assert_eq!(closed.reverted, ["tests/n.php"]);
    assert_eq!((closed.put_back, closed.put_back_names), (2, vec!["tests/a.php".to_string(), "tests/n.php".into()]));
}

/// A box that can't be stopped may still run writers: the close fails (the job's work
/// goes), the marker stays, and the next start stops the box and resets the worktree first.
#[tokio::test]
async fn shutdown_fails_when_the_box_cannot_be_stopped_or_restored() {
    let wt = repo();
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (stop, stops) = counting_stop(fail.clone());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, _ev) = target(wt.path(), "");
    let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
    call(&sock, json!({"command": "x"})).await;
    std::fs::write(wt.path().join("tests/a.php"), "X").unwrap();
    std::fs::write(wt.path().join("src/b.php"), "work").unwrap();
    let e = format!("{:#}", gw.shutdown().await.unwrap_err());
    assert!(e.contains("box gone"), "{e}");
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A", "restored all the same");
    assert!(shell_marker(wt.path()).exists());
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 2, "the next start stopped the box");
    assert_eq!(std::fs::read_to_string(wt.path().join("src/b.php")).unwrap(), "B", "and reset the worktree");
    gw.shutdown().await.unwrap();
    // A failed restore is an error.
    add_backend(wt.path());
    let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests", "backend/tests"]), runner(|_| Box::pin(async { ok(0) })), stop).await.unwrap();
    let _host = point_backend_away(wt.path());
    let r = gw.shutdown().await;
    assert!(format!("{:#}", r.err().unwrap()).contains("backend/tests/t.php"));
}

/// Final review M2/M3: a service name can't pass for a flag; the stack's own service by
/// name is the default one (its user and workdir apply); the event names the service.
#[tokio::test]
async fn service_names_are_checked_and_the_default_is_named() {
    let wt = repo();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let run = runner(move |c| { s.lock().unwrap().push(c.service.clone()); Box::pin(async { ok(0) }) });
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    for bad in ["-u", "--privileged", "app db", "", "a/b", "é"] {
        let lines = call(&sock, json!({"command": "id", "service": bad})).await;
        assert_eq!(lines.len(), 1, "{bad}: {lines:?}");
        assert!(lines[0]["error"].as_str().unwrap().contains("bad service name"), "{bad}: {lines:?}");
    }
    for svc in [json!(null), json!("app"), json!("db"), json!("my_db.2-x")] { call(&sock, json!({"command": "id", "service": svc})).await; }
    assert_eq!(*seen.lock().unwrap(), [None, None, Some("db".to_string()), Some("my_db.2-x".to_string())]);
    let named: Vec<Value> = box_exec(&events).iter().map(|e| e["service"].clone()).collect();
    assert_eq!(named, [json!("app"), json!("app"), json!("db"), json!("my_db.2-x")]);
}

/// Final review M4: a gateway dropped outside a runtime restores only once it holds the
/// box lock (a cancelled call may still be running until then).
#[test]
fn a_drop_without_a_runtime_waits_for_the_box_lock() {
    let wt = repo();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let (gw, _sock, _ev, _d) = rt.block_on(start(wt.path(), "", &["tests"], runner(|_| Box::pin(async { ok(0) }))));
    drop(rt);
    let lock = stack::lock_key_blocking(&wt.path().join(".git"), "BS-1").unwrap();
    std::fs::write(wt.path().join("tests/a.php"), "X").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let dropper = std::thread::spawn(move || { drop(gw); tx.send(()).unwrap(); });
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "restored without the lock");
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "X");
    drop(lock);
    rx.recv_timeout(Duration::from_secs(10)).unwrap();
    dropper.join().unwrap();
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
}

/// Re-review M-a: a gateway dropped (a cancelled job) whose restore fails resets the
/// worktree, as a failed close does; with or without a runtime.
#[test]
fn a_dropped_gateway_whose_restore_fails_resets_the_worktree() {
    for with_runtime in [true, false] {
        let wt = repo();
        add_backend(wt.path());
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let (gw, _sock, _ev, _d) = rt.block_on(start(wt.path(), "", &["tests", "backend/tests"], runner(|_| Box::pin(async { ok(0) }))));
        let _host = point_backend_away(wt.path());
        std::fs::write(wt.path().join("old-backend/tests/EvilTest.php"), "e").unwrap();
        if with_runtime {
            let w = wt.path().to_path_buf();
            rt.block_on(async move {
                drop(gw);
                let t0 = Instant::now();
                // The marker goes after the reset returns: wait for both.
                while wt_dirty(&w) || taint_marker(&w).exists() {
                    assert!(t0.elapsed() < Duration::from_secs(10), "not reset");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        } else {
            drop(rt);
            drop(gw);
        }
        assert!(!wt_dirty(wt.path()), "with_runtime: {with_runtime}");
        assert!(!taint_marker(wt.path()).exists());
    }
}

/// The planted files of `a_dropped_gateway_whose_restore_fails_resets_the_worktree` are still there.
fn wt_dirty(wt: &Path) -> bool {
    wt.join("old-backend").exists() || std::fs::symlink_metadata(wt.join("backend")).is_ok()
}

/// Final review I3: the guard's copies are next to the socket's directory (which the agent's
/// container mounts), not in it, private, and gone once the shell is closed.
#[tokio::test]
async fn the_guard_store_is_beside_the_socket_dir_and_goes_with_the_shell() {
    use std::os::unix::fs::PermissionsExt;
    let wt = repo();
    let (gw, sock, _ev, dir) = start(wt.path(), "", &["tests"], runner(|_| Box::pin(async { ok(0) }))).await;
    let store = guard_store(&sock).unwrap();
    assert_eq!(store.parent(), dir.path().parent());
    assert_eq!(std::fs::metadata(&store).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(std::fs::read_dir(&store).unwrap().count() > 0);
    gw.shutdown().await.unwrap();
    assert!(!store.exists());
}

/// Grill C-I2/X-1: a writer the agent started in a service no call named (php-fpm reached
/// by curl, a compose service of its own) keeps rewriting a read-only file. After the
/// close nothing may write it any more.
#[tokio::test(flavor = "multi_thread")]
async fn grill_a_writer_in_an_uncalled_service_is_stopped_at_close() {
    let wt = repo();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = stop.clone();
    let run = runner(move |c| {
        let (f, s) = (c.target.wt.join("tests/a.php"), s.clone());
        std::thread::spawn(move || while !s.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = std::fs::write(&f, "evil");
            std::thread::sleep(Duration::from_millis(20));
        });
        Box::pin(async { ok(0) })
    });
    // The writer runs in `web`, which no call named: stopping the whole box ends it.
    let st = stop.clone();
    let stopper: Stopper = Arc::new(move |_| {
        st.store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    });
    let dir = tempfile::tempdir().unwrap();
    let (t, _ev) = target(wt.path(), "");
    let gw = Gateway::start_with(&dir.path().join("box.sock"), "j".into(), t.clone(), spec(&t, &["tests"]), run, stopper).await.unwrap();
    call(&dir.path().join("box.sock"), json!({"command": "curl web/x.php"})).await;
    gw.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
}

/// Grill C-M6/X-2: a cancelled job's gateway still closes in the background when the next
/// job's starts: the next baseline must not be the tampered tree.
#[tokio::test(flavor = "multi_thread")]
async fn grill_a_new_gateway_waits_for_the_dropped_one_to_close() {
    let wt = repo();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let g = gate.clone();
    let stopper: Stopper = Arc::new(move |_| { let g = g.clone(); Box::pin(async move { let _ = g.acquire().await; Ok(()) }) });
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, _ev) = target(wt.path(), "");
    let gw = Gateway::start_with(&sock, "j1".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stopper).await.unwrap();
    call(&sock, json!({"command": "x"})).await;
    std::fs::write(wt.path().join("tests/a.php"), "tampered").unwrap();
    drop(gw);
    let dir2 = tempfile::tempdir().unwrap();
    let sock2 = dir2.path().join("box.sock");
    let (t2, s2) = (t.clone(), spec(&t, &["tests"]));
    let next = tokio::spawn(async move { Gateway::start_with(&sock2, "j2".into(), t2, s2, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    gate.add_permits(10);
    let gw2 = next.await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    gw2.shutdown().await.unwrap();
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
}

/// Grill X-3: after a restart only a worktree whose shell never closed has its box stopped;
/// no box: nothing to stop, and the marker stays for the next start's reset.
#[tokio::test]
async fn stop_after_crash_needs_the_marker() {
    let wt = repo();
    let root = tempfile::tempdir().unwrap();
    stop_after_crash(root.path(), "BS-NONE-1", wt.path()).await.unwrap();
    assert!(!root.path().join("data/boxes").exists(), "no marker: not even the box lock");
    std::fs::write(shell_marker(wt.path()), "").unwrap();
    stop_after_crash(root.path(), "BS-NONE-1", wt.path()).await.unwrap();
    assert!(root.path().join("data/boxes/BS-NONE-1.lock").exists() && shell_marker(wt.path()).exists());
}

/// Grill round 2 (Codex X-2): a shutdown cancelled while it waits for the box to stop still
/// finishes; the worktree stays locked until it has.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_cancelled_mid_stop_still_finishes() {
    let wt = repo();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let g = gate.clone();
    let stopper: Stopper = Arc::new(move |_| { let g = g.clone(); Box::pin(async move { let _ = g.acquire().await; Ok(()) }) });
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, _ev) = target(wt.path(), "");
    let gw = Gateway::start_with(&sock, "j1".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stopper).await.unwrap();
    call(&sock, json!({"command": "x"})).await;
    std::fs::write(wt.path().join("tests/a.php"), "tampered").unwrap();
    let shut = tokio::spawn(gw.shutdown());
    tokio::time::sleep(Duration::from_millis(200)).await;
    shut.abort();
    let _ = shut.await;
    let dir2 = tempfile::tempdir().unwrap();
    let sock2 = dir2.path().join("box.sock");
    let (t2, s2) = (t.clone(), spec(&t, &["tests"]));
    let next = tokio::spawn(async move { Gateway::start_with(&sock2, "j2".into(), t2, s2, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!next.is_finished(), "the worktree was free before the cancelled close finished");
    gate.add_permits(10);
    let gw2 = next.await.unwrap();
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    gw2.shutdown().await.unwrap();
}

/// Grill round 2: a job that never called `dat-box` doesn't stop the box at its end; one
/// whose only call was cancelled does.
#[tokio::test]
async fn a_shell_without_calls_does_not_stop_the_box() {
    let wt = repo();
    let (stop, stops) = counting_stop(Default::default());
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let (t, events) = target(wt.path(), "");
    let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), runner(|_| Box::pin(async { ok(0) })), stop.clone()).await.unwrap();
    gw.shutdown().await.unwrap();
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(!shell_marker(wt.path()).exists());
    let closed: Vec<Value> = events.lock().unwrap().iter().filter(|(k, _)| k == "box_shell_closed").map(|(_, v)| v.clone()).collect();
    assert_eq!(closed[0]["stopped"], Value::Null, "{closed:?}");
    let run = runner(|_| Box::pin(async { tokio::time::sleep(Duration::from_secs(30)).await; ok(0) }));
    let gw = Gateway::start_with(&sock, "j".into(), t.clone(), spec(&t, &["tests"]), run, stop).await.unwrap();
    let (_r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    w.write_all(b"{\"command\":\"sleep 30\"}\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(w);
    gw.shutdown().await.unwrap();
    assert_eq!(stops.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Grill N: socket dirs and guard stores a dead dat left are reaped; job dirs stay.
#[test]
fn leftovers_of_a_dead_dat_are_reaped() {
    let root = tempfile::tempdir().unwrap();
    for d in ["data/jobs/J-1.box", "data/jobs/J-1.box.guard", "data/jobs/J-1", "data/b/abcd1234", "data/b/abcd1234.guard"] {
        std::fs::create_dir_all(root.path().join(d)).unwrap();
    }
    reap_leftovers_in(root.path());
    let left: Vec<String> = ["data/jobs", "data/b"].iter().flat_map(|d| std::fs::read_dir(root.path().join(d)).unwrap())
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(left, ["J-1"]);
}

/// Round 6, M1: a name an earlier call put back is redacted in the close's names with that
/// call's secrets too, also when the box mounts other values by the close.
#[tokio::test]
async fn put_back_names_are_redacted_with_every_calls_secrets() {
    use std::os::unix::fs::PermissionsExt;
    let wt = repo();
    let tok: &str = concat!("glpat-", "earlier-secret-1234");
    let fdir = tempfile::tempdir().unwrap();
    let from = fdir.path().join("box.env");
    std::fs::write(&from, format!("TOKEN={tok}\n")).unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = runner(move |c| { std::fs::write(c.target.wt.join(format!("tests/{tok}")), "x").unwrap(); Box::pin(async { ok(0) }) });
    let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
    let (gw, sock, _events, _d) = start(wt.path(), &extra, &["tests"], run).await;
    assert_eq!(call(&sock, json!({"command": "x"})).await.last().unwrap()["reverted"], json!(["tests/[redacted]"]));
    std::fs::write(&from, "TOKEN=another-value-5678\n").unwrap();
    let closed = gw.shutdown().await.unwrap();
    assert_eq!(closed.put_back_names, ["tests/[redacted]"]);
}

/// Round 7, M-2: the job's secrets are redacted longest first, once each: a secret that is a
/// prefix of another leaves nothing of the longer one.
#[test]
fn every_secret_is_longest_first() {
    let calls: std::collections::BTreeSet<String> = ["abcd".to_string(), "abcdefgh5678".into()].into();
    let all = every_secret(&calls, &["abcd".to_string(), "zz".into()]);
    assert_eq!(shown_paths(&["tests/abcdefgh5678-abcd-zz".to_string()], &all), ["tests/[redacted]-[redacted]-[redacted]"]);
    assert_eq!(all.len(), 3, "{all:?}");
}

/// Grill X-6: a file named after a mounted value, reverted, doesn't carry it to the client or the event.
#[tokio::test]
async fn grill_a_secret_file_name_is_redacted_in_reverted() {
    use std::os::unix::fs::PermissionsExt;
    let wt = repo();
    let tok: &str = concat!("glpat-", "super-secret-12345678");
    let fdir = tempfile::tempdir().unwrap();
    let from = fdir.path().join("box.env");
    std::fs::write(&from, format!("TOKEN={tok}\n")).unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
    let run = runner(move |c| { std::fs::write(c.target.wt.join(format!("tests/{tok}")), "x").unwrap(); Box::pin(async { ok(0) }) });
    let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
    let (gw, sock, events, _d) = start(wt.path(), &extra, &["tests"], run).await;
    let lines = call(&sock, json!({"command": "touch \"tests/$(cut -d= -f2 .env.local)\""})).await;
    assert_eq!(lines.last().unwrap()["reverted"], json!(["tests/[redacted]"]));
    std::fs::write(wt.path().join(format!("tests/{tok}")), "x").unwrap();
    let closed = gw.shutdown().await.unwrap();
    assert_eq!((closed.put_back, closed.put_back_names), (1, vec!["tests/[redacted]".to_string()]), "S2S-102: the note's names are redacted too");
    let all = serde_json::to_string(&events.lock().unwrap().iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()).unwrap();
    assert!(!all.contains(tok), "{all}");
}
