use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_needed_drain_waits_for_the_running_op_then_launches_apply() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    let at_run = fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    let a = fx.start(needed("0.2.0", By::Owner)).await;
    fx.until_waiting_for(1).await;
    assert_eq!(fx.up.waiting_for(), Some(1));
    assert_eq!(try_start(&mut c, "new1").await, "error: updating: 0.2.0, waiting for 1 job");
    assert_eq!(fx.state().attempt.unwrap().step, Step::Draining, "the op still runs");
    assert!(fx.runs().is_empty());
    fx.end_op("run1");
    until_done(&d, "run1").await;
    fx.until_runs(1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    assert_eq!(fx.runs(), [fx.apply_argv(&a.id)]);
    assert_eq!(*at_run.lock().unwrap(), [0]);
    assert_eq!(fx.up.waiting_for(), None);
    assert!(try_start(&mut c, "new2").await.contains("updating: 0.2.0"), "the on-disk gate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_optional_drain_waits_for_an_idle_moment_and_starts_keep_running_meanwhile() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    let at_run = fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    fx.start(req("0.2.0", By::Owner)).await;
    fx.until_waiting_for(1).await;
    fx.start_held(&mut c, "run2").await;
    fx.end_op("run1");
    until_done(&d, "run1").await;
    fx.until_waiting_for(1).await;
    assert!(fx.runs().is_empty(), "run2 still runs");
    fx.end_op("run2");
    until_done(&d, "run2").await;
    fx.until_runs(1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    assert_eq!(*at_run.lock().unwrap(), [0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn now_upgrades_a_waiting_optional_drain_to_needed() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    let at_run = fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    fx.start(req("0.2.0", By::Owner)).await;
    fx.until_waiting_for(1).await;
    fx.start_held(&mut c, "run2").await;
    assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(a)) if a.mode == Mode::Needed));
    until_refused(&mut c, "0.2.0").await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Draining);
    fx.end_op("run1");
    fx.end_op("run2");
    until_done(&d, "run1").await;
    until_done(&d, "run2").await;
    fx.until_runs(1).await;
    assert_eq!(*at_run.lock().unwrap(), [0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_restart_during_the_drain_re_sends_it() {
    let granted = pause();
    let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
    let d = daemon(&fx).await;
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    fx.start(needed("0.2.0", By::Owner)).await;
    fx.until_waiting_for(1).await;
    // A crash (spec §8 "daemon restarts"), not an update path: the restarted daemon fails run1 (WorkerRestarted).
    d.kill();
    let d = daemon(&fx).await;
    assert_eq!(d.daemon.ops.status("run1").unwrap(), Some(Status::Failed));
    granted.reached.notified().await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Draining, "the gate on disk is still open");
    let mut c = fx.client().await;
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the re-sent drain refuses");
    granted.go.notify_one();
    fx.until_runs(1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_systemd_run_fails_the_attempt_and_lifts_the_drain() {
    let fx = live(Running::default());
    let _d = daemon(&fx).await;
    fx.systemd.fail_run.store(true, Ordering::SeqCst);
    let mut c = fx.client().await;
    let a = fx.start(needed("0.2.0", By::Owner)).await;
    let s = fx.until_ended().await;
    assert!(s.failed["0.2.0"].starts_with("couldn't start the apply unit"), "{:?}", s.failed);
    assert_eq!(fx.runs(), [fx.apply_argv(&a.id)]);
    assert!(fx.any_staging().is_empty(), "{:?}", fx.any_staging());
    assert_eq!(fx.releases(), ["0.1.0"]);
    until_admitted(&mut c).await;
    assert!(fx.up.running.drain.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_launch_failure_and_a_delayed_apply_never_both_win() {
    // (a) The driver holds state.lock at the pause when the apply starts: the apply waits, then finds nothing open.
    let hook = pause();
    let fx = live(Running { launch_failed: Some(hook.clone()), ..Default::default() });
    let _d = daemon(&fx).await;
    fx.systemd.fail_run.store(true, Ordering::SeqCst);
    let mut c = fx.client().await;
    let a = fx.start(needed("0.2.0", By::Owner)).await;
    hook.reached.notified().await;
    let docker_calls = fx.docker.calls.lock().unwrap().len();
    let (l, id) = (fx.layout.clone(), a.id.clone());
    let apply = tokio::task::spawn_blocking(move || state::claim_apply(&l, &id, Duration::from_secs(10)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!apply.is_finished(), "the apply waits for state.lock");
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    hook.go.notify_one();
    assert!(!apply.await.unwrap().unwrap(), "NotOpen");
    assert!(!fx.layout.apply_started(&a.id).exists());
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed["0.2.0"].starts_with("couldn't start the apply unit"), "{s:?}");
    assert_eq!(fx.systemd.calls.lock().unwrap().clone(), [fx.apply_argv(&a.id)], "one launch, nothing else");
    let after: Vec<String> = fx.docker.calls.lock().unwrap()[docker_calls..].to_vec();
    assert!(after.iter().all(|c| c.starts_with("untag ") && c.contains(":staging-")), "only the attempt's cleanup: {after:?}");
    until_admitted(&mut c).await;

    // (b) The apply takes the lock first and writes its marker: the driver ends nothing and watches.
    let fx = build(None, Running::default(), UpdateTuning { watch: Duration::from_secs(3600), ..UpdateTuning::fast() });
    let _d = daemon(&fx).await;
    fx.systemd.fail_run.store(true, Ordering::SeqCst);
    let claimed = Arc::new(std::sync::Mutex::new(None));
    let (l, cl) = (fx.layout.clone(), claimed.clone());
    *fx.systemd.on_run.lock().unwrap() = Some(Box::new(move |_: &FakeSystemd, _: &str| {
        let s = state::read(&l).unwrap();
        let id = s.attempt.unwrap().id;
        *cl.lock().unwrap() = Some(state::claim_apply(&l, &id, Duration::from_secs(10)).unwrap());
    }));
    let mut c = fx.client().await;
    let a = fx.start(needed("0.2.0", By::Owner)).await;
    fx.until_watching().await;
    assert_eq!(*claimed.lock().unwrap(), Some(true));
    assert!(fx.layout.apply_started(&a.id).exists());
    let s = fx.state();
    assert_eq!(s.attempt.unwrap().step, Step::Applying);
    assert!(s.failed.is_empty());
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the gate stays closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ambiguous_launch_is_left_to_the_watch() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    fx.systemd.fail_run.store(true, Ordering::SeqCst);
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let mut c = fx.client().await;
    fx.start(needed("0.2.0", By::Owner)).await;
    fx.until_watching().await;
    tokio::time::sleep(Duration::from_millis(100)).await; // five watch periods
    assert_eq!(fx.runs().len(), 1, "an active unit is left alone");
    let s = fx.state();
    assert_eq!(s.attempt.unwrap().step, Step::Applying);
    assert!(s.failed.is_empty());
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"));
    // The unit ends with the attempt still open: the watch launches it again.
    fx.systemd.fail_run.store(false, Ordering::SeqCst);
    fx.runs_stay_active(&d);
    fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
    fx.until_runs(2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(fx.runs().len(), 2);
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_unit_that_dies_is_launched_again_then_the_attempt_ends() {
    let fx = live(Running::default());
    let _d = daemon(&fx).await;
    let kept = fx.kept();
    let mut c = fx.client().await;
    let a = fx.start(needed("0.2.0", By::Owner)).await;
    let s = fx.until_ended().await;
    assert_eq!(fx.runs(), vec![fx.apply_argv(&a.id); 4], "1 + 3 launches");
    assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
    assert!(s.repair.is_none());
    assert_eq!(s.current.as_deref(), Some("0.1.0"));
    assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    assert_eq!(fx.kept(), kept, "the live tags are 0.1.0's");
    until_admitted(&mut c).await;
    assert!(fx.up.running.drain.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_after_the_grant_never_lifts_the_drain() {
    let granted = pause();
    let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
    let d = daemon(&fx).await;
    let at_run = fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start(req("0.2.0", By::Owner)).await;
    granted.reached.notified().await;
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "granted");
    assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
    assert!(try_start(&mut c, "new2").await.contains("updating: 0.2.0"), "the granted drain holds");
    granted.go.notify_one();
    fx.until_runs(1).await;
    assert_eq!(*at_run.lock().unwrap(), [0]);
    assert!(try_start(&mut c, "new3").await.contains("updating: 0.2.0"));
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseding_during_the_drain_lifts_it() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    fx.fetch.fail(&fx.url("0.2.1", MANIFEST), "connection refused");
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    fx.start(needed("0.2.0", By::Controller)).await;
    fx.until_waiting_for(1).await;
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"));
    let new = fx.start(req("0.2.1", By::Owner)).await;
    until_admitted(&mut c).await;
    assert!(fx.up.running.drain.lock().unwrap().is_none());
    assert_eq!(fx.up.waiting_for(), None);
    assert_eq!(fx.state().attempt.unwrap().id, new.id);
    fx.end_op("run1");
    until_done(&d, "run1").await;
}

/// Spec §9.2/§9.4: `update.auto` off abandons a controller's attempt at its next step, the drain included, with
/// no other hello; an owner's attempt is not touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_abandons_a_controllers_drain_in_either_mode() {
    for mode in [Mode::Optional, Mode::Needed] {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(Request { mode, ..req("0.2.0", By::Controller) }).await;
        fx.until_waiting_for(1).await;
        if mode == Mode::Needed {
            until_refused(&mut c, "0.2.0").await;
        }
        profile(&fx.root, "  auto: false\n");
        let s = fx.until_ended().await;
        assert!(s.failed.is_empty() && s.manual.is_empty(), "{mode:?}: {s:?}");
        until_admitted(&mut c).await;
        assert!(fx.up.running.drain.lock().unwrap().is_none(), "{mode:?}");
        fx.end_op("run1");
        until_done(&d, "run1").await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(fx.runs().is_empty(), "{mode:?}: no apply");
        assert!(fx.any_staging().is_empty(), "{mode:?}: {:?}", fx.any_staging());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_during_a_successful_build_never_applies() {
    let fx = live(Running::default());
    let _d = daemon(&fx).await;
    let root = fx.root.clone();
    *fx.docker.on_build.lock().unwrap() = Some(Box::new(move |_| profile(&root, "  auto: false\n")));
    fx.start(needed("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert!(s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.runs().is_empty(), "no apply");
    let mut c = fx.client().await;
    assert!(!try_start(&mut c, "n1").await.contains("updating:"), "no drain left");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_with_auto_off_abandons_a_controllers_drain_instead_of_resending_it() {
    let fx = fixture();
    let _d = daemon(&fx).await;
    let mut s = fx.state();
    s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000011", Step::Draining, T0) });
    state::write(&fx.layout, &s).unwrap();
    profile(&fx.root, "  auto: false\n");
    fx.up.resume().await.unwrap();
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
    let mut c = fx.client().await;
    assert!(!try_start(&mut c, "n1").await.contains("updating:"));
    assert!(fx.up.running.driver.lock().unwrap().is_none() && fx.up.running.drain.lock().unwrap().is_none());
    // An owner's attempt is re-sent as before.
    let mut s = fx.state();
    s.attempt = Some(Attempt { mode: Mode::Needed, by: By::Owner, ..open("999-00000012", Step::Draining, T0) });
    state::write(&fx.layout, &s).unwrap();
    fx.up.resume().await.unwrap();
    assert!(try_start(&mut c, "n2").await.contains("updating: 0.2.0"));
    fx.up.stop_driver("999-00000012");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_reopens_a_waiting_optional_drain_once_without_an_error() {
    let fx = live(Running::default());
    let d = daemon(&fx).await;
    fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start_held(&mut c, "run1").await;
    fx.start(req("0.2.0", By::Owner)).await;
    fx.until_waiting_for(1).await;
    assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
    // A second message finds the session already needed: nothing more is reopened.
    fx.up.running.driver.lock().unwrap().as_ref().unwrap().upgrade.send(()).unwrap();
    until_refused(&mut c, "0.2.0").await;
    fx.until_waiting_for(1).await;
    assert_eq!(fx.up.running.errors.load(Ordering::SeqCst), 0);
    assert!(fx.state().attempt.unwrap().last_error.is_none());
    fx.end_op("run1");
    until_done(&d, "run1").await;
    fx.until_runs(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_timeout_after_the_grant_keeps_the_drain_and_still_applies() {
    let granted = pause();
    let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
    let d = daemon(&fx).await;
    fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start(req("0.2.0", By::Owner)).await;
    granted.reached.notified().await;
    fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
    let l = fx.layout.clone();
    let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
    granted.go.notify_one();
    for _ in 0..1000 {
        if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the advance never hit the held lock");
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the granted drain holds meanwhile");
    drop(held);
    fx.until_runs(1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_admitted_after_a_restart_lost_the_drain_is_waited_for_before_the_launch() {
    let granted = pause();
    let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
    let d = daemon(&fx).await;
    fx.runs_stay_active(&d);
    fx.start(needed("0.2.0", By::Owner)).await;
    granted.reached.notified().await;
    // The daemon restarts after "done" and before `advance(Applying)`: its drain is gone and `draining` gates
    // nothing on disk, so a start is admitted.
    d.kill();
    let d = daemon(&fx).await;
    let at_run = fx.runs_stay_active(&d);
    let mut c = fx.client().await;
    fx.start_held(&mut c, "late1").await;
    granted.go.notify_one();
    fx.until_step(Step::Applying).await;
    assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the on-disk gate");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.runs().is_empty(), "no launch while late1 runs");
    fx.end_op("late1");
    until_done(&d, "late1").await;
    fx.until_runs(1).await;
    assert_eq!(*at_run.lock().unwrap(), [0]);
}

/// A stub daemon on connector.sock: each drain session gets `ok waiting`, then the pushes the test sends;
/// a `running` request gets 0. Returns the push sender and the count of drain sessions.
fn stub_daemon(root: &Path) -> (tokio::sync::mpsc::UnboundedSender<Msg>, Arc<AtomicU32>) {
    use crate::worker::proto::{self, Line, LINE_MAX};
    let sock = crate::worker::daemon::connector_socket_path(root);
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
    let rx = Arc::new(tokio::sync::Mutex::new(rx));
    let drains = Arc::new(AtomicU32::new(0));
    let n = drains.clone();
    tokio::spawn(async move {
        loop {
            let (s, _) = listener.accept().await.unwrap();
            let (rx, n) = (rx.clone(), n.clone());
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = tokio::io::BufReader::new(r);
                let Ok(Line::Text(l)) = proto::read_line_capped(&mut r, LINE_MAX).await else { return };
                let Ok(Msg::Admin(req)) = proto::decode(&l) else { return };
                if req.get("running").is_some() {
                    let _ = proto::write_msg(&mut w, &Msg::Ok(json!({"running": 0}))).await;
                    return;
                }
                n.fetch_add(1, Ordering::SeqCst);
                proto::write_msg(&mut w, &Msg::Ok(json!({"drain": "waiting"}))).await.unwrap();
                let mut rx = rx.lock().await;
                while let Some(m) = rx.recv().await {
                    if proto::write_msg(&mut w, &m).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (tx, drains)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_after_the_grant_while_the_count_is_still_read_keeps_the_session() {
    let fx = live(Running::default());
    fx.systemd.on_run.lock().unwrap().replace(Box::new(|sd: &FakeSystemd, u: &str| {
        sd.active.lock().unwrap().insert(u.to_string());
    }));
    let (push, drains) = stub_daemon(&fx.root);
    fx.start(req("0.2.0", By::Owner)).await;
    fx.until_step(Step::Draining).await;
    push.send(Msg::Drained(true)).unwrap();
    // Pushes arrive in order: once 5 is recorded, the grant was read, and the loop still waits for 0.
    push.send(Msg::Running(5)).unwrap();
    fx.until_waiting_for(5).await;
    assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(drains.load(Ordering::SeqCst), 1, "the granted session was kept");
    assert_eq!(fx.state().attempt.unwrap().step, Step::Draining);
    push.send(Msg::Running(0)).unwrap();
    fx.until_runs(1).await;
    assert_eq!(drains.load(Ordering::SeqCst), 1);
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

/// Decision 20, as the apply's own wait: no admin socket and daemon.lock free means no daemon, so nothing runs;
/// daemon.lock held without an answer is waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_launch_waits_for_a_daemon_that_holds_its_lock_but_not_for_none() {
    let fx = fixture();
    let mut s = fx.state();
    s.attempt = Some(open("999-00000013", Step::Applying, T0));
    state::write(&fx.layout, &s).unwrap();
    let held = crate::worker::daemon::lock_root(&fx.root).unwrap().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), fx.up.wait_idle("999-00000013")).await.is_err(), "daemon.lock is held");
    drop(held);
    let idle = tokio::time::timeout(Duration::from_secs(5), fx.up.wait_idle("999-00000013")).await;
    assert_eq!(idle.ok(), Some(true), "no daemon runs");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dying_apply_unit_after_the_swap_ends_in_repair_on_to_without_a_stop() {
    let fx = live(Running::default());
    // The apply swapped and restarted, then kept dying: the daemon answers 0.2.0, the link → 0.2.0.
    let _d = spawn_gated_with_release(&fx.root, fx.layout.state_json(), "0.2.0").await.unwrap();
    let l = fx.layout.clone();
    *fx.systemd.on_run.lock().unwrap() = Some(Box::new(move |_: &FakeSystemd, _: &str| l.swap_current(&v("0.2.0")).unwrap()));
    let mut c = fx.client().await;
    fx.start(needed("0.2.0", By::Owner)).await;
    let s = fx.until_ended().await;
    assert_eq!(fx.runs().len(), 4);
    assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
    let r = s.repair.expect("repair");
    assert_eq!((r.version.as_str(), s.current.as_deref(), s.previous.as_deref()), ("0.2.0", Some("0.2.0"), Some("0.1.0")));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert!(!fx.systemd.calls.lock().unwrap().iter().any(|c| c.starts_with("systemctl")), "nothing stopped");
    assert!(try_start(&mut c, "new1").await.starts_with("error: repair:"), "gate case (c)");
    assert!(fx.up.running.drain.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redrain_re_sends_a_recorded_drain_once() {
    let fx = fixture();
    let _d = daemon(&fx).await;
    fx.up.redrain().await.unwrap(); // nothing recorded: a no-op
    let mut c = fx.client().await;
    assert!(!try_start(&mut c, "n0").await.contains("updating:"));
    let mut s = fx.state();
    s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000010", Step::Draining, T0) });
    state::write(&fx.layout, &s).unwrap();
    fx.up.redrain().await.unwrap();
    assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.0"));
    fx.up.redrain().await.unwrap(); // already held by this updater: no second session
    assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == "999-00000010"));
}
