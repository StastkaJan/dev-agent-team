use super::*;

/// Delegates to a `FakeDocker`; the first build waits for `go` after signalling `entered`.
struct Blocking<'a> {
    inner: &'a FakeDocker,
    entered: tokio::sync::Notify,
    go: tokio::sync::Notify,
    once: AtomicBool,
}

impl Docker for Blocking<'_> {
    fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8],
        emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !self.once.swap(true, Ordering::SeqCst) {
                self.entered.notify_one();
                self.go.notified().await;
            }
            self.inner.build(root, image, tag, digest, tar, emit).await
        })
    }
    fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()> { self.inner.tag(src, dst) }
    fn untag(&self, tag: &str) -> anyhow::Result<()> { self.inner.untag(tag) }
    fn label(&self, tag: &str) -> anyhow::Result<Option<String>> { self.inner.label(tag) }
    fn id(&self, tag: &str) -> anyhow::Result<Option<String>> { self.inner.id(tag) }
    fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>> { self.inner.tags(image, prefix) }
}

#[tokio::test]
async fn an_incompatible_hello_meanwhile_sees_the_owner_installing() {
    let fx = fixture(Some("0.2.0"));
    let d = Blocking { inner: &fx.docker, entered: Default::default(), go: Default::default(), once: AtomicBool::new(false) };
    let probe = async {
        d.entered.notified().await;
        let during = state::installing(&fx.layout);
        d.go.notify_one();
        during
    };
    let o = opts();
    let (ok, during) = tokio::join!(fx.run_with(&o, None, &d), probe);
    assert!(ok, "{}", fx.text());
    assert!(during, "install.lock is held while building");
    assert!(!state::installing(&fx.layout));
}

/// Delegates to a `FakeSystemd`; the first `daemon-reload` signals `entered` and waits for `go`.
struct PausedReload<'a> {
    inner: &'a FakeSystemd,
    entered: std::sync::mpsc::Sender<()>,
    go: Mutex<std::sync::mpsc::Receiver<()>>,
    once: AtomicBool,
}

impl Systemd for PausedReload<'_> {
    fn systemctl(&self, args: &[&str]) -> anyhow::Result<()> {
        if args == ["daemon-reload"] && !self.once.swap(true, Ordering::SeqCst) {
            self.entered.send(()).unwrap();
            self.go.lock().unwrap().recv().unwrap();
        }
        self.inner.systemctl(args)
    }
    fn is_active(&self, unit: &str) -> bool { self.inner.is_active(unit) }
    fn run_transient(&self, unit: &str, env: &[(String, String)], argv: &[String]) -> anyhow::Result<()> {
        self.inner.run_transient(unit, env, argv)
    }
    fn journal_tail(&self, unit: &str, n: usize) -> String { self.inner.journal_tail(unit, n) }
    fn linger(&self) -> Option<bool> { self.inner.linger() }
    fn unit_dir(&self) -> PathBuf { self.inner.unit_dir() }
}

/// Installer A has installed its files and is about to restart: B on the same home must not install and
/// restart in between (A's restart would then kill a job B's daemon admitted).
#[test]
fn a_second_installer_waits_out_the_firsts_restart() {
    let fx = fixture(Some("0.2.0"));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let paused = PausedReload { inner: &fx.systemd, entered: entered_tx, go: Mutex::new(go_rx), once: AtomicBool::new(false) };
    let rt = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    std::thread::scope(|sc| {
        let (fx, paused, go_tx) = (&fx, &paused, go_tx);
        let a = sc.spawn(move || rt().block_on(fx.run_on(&opts(), None, &*fx.docker, paused)));
        entered_rx.recv().unwrap();
        let before = fx.systemctl().len();
        assert!(!rt().block_on(fx.run(&LocalOpts { yes: true, ..opts() }, None)), "B ran while A was restarting");
        assert!(fx.text().contains("another `setup --local` runs for"), "{}", fx.text());
        assert_eq!(fx.systemctl().len(), before, "B touched no unit");
        go_tx.send(()).unwrap();
        assert!(a.join().unwrap(), "{}", fx.text());
    });
    assert!(!state::installing(&fx.layout), "A let install.lock go at the end");
}

/// No daemon at step 2: daemon.lock isn't held through the build (a daemon may start meanwhile), and one that
/// did is drained and stopped at step 4 like any other.
#[tokio::test]
async fn a_daemon_started_during_the_build_is_drained() {
    let mut fx = fixture(Some("0.2.0"));
    fx.installed(&["0.2.0"], "0.2.0", None);
    fx.source(Some("0.3.0"));
    let d = Blocking { inner: &fx.docker, entered: Default::default(), go: Default::default(), once: AtomicBool::new(false) };
    let probe = async {
        d.entered.notified().await;
        let free = lock_root(&fx.root).unwrap().is_some();
        if free {
            fx.up().await;
        }
        d.go.notify_one();
        free
    };
    let o = opts();
    let (ok, free) = tokio::join!(fx.run_with(&o, None, &d), probe);
    assert!(free, "daemon.lock is free during the build");
    assert!(ok, "{}", fx.text());
    assert!(fx.systemctl().contains(&format!("systemctl stop {CONNECTOR_UNIT} {DAEMON_UNIT}")), "{:?}", fx.systemctl());
    assert!(fx.daemon.lock().unwrap().is_none(), "drained and stopped");
    assert_eq!(fx.layout.current(), Some(v("0.3.0")));
}
