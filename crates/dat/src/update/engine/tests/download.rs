use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_download_and_build_reach_draining_with_nothing_live_touched() {
    let fx = fixture();
    let kept = fx.kept();
    let a = fx.start(req("0.2.0", By::Controller)).await;
    assert_eq!((a.step, a.started_at), (Step::Fetching, T0));
    let a = fx.until_step(Step::Draining).await;
    assert!(fx.layout.release(&v("0.2.0")).join("release.json").is_file());
    assert_eq!(fx.releases(), ["0.1.0", "0.2.0"], "no partial left");
    assert_eq!(a.staged.len(), SETUP_IMAGES.len(), "{:?}", a.staged);
    let mut built = fx.staging(&a.id);
    built.sort();
    let mut staged = a.staged.clone();
    staged.sort();
    assert_eq!(built, staged);
    let ctxs = stage::contexts(&Install::Layout { layout: fx.layout.clone(), version: v("0.2.0") }).unwrap();
    for c in &ctxs {
        assert_eq!(fx.docker.label(&format!("{}:staging-{}", c.image, a.id)).unwrap().as_deref(), Some(c.digest.as_str()));
    }
    assert_eq!(fx.kept(), kept);
    assert!(fx.state().failed.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bad_signature_fails_at_once_and_marks_the_version() {
    let fx = fixture();
    // Our key over other bytes: a trusted key id with a bad signature.
    fx.fetch.put(&fx.url("0.2.0", "dat-release.json.minisig"), fx.key.sign(b"something else").into_bytes());
    fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert!(s.failed["0.2.0"].contains("signature"), "{:?}", s.failed);
    assert!(s.manual.is_empty());
    assert_eq!(fx.releases(), ["0.1.0"]);
    assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_source_is_retried_then_fails_after_six_hours() {
    let fx = fixture();
    fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
    fx.start(req("0.2.0", By::Controller)).await;
    let a = fx.until("a last_error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await.attempt.unwrap();
    assert!(a.last_error.unwrap().contains("connection refused"));
    fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
    fx.clock.advance(SIX_H + Duration::from_secs(1));
    let s = fx.until_ended().await;
    let why = &s.failed["0.2.0"];
    assert!(why.starts_with("couldn't download 0.2.0") && why.contains("connection refused"), "{why}");
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deterministic_build_failure_after_two_images_fails_cleanly() {
    let fx = fixture();
    let kept = fx.kept();
    let line = "E: Package 'nope' has no installation candidate";
    fx.docker.fail_next("dat/proxy", &[line, line]);
    let a = fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert_eq!(s.failed["0.2.0"], format!("image dat/proxy failed to build: {line}"));
    assert_eq!(fx.builds().iter().filter(|b| b.starts_with("dat/proxy:")).count(), 2, "retried once at once: {:?}", fx.builds());
    assert!(fx.builds().contains(&format!("dat/egress:staging-{}", a.id)));
    assert!(fx.any_staging().is_empty(), "{:?}", fx.any_staging());
    assert_eq!(fx.kept(), kept);
    assert_eq!(fx.releases(), ["0.1.0"], "the downloaded release goes with the attempt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_build_failure_then_success_is_one_update_without_a_mark() {
    let fx = fixture();
    fx.docker.fail_next("dat/egress", &[&format!("#7 1.2 {NET}\nE: Unable to locate package curl")]);
    let a = fx.start(req("0.2.0", By::Controller)).await;
    let got = fx.until_step(Step::Draining).await;
    assert_eq!(got.id, a.id);
    assert!(fx.state().failed.is_empty());
    assert_eq!(fx.staging(&a.id).len(), SETUP_IMAGES.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_attempt_for_an_auto_false_release_ends_manual() {
    let fx = fixture();
    publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", NOT_AUTO);
    fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
    assert!(s.failed.is_empty());
    fx.start(req("0.2.0", By::Owner)).await;
    fx.until_step(Step::Draining).await;
    assert!(fx.state().manual.is_empty(), "the owner's request cleared it");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_return_to_previous_with_intact_images_builds_nothing() {
    let fx = fixture_with(Some("0.0.9"));
    let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
    assert!(a.back);
    fx.until_step(Step::Draining).await;
    assert!(fx.fetch.asked.lock().unwrap().is_empty());
    assert!(fx.builds().is_empty(), "{:?}", fx.builds());
}

/// Spec §12: a return to `previous` whose build fails (or is cut short) leaves `:dat-<previous>`, `:dat-<current>`
/// and the live tags as they were; only its staging tags were built, and they go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_return_build_leaves_both_releases_tags_unchanged() {
    let fx = fixture_with(Some("0.0.9"));
    // `:dat-0.0.9` of dat/proxy doesn't carry its label any more: the return rebuilds that image.
    fx.docker.put("dat/proxy:dat-0.0.9", "stale");
    let tags = || {
        let t = fx.docker.tags.lock().unwrap();
        t.iter().filter(|(k, _)| !k.contains(":staging-")).map(|(k, v)| (k.clone(), v.0.clone())).collect::<Vec<_>>()
    };
    let before = tags();
    let line = "E: Package 'nope' has no installation candidate";
    fx.docker.fail_next("dat/proxy", &[line, line]);
    let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
    assert!(a.back);
    let s = fx.until_ended().await;
    assert!(s.failed["0.0.9"].contains(line), "{:?}", s.failed);
    assert_eq!(fx.builds(), vec![format!("dat/proxy:staging-{}", a.id); 2], "only the staging tag is built");
    assert_eq!(tags(), before, "no :dat- or live tag moved");
    assert!(fx.any_staging().is_empty());
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.1.0"), Some("0.0.9")));

    // Cut short: superseded by the owner's cancel while it builds.
    let fx = fixture_with(Some("0.0.9"));
    fx.docker.put("dat/proxy:dat-0.0.9", "stale");
    let before = {
        let t = fx.docker.tags.lock().unwrap();
        t.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect::<Vec<_>>()
    };
    fx.docker.fail_next("dat/proxy", &[NET; 10000]);
    let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
    fx.until("a build tried", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await;
    assert!(matches!(fx.up.request(req("0.1.0", By::Owner)).await, Ok(Outcome::Cancelled(c)) if c.id == a.id));
    let after: Vec<_> = fx.docker.tags.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.0.clone())).collect();
    assert_eq!(after, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_building_attempt_reuses_matching_staged_images() {
    let fx = fixture();
    install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
    let id = "999-0000000a";
    let ctxs = stage::contexts(&Install::Layout { layout: fx.layout.clone(), version: v("0.2.0") }).unwrap();
    let mut a = open(id, Step::Building, T0);
    for c in &ctxs[..3] {
        let tag = format!("{}:staging-{id}", c.image);
        fx.docker.put(&tag, if c.image == "dat/egress" { "wrong" } else { &c.digest });
        a.staged.push(tag);
    }
    fx.resume(a);
    fx.until_step(Step::Draining).await;
    let mut builds = fx.builds();
    builds.sort();
    assert_eq!(builds, ["dat/agent-base", "dat/agent-playwright", "dat/egress", "dat/mcp"].map(|i| format!("{i}:staging-{id}")));
    assert!(fx.fetch.asked.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseding_drops_only_the_old_attempts_staging_tags() {
    let fx = fixture();
    fx.docker.put("dat/box:staging-other", "x");
    // The proxy build keeps failing on the network, so 0.2.0 stays in building.
    fx.docker.fail_next("dat/proxy", &[NET; 10000]);
    let old = fx.start(req("0.2.0", By::Controller)).await;
    fx.until("two images staged", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Building && a.staged.len() >= 3)).await;
    publish_release(&fx.fetch, SRC, &fx.key, "0.2.1", POLICY);
    let new = fx.start(req("0.2.1", By::Owner)).await;
    fx.docker.fail_build.lock().unwrap().clear();
    assert!(fx.staging(&old.id).is_empty(), "{:?}", fx.staging(&old.id));
    let got = fx.until_step(Step::Draining).await;
    assert_eq!((got.id.as_str(), got.to.as_str()), (new.id.as_str(), "0.2.1"));
    assert_eq!(fx.staging(&new.id).len(), SETUP_IMAGES.len());
    assert!(fx.staging(&old.id).is_empty(), "{:?}", fx.staging(&old.id));
    assert!(fx.docker.id("dat/box:staging-other").unwrap().is_some(), "another attempt's tag stays");
    let s = fx.state();
    assert!(s.failed.is_empty() && s.manual.is_empty());
    assert_eq!(fx.releases(), ["0.1.0", "0.2.1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_controller_request_with_auto_off_abandons_and_refuses() {
    let fx = fixture();
    fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
    profile(&fx.root, "  auto: false\n");
    assert_eq!(fx.up.request(req("0.2.0", By::Controller)).await.unwrap_err(), "automatic updates are off");
    let s = fx.state();
    assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty());
    assert!(fx.up.running.driver.lock().unwrap().is_none(), "the driver of {} was stopped", a.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_abandons_a_controller_attempt_at_its_next_step() {
    let fx = fixture();
    fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
    fx.start(req("0.2.0", By::Controller)).await;
    fx.until("a last_error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await;
    profile(&fx.root, "  auto: false\n");
    let s = fx.until_ended().await;
    assert!(s.failed.is_empty() && s.manual.is_empty());
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_fetch_replaces_its_half_written_partial() {
    let fx = fixture();
    let id = "999-0000000b";
    let partial = fx.layout.partial(&v("0.2.0"), id);
    std::fs::create_dir_all(partial.join("dev-agent-team/junk")).unwrap();
    std::fs::write(partial.join("dev-agent-team/junk/half"), b"killed").unwrap();
    fx.resume(open(id, Step::Fetching, T0));
    fx.until_step(Step::Draining).await;
    assert!(!partial.exists());
    assert!(!fx.layout.asset_root(&v("0.2.0")).join("junk").exists());
    assert!(fx.layout.release(&v("0.2.0")).join("release.json").is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_attempt_reuses_a_verified_release() {
    let fx = fixture();
    install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_step(Step::Draining).await;
    assert!(fx.fetch.asked.lock().unwrap().is_empty(), "{:?}", fx.fetch.asked.lock().unwrap());
    assert!(fx.up.finish(&a.id, End::Fail("x".into())).await.unwrap());
    assert_eq!(fx.state().failed["0.2.0"], "x");
    assert_eq!(fx.releases(), ["0.1.0"], "retention removed the release");
    assert!(fx.any_staging().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_only_release_is_never_downloaded() {
    let fx = fixture();
    publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", NOT_AUTO);
    fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert!(s.manual.contains_key("0.2.0"));
    assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_needing_a_newer_updater_is_manual_for_the_owner_too() {
    let fx = fixture();
    publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", r#"{"min_updater": "0.1.5"}"#);
    fx.start(req("0.2.0", By::Owner)).await;
    let s = fx.until_ended().await;
    assert!(s.manual["0.2.0"].starts_with("install 0.2.0 by hand: `dat worker setup --local` from its tarball ("), "{:?}", s.manual);
    assert!(s.failed.is_empty());
    assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_key_is_manual_not_failed() {
    let fx = fixture();
    publish_release(&fx.fetch, SRC, &TestKey::new(), "0.2.0", POLICY);
    fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert_eq!(s.manual["0.2.0"],
        "0.2.0 is signed with a key this release doesn't know: install it by hand (`dat worker setup --local` from its tarball)");
    assert!(s.failed.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_identical_network_failures_stay_transient() {
    let fx = fixture();
    fx.docker.fail_next("dat/egress", &[NET, NET]);
    fx.start(req("0.2.0", By::Controller)).await;
    fx.until_step(Step::Draining).await;
    assert!(fx.state().failed.is_empty());
    assert_eq!(fx.builds().iter().filter(|b| b.starts_with("dat/egress:")).count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hanging_fetch_is_cut_at_the_six_hour_bound() {
    let fx = fixture();
    fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
    assert!(fx.layout.partial(&v("0.2.0"), &a.id).exists());
    fx.clock.advance(SIX_H + Duration::from_secs(1));
    let s = fx.until_ended().await;
    assert_eq!(s.failed["0.2.0"], "couldn't download 0.2.0 within 6 h");
    assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
    assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trickling_tarball_is_cut_at_the_six_hour_bound() {
    let fx = fixture();
    let tgz = crate::update::testing::release_tarball("0.2.0", POLICY);
    fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(20));
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.tarball_url("0.2.0")).await;
    let cancel = fx.up.running.driver.lock().unwrap().as_ref().unwrap().cancel.fetch.lock().unwrap().clone();
    let seen = Arc::new(std::sync::Mutex::new(None));
    let s2 = seen.clone();
    *fx.fetch.on_drop.lock().unwrap() = Some(Box::new(move || *s2.lock().unwrap() = Some(cancel.load(Ordering::SeqCst))));
    fx.clock.advance(SIX_H + Duration::from_secs(1));
    let s = fx.until_ended().await;
    assert_eq!(s.failed["0.2.0"], "couldn't download 0.2.0 within 6 h");
    assert_eq!(*seen.lock().unwrap(), Some(true), "the cancel flag was set before the get was dropped");
    assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumed_attempt_past_its_six_hours_fails_without_work() {
    let fx = fixture();
    fx.resume(open("999-0000000c", Step::Building, T0 - 7 * 3600));
    let s = fx.until_ended().await;
    assert!(s.failed["0.2.0"].starts_with("couldn't build images for 6 h"), "{:?}", s.failed);
    assert!(fx.builds().is_empty() && fx.fetch.asked.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_answered_same_restarts_a_missing_driver() {
    let fx = fixture();
    let mut s = fx.state();
    s.attempt = Some(open("999-0000000d", Step::Fetching, T0));
    state::write(&fx.layout, &s).unwrap();
    assert!(matches!(fx.up.request(req("0.2.0", By::Controller)).await, Ok(Outcome::Same(a)) if a.id == "999-0000000d"));
    fx.until_step(Step::Draining).await;
}

/// Holds state.lock from the test until the driver has run into its (shortened) wait at least once.
async fn hold_lock_until_an_error(fx: &Fx, a: Attempt) {
    fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
    let l = fx.layout.clone();
    let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
    fx.resume(a);
    for _ in 0..1000 {
        if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the driver never hit the held lock");
    assert!(fx.up.running.driver.lock().unwrap().is_some(), "the driver lives");
    assert!(fx.builds().is_empty(), "nothing builds before its tag is on record");
    drop(held);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_timeout_after_a_download_keeps_the_driver_going() {
    let fx = fixture();
    hold_lock_until_an_error(&fx, open("999-0000000e", Step::Fetching, T0)).await;
    fx.until_step(Step::Draining).await;
    assert!(fx.state().failed.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_timeout_while_staging_is_not_a_build_failure() {
    let fx = fixture();
    install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
    hold_lock_until_an_error(&fx, open("999-0000000f", Step::Building, T0)).await;
    let a = fx.until_step(Step::Draining).await;
    assert!(fx.state().failed.is_empty());
    assert_eq!(fx.staging(&a.id).len(), SETUP_IMAGES.len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cut_whose_ending_times_out_once_still_ends_the_attempt() {
    let fx = fixture();
    fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
    fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
    fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
    let l = fx.layout.clone();
    let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
    fx.clock.advance(SIX_H + Duration::from_secs(1));
    for _ in 0..1000 {
        if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the ending never hit the held lock");
    drop(held);
    let s = fx.until_ended().await;
    assert!(s.failed["0.2.0"].starts_with("couldn't download 0.2.0"), "{:?}", s.failed);
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_off_cuts_a_hanging_fetch() {
    let fx = fixture();
    fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
    profile(&fx.root, "  auto: false\n");
    let s = fx.until_ended().await;
    assert!(s.failed.is_empty() && s.manual.is_empty());
    assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_takeover_survives_auto_off_during_its_fetch() {
    let fx = fixture();
    let tgz = publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", POLICY);
    fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(40));
    let a = fx.start(req("0.2.0", By::Controller)).await;
    fx.until_asked(&fx.tarball_url("0.2.0")).await;
    assert!(matches!(fx.up.request(req("0.2.0", By::Owner)).await, Ok(Outcome::Same(o)) if o.id == a.id && o.by == By::Owner));
    profile(&fx.root, "  auto: false\n");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(fx.state().attempt.is_some_and(|o| o.id == a.id), "the owner's attempt stays");
    let got = fx.until_step(Step::Draining).await;
    assert_eq!((got.id.as_str(), got.by), (a.id.as_str(), By::Owner));
}

/// A retained `previous` newer than `current` (after an owner's downgrade) is no return: its policy applies.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_retained_previous_goes_through_its_policy() {
    let fx = fixture_with(Some("0.2.0"));
    let mut info = ReleaseInfo { version: "0.2.0".into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: false,
        rollback_to_previous: true };
    std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    let a = fx.start(req("0.2.0", By::Controller)).await;
    assert!(!a.back && a.step == Step::Fetching, "{a:?}");
    let s = fx.until_ended().await;
    assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
    assert!(fx.builds().is_empty() && fx.fetch.asked.lock().unwrap().is_empty());

    let fx = fixture_with(Some("0.2.0"));
    (info.auto, info.min_updater) = (true, "0.1.5".into());
    std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    fx.start(req("0.2.0", By::Owner)).await;
    let s = fx.until_ended().await;
    assert!(s.manual["0.2.0"].starts_with("install 0.2.0 by hand"), "{:?}", s.manual);
    assert!(fx.builds().is_empty());
}

/// Decision 22: an attempt at a step this build doesn't know is a later release's; no request changes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_changes_an_attempt_at_a_later_releases_step() {
    use crate::worker::daemon::gate;
    let fx = fixture();
    let raw = json!({"root": fx.root, "current": "0.1.0", "attempt": {"id": "7-0000000a", "to": "0.2.0", "from": "0.1.0",
        "step": "verifying", "mode": "optional", "by": "controller", "started_at": T0}}).to_string();
    std::fs::write(fx.layout.state_json(), &raw).unwrap();
    let gated = || gate(&fx.layout.state_json(), &fx.root, Some("0.1.0"), 0);
    let before = gated();
    assert!(before.is_some(), "the gate is closed");
    let check = |what: &str, r: Result<Outcome, String>| {
        let e = r.expect_err(what);
        assert_eq!(e, "an update to 0.2.0 that a newer release started is in progress", "{what}");
        assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), raw, "{what}");
        assert_eq!(gated(), before, "{what}");
    };
    check("an owner's cancel", fx.up.request(req("0.1.0", By::Owner)).await);
    check("an owner's supersede", fx.up.request(req("0.3.0", By::Owner)).await);
    check("an owner's same target", fx.up.request(req("0.2.0", By::Owner)).await);
    profile(&fx.root, "  auto: false\n");
    check("a controller with auto off", fx.up.request(req("0.2.0", By::Controller)).await);
    assert!(fx.up.running.driver.lock().unwrap().is_none());
}

/// Decision 18: a source that isn't https (or loopback http) turns automatic updates off, and an owner's request is
/// refused naming it rather than fetched from the default source; a cancellation still goes through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_request_with_a_bad_source_is_refused_naming_it() {
    let fx = fixture();
    let a = fx.start(req("0.2.0", By::Owner)).await;
    fx.up.stop_driver(&a.id);
    // Replaced in one rename: a step reading it mid-write would see an empty file (the default source).
    let profile = fx.root.join("config/local/worker/profile.yaml");
    std::fs::write(profile.with_extension("tmp"), "update:\n  source: http://mirror.lan/dat\n").unwrap();
    std::fs::rename(profile.with_extension("tmp"), &profile).unwrap();
    let e = fx.up.request(req("0.3.0", By::Owner)).await.unwrap_err();
    assert!(e.contains("update.source \"http://mirror.lan/dat\"") && e.contains("profile.yaml"), "{e}");
    assert_eq!(fx.state().attempt.unwrap().id, a.id, "nothing changed");
    assert!(matches!(fx.up.request(req("0.1.0", By::Owner)).await, Ok(Outcome::Cancelled(c)) if c.id == a.id));
    let asked = fx.fetch.asked.lock().unwrap().clone();
    assert!(asked.iter().all(|u| u.starts_with(SRC)), "never the default source: {asked:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_release_marked_not_auto_is_manual_for_a_controller() {
    let fx = fixture();
    install(&fx.layout, &FakeDocker::new(), "0.2.0", NOT_AUTO);
    let info = ReleaseInfo { version: "0.2.0".into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: false, rollback_to_previous: true };
    std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    fx.start(req("0.2.0", By::Controller)).await;
    let s = fx.until_ended().await;
    assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
    assert!(fx.fetch.asked.lock().unwrap().is_empty());
    assert_eq!(fx.releases(), ["0.1.0"]);
}

#[test]
fn network_causes_are_transient() {
    for l in [NET, "Could not resolve host: x", "net/http: TLS handshake timeout", "toomanyrequests: rate", "dial tcp: i/o timeout",
              "connect: Connection refused", "read: connection reset by peer", "received HTTP 503", "Err:1 http://x 502 Bad Gateway",
              "connect: network is unreachable", "unexpected EOF"] {
        assert!(network(&[l.to_string()]), "{l}");
    }
    for l in ["E: Unable to locate package curl", "error 5023 in step", "COPY failed: file not found"] {
        assert!(!network(&[l.to_string()]), "{l}");
    }
}
