use super::*;

#[tokio::test]
async fn a_healthy_apply_commits_and_keeps_current_and_previous_only() {
    let fx = fixture(Some("0.0.9"), "0.1.0", "0.2.0");
    let new_box = fx.id("dat/box:staging-1-0a0b0c0d");
    assert_eq!(fx.apply().await, Applied::Committed);
    let s = fx.state();
    assert!(s.attempt.is_none());
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
    assert!(fx.tag_names().iter().all(|t| !t.contains(":dat-0.0.9")), "{:?}", fx.tag_names());
    assert!(fx.staging().is_empty(), "{:?}", fx.staging());
    assert_eq!(fx.id("dat/box"), new_box);
    fx.live_is("0.2.0");
    assert!(SETUP_IMAGES.iter().all(|i| fx.id(&format!("{i}:dat-0.1.0")).is_some()), "the new previous keeps its tags");
    assert_eq!(fx.calls(), RESTARTS);
    assert!(!fx.layout.healthy(ID).exists() && !fx.layout.apply_started(ID).exists(), "markers removed");
    for step in ["startup fence", "wait idle", "retag", "swap", "restart dat-worker.service", "commit"] {
        assert!(fx.logged(&format!("apply {ID}: {step}")), "{step}: {:?}", fx.logs.lock().unwrap());
    }
    assert_eq!(fx.apply().await, Applied::NotOpen, "a finished re-run");
    assert!(!fx.layout.apply_started(ID).exists(), "NotOpen creates nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_waits_for_running_ops_before_any_restart() {
    let fx = forward();
    fx.set(|s| s.attempt.as_mut().unwrap().step = Step::Draining);
    let d = fx.daemon("0.1.0").await;
    fx.start_held("j1").await;
    fx.set(|s| s.attempt.as_mut().unwrap().step = Step::Applying);
    // D23: what ran at each restart.
    let (daemon, at_restart) = (d.daemon.clone(), Arc::new(Mutex::new(vec![])));
    let a2 = at_restart.clone();
    *fx.on_restart.lock().unwrap() = Some(Box::new(move |_u: &str| a2.lock().unwrap().push(daemon.running_count())));
    // Each answer of the running count that says j1 still runs.
    let (busy, inner) = (Arc::new(tokio::sync::Notify::new()), admin_running(fx.root.clone()));
    let b2 = busy.clone();
    let running = move || -> BoxFut<'static, Option<u64>> {
        let (fut, b) = (inner(), b2.clone());
        Box::pin(async move {
            let n = fut.await?;
            if n.is_some_and(|n| n > 0) {
                b.notify_one();
            }
            Ok(n)
        })
    };
    let release = fx.release_probe();
    let wait = async {
        // Two polls (`poll` apart) saw j1 running, and nothing was restarted meanwhile.
        busy.notified().await;
        busy.notified().await;
        assert!(fx.calls().is_empty(), "no systemctl call while j1 runs: {:?}", fx.calls());
        assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running));
        assert!(fx.logged("waiting for 1"), "{:?}", fx.logs.lock().unwrap());
        fx.end_op("j1");
    };
    let (r, ()) = tokio::join!(fx.apply_with(&running, &release), wait);
    assert_eq!(r, Applied::Committed);
    assert_eq!(fx.calls(), RESTARTS);
    assert_eq!(*at_restart.lock().unwrap(), [0, 0], "nothing ran at either restart");
    until_done(&d, "j1").await;
    d.kill();
}

#[tokio::test]
async fn every_error_ends_the_attempt() {
    // A staged tag missing: the promote fails before the swap.
    let fx = forward();
    fx.docker.untag("dat/egress:staging-1-0a0b0c0d").unwrap();
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::Failed(why) if why.contains("dat/egress")), "{r:?}");
    fx.live_is("0.1.0");
    assert!(fx.calls().is_empty(), "no restart: {:?}", fx.calls());
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed.contains_key("0.2.0") && s.repair.is_none(), "{s:?}");
    assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
    assert!(fx.staging().is_empty(), "{:?}", fx.staging());

    // A restart that fails: an unhealthy release, rolled back.
    let fx = forward();
    fx.systemd.fail.lock().unwrap().insert("restart dat-worker-connector.service".into());
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::RolledBack(why) if why.contains("dat-worker-connector.service")), "{r:?}");
    assert!(fx.state().attempt.is_none());
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    fx.live_is("0.1.0");

    // An unreadable release.json of `to`: repair.
    let fx = forward();
    fx.world.healthy.store(false, Ordering::SeqCst);
    std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), "{broken").unwrap();
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::Repair(why) if why.contains("release.json")), "{r:?}");
    let s = fx.state();
    assert!(s.attempt.is_none() && s.repair.as_ref().is_some_and(|r| r.version == "0.2.0"), "{s:?}");
}

#[tokio::test]
async fn a_marker_from_another_attempt_never_counts() {
    let fx = forward();
    fx.world.healthy.store(false, Ordering::SeqCst);
    std::fs::create_dir_all(fx.layout.update_dir()).unwrap();
    std::fs::write(fx.layout.healthy("old"), b"").unwrap();
    // One that this attempt's killed earlier run left is removed before the restart: it doesn't count either.
    std::fs::write(fx.layout.healthy(ID), b"").unwrap();
    assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
}

/// The commit's retention runs under state.lock with fresh state: a request that starts right after the commit
/// never loses its partial or its verified release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commits_retention_never_removes_the_next_attempts_release() {
    let fx = forward();
    let next = Arc::new(Mutex::new(None));
    let (l, n2) = (fx.layout.clone(), next.clone());
    *fx.on_log.lock().unwrap() = Some(Box::new(move |line: &str| {
        if !line.contains("retention") || n2.lock().unwrap().is_some() {
            return;
        }
        // A new owner request (attempt B to 0.3.0), as soon as state.lock is free.
        let l = l.clone();
        *n2.lock().unwrap() = Some(std::thread::spawn(move || {
            let _held = state::lock(&l, Duration::from_secs(10)).unwrap();
            let mut s = state::read(&l).unwrap();
            s.attempt = Some(Attempt { id: "2-0b0b0c0d".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Fetching,
                mode: Mode::Optional, by: By::Owner, started_at: 2, staged: vec![], back: false, waiting_for: None, last_error: None });
            state::write(&l, &s).unwrap();
            std::fs::create_dir_all(l.partial(&v("0.3.0"), "2-0b0b0c0d")).unwrap();
            release_json(&l, "0.3.0", true);
        }));
        std::thread::sleep(Duration::from_millis(200));
    }));
    assert_eq!(fx.apply().await, Applied::Committed);
    next.lock().unwrap().take().expect("retention ran").join().unwrap();
    assert!(fx.layout.partial(&v("0.3.0"), "2-0b0b0c0d").is_dir(), "B's partial survives");
    assert!(fx.layout.release(&v("0.3.0")).join("release.json").is_file(), "B's release survives");
    assert_eq!(fx.state().attempt.unwrap().id, "2-0b0b0c0d");
}

#[tokio::test]
async fn a_re_run_after_a_crash_at_each_step_finishes_the_same_attempt() {
    let committed = {
        let fx = forward();
        assert_eq!(fx.apply().await, Applied::Committed);
        fx.end()
    };
    let (rolled, why) = {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        let r = fx.apply().await;
        let Applied::RolledBack(why) = r else { panic!("{r:?}") };
        (fx.end(), why)
    };
    type Crash = Box<dyn Fn(&Fx)>;
    let to = || v("0.2.0");
    let commits: Vec<(&str, Crash)> = vec![
        ("after the retag", Box::new(|fx: &Fx| fx.retagged())),
        ("after the swap", Box::new(move |fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&to()).unwrap();
        })),
        ("after the first restart", Box::new(move |fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&to()).unwrap();
            *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
        })),
        ("after the marker, before the commit", Box::new(move |fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&to()).unwrap();
            *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
            std::fs::write(fx.layout.healthy(ID), b"").unwrap();
            let l = fx.layout.clone();
            // The old marker is gone before the restart: only a fresh one counts.
            *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| assert!(!l.healthy(ID).exists(), "a stale marker at {u}")));
        })),
        ("after the commit dropped the staging tags, before its write", Box::new(move |fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&to()).unwrap();
            *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
            stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
        })),
        ("after the commit's write", Box::new(move |fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&to()).unwrap();
            // Staging tags go before the write (nothing would know them after it).
            stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
            fx.set(|s| {
                crate::update::attempt::end_applying(s, ID, crate::update::attempt::Ending::Committed).unwrap();
            });
        })),
    ];
    for (at, crash) in commits {
        let fx = forward();
        crash(&fx);
        let r = fx.apply().await;
        let want = if at == "after the commit's write" { Applied::NotOpen } else { Applied::Committed };
        assert_eq!(r, want, "{at}");
        assert_eq!(fx.end(), committed, "{at}");
        assert_eq!(fx.apply().await, Applied::NotOpen, "{at}");
    }
    let rollbacks: Vec<(&str, Crash)> = vec![
        ("after rolling_back was written", Box::new(|fx: &Fx| {
            fx.retagged();
            fx.layout.swap_current(&v("0.2.0")).unwrap();
            *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
        })),
        ("after the rollback's restarts, before its final write", Box::new(|fx: &Fx| {
            fx.retagged();
            stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
        })),
        ("between the rollback's daemon and connector restarts", Box::new(|fx: &Fx| {
            fx.retagged();
            stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
        })),
        ("after the rollback dropped the staging tags, before its final write", Box::new(|fx: &Fx| {
            fx.retagged();
            stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
            stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
        })),
    ];
    for (at, crash) in rollbacks {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        crash(&fx);
        fx.set(|s| {
            s.attempt.as_mut().unwrap().step = Step::RollingBack;
            s.failed.insert("0.2.0".into(), why.clone());
        });
        assert_eq!(fx.apply().await, Applied::RolledBack(why.clone()), "{at}");
        assert_eq!(fx.end(), rolled, "{at}");
        assert_eq!(fx.apply().await, Applied::NotOpen, "{at}");
        if !at.starts_with("after rolling_back was written") {
            // The daemon answers `from`: never restarted; the connector is (it may still be `to`'s).
            assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "{at}");
        }
    }
}
