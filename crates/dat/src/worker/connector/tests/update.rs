use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_update_runs_through_connector_ctl() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    // Recovery at start retains only `current` (and `previous`): 0.2.0 is downloaded again.
    publish_release(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.2.0", r#"{"min_updater": "0.1.0"}"#);
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let a = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap().attempt();
    assert_eq!((a["to"].as_str(), a["from"].as_str(), a["by"].as_str(), a["mode"].as_str()),
        (Some("0.2.0"), Some("0.1.0"), Some("owner"), Some("optional")), "{a}");
    let s = fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await;
    assert_eq!(s.attempt.unwrap().id, a["id"].as_str().unwrap());
    eventually(|| fx.runs().len() == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owners_update_without_to_uses_the_asked_release() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let e = ctl::request_update(w.root.path(), None, false, false, None).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "no laptop has asked for a release yet: `dat worker update --to <version>`");
    let e = ctl::request_update(w.root.path(), Some("0.1.0".into()), false, false, None).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "already on 0.1.0");
    fx.set(|s| s.asked = Some("0.2.0".into()));
    let a = ctl::request_update(w.root.path(), None, false, true, None).await.unwrap().attempt();
    assert_eq!((a["to"].as_str(), a["mode"].as_str()), (Some("0.2.0"), Some("needed")), "{a}");
}

/// The downgrade warning is the connector's, under state.lock: a CLI that reads another home (an unpacked binary
/// outside the layout, with no home variables) still has to confirm.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_downgrade_from_an_unpacked_cli_is_confirmed_against_the_connectors_current() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    let info = ReleaseInfo { version: "0.2.0".into(), proto: proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: false };
    std::fs::write(fx.layout.release(&rel("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    fx.set(|s| (s.current, s.previous) = (Some("0.2.0".into()), None));
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let elsewhere = tempfile::tempdir().unwrap();
    let cli_home = Layout { home: elsewhere.path().join("default-home") };
    let root = w.root.path().to_path_buf();
    let e = crate::update::cli::update_in(&cli_home, Some("0.1.0".into()), true, false, None,
        |to, c| ctl::request_update(&root, Some(to), true, false, c)).await.unwrap_err();
    assert!(format!("{e:#}").contains("0.2.0 doesn't allow going back") && format!("{e:#}").contains("--yes"), "{e:#}");
    assert!(fx.state().attempt.is_none(), "nothing started");
    let out = crate::update::cli::update_in(&cli_home, Some("0.1.0".into()), true, true, None,
        |to, c| ctl::request_update(&root, Some(to), true, false, c)).await.unwrap();
    assert!(out.contains("updating to 0.1.0"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_connector_refuses_update() {
    let w = PairedWorker::start(false).await;
    let e = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "this worker runs dat from a checkout without self-update");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_connector_resumes_building_without_a_drain() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Building, Mode::Needed)));
    // The build keeps meeting a network outage, so the attempt stays in `building` until the test clears it.
    fx.docker.fail_next("dat/egress", &[NET; 5000]);
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = open_when_ready(&w, &laptop).await;
    let status = try_start(&mut c, "s1").await;
    assert!(!status.contains("updating"), "no drain while building: {status}");
    assert_eq!(fx.state().attempt.unwrap().step, Step::Building);
    fx.docker.fail_build.lock().unwrap().clear();
    fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await;
    eventually(|| fx.runs().len() == 1).await;
    assert!(fx.state().failed.is_empty(), "a restart never marks a version failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_connector_re_sends_a_drain_before_admitting_anyone() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
    let d = fx.daemon("0.1.0").await;
    let _ssh = fx.start_held("run1").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = open_when_ready(&w, &laptop).await;
    assert!(try_start(&mut c, "s1").await.contains("updating: 0.2.0"), "the first start after the barrier is refused");
    assert!(fx.runs().is_empty(), "run1 still runs");
    std::fs::write(fx.hold("run1"), b"").unwrap();
    until_done(&w.daemon, "run1").await;
    eventually(|| fx.runs().len() == 1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

/// Spec §9.4 step 3: after a daemon restart during a drain, no laptop is admitted until the drain is set again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_restart_during_a_drain_closes_admission_until_it_is_re_sent() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
    let lost = fx.up.pause_when_drain_lost();
    let d = fx.daemon("0.1.0").await;
    let _ssh = fx.start_held("run1").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = open_when_ready(&w, &laptop).await;
    assert!(try_start(&mut c, "s1").await.contains("updating: 0.2.0"));
    // The daemon restarts (a crash, not an update path; its restart fails run1): the drain went with its session.
    w.daemon.halt();
    lost.reached.notified().await;
    let _d2 = fx.daemon("0.1.0").await;
    for _ in 0..3 {
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed before the drain is re-sent");
        assert!(refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0"), "{e:#}");
    }
    lost.go.notify_one();
    refused_for_the_update(&fx, &w, &laptop, "s2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applying_with_the_unit_active_is_left_to_it_and_the_marker_is_written() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let d = fx.daemon("0.2.0").await;
    let _w = fx.worker(d).await;
    eventually(|| fx.layout.healthy(ID).exists()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.runs().is_empty(), "the active unit is left to finish");
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn applying_with_the_unit_gone_is_applied_again() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    let d = fx.daemon("0.1.0").await;
    let _w = fx.worker(d).await;
    eventually(|| fx.runs().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fx.runs().len(), 1, "launched once, then watched");
    assert!(fx.runs()[0].ends_with(&format!("worker update apply {ID}")), "{:?}", fx.runs());
}

/// Only the connector of `to` writes the marker: `from`'s (still up, or restarted by a crash loop) never does,
/// even while the daemon answers `to`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_from_connector_never_writes_the_marker() {
    let mut fx = up_fx("0.1.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let d = fx.daemon("0.2.0").await;
    let _w = fx.worker(d).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!fx.layout.healthy(ID).exists(), "the connector runs 0.1.0");
}

/// Spec §12: the relay down during the health window; the marker depends on the daemon only, so it commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marker_is_written_with_the_relay_down() {
    let fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    // A relay nobody listens on.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", dead.local_addr().unwrap());
    drop(dead);
    cli::relay_init(&fx.path, &url, false, None).unwrap();
    let _d = fx.daemon("0.2.0").await;
    // The connector serves through the relay alone, which never answers.
    let (root, up) = (fx.path.clone(), fx.up.clone());
    let connector = tokio::spawn(async move { serve_with(&root, Listen::Bound(vec![]), Tuning::default(), None, Some(up), None).await });
    eventually(|| fx.layout.healthy(ID).exists()).await;
    assert!(!connector.is_finished(), "the connector serves on");
    connector.abort();
}

/// Spec §12: a connector restarted while an optional attempt fetches sends no drain, and a compatible laptop's
/// start is admitted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_connector_resumes_an_optional_fetch_without_a_drain() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    let mut a = open_attempt(Step::Fetching, Mode::Optional);
    (a.to, a.by) = ("0.3.0".into(), By::Controller);
    fx.set(|s| s.attempt = Some(a));
    // Nothing is published for 0.3.0: the fetch keeps meeting a passing error.
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = open_when_ready(&w, &laptop).await;
    let status = try_start(&mut c, "s1").await;
    assert!(!status.contains("updating"), "no drain while fetching: {status}");
    let a = fx.until("a passing error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await.attempt.unwrap();
    assert_eq!(a.step, Step::Fetching);
    assert!(fx.state().failed.is_empty(), "a restart never marks a version failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_marker_waits_for_the_daemon_of_this_release() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let d = fx.daemon("0.1.0").await;
    let _w = fx.worker(d).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!fx.layout.healthy(ID).exists(), "the daemon answers 0.1.0");
}

#[tokio::test]
async fn update_with_the_connector_stopped_says_how_to_start_it() {
    let d = tempfile::tempdir().unwrap();
    let e = ctl::request_update(d.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
    assert_eq!(format!("{e:#}"), "the connector isn't running; `systemctl --user start dat-worker-connector`");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_left_by_a_crash_is_relaunched_with_no_daemon_running() {
    let mut fx = up_fx("0.1.0", "0.2.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    let d = fx.daemon("0.2.0").await;
    d.halt();
    let w = fx.worker(d).await;
    eventually(|| fx.runs().len() == 1).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    for _ in 0..3 {
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed");
        let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!((r.kind.as_str(), &r.extra["to"]), ("updating", &json!("0.2.0")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connector_in_repair_serves_without_its_daemon() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| {
        s.current = Some("0.2.0".into());
        s.previous = Some("0.1.0".into());
        s.repair = Some(Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
    });
    let d = fx.daemon("0.2.0").await;
    d.halt();
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed");
    let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
    assert_eq!((r.kind.as_str(), &r.extra["version"]), ("update_failed", &json!("0.2.0")));
    let e = ctl::request_update(w.root.path(), Some("0.2.0".into()), false, false, None).await.unwrap_err();
    assert!(format!("{e:#}").contains("needs a manual repair"), "connector-ctl.sock answers: {e:#}");
    assert_eq!(fx.layout.current(), Some(rel("0.2.0")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_redrain_keeps_admission_closed_until_it_succeeds() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.runs_stay_active();
    fx.set(|s| s.attempt = Some(open_attempt(Step::Draining, Mode::Needed)));
    let d = fx.daemon("0.1.0").await;
    d.daemon.refuse_drains.store(u32::MAX, Ordering::SeqCst);
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    // Refused twice: the connector retries the drain.
    eventually(|| w.daemon.daemon.refuse_drains.load(Ordering::SeqCst) <= u32::MAX - 2).await;
    for _ in 0..3 {
        let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("never welcomed while the drain is refused");
        assert!(refusal(&e).is_some_and(|r| r.kind == "updating"), "{e:#}");
    }
    w.daemon.daemon.refuse_drains.store(0, Ordering::SeqCst);
    refused_for_the_update(&fx, &w, &laptop, "s1").await;
    eventually(|| fx.runs().len() == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connector_restarted_mid_apply_leaves_current_at_to() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let d = fx.daemon("0.2.0").await;
    let _w = fx.worker(d).await;
    eventually(|| fx.layout.healthy(ID).exists()).await;
    assert_eq!(fx.layout.current(), Some(rel("0.2.0")), "the apply unit owns the link while applying");
    assert_eq!(fx.state().current.as_deref(), Some("0.1.0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_give_up_decides_on_what_runs() {
    // The swap never happened: `failed`, and the gate opens.
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.up.spent_relaunches(ID, 3);
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let s = fx.until("ended", |s| s.attempt.is_none()).await;
    assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
    assert!(s.repair.is_none());
    assert!(fx.runs().is_empty());
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let mut c = open_when_ready(&w, &laptop).await;
    assert!(!try_start(&mut c, "s1").await.contains("updating"), "the gate is open");

    // The link is on `to` and `to` answers: repair there, nothing stopped.
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.up.spent_relaunches(ID, 3);
    let d = fx.daemon("0.2.0").await;
    let _w = fx.worker(d).await;
    let s = fx.until("ended", |s| s.attempt.is_none()).await;
    assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.2.0"));
    assert_eq!(fx.layout.current(), Some(rel("0.2.0")));
    assert!(!fx.systemd.calls.lock().unwrap().iter().any(|c| c.starts_with("systemctl")), "{:?}", fx.systemd.calls.lock().unwrap());
    assert!(fx.runs().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_restart_with_no_attempt_closes_without_a_welcome() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    let d = fx.daemon("0.1.0").await;
    d.halt();
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = w.open(&laptop, &w.endpoints(true, false)).await.err().expect("no welcome");
    assert!(no_welcome(&e) && refusal(&e).is_none(), "{e:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_active_apply_found_at_start_is_watched() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Applying, Mode::Needed)));
    fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
    let d = fx.daemon("0.1.0").await;
    let _w = fx.worker(d).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fx.runs().is_empty(), "the active unit is left to finish");
    fx.runs_stay_active();
    fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
    eventually(|| fx.runs().len() == 1).await;
    assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
}

// R2d Task 3: the connector's hello answers with the decision (spec §4.2 step 4, §8, §9.4).
