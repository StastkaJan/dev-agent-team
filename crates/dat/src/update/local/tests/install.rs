use super::*;

#[tokio::test]
async fn a_first_install_from_a_download_builds_installs_and_starts_both_units() {
    let fx = fixture(Some("0.2.0"));
    assert!(!fx.src.starts_with(&fx.layout.home));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    let copy = fx.layout.asset_root(&v("0.2.0"));
    assert_eq!(std::fs::read(copy.join("target/release/dat")).unwrap(), b"#!dat");
    assert!(fx.src.join("target/release/dat").exists(), "the download stays where it was");
    for (image, digest) in fx.digests() {
        assert_eq!(fx.docker.label(&image).unwrap().as_deref(), Some(digest.as_str()), "{image}");
        assert_eq!(fx.docker.id(&format!("{image}:dat-0.2.0")).unwrap(), fx.docker.id(&image).unwrap(), "{image}");
    }
    assert_eq!(fx.builds().len(), SETUP_IMAGES.len());
    assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    let s = fx.state();
    assert_eq!((s.root.as_deref(), s.current.as_deref(), s.previous.as_deref()), (Some(fx.root.as_path()), Some("0.2.0"), None));
    let home = fx.layout.home.display();
    for name in [DAEMON_UNIT, CONNECTOR_UNIT] {
        let unit = fx.unit(name).expect(name);
        assert!(unit.contains(&format!("ExecStart={home}/current/dev-agent-team/target/release/dat --root {} worker", fx.root.display())), "{unit}");
        assert!(unit.contains(&format!("Environment=DAT_WORKER_HOME={home}\n")), "{unit}");
    }
    let calls = fx.systemctl();
    assert_eq!(calls[calls.len() - 2..], [format!("systemctl enable {DAEMON_UNIT} {CONNECTOR_UNIT}"),
        format!("systemctl restart {DAEMON_UNIT} {CONNECTOR_UNIT}")], "{calls:?}");
    assert!(calls.contains(&"systemctl daemon-reload".to_string()), "{calls:?}");
    assert!(fx.text().contains("linger is on"), "{}", fx.text());
    assert!(!state::installing(&fx.layout), "no lock left held");
}

#[tokio::test]
async fn an_upgrade_from_a_newer_tarball_goes_into_the_layout() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    fx.source(Some("0.3.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(fx.layout.asset_root(&v("0.3.0")).join("target/release/dat").exists());
    assert_eq!(fx.layout.current(), Some(v("0.3.0")));
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.3.0"), Some("0.2.0")));
    assert!(fx.layout.release(&v("0.2.0")).is_dir(), "previous is kept");
}

#[tokio::test]
async fn a_re_run_from_current_copies_nothing() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    let dat = fx.layout.current_dat();
    let ino = |p: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(p).unwrap());
    let before = ino(&dat);
    fx.src = fx.layout.current_link().join("dev-agent-team");
    fx.release = Some((v("0.2.0"), release_info_for(&v("0.2.0"), &fx.src).unwrap()));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(ino(&dat), before, "the same file");
    assert!(!fx.layout.partial(&v("0.2.0"), "local").exists());
    assert!(fx.builds().is_empty(), "{:?}", fx.builds());
}

#[tokio::test]
async fn a_no_op_re_run_restarts_nothing() {
    let fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    // The worker runs the installed release, units and images as this run would leave them.
    fx.up().await;
    fx.systemd.calls.lock().unwrap().clear();
    fx.log.lock().unwrap().clear();
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(fx.systemctl().is_empty(), "{:?}", fx.systemctl());
    assert!(fx.text().contains("0.2.0 is installed and up to date"), "{}", fx.text());
    assert!(fx.builds().is_empty() && fx.daemon.lock().unwrap().is_some());
    let mut c = Client::hello(&socket_path(&fx.root)).await;
    c.send(&start("n1")).await;
    assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain");
    // The running daemon is another release (a killed run's units started without a daemon-reload): the full path.
    fx.systemd.calls.lock().unwrap().clear();
    *fx.first_answer.lock().unwrap() = Some(DaemonSeen::Speaks(proto::VERSION, Some("0.1.0".into())));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
    assert!(fx.systemctl().iter().any(|c| c.starts_with("systemctl restart")), "{:?}", fx.systemctl());
    fx.up().await;
    fx.systemd.calls.lock().unwrap().clear();
    // A unit that differs is no no-op.
    let edited = fx.unit(CONNECTOR_UNIT).unwrap() + "# edited\n";
    std::fs::write(fx.systemd.unit_dir.join(CONNECTOR_UNIT), edited).unwrap();
    assert!(fx.run(&LocalOpts { yes: true, ..opts() }, None).await, "{}", fx.text());
    assert!(fx.systemctl().iter().any(|c| c.starts_with("systemctl restart")), "{:?}", fx.systemctl());
}

#[tokio::test]
async fn a_re_run_restores_a_missing_retained_tag() {
    let fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.docker.untag("dat/box:dat-0.2.0").unwrap();
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(fx.docker.id("dat/box:dat-0.2.0").unwrap(), fx.docker.id("dat/box").unwrap());
    assert!(fx.docker.id("dat/box").unwrap().is_some());
    assert!(fx.builds().is_empty(), "{:?}", fx.builds());
}

#[tokio::test]
async fn a_crash_between_state_and_symlink_heals() {
    // The state says 0.3.0 (previous 0.2.0), the link still names 0.2.0.
    let mut fx = fixture(Some("0.3.0"));
    fx.installed(&["0.2.0", "0.3.0"], "0.3.0", Some("0.2.0"));
    fx.layout.swap_current(&v("0.2.0")).unwrap();
    fx.source(Some("0.3.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(fx.layout.current(), Some(v("0.3.0")));
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.3.0"), Some("0.2.0")));
    assert!(fx.layout.release(&v("0.2.0")).is_dir() && fx.docker.id("dat/box:dat-0.2.0").unwrap().is_some());

    // The reverse: the link names 0.3.0, the state 0.2.0 (previous 0.1.0): the state wins.
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.1.0", "0.2.0", "0.3.0"], "0.2.0", Some("0.1.0"));
    fx.layout.swap_current(&v("0.3.0")).unwrap();
    fx.source(Some("0.2.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    let s = fx.state();
    assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
    assert!(fx.layout.release(&v("0.1.0")).is_dir() && fx.docker.id("dat/box:dat-0.1.0").unwrap().is_some(), "previous is kept");
    assert!(!fx.layout.release(&v("0.3.0")).exists() && fx.docker.id("dat/box:dat-0.3.0").unwrap().is_none(), "0.3.0 was never installed");
}

#[tokio::test]
async fn a_deleted_current_release_is_reinstalled_from_its_own_tarball() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    std::fs::remove_dir_all(fx.layout.release(&v("0.2.0"))).unwrap();
    // Another release can't install over it: the message names the way out.
    fx.source(Some("0.3.0"));
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("run `setup --local` from the 0.2.0 release tarball (unpacked outside"), "{}", fx.text());
    assert!(!fx.text().contains("aside"), "setting state.json aside would only switch homes: {}", fx.text());
    assert!(fx.builds().is_empty() && !fx.layout.release(&v("0.3.0")).exists());
    // Its own tarball copies it back first; the link (lost too) then follows.
    std::fs::remove_file(fx.layout.current_link()).unwrap();
    fx.source(Some("0.2.0"));
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert!(fx.layout.dat(&v("0.2.0")).exists());
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    assert_eq!(fx.state().current.as_deref(), Some("0.2.0"));
}

#[tokio::test]
async fn leaked_staging_tags_are_swept() {
    let fx = fixture(Some("0.2.0"));
    let ns = namespace(&fx.layout);
    fx.docker.put(&format!("dat/box:staging-local-{ns}-1-2"), "x");
    fx.docker.put("dat/box:staging-local-0badc0de-1-2", "x");
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(fx.staging_tags(), ["dat/box:staging-local-0badc0de-1-2"], "only this installation's");
}

#[test]
fn another_installations_staging_tags_survive() {
    let a = fixture(Some("0.2.0"));
    let b = fixture_with(Some("0.2.0"), a.docker.clone());
    // B pauses at its unit question: its daemon unit names an older binary.
    let old = units(&b.root, Path::new("/old/dat"), None).unwrap();
    std::fs::create_dir_all(&b.systemd.unit_dir).unwrap();
    std::fs::write(b.systemd.unit_dir.join(DAEMON_UNIT), &old[0].1).unwrap();
    let (asked_tx, asked_rx) = std::sync::mpsc::channel::<String>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<bool>();
    let rt = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let ns_b = namespace(&b.layout);
    std::thread::scope(|sc| {
        let b = &b;
        let bt = sc.spawn(move || {
            let mut ask = move |q: &str| {
                asked_tx.send(q.to_string()).unwrap();
                go_rx.recv().unwrap()
            };
            rt().block_on(b.run_with(&opts(), Some(&mut ask), &*b.docker))
        });
        asked_rx.recv().unwrap();
        let staged_b: Vec<String> = a.staging_tags().into_iter().filter(|t| t.contains(&ns_b)).collect();
        assert_eq!(staged_b.len(), SETUP_IMAGES.len(), "{staged_b:?}");
        assert!(rt().block_on(a.run(&opts(), None)), "{}", a.text());
        for t in &staged_b {
            assert!(a.docker.id(t).unwrap().is_some(), "A removed B's {t}");
        }
        go_tx.send(true).unwrap();
        assert!(bt.join().unwrap(), "{}", b.text());
    });
    assert!(a.staging_tags().is_empty(), "{:?}", a.staging_tags());
}

#[tokio::test]
async fn a_daemon_not_under_systemd_is_stopped_by_pid_after_its_drain() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.systemd.active.lock().unwrap().clear();
    fx.systemd.active.lock().unwrap().insert(CONNECTOR_UNIT.into());
    fx.up().await;
    std::fs::write(fx.root.join("data/worker/daemon.pid"), "4242").unwrap();
    fx.source(Some("0.3.0"));
    // A pid whose cmdline names another root: refused before anything stops.
    fx.foreign.store(true, Ordering::SeqCst);
    assert!(!fx.run(&opts(), None).await);
    assert!(fx.text().contains("process 4242 isn't the dat worker daemon"), "{}", fx.text());
    assert!(!fx.text().contains("the worker is stopped"), "{}", fx.text());
    assert!(fx.systemctl().is_empty() && fx.signals.lock().unwrap().is_empty(), "{:?}", fx.systemctl());
    assert!(fx.systemd.is_active(CONNECTOR_UNIT));
    assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    // Its own daemon: the connector alone goes by systemctl, the daemon by its pid.
    fx.foreign.store(false, Ordering::SeqCst);
    assert!(fx.run(&opts(), None).await, "{}", fx.text());
    assert_eq!(*fx.signals.lock().unwrap(), [4242]);
    let stops: Vec<String> = fx.systemctl().into_iter().filter(|c| c.starts_with("systemctl stop")).collect();
    assert_eq!(stops, [format!("systemctl stop {CONNECTOR_UNIT}")]);
    assert_eq!(fx.layout.current(), Some(v("0.3.0")));
}

/// Delegates to a `FakeDocker` whose `tag` fails: step 5's `promote` fails.
struct FailTag<'a>(&'a FakeDocker);

impl Docker for FailTag<'_> {
    fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
        emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
        self.0.build(root, image, tag, digest, tar, emit)
    }
    fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()> { anyhow::bail!("docker tag {src} {dst}: disk full") }
    fn untag(&self, tag: &str) -> anyhow::Result<()> { self.0.untag(tag) }
    fn label(&self, tag: &str) -> anyhow::Result<Option<String>> { self.0.label(tag) }
    fn id(&self, tag: &str) -> anyhow::Result<Option<String>> { self.0.id(tag) }
    fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>> { self.0.tags(image, prefix) }
}

#[tokio::test]
async fn a_failure_after_the_units_stopped_says_the_worker_is_stopped() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.up().await;
    fx.source(Some("0.3.0"));
    assert!(!fx.run_with(&opts(), None, &FailTag(&fx.docker)).await);
    assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
    assert!(fx.text().contains("disk full; the worker is stopped: run this again, or \
        `systemctl --user start dat-worker dat-worker-connector`"), "{}", fx.text());
    assert!(fx.staging_tags().is_empty(), "{:?}", fx.staging_tags());
    // Nothing ran, so nothing was stopped: the same failure doesn't claim it.
    let fx = fixture(Some("0.2.0"));
    assert!(!fx.run_with(&opts(), None, &FailTag(&fx.docker)).await);
    assert!(fx.text().contains("disk full") && !fx.text().contains("the worker is stopped"), "{}", fx.text());
}
