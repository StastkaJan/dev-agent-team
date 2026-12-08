use super::*;

#[tokio::test]
async fn no_marker_rolls_back_by_retagging_only() {
    let fx = forward();
    fx.world.healthy.store(false, Ordering::SeqCst);
    fx.world.slow.store(3, Ordering::SeqCst);
    // At each restart and at each probe that finds no daemon yet: the step, and whether `to` is refused.
    let seen = Arc::new(Mutex::new(vec![]));
    let (s2, l, root) = (seen.clone(), fx.layout.clone(), fx.root.clone());
    let check = Arc::new(move |when: String| {
        let st = state::read(&l).unwrap();
        let refused = gate(&l.state_json(), &root, Some("0.2.0"), 0).is_some_and(|r| r.starts_with(UPDATING));
        s2.lock().unwrap().push((when, st.attempt.map(|a| a.step), refused));
    });
    let c3 = check.clone();
    *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| check(format!("restart {u}"))));
    *fx.world.on_wait.lock().unwrap() = Some(Box::new(move || c3("probe".into())));
    let r = fx.apply().await;
    let Applied::RolledBack(why) = r else { panic!("{r:?}") };
    assert!(why.starts_with("no health marker within"), "{why}");
    let s = fx.state();
    assert!(s.attempt.is_none());
    assert!(s.failed["0.2.0"].starts_with("no health marker within"), "{:?}", s.failed);
    assert_eq!(s.current.as_deref(), Some("0.1.0"));
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    fx.live_is("0.1.0");
    assert!(fx.docker.calls.lock().unwrap().iter().all(|c| !c.starts_with("build")), "nothing rebuilt");
    assert_eq!(fx.calls(), [RESTARTS, RESTARTS].concat());
    let seen = seen.lock().unwrap();
    // The second pair of restarts and every probe until 0.1.0 answered: still open in `rolling_back`, `to` refused.
    let rollback: Vec<_> = seen.iter().skip(2).collect();
    assert_eq!(rollback.iter().filter(|(w, _, _)| w.starts_with("restart")).count(), 2, "{seen:?}");
    assert!(rollback.iter().filter(|(w, _, _)| w == "probe").count() >= 3, "{seen:?}");
    assert!(rollback.iter().all(|(_, step, refused)| *step == Some(Step::RollingBack) && *refused), "{seen:?}");
    assert!(fx.releases() == ["0.1.0"] && fx.staging().is_empty(), "{:?} {:?}", fx.releases(), fx.staging());
}

#[tokio::test]
async fn a_failed_return_to_previous_keeps_previous() {
    let fx = fixture(Some("0.1.0"), "0.2.0", "0.1.0");
    fx.world.healthy.store(false, Ordering::SeqCst);
    assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    fx.live_is("0.2.0");
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
    assert!(SETUP_IMAGES.iter().all(|i| fx.id(&format!("{i}:dat-0.1.0")).is_some()), "{:?}", fx.tag_names());
    assert!(s.failed.contains_key("0.1.0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_retag_is_undone_by_every_ending_onto_from() {
    // Killed after step 3's retag, before the swap, three times; then the connector gives up (decision 12).
    let fx = forward();
    for _ in 0..3 {
        assert!(state::claim_apply(&fx.layout, ID, Duration::from_secs(1)).unwrap());
        fx.retagged();
    }
    fx.live_is("0.2.0");
    let d = fx.daemon("0.1.0").await;
    fx.updater().give_up(&fx.state().attempt.unwrap()).await.unwrap();
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed["0.2.0"].starts_with("the apply unit kept ending") && s.repair.is_none(), "{s:?}");
    assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
    fx.live_is("0.1.0");
    assert!(fx.calls().is_empty(), "{:?}", fx.calls());
    d.kill();

    // Step 4 fails after the swap while the daemon still answers `from`: step 7 retags and swaps back, no restart.
    let fx = forward();
    fx.systemd.fail.lock().unwrap().insert("restart dat-worker.service".into());
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::RolledBack(_)), "{r:?}");
    assert_eq!(fx.calls(), ["systemctl restart dat-worker.service", "systemctl start dat-worker-connector.service"],
        "the failed restart, then only the connector");
    assert!(fx.logged("already runs 0.1.0"), "{:?}", fx.logs.lock().unwrap());
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    // Retention removed `:dat-0.2.0`, never an image a live tag uses.
    fx.live_is("0.1.0");
    assert!(fx.tag_names().iter().all(|t| !t.contains(":dat-0.2.0") && !t.contains(":staging-")), "{:?}", fx.tag_names());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollback_re_run_never_restarts_a_daemon_on_from() {
    let fx = forward();
    fx.retagged();
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    fx.set(|s| {
        s.attempt.as_mut().unwrap().step = Step::RollingBack;
        s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
    });
    // The `from` daemon (gate case (b) admits it) took a job after the rollback's restart.
    let d = fx.daemon("0.1.0").await;
    fx.start_held("j1").await;
    let (running, release) = (admin_running(fx.root.clone()), hello_release(fx.root.clone()));
    let r = fx.apply_with(&running, &release).await;
    assert_eq!(r, Applied::RolledBack("no health marker within 120 s".into()));
    assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "only the connector, never the daemon");
    assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running), "j1 runs on");
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    fx.live_is("0.1.0");
    assert!(fx.state().attempt.is_none());
    fx.end_op("j1");
    until_done(&d, "j1").await;
    d.kill();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_from_daemon_that_came_up_after_the_swap_is_never_restarted() {
    let fx = forward();
    fx.retagged();
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    fx.set(|s| {
        s.attempt.as_mut().unwrap().step = Step::RollingBack;
        s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
    });
    // The rollback's first probe sees the `to` daemon. Then a crashing `to` daemon is restarted onto the swapped
    // link as `from` and admits a job after the idle wait answered 0; the probes before the restart error twice.
    let d = fx.daemon("0.1.0").await;
    fx.start_held("j1").await;
    let (n, real) = (Arc::new(AtomicU32::new(0)), hello_release(fx.root.clone()));
    let n2 = n.clone();
    let release = move || -> BoxFut<'static, Option<String>> {
        match n2.fetch_add(1, Ordering::SeqCst) {
            0 => Box::pin(async { Ok(Some("0.2.0".to_string())) }),
            1 | 2 => Box::pin(async { anyhow::bail!("the daemon's socket reset") }),
            _ => real(),
        }
    };
    let r = fx.apply_with(&idle, &release).await;
    assert_eq!(r, Applied::RolledBack("no health marker within 120 s".into()));
    assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "no daemon restart");
    assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running), "j1 runs on");
    assert!(n.load(Ordering::SeqCst) >= 4, "asked again after the errors");
    assert!(fx.state().attempt.is_none());
    fx.end_op("j1");
    until_done(&d, "j1").await;
    d.kill();
}

/// The production seam over a daemon.sock that accepts and never answers `hello`: unclear, never "not `from`".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unclear_daemon_is_never_restarted_by_the_rollback() {
    let fx = forward();
    fx.retagged();
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    fx.set(|s| {
        s.attempt.as_mut().unwrap().step = Step::RollingBack;
        s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
    });
    let sock = socket_path(&fx.root);
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    // Holds daemon.lock, as a daemon that runs does.
    let held = crate::worker::daemon::lock_root(&fx.root).unwrap().unwrap();
    let silent = tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            drop(s);
        }
    });
    let release = real_daemon_release(fx.root.clone());
    let daemon_calls = |fx: &Fx| fx.calls().into_iter().filter(|c| c.ends_with(DAEMON_UNIT)).collect::<Vec<_>>();
    let apply = fx.apply_with(&idle, &release);
    tokio::pin!(apply);
    assert!(tokio::time::timeout(Duration::from_millis(500), &mut apply).await.is_err(), "it waits while the daemon is unclear");
    assert!(daemon_calls(&fx).is_empty(), "no daemon restart while unclear: {:?}", fx.calls());
    // The daemon is gone (no socket, daemon.lock free): proven absent, so it is started.
    silent.abort();
    std::fs::remove_file(&sock).unwrap();
    drop(held);
    assert_eq!(apply.await, Applied::RolledBack("no health marker within 120 s".into()));
    assert_eq!(daemon_calls(&fx), ["systemctl start dat-worker.service"]);
}

#[tokio::test]
async fn a_rollback_whose_from_never_answers_still_ends() {
    let fx = forward();
    fx.world.healthy.store(false, Ordering::SeqCst);
    *fx.world.silent.lock().unwrap() = Some("0.1.0".into());
    let started = std::time::Instant::now();
    assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(fx.state().attempt.is_none());
    assert!(fx.logged("0.1.0 didn't answer"), "{:?}", fx.logs.lock().unwrap());
    assert_eq!(fx.calls(), [RESTARTS, RESTARTS].concat(), "one rollback restart, no relaunch loop");
}
