use super::*;

#[tokio::test]
async fn repair_closes_the_gate_before_the_stop() {
    let fx = forward();
    release_json(&fx.layout, "0.2.0", false);
    fx.world.healthy.store(false, Ordering::SeqCst);
    let seen = Arc::new(Mutex::new(vec![]));
    let (s2, l, root) = (seen.clone(), fx.layout.clone(), fx.root.clone());
    *fx.on_stop.lock().unwrap() = Some(Box::new(move |u: &str| {
        s2.lock().unwrap().push((u.to_string(), gate(&l.state_json(), &root, Some("0.2.0"), 0)));
    }));
    assert!(matches!(fx.apply().await, Applied::Repair(_)));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0, DAEMON_UNIT);
    assert!(seen[0].1.as_deref().is_some_and(|r| r.starts_with(REPAIR)), "{seen:?}");
}

#[tokio::test]
async fn rollback_to_previous_false_ends_in_repair() {
    let fx = forward();
    release_json(&fx.layout, "0.2.0", false);
    fx.world.healthy.store(false, Ordering::SeqCst);
    let r = fx.apply().await;
    let Applied::Repair(why) = r else { panic!("{r:?}") };
    let s = fx.state();
    assert!(s.attempt.is_none());
    assert_eq!(s.repair.as_ref().map(|r| (r.version.as_str(), r.why.as_str())), Some(("0.2.0", why.as_str())));
    assert_eq!(s.failed.get("0.2.0"), Some(&why));
    assert_eq!(s.current.as_deref(), Some("0.2.0"));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert_eq!(fx.calls(), [RESTARTS.as_slice(), &["systemctl stop dat-worker.service"]].concat());
    assert_eq!(*fx.world.daemon.lock().unwrap(), None, "the daemon stays stopped");
}

#[tokio::test]
async fn repair_keeps_current_on_to_across_restarts() {
    let fx = forward();
    release_json(&fx.layout, "0.2.0", false);
    fx.world.healthy.store(false, Ordering::SeqCst);
    let links = Arc::new(Mutex::new(vec![]));
    let (l2, l) = (links.clone(), fx.layout.clone());
    *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| l2.lock().unwrap().push((u.to_string(), l.current()))));
    assert!(matches!(fx.apply().await, Applied::Repair(_)));
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
    // A reboot: `follow_state` from the file leaves the link on `to`. (A connector restart's `resume_early` is
    // Task 6's to test.)
    fx.layout.follow_state(&fx.state()).unwrap();
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    let links = links.lock().unwrap();
    assert!(!links.is_empty() && links.iter().all(|(_, at)| *at == Some(v("0.2.0"))), "no unit started on 0.1.0: {links:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_before_the_swap_keeps_from() {
    // apply: the retag fails, and so does the return to `from`'s images.
    let fx = forward();
    fx.docker.untag("dat/egress:staging-1-0a0b0c0d").unwrap();
    fx.docker.untag("dat/egress:dat-0.1.0").unwrap();
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::Repair(why) if why.contains("manual repair")), "{r:?}");
    let s = fx.state();
    assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
    assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.1.0"));
    assert!(fx.calls().is_empty(), "the daemon answers 0.1.0: nothing stopped: {:?}", fx.calls());

    // The connector's give-up (decision 12) whose `live_from(from)` fails.
    let fx = forward();
    fx.docker.untag("dat/egress:dat-0.1.0").unwrap();
    let d = fx.daemon("0.1.0").await;
    fx.updater().give_up(&fx.state().attempt.unwrap()).await.unwrap();
    let s = fx.state();
    assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
    assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.1.0"));
    d.kill();
}

/// The Repair's stop is fenced by install.lock: a `setup --local` that repairs the worker meanwhile is never
/// undone by the old apply's stop, and one that holds install.lock at the Repair skips the stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_never_stops_a_worker_its_owner_repaired_meanwhile() {
    let fx = forward();
    release_json(&fx.layout, "0.2.0", false);
    fx.world.healthy.store(false, Ordering::SeqCst);
    // At each stop: does state.json still say repair?
    let stops = Arc::new(Mutex::new(vec![]));
    let (s2, l) = (stops.clone(), fx.layout.clone());
    *fx.on_stop.lock().unwrap() = Some(Box::new(move |u: &str| s2.lock().unwrap().push((u.to_string(), state::read(&l).unwrap().repair.is_some()))));
    // The Repair's idle wait can't tell for a while (a transient admin-probe error).
    let (paused, asked) = (Arc::new(AtomicBool::new(true)), Arc::new(tokio::sync::Notify::new()));
    let (p2, a2, l) = (paused.clone(), asked.clone(), fx.layout.clone());
    let running = move || -> BoxFut<'static, Option<u64>> {
        let in_repair = state::read(&l).unwrap().repair.is_some();
        let (p, a) = (p2.clone(), a2.clone());
        Box::pin(async move {
            if in_repair && p.load(Ordering::SeqCst) {
                a.notify_one();
                anyhow::bail!("the admin socket reset");
            }
            Ok(Some(0))
        })
    };
    // The owner's `setup --local` meanwhile: install.lock, then the repair cleared and the worker restarted on 0.2.0.
    let (l, p3, a3) = (fx.layout.clone(), paused.clone(), asked.clone());
    let setup = tokio::spawn(async move {
        a3.notified().await;
        let mut repaired = false;
        for _ in 0..15 {
            if let Some(_install) = state::try_install_lock(&l).unwrap() {
                let _held = state::lock(&l, Duration::from_secs(5)).unwrap();
                let mut s = state::read(&l).unwrap();
                s.repair = None;
                state::write(&l, &s).unwrap();
                repaired = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        p3.store(false, Ordering::SeqCst);
        repaired
    });
    let release = fx.release_probe();
    assert!(matches!(fx.apply_with(&running, &release).await, Applied::Repair(_)));
    let repaired = setup.await.unwrap();
    let stops = stops.lock().unwrap().clone();
    assert!(stops.iter().all(|(_, repair)| *repair), "a stop after the owner's repair: {stops:?}");
    assert!(!repaired, "setup --local waits for the finalizer's install.lock");
    assert_eq!(stops.len(), 1, "{stops:?}");

    // install.lock held at the Repair (setup --local runs): the Repair is written, nothing is stopped.
    let fx = forward();
    release_json(&fx.layout, "0.2.0", false);
    fx.world.healthy.store(false, Ordering::SeqCst);
    let _install = state::try_install_lock(&fx.layout).unwrap().unwrap();
    assert!(matches!(fx.apply().await, Applied::Repair(_)));
    assert!(fx.state().repair.is_some());
    assert_eq!(fx.calls(), RESTARTS, "no stop");
    assert!(fx.logged("install.lock"), "{:?}", fx.logs.lock().unwrap());
}

#[tokio::test]
async fn retained_images_missing_is_a_repair_not_a_hang() {
    let fx = forward();
    fx.world.healthy.store(false, Ordering::SeqCst);
    // Another Unix user's commit removed every `:dat-0.1.0` meanwhile (spec §5.4).
    let (l, d) = (fx.layout.clone(), fx.docker.clone());
    *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| {
        if u == DAEMON_UNIT && l.current() == Some(v("0.2.0")) {
            for i in SETUP_IMAGES {
                d.untag(&format!("{i}:dat-0.1.0")).unwrap();
            }
        }
    }));
    let r = fx.apply().await;
    assert!(matches!(&r, Applied::Repair(why) if why.contains("manual repair")), "{r:?}");
    let s = fx.state();
    assert!(s.attempt.is_none() && s.repair.as_ref().is_some_and(|r| r.version == "0.2.0"), "{s:?}");
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
}
