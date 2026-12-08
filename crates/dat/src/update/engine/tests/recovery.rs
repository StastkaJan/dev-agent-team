use super::*;

// Recovery at connector start (Task 6).

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_early_after_a_repair_on_to_keeps_the_link_and_starts_nothing() {
    let fx = fixture_with(None);
    install(&fx.layout, &fx.docker, "0.2.0", POLICY);
    // What `apply`'s repair on `to` left: state and link on 0.2.0, which is gated (case c).
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    let mut s = fx.state();
    (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
    s.repair = Some(state::Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
    state::write(&fx.layout, &s).unwrap();
    let links = Arc::new(Mutex::new(vec![]));
    let (l2, l) = (links.clone(), fx.layout.clone());
    *fx.systemd.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| l2.lock().unwrap().push((u.to_string(), l.current()))));
    for _ in 0..2 {
        fx.up.resume_early().await.unwrap();
        fx.up.resume().await.unwrap();
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    }
    assert!(fx.systemd.calls.lock().unwrap().is_empty(), "no unit started or stopped: {:?}", fx.systemd.calls.lock().unwrap());
    assert!(links.lock().unwrap().is_empty());
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"], "a repair runs no retention");
    assert!(fx.up.running.driver.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recovery_with_no_attempt_finishes_a_commits_cleanup() {
    // A commit to 0.2.0 crashed between its write and its cleanup: 0.0.9 (the old previous), its tags and the
    // attempt's markers are left; and an older attempt's markers from another crash.
    let fx = fixture_with(Some("0.0.9"));
    install(&fx.layout, &fx.docker, "0.2.0", POLICY);
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    let mut s = fx.state();
    (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
    state::write(&fx.layout, &s).unwrap();
    for m in [fx.layout.healthy("5-0000000a"), fx.layout.apply_started("5-0000000a"), fx.layout.healthy("4-0000000b")] {
        std::fs::write(m, b"").unwrap();
    }
    std::fs::create_dir_all(fx.layout.partial(&v("0.3.0"), "3-0000000c")).unwrap();
    fx.up.resume_early().await.unwrap();
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
    assert!(fx.docker.tags.lock().unwrap().keys().all(|t| !t.ends_with(":dat-0.0.9")));
    let left: Vec<_> = std::fs::read_dir(fx.layout.update_dir()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("healthy-") || n.starts_with("apply-started-")).collect();
    assert!(left.is_empty(), "{left:?}");
    fx.up.resume_early().await.unwrap(); // idempotent
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);

    // An open attempt's markers stay; others go, and no retention runs.
    let fx = fixture_with(Some("0.0.9"));
    let mut s = fx.state();
    s.attempt = Some(open("7-0000000d", Step::Applying, T0));
    state::write(&fx.layout, &s).unwrap();
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    for m in [fx.layout.healthy("7-0000000d"), fx.layout.apply_started("7-0000000d"), fx.layout.healthy("5-0000000a")] {
        std::fs::write(m, b"").unwrap();
    }
    fx.up.resume_early().await.unwrap();
    assert!(fx.layout.healthy("7-0000000d").exists() && fx.layout.apply_started("7-0000000d").exists());
    assert!(!fx.layout.healthy("5-0000000a").exists());
    assert_eq!(fx.releases(), ["0.0.9", "0.1.0"]);
    fx.up.stop_driver("7-0000000d");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_apply_whose_unit_is_gone_is_launched_at_once() {
    // An hour between watches: only resume_early's own launch can be seen.
    let fx = build(None, Running::default(), UpdateTuning { watch: Duration::from_secs(3600), ..UpdateTuning::fast() });
    let mut s = fx.state();
    s.attempt = Some(open("7-0000000d", Step::Applying, T0));
    state::write(&fx.layout, &s).unwrap();
    fx.up.resume_early().await.unwrap();
    assert_eq!(fx.runs(), [fx.apply_argv("7-0000000d")]);
    assert_eq!(fx.up.running.relaunches.lock().unwrap().clone(), ("7-0000000d".to_string(), 1), "it counts toward the 3");
    assert!(fx.up.running.driver.lock().unwrap().as_ref().is_some_and(|d| d.id == "7-0000000d"), "the watch follows");
    fx.up.stop_driver("7-0000000d");
}

/// Recovery's redrain publishes its session only while its attempt is still the open draining one, under the lock
/// a supersede takes: a session opened for A, superseded by B meanwhile, is closed, and B's drain is granted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redrain_superseded_while_it_opens_leaves_no_session() {
    let granted = pause();
    let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
    let _d = daemon(&fx).await;
    publish_release(&fx.fetch, SRC, &fx.key, "0.2.1", POLICY);
    let mut s = fx.state();
    s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000014", Step::Draining, T0) });
    state::write(&fx.layout, &s).unwrap();
    let opened = pause();
    *fx.up.running.opened.lock().unwrap() = Some(opened.clone());
    let up = fx.up.clone();
    let resumed = tokio::spawn(async move { up.resume().await });
    opened.reached.notified().await;
    let b = fx.start(req("0.2.1", By::Owner)).await;
    opened.go.notify_one();
    resumed.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(10), granted.reached.notified()).await.expect("B's drain is granted");
    assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == b.id), "only B's session");
    let a = fx.state().attempt.unwrap();
    assert_eq!((a.id.as_str(), a.step), (b.id.as_str(), Step::Draining));
    let mut c = fx.client().await;
    assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.1"));
    fx.up.stop_driver(&b.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_retries_a_redrain_that_lost_to_another_session() {
    let fx = fixture();
    let _d = daemon(&fx).await;
    let mut s = fx.state();
    s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000010", Step::Draining, T0) });
    state::write(&fx.layout, &s).unwrap();
    // Another admin session holds a drain (what the driver's own session looks like to a racing redrain).
    let held = Drain::open(&fx.root, "0.2.0", false).await.unwrap().unwrap();
    let e = fx.up.resume().await.unwrap_err();
    assert!(format!("{e:#}").contains("already held"), "{e:#}");
    assert!(fx.up.running.driver.lock().unwrap().is_none(), "no driver until the drain is set");
    drop(held);
    fx.up.resume().await.unwrap();
    assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == "999-00000010"));
    let mut c = fx.client().await;
    assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.0"));
}

/// A controller attempt to 0.2.0 whose tarball trickles in: its driver is active, fetching, when this returns.
async fn driven_fetch(fx: &Fx) -> Attempt {
    let tgz = publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", POLICY);
    fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(40));
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.tarball_url("0.2.0")).await;
    a
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandon_declined_by_auto_turned_on_leaves_the_attempt_driven() {
    let fx = fixture();
    let a = driven_fetch(&fx).await;
    profile(&fx.root, "  auto: false\n");
    // The owner turns automatic updates back on while the hello's abandon makes its checks.
    let root = fx.root.clone();
    let still = move || {
        profile(&root, "  auto: true\n");
        true
    };
    assert!(!fx.up.abandon_if(&a.id, still).await, "declined");
    let got = fx.until_step(Step::Draining).await;
    assert_eq!(got.id, a.id, "the same attempt, still driven");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandon_whose_write_fails_leaves_the_attempt_driven() {
    let fx = fixture();
    let a = driven_fetch(&fx).await;
    profile(&fx.root, "  auto: false\n");
    fx.up.running.fail_ending_write.store(true, Ordering::SeqCst);
    assert!(!fx.up.abandon_if(&a.id, || true).await, "the ending wasn't written");
    fx.up.running.fail_ending_write.store(false, Ordering::SeqCst);
    profile(&fx.root, "  auto: true\n");
    assert_eq!(fx.state().attempt.map(|o| o.id), Some(a.id.clone()), "still open");
    let got = fx.until_step(Step::Draining).await;
    assert_eq!(got.id, a.id, "the same attempt, still driven");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abandon_with_auto_off_ends_the_driven_attempt() {
    let fx = fixture();
    let a = driven_fetch(&fx).await;
    profile(&fx.root, "  auto: false\n");
    assert!(fx.up.abandon_if(&a.id, || true).await);
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
    assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
}
