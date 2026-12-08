use super::*;
use crate::update::install::{copy_release, release_info_for, units};
use crate::update::layout::Install;
use crate::update::stage::contexts;
use crate::update::state::{self, Attempt, By, Mode, Repair, State, Step};
use crate::update::sys::{CONNECTOR_UNIT, DAEMON_UNIT, UPDATE_UNIT};
use crate::update::testing::{tree, FakeDocker, FakeSystemd};
use crate::worker::daemon::{lock_root, socket_path, spawn, Handle};
use crate::worker::proto::{self, Msg};
use crate::worker::status::SETUP_IMAGES;
use crate::worker::testing::{fake_job, Client, FakeExecutor};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

mod install;
mod refusals;
mod concurrency;

fn v(s: &str) -> Release {
    Release::parse(s).unwrap()
}

type Daemon = Arc<Mutex<Option<(Handle, std::fs::File)>>>;

/// Ends the fixture's in-process daemon and lets its daemon.lock go, as a stopped unit would.
fn end(d: &Daemon) {
    if let Some((h, lock)) = d.lock().unwrap().take() {
        h.kill();
        // Unlock explicitly: a child another test thread forked holds a copy of the fd until its exec.
        let _ = lock.unlock();
        drop(lock);
    }
}

struct Fx {
    _dirs: Vec<tempfile::TempDir>,
    root: PathBuf,
    layout: Layout,
    /// The unpacked source tree, outside the home.
    tree: PathBuf,
    src: PathBuf,
    /// The running binary (`src/target/release/dat` unless a test says otherwise).
    exe: PathBuf,
    release: Option<(Release, ReleaseInfo)>,
    docker: Arc<FakeDocker>,
    systemd: FakeSystemd,
    log: Mutex<Vec<Value>>,
    asked: Mutex<Vec<String>>,
    /// What the restarted daemon answers; `None`: the release state.json names, at once.
    answer: Mutex<Option<DaemonSeen>>,
    /// Answered once, before `answer`: the daemon that runs before this run restarts anything.
    first_answer: Mutex<Option<DaemonSeen>>,
    signals: Mutex<Vec<u32>>,
    /// The daemon pid's cmdline names another root.
    foreign: AtomicBool,
    daemon: Daemon,
}

fn fixture(release: Option<&str>) -> Fx {
    fixture_with(release, Arc::new(FakeDocker::new()))
}

fn fixture_with(release: Option<&str>, docker: Arc<FakeDocker>) -> Fx {
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let canon = |d: &tempfile::TempDir| std::fs::canonicalize(d.path()).unwrap();
    let (root, home, unpacked) = (canon(&dirs[0]), canon(&dirs[1]), canon(&dirs[2]));
    let src = unpacked.join("dev-agent-team");
    tree(&src);
    let layout = Layout { home: home.join("dat-worker") };
    std::fs::create_dir_all(&layout.home).unwrap();
    let systemd = FakeSystemd::new(home.join("units"));
    systemd.active.lock().unwrap().insert(DAEMON_UNIT.into());
    let release = release.map(|r| (v(r), release_info_for(&v(r), &src).unwrap()));
    Fx {
        _dirs: dirs, root, layout, tree: src.clone(), exe: src.join("target/release/dat"), src, release, docker, systemd,
        log: Mutex::new(vec![]), asked: Mutex::new(vec![]), answer: Mutex::new(None), first_answer: Mutex::new(None), signals: Mutex::new(vec![]),
        foreign: AtomicBool::new(false),
        daemon: Arc::new(Mutex::new(None)),
    }
}

fn opts() -> LocalOpts {
    LocalOpts { images: ImageMode::Build, allow_downgrade: false, yes: false, restart_wait: Duration::from_millis(200) }
}

fn pass(_: &Path) -> BoxFut<'_, Vec<Check>> {
    Box::pin(async { Ok(vec![Check::ok("Docker", "27.3.1"), Check::ok("Git", "installed")]) })
}

fn no_docker(_: &Path) -> BoxFut<'_, Vec<Check>> {
    Box::pin(async { Ok(vec![Check::fail("Docker", "install Docker")]) })
}

fn answering<F: for<'p> Fn(&'p Path) -> BoxFut<'p, DaemonSeen> + Send + Sync>(f: F) -> F {
    f
}

impl Fx {
    /// Source release `r` from the unpacked tree (or, with `None`, a checkout).
    fn source(&mut self, r: Option<&str>) {
        self.src = self.tree.clone();
        self.exe = self.tree.join("target/release/dat");
        self.release = r.map(|r| (v(r), release_info_for(&v(r), &self.src).unwrap()));
    }

    async fn run(&self, o: &LocalOpts, answer: Option<bool>) -> bool {
        let mut f = |q: &str| {
            self.asked.lock().unwrap().push(q.to_string());
            answer.unwrap_or(false)
        };
        let ask = answer.is_some().then_some(&mut f as &mut (dyn FnMut(&str) -> bool + Send));
        self.run_with(o, ask, &*self.docker).await
    }

    async fn run_with(&self, o: &LocalOpts, ask: Option<&mut (dyn FnMut(&str) -> bool + Send)>, docker: &dyn Docker) -> bool {
        self.run_on(o, ask, docker, &self.systemd).await
    }

    async fn run_on(&self, o: &LocalOpts, ask: Option<&mut (dyn FnMut(&str) -> bool + Send)>, docker: &dyn Docker,
        systemd: &dyn Systemd) -> bool {
        let answer = answering(|_| {
            let first = self.first_answer.lock().unwrap().take();
            let seen = first.or_else(|| self.answer.lock().unwrap().clone()).unwrap_or_else(|| {
                DaemonSeen::Speaks(proto::VERSION, state::read(&self.layout).ok().and_then(|s| s.current))
            });
            Box::pin(async move { Ok(seen) })
        });
        let check = |pid: u32, root: &Path| {
            if self.foreign.load(Ordering::SeqCst) {
                anyhow::bail!("process {pid} isn't the dat worker daemon of {}", root.display());
            }
            Ok(())
        };
        let signal = |pid: u32, _root: &Path| {
            self.signals.lock().unwrap().push(pid);
            end(&self.daemon);
            Ok(())
        };
        let mut emit = |line: Value| self.log.lock().unwrap().push(line);
        let ask = ask.map(|a| &mut *a as &mut (dyn FnMut(&str) -> bool + Send));
        let env = LocalEnv {
            root: &self.root, layout: &self.layout,
            source: Source { asset_root: self.src.clone(), exe: self.exe.clone(), release: self.release.clone() },
            preflight: &pass, daemon_answer: &answer, docker, systemd, daemon_check: &check, signal: &signal, ask,
            emit: &mut emit,
        };
        setup_local(env, o).await.unwrap()
    }

    fn text(&self) -> String {
        self.log.lock().unwrap().iter().map(|l| match l.get("log") {
            Some(t) => t.as_str().unwrap_or_default().to_string(),
            None => format!("{} {} {}", l["step"].as_str().unwrap_or_default(), l["state"].as_str().unwrap_or_default(),
                l["detail"].as_str().unwrap_or_default()),
        }).collect::<Vec<_>>().join("\n")
    }

    fn state(&self) -> State {
        state::read(&self.layout).unwrap()
    }

    fn builds(&self) -> Vec<String> {
        self.docker.calls.lock().unwrap().iter().filter(|c| c.starts_with("build ")).cloned().collect()
    }

    fn staging_tags(&self) -> Vec<String> {
        self.docker.tags.lock().unwrap().keys().filter(|t| t.contains(":staging-")).cloned().collect()
    }

    fn systemctl(&self) -> Vec<String> {
        self.systemd.calls.lock().unwrap().clone()
    }

    fn live(&self) -> Vec<Option<String>> {
        SETUP_IMAGES.iter().map(|i| self.docker.id(i).unwrap()).collect()
    }

    fn digests(&self) -> Vec<(String, String)> {
        contexts(&Install::Checkout { asset_root: self.tree.clone() }).unwrap().into_iter().map(|c| (c.image, c.digest)).collect()
    }

    /// `vs` in the layout as `copy_release` leaves them, each with its `:dat-<v>` tags labelled as the tree
    /// builds them; the live tags at `current`'s; `current` → `current`; state.json `{root, current, previous}`.
    fn installed(&self, vs: &[&str], current: &str, previous: Option<&str>) {
        for r in vs {
            copy_release(&self.layout, &v(r), &self.tree, &release_info_for(&v(r), &self.tree).unwrap()).unwrap();
            for (image, digest) in self.digests() {
                self.docker.put(&format!("{image}:dat-{r}"), &digest);
            }
        }
        for image in SETUP_IMAGES {
            self.docker.tag(&format!("{image}:dat-{current}"), image).unwrap();
        }
        self.layout.swap_current(&v(current)).unwrap();
        state::write(&self.layout, &State { root: Some(self.root.clone()), current: Some(current.into()),
            previous: previous.map(Into::into), ..Default::default() }).unwrap();
        self.docker.calls.lock().unwrap().clear();
    }

    /// An in-process v4 daemon holding daemon.lock; stopping `dat-worker.service` ends it.
    async fn up(&self) {
        // A fork in another test thread can hold a copy of the previous daemon's lock fd until its exec.
        let mut lock = lock_root(&self.root).unwrap();
        for _ in 0..200 {
            if lock.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            lock = lock_root(&self.root).unwrap();
        }
        let lock = lock.expect("the lock is free");
        let h = spawn(&self.root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap();
        *self.daemon.lock().unwrap() = Some((h, lock));
        let d = self.daemon.clone();
        *self.systemd.on_stop.lock().unwrap() = Some(Box::new(move |u| if u == DAEMON_UNIT { end(&d) }));
    }

    fn unit(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.systemd.unit_dir.join(name)).ok()
    }
}

fn start(id: &str) -> Msg {
    Msg::Start { id: id.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }
}

/// Retries a `start` every 20 ms, up to 100 times, until it isn't refused `updating:`.
async fn eventually_admits(c: &mut Client) {
    for n in 1.. {
        c.send(&start(&format!("after{n}"))).await;
        match c.recv().await {
            Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
            Some(Msg::Started { status, .. }) => {
                assert!(!status.contains("updating:"), "{status}");
                return;
            }
            other => panic!("{other:?}"),
        }
    }
}
