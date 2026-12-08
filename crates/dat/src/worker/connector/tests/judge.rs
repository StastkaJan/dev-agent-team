use super::*;

const ARCH: &str = std::env::consts::ARCH;

/// A laptop on `release` whose setup images have `side`'s contexts.
fn laptop_hello(release: &str, side: &Side) -> Hello {
    Hello { proto: side.proto.max, protocol: Some(side.proto), release: Some(release.into()), images: side.contexts.clone(), arch: Some(ARCH.into()), caps: vec![] }
}

/// `side` with another dat/agent-base context.
fn other(side: &Side) -> Side {
    let mut s = side.clone();
    s.contexts.insert("dat/agent-base".into(), "another".into());
    s
}

/// Opens with `hello` until the answer is more than a close without a welcome (the barrier while recovery runs).
async fn answer(w: &PairedWorker, laptop: &Keypair, hello: &Hello) -> Result<Opened, anyhow::Error> {
    for _ in 0..250 {
        match w.open_with(laptop, &w.endpoints(true, false), hello).await {
            Err(e) if no_welcome(&e) => tokio::time::sleep(Duration::from_millis(20)).await,
            other => return other,
        }
    }
    panic!("never answered");
}

/// The laptop's error for the hello's refusal.
fn laptop_error(e: &anyhow::Error) -> anyhow::Error {
    crate::worker::refusal("desk-pc", refusal(e).unwrap_or_else(|| panic!("not a refusal: {e:#}")))
}

fn refused_kind(e: &anyhow::Error) -> String {
    let le = laptop_error(e);
    le.downcast_ref::<WorkerRefused>().unwrap_or_else(|| panic!("not WorkerRefused: {le:#}")).kind.clone()
}

/// Edits 0.3.0's asset root: its dat/agent-base context differs from 0.2.0's.
fn edit_030(at: &Path) {
    let f = at.join("images/agent-base/Dockerfile");
    let mut text = std::fs::read_to_string(&f).unwrap();
    text.push_str("\n# 0.3.0\n");
    std::fs::write(f, text).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_incompatible_laptop_waits_while_the_worker_updates_and_is_then_welcomed() {
    use crate::update::apply::{apply, ApplyEnv, Applied};
    use crate::update::sys::CONNECTOR_UNIT;
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    fx.runs_stay_active();
    let tgz = crate::update::testing::release_tarball_with("0.3.0", r#"{"min_updater": "0.1.0"}"#, edit_030);
    crate::update::testing::publish(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.3.0", &tgz);
    // The laptop on 0.3.0 runs that release's images.
    let laptop_tree = tempfile::tempdir().unwrap();
    tree(laptop_tree.path());
    edit_030(laptop_tree.path());
    let side_030 = Side::of(&Install::Checkout { asset_root: laptop_tree.path().into() }, proto::SUPPORTED);
    assert_ne!(side_030.contexts["dat/agent-base"], fx.side("0.2.0").contexts["dat/agent-base"]);
    let hello = laptop_hello("0.3.0", &side_030);

    let d = fx.daemon("0.2.0").await;
    let mut w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = answer(&w, &laptop, &hello).await.err().expect("the laptop waits");
    let le = laptop_error(&e);
    assert!(le.is::<WorkerUpdating>(), "{le:#}");
    assert_eq!(le.to_string(), "desk-pc is updating dat to 0.3.0 (downloading)");
    assert_eq!(fx.state().asked.as_deref(), Some("0.3.0"));

    // Fetched, staged, drained, and the apply unit launched.
    let a = fx.until("applying", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Applying)).await.attempt.unwrap();
    assert_eq!((a.to.as_str(), a.by, a.mode), ("0.3.0", By::Controller, Mode::Needed));
    assert!(!a.staged.is_empty() && fx.layout.release(&rel("0.3.0")).join("release.json").is_file());
    eventually(|| fx.runs().len() == 1).await;

    // The apply unit's run: its restart of the connector unit is where the new connector writes the marker.
    let (l, id) = (fx.layout.clone(), a.id.clone());
    *fx.systemd.on_restart.lock().unwrap() = Some(Box::new(move |unit: &str| {
        if unit == CONNECTOR_UNIT {
            std::fs::write(l.healthy(&id), b"").unwrap();
        }
    }));
    let at = fx.layout.clone();
    let running = || -> crate::executor::BoxFut<'static, Option<u64>> { Box::pin(async { Ok(Some(0)) }) };
    let daemon_release = move || -> crate::executor::BoxFut<'static, Option<String>> {
        let at = at.current().map(|r| r.to_string());
        Box::pin(async move { Ok(at) })
    };
    let env = ApplyEnv { root: &fx.path, layout: &fx.layout, docker: &*fx.docker, systemd: &*fx.systemd, tuning: UpdateTuning::fast(),
        running: &running, daemon_release: &daemon_release, log: &|_: &str| {} };
    assert_eq!(apply(&env, &a.id).await.unwrap(), Applied::Committed);
    assert_eq!(fx.state().current.as_deref(), Some("0.3.0"));

    // The connector of 0.3.0 welcomes the laptop.
    w.restart_updating(fx.updater_of("0.3.0")).await;
    let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(o.welcome.release.as_deref(), Some("0.3.0"));
    assert_eq!(o.welcome.update, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compatible_laptop_runs_a_job_while_an_optional_update_waits_for_idle() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    fx.runs_stay_active();
    publish_release(&fx.fetch, crate::update::fetch::DEFAULT_SOURCE, &fx.key, "0.3.0", r#"{"min_updater": "0.1.0"}"#);
    let d = fx.daemon("0.2.0").await;
    let _ssh = fx.start_held("run1").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    // 0.3.0's images are 0.2.0's: the laptop fits.
    let hello = laptop_hello("0.3.0", &fx.side("0.2.0"));
    let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(o.welcome.release.as_deref(), Some("0.2.0"));
    let a = fx.until("draining", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Draining)).await.attempt.unwrap();
    assert_eq!((a.to.as_str(), a.mode, a.by), ("0.3.0", Mode::Optional, By::Controller));
    let mut c = LineClient::hello(o, "x").await;
    assert!(!try_start(&mut c, "s1").await.contains("updating"), "an optional drain refuses no start");
    let mut update = Value::Null;
    for _ in 0..250 {
        let o = answer(&w, &laptop, &hello).await.unwrap_or_else(|e| panic!("{e:#}"));
        update = o.welcome.update.clone().unwrap_or_default();
        if update["waiting_for"].as_u64().is_some_and(|n| n > 0) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!((update["state"].as_str(), update["to"].as_str(), update["mode"].as_str()), (Some("draining"), Some("0.3.0"), Some("optional")), "{update}");
    assert!(update["waiting_for"].as_u64().is_some_and(|n| n > 0), "{update}");
    assert!(fx.runs().is_empty(), "the update waits for idle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_welcome_carries_release_and_update() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    fx.set(|s| s.attempt = Some(open_attempt(Step::Building, Mode::Needed)));
    // The build keeps meeting a network outage: the attempt stays in `building`.
    fx.docker.fail_next("dat/egress", &[NET; 5000]);
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let o = answer(&w, &laptop, &laptop_hello("0.1.0", &fx.side("0.1.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(o.welcome.release.as_deref(), Some("0.1.0"));
    let update = o.welcome.update.clone().expect("an attempt is open");
    assert_eq!((update["state"].as_str(), update["to"].as_str(), update["mode"].as_str()), (Some("building"), Some("0.2.0"), Some("needed")), "{update}");
    fx.docker.fail_build.lock().unwrap().clear();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pruned_images_are_images_missing() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    // Pruned and rebuilt by hand: the live dat/box lost 0.1.0's label.
    fx.docker.put("dat/box", "relabelled");
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = answer(&w, &laptop, &laptop_hello("0.1.0", &fx.side("0.1.0"))).await.err().expect("refused");
    assert_eq!(refused_kind(&e), "images_missing");
    assert_eq!(w.daemon.daemon.sessions_opened(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_r1_laptop_hello_still_works() {
    let mut fx = up_fx("0.1.0", "0.1.0");
    let d = fx.daemon("0.1.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    // No arch, no images, no release: R1's hello.
    let o = answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(o.welcome.proto, proto::VERSION);
    LineClient::hello(o, "x").await;
}

#[tokio::test]
async fn without_a_judge_the_r1_answer_stays() {
    let w = PairedWorker::start(false).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = w.open_with(&laptop, &w.endpoints(true, false), &Hello { proto: 5, ..Default::default() }).await.err().unwrap();
    assert_eq!(refused_kind(&e), "no_updater");
    assert_eq!(w.daemon.daemon.sessions_opened(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_connector_judges_images_and_answers_no_updater() {
    let root = tempfile::tempdir().unwrap();
    let checkout = root.path().join("checkout");
    tree(&checkout);
    let install = Install::Checkout { asset_root: checkout };
    let side = Side::of(&install, proto::SUPPORTED);
    let docker = Arc::new(FakeDocker::new());
    for (image, digest) in &side.contexts {
        docker.put(image, digest);
    }
    let judge = Judge::new(root.path().into(), install, Layout { home: root.path().join("home") }, docker, None);
    let d = crate::worker::daemon::spawn(root.path(), "w", Arc::new(crate::worker::testing::FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let w = PairedWorker::start_judged(root, d, Arc::new(judge)).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&side))).await.err().expect("refused");
    assert_eq!(refused_kind(&e), "no_updater");
    let o = answer(&w, &laptop, &laptop_hello("0.3.0", &side)).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!((o.welcome.release, o.welcome.update), (None, None));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hello_during_a_long_setup_local_is_answered_in_time() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    open_when_ready(&w, &laptop).await;
    // `setup --local` holds both locks for minutes.
    let (layout, (tx, rx), (done_tx, done_rx)) = (fx.layout.clone(), std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let holder = std::thread::spawn(move || {
        let _state = ustate::lock(&layout, Duration::from_secs(1)).unwrap();
        let _install = ustate::try_install_lock(&layout).unwrap().expect("install.lock is free");
        tx.send(()).unwrap();
        let _ = done_rx.recv();
    });
    rx.recv().unwrap();
    let before = fx.state();
    let t = std::time::Instant::now();
    let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert!(t.elapsed() < Duration::from_secs(1), "answered in {:?}", t.elapsed());
    assert_eq!(o.welcome.update, None);
    let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
    let r = refusal(&e).unwrap();
    assert_eq!((r.kind.as_str(), &r.extra), ("updating", &serde_json::Map::new()));
    assert_eq!(laptop_error(&e).to_string(), "desk-pc is being updated by its owner (installing dat there)");
    assert_eq!(fx.state(), before, "no attempt, `asked` unchanged");
    done_tx.send(()).unwrap();
    holder.join().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repair_is_answered_without_a_daemon() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.set(|s| {
        (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
        s.repair = Some(Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
    });
    let d = fx.daemon("0.2.0").await;
    d.halt();
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    for h in [laptop_hello("0.2.0", &fx.side("0.2.0")), laptop_hello("0.3.0", &other(&fx.side("0.2.0")))] {
        let e = w.open_with(&laptop, &w.endpoints(true, false), &h).await.err().expect("never welcomed");
        let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
        assert_eq!(r.extra["why"], "manual repair");
        assert_eq!(refused_kind(&e), "update_failed");
        assert!(laptop_error(&e).to_string().starts_with("desk-pc needs a manual repair after updating to 0.2.0"), "{:#}", laptop_error(&e));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_revoked_before_its_hello_is_judged_changes_nothing() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    open_when_ready(&w, &laptop).await;
    let before = fx.state();
    let l = dat_remote::ws::dial_path(&w.direct, "/v1/worker").await.unwrap();
    let mut s = dat_remote::noise::connect_ik(l, &laptop, &worker_key(&w), Purpose::Worker).await.unwrap();
    files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
    w.ctx().refresh().unwrap();
    // A newer incompatible laptop: judged, it would record `asked` and start an update.
    let e = link::client_hello(&mut s, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.unwrap_err();
    assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fx.state(), before, "no `asked`, no attempt");
}

/// A worker on 0.2.0 whose controller attempt to 0.2.5 has a staging tag, a laptop admitted once the barrier
/// opened, and from then on every untag blocked until the returned flag is set (a slow `docker rmi`).
async fn slow_untag() -> (UpFx, PairedWorker, Keypair, Arc<std::sync::atomic::AtomicBool>) {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    let mut a = open_attempt(Step::Fetching, Mode::Optional);
    (a.to, a.from, a.by) = ("0.2.5".into(), "0.2.0".into(), By::Controller);
    a.staged = vec![format!("dat/box:staging-{ID}")];
    fx.set(|s| s.attempt = Some(a));
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
    let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let r = released.clone();
    *fx.docker.on_untag.lock().unwrap() = Some(Box::new(move |_: &str| {
        let t = std::time::Instant::now();
        while !r.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }));
    (fx, w, laptop, released)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_supersede_never_holds_up_a_compatible_laptops_welcome() {
    let (fx, w, laptop, released) = slow_untag().await;
    let t = std::time::Instant::now();
    let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert!(t.elapsed() < Duration::from_secs(1), "welcomed in {:?}", t.elapsed());
    let update = o.welcome.update.expect("the snapshot's attempt");
    assert_eq!((update["state"].as_str(), update["to"].as_str()), (Some("fetching"), Some("0.2.5")), "{update}");
    eventually(|| fx.docker.calls.lock().unwrap().iter().any(|c| c.starts_with("untag dat/box:staging-"))).await;
    released.store(true, Ordering::SeqCst);
    let a = fx.until("superseded", |s| s.attempt.as_ref().is_some_and(|a| a.to == "0.3.0")).await.attempt.unwrap();
    assert_eq!((a.mode, a.by), (Mode::Optional, By::Controller), "the action went on after the welcome");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_supersede_answers_an_incompatible_laptop_in_time() {
    let (fx, w, laptop, released) = slow_untag().await;
    let t = std::time::Instant::now();
    let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
    assert!(t.elapsed() < Duration::from_secs(2), "answered in {:?}", t.elapsed());
    let r = refusal(&e).unwrap_or_else(|| panic!("{e:#}"));
    assert_eq!((r.kind.as_str(), json!(r.extra)), ("updating", json!({"to": "0.3.0", "fetching": true})), "still running: decide's answer");
    assert_eq!(laptop_error(&e).to_string(), "desk-pc is updating dat to 0.3.0 (downloading)");
    assert!(fx.docker.calls.lock().unwrap().iter().any(|c| c.starts_with("untag dat/box:staging-")), "the supersede was under way");
    released.store(true, Ordering::SeqCst);
    let a = fx.until("superseded", |s| s.attempt.as_ref().is_some_and(|a| a.to == "0.3.0")).await.attempt.unwrap();
    assert_eq!((a.mode, a.by), (Mode::Needed, By::Controller));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_state_lock_skips_the_action() {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    open_when_ready(&w, &laptop).await;
    // A step being written, or `setup --local` before it takes install.lock: only state.lock is held.
    let (layout, (tx, rx), (done_tx, done_rx)) = (fx.layout.clone(), std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let holder = std::thread::spawn(move || {
        let _state = ustate::lock(&layout, Duration::from_secs(1)).unwrap();
        tx.send(()).unwrap();
        let _ = done_rx.recv();
    });
    rx.recv().unwrap();
    let before = fx.state();
    let e = answer(&w, &laptop, &laptop_hello("0.3.0", &other(&fx.side("0.2.0")))).await.err().expect("refused");
    let r = refusal(&e).unwrap();
    assert_eq!((r.kind.as_str(), json!(r.extra)), ("updating", json!({"to": "0.3.0", "fetching": true})), "skipped: decide's answer");
    let o = answer(&w, &laptop, &laptop_hello("0.3.0", &fx.side("0.2.0"))).await.unwrap_or_else(|e| panic!("{e:#}"));
    assert_eq!(o.welcome.update, None);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fx.state(), before, "skipped: no attempt, `asked` unchanged");
    done_tx.send(()).unwrap();
    holder.join().unwrap();
}

/// A gate for `FakeDocker::on_label`: every label read blocks until it opens (a hung `docker image inspect`);
/// `entered` counts the reads begun, `most` the most outstanding at once.
#[derive(Default)]
struct LabelGate {
    open: std::sync::atomic::AtomicBool,
    entered: AtomicU64,
    now: AtomicU64,
    most: AtomicU64,
}

impl LabelGate {
    fn install(docker: &FakeDocker) -> Arc<LabelGate> {
        let g = Arc::new(LabelGate::default());
        let h = g.clone();
        *docker.on_label.lock().unwrap() = Some(Arc::new(move |_: &str| {
            h.entered.fetch_add(1, Ordering::SeqCst);
            let n = h.now.fetch_add(1, Ordering::SeqCst) + 1;
            h.most.fetch_max(n, Ordering::SeqCst);
            let t = std::time::Instant::now();
            while !h.open.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(10));
            }
            h.now.fetch_sub(1, Ordering::SeqCst);
        }));
        g
    }

    /// Opens the gate and waits until no read is outstanding.
    async fn release(&self) {
        self.open.store(true, Ordering::SeqCst);
        eventually(|| self.now.load(Ordering::SeqCst) == 0).await;
    }
}

/// A worker on 0.2.0 with a laptop admitted by a hello that judged no image: the label cache is empty.
async fn cold_labels() -> (UpFx, PairedWorker, Keypair) {
    let mut fx = up_fx("0.2.0", "0.2.0");
    fx.on_020();
    let d = fx.daemon("0.2.0").await;
    let w = fx.worker(d).await;
    let laptop = Keypair::generate();
    w.admit(&laptop, "laptop").await;
    answer(&w, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.unwrap_or_else(|e| panic!("{e:#}"));
    (fx, w, laptop)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hung_docker_never_holds_up_a_compatible_laptops_welcome() {
    let (fx, w, laptop) = cold_labels().await;
    let gate = LabelGate::install(&fx.docker);
    let hello = laptop_hello("0.2.0", &fx.side("0.2.0"));
    let eps = w.endpoints(true, false);
    let both = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(w.open_with(&laptop, &eps, &hello), w.open_with(&laptop, &eps, &hello))
    }).await;
    gate.release().await;
    let (a, b) = both.expect("both welcomed within 3 s");
    a.unwrap_or_else(|e| panic!("{e:#}"));
    b.unwrap_or_else(|e| panic!("{e:#}"));
    assert!(gate.entered.load(Ordering::SeqCst) >= 1, "the labels were read");
    assert_eq!(gate.most.load(Ordering::SeqCst), 1, "one read in flight for both hellos");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_revoked_while_its_hello_is_judged_changes_nothing() {
    let (fx, w, laptop) = cold_labels().await;
    let gate = LabelGate::install(&fx.docker);
    let before = fx.state();
    // A newer compatible laptop: judged, it would record `asked` and start an optional update.
    let hello = laptop_hello("0.3.0", &fx.side("0.2.0"));
    let eps = w.endpoints(true, false);
    let (opened, ()) = tokio::join!(w.open_with(&laptop, &eps, &hello), async {
        eventually(|| gate.entered.load(Ordering::SeqCst) >= 1).await;
        files::controllers(&files::dir(w.root.path())).remove_key(&laptop.public).unwrap();
        w.ctx().refresh().unwrap();
        gate.release().await;
    });
    let e = opened.err().expect("refused");
    assert!(e.chain().any(|c| c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fx.state(), before, "no `asked`, no attempt");
    assert!(fx.fetch.asked.lock().unwrap().is_empty(), "no driver fetched anything");
}

/// `update.auto` in the worker profile (the connector's `listen` kept).
fn set_auto(fx: &UpFx, on: bool) {
    let p = fx.path.join("config/local/worker/profile.yaml");
    let text = std::fs::read_to_string(&p).unwrap();
    let kept = text.split("update:\n").next().unwrap().to_string();
    std::fs::write(&p, format!("{kept}update:\n  auto: {on}\n")).unwrap();
    assert_eq!(fx.up.settings().auto, on);
}

/// A controller attempt `id` to `to`, fetching.
fn controller_attempt(id: &str, to: &str) -> Attempt {
    Attempt { id: id.into(), to: to.into(), from: "0.2.0".into(), by: By::Controller, ..open_attempt(Step::Fetching, Mode::Optional) }
}

/// With `update.auto` off and controller attempt A open, a compatible hello is judged (it would abandon A) and
/// paused on its label read while `meanwhile` changes the worker; then it goes on.
async fn abandon_paused(meanwhile: impl FnOnce(&UpFx)) -> (UpFx, PairedWorker) {
    let (fx, w, laptop) = cold_labels().await;
    set_auto(&fx, false);
    fx.set(|s| s.attempt = Some(controller_attempt("1000-0000000a", "0.2.5")));
    let gate = LabelGate::install(&fx.docker);
    let (eps, hello) = (w.endpoints(true, false), laptop_hello("0.2.0", &fx.side("0.2.0")));
    let (opened, ()) = tokio::join!(w.open_with(&laptop, &eps, &hello), async {
        eventually(|| gate.entered.load(Ordering::SeqCst) >= 1).await;
        meanwhile(&fx);
        gate.release().await;
    });
    opened.unwrap_or_else(|e| panic!("{e:#}"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    (fx, w)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_abandon_never_starts_the_attempt_again() {
    // A ended meanwhile and the owner turned automatic updates back on.
    let (fx, _w) = abandon_paused(|fx| {
        fx.set(|s| s.attempt = None);
        set_auto(fx, true);
    }).await;
    assert_eq!(fx.state().attempt, None, "nothing started");
    assert!(fx.fetch.asked.lock().unwrap().is_empty(), "no driver fetched anything");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_abandon_leaves_the_attempt_that_replaced_it() {
    let b = controller_attempt("1001-0000000b", "0.2.6");
    let (fx, _w) = abandon_paused({
        let b = b.clone();
        move |fx| fx.set(|s| s.attempt = Some(b))
    }).await;
    assert_eq!(fx.state().attempt, Some(b), "B untouched");
}
