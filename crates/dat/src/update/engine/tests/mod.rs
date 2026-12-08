use super::*;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::update::fetch::release_url;
use crate::update::manifest::{ReleaseInfo, MANIFEST};
use crate::update::state::{By, Mode};
use crate::update::testing::{publish_release, tree, Clock, FakeDocker, FakeFetch, FakeSystemd, TestKey};
use crate::worker::status::SETUP_IMAGES;

mod download;
mod session;
mod recovery;

const SRC: &str = "https://mirror.example/releases";
const POLICY: &str = r#"{"min_updater": "0.1.0"}"#;
const NOT_AUTO: &str = r#"{"min_updater": "0.1.0", "not_auto": {"0.2.0": "x"}}"#;
const NET: &str = "W: Failed to fetch http://deb.debian.org/debian/dists/bookworm/InRelease  Temporary failure resolving 'deb.debian.org'";
const T0: i64 = 1_000_000;
const SIX_H: Duration = Duration::from_secs(6 * 3600);

fn v(s: &str) -> Release {
    Release::parse(s).unwrap()
}

struct Fx {
    _d: tempfile::TempDir,
    up: Arc<Updater>,
    fetch: Arc<FakeFetch>,
    docker: Arc<FakeDocker>,
    systemd: Arc<FakeSystemd>,
    clock: Clock,
    key: TestKey,
    layout: Layout,
    root: PathBuf,
}

/// Installs release `r` into the layout (tree and release.json) and gives every setup image its `:dat-<r>`
/// tag, labelled right.
fn install(l: &Layout, d: &FakeDocker, r: &str, policy: &str) {
    let at = l.asset_root(&v(r));
    tree(&at);
    std::fs::write(at.join("release/policy.json"), policy).unwrap();
    let info = ReleaseInfo { version: r.into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
    std::fs::write(l.release(&v(r)).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
    for c in stage::contexts(&Install::Layout { layout: l.clone(), version: v(r) }).unwrap() {
        d.put(&format!("{}:dat-{r}", c.image), &c.digest);
    }
}

fn fixture_with(previous: Option<&str>) -> Fx {
    build(previous, Running { stop_before: Some(Step::Draining), ..Default::default() }, UpdateTuning::fast())
}

fn build(previous: Option<&str>, running: Running, tuning: UpdateTuning) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let (home, root) = (d.path().join("home"), d.path().join("root"));
    std::fs::create_dir_all(&root).unwrap();
    let layout = Layout { home };
    let docker = Arc::new(FakeDocker::new());
    install(&layout, &docker, "0.1.0", POLICY);
    for i in SETUP_IMAGES {
        docker.tag(&format!("{i}:dat-0.1.0"), i).unwrap();
    }
    if let Some(p) = previous {
        install(&layout, &docker, p, POLICY);
    }
    layout.swap_current(&v("0.1.0")).unwrap();
    let s = State { root: Some(root.clone()), current: Some("0.1.0".into()), previous: previous.map(Into::into), ..Default::default() };
    state::write(&layout, &s).unwrap();
    profile(&root, "");
    let (fetch, key, clock) = (Arc::new(FakeFetch::new()), TestKey::new(), Clock::new(T0));
    publish_release(&fetch, SRC, &key, "0.2.0", POLICY);
    let systemd = Arc::new(FakeSystemd::new(d.path().join("units")));
    let up = Updater {
        root: root.clone(),
        layout: layout.clone(),
        install: Install::Layout { layout: layout.clone(), version: v("0.1.0") },
        docker: docker.clone(),
        systemd: systemd.clone(),
        fetch: fetch.clone(),
        keys: vec![key.public.clone()],
        tuning,
        now: clock.reader(),
        running,
    };
    Fx { _d: d, up: Arc::new(up), fetch, docker, systemd, clock, key, layout, root }
}

fn fixture() -> Fx {
    fixture_with(None)
}

/// The worker profile's `update:` with `extra` lines below the source.
fn profile(root: &Path, extra: &str) {
    let p = root.join("config/local/worker/profile.yaml");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, format!("update:\n  source: {SRC}\n{extra}")).unwrap();
}

fn req(to: &str, by: By) -> Request {
    Request { to: v(to), by, mode: Mode::Optional, allow_downgrade: false, confirmed_current: None }
}

impl Fx {
    fn state(&self) -> State {
        state::read(&self.layout).unwrap()
    }

    /// Polls state.json (10 ms) until `f` holds; panics after 10 s.
    async fn until(&self, what: &str, f: impl Fn(&State) -> bool) -> State {
        for _ in 0..1000 {
            let s = self.state();
            if f(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never {what}: {:?}", self.state());
    }

    async fn until_step(&self, step: Step) -> Attempt {
        self.until(&format!("{step:?}"), |s| s.attempt.as_ref().is_some_and(|a| a.step == step)).await.attempt.unwrap()
    }

    /// Ended, and the clean-up that follows the ending under state.lock done too: the lock is
    /// taken once before the state is read again.
    async fn until_ended(&self) -> State {
        self.until("ended", |s| s.attempt.is_none()).await;
        drop(state::lock(&self.layout, Duration::from_secs(10)).unwrap());
        self.state()
    }

    async fn until_asked(&self, url: &str) {
        for _ in 0..1000 {
            if self.fetch.asked.lock().unwrap().iter().any(|u| u == url) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{url} never asked");
    }

    async fn start(&self, r: Request) -> Attempt {
        match self.up.request(r).await {
            Ok(Outcome::Started(a)) => a,
            other => panic!("{other:?}"),
        }
    }

    /// Image id of every live and retained tag.
    fn kept(&self) -> Vec<(String, Option<String>)> {
        let tags = SETUP_IMAGES.iter().flat_map(|i| [i.to_string(), format!("{i}:dat-0.1.0")]);
        tags.map(|t| (t.clone(), self.docker.id(&t).unwrap())).collect()
    }

    fn staging(&self, id: &str) -> Vec<String> {
        self.docker.tags.lock().unwrap().keys().filter(|t| t.ends_with(&format!(":staging-{id}"))).cloned().collect()
    }

    fn any_staging(&self) -> Vec<String> {
        self.docker.tags.lock().unwrap().keys().filter(|t| t.contains(":staging-")).cloned().collect()
    }

    fn builds(&self) -> Vec<String> {
        self.docker.calls.lock().unwrap().iter().filter_map(|c| c.strip_prefix("build ")).map(str::to_owned).collect()
    }

    fn releases(&self) -> Vec<String> {
        let mut n: Vec<_> = std::fs::read_dir(self.layout.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        n.sort();
        n
    }

    fn url(&self, version: &str, file: &str) -> String {
        release_url(SRC, &v(version), file)
    }

    fn tarball_url(&self, version: &str) -> String {
        self.url(version, &format!("dev-agent-team-v{version}-linux-x86_64.tar.gz"))
    }

    /// Writes `attempt` into state.json and starts its driver (a restarted connector resuming it).
    fn resume(&self, a: Attempt) {
        let mut s = self.state();
        s.attempt = Some(a.clone());
        state::write(&self.layout, &s).unwrap();
        self.up.start_driver(&tokio::runtime::Handle::current(), &a.id);
    }
}

fn open(id: &str, step: Step, started_at: i64) -> Attempt {
    Attempt { id: id.into(), to: "0.2.0".into(), from: "0.1.0".into(), step, mode: Mode::Optional, by: By::Controller, started_at,
        staged: vec![], back: false, waiting_for: None, last_error: None }
}

// Step 3 and the apply unit's launch (Task 4): an in-process gated daemon on the fixture's root.

use crate::update::sys::UPDATE_UNIT;
use crate::worker::daemon::{socket_path, spawn_gated_with_release, Handle};
use crate::worker::ops::Status;
use crate::worker::proto::Msg;
use crate::worker::testing::{fake_job, Client};
use serde_json::json;

/// The fixture without Task 3's stop: the driver runs on through the drain and the launch.
fn live(running: Running) -> Fx {
    build(None, running, UpdateTuning::fast())
}

fn needed(to: &str, by: By) -> Request {
    Request { mode: Mode::Needed, ..req(to, by) }
}

/// A gated daemon serving the fixture's root whose hello names release 0.1.0 (decision 12 asks it).
async fn daemon(fx: &Fx) -> Handle {
    spawn_gated_with_release(&fx.root, fx.layout.state_json(), "0.1.0").await.unwrap()
}

fn pause() -> Arc<Pause> {
    Arc::new(Pause::default())
}

impl Fx {
    async fn client(&self) -> Client {
        Client::hello(&socket_path(&self.root)).await
    }

    fn hold(&self, op: &str) -> PathBuf {
        self._d.path().join(format!("hold-{op}"))
    }

    /// Starts agent job `op`, which runs until `end_op(op)`.
    async fn start_held(&self, c: &mut Client, op: &str) {
        let mut job = fake_job(&[], 0);
        job.input["hold"] = json!(self.hold(op));
        c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
    }

    fn end_op(&self, op: &str) {
        std::fs::write(self.hold(op), b"").unwrap();
    }

    /// `run …` calls on the fake systemd.
    fn runs(&self) -> Vec<String> {
        self.systemd.calls.lock().unwrap().iter().filter(|c| c.starts_with("run ")).cloned().collect()
    }

    async fn until_runs(&self, n: usize) {
        for _ in 0..1000 {
            if self.runs().len() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never {n} runs: {:?}", self.runs());
    }

    /// The apply unit stays active once run, and each run records the daemon's running count.
    fn runs_stay_active(&self, d: &Handle) -> Arc<std::sync::Mutex<Vec<usize>>> {
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let (s2, daemon) = (seen.clone(), d.daemon.clone());
        *self.systemd.on_run.lock().unwrap() = Some(Box::new(move |sd: &FakeSystemd, unit: &str| {
            s2.lock().unwrap().push(daemon.running_count());
            sd.active.lock().unwrap().insert(unit.to_string());
        }));
        seen
    }

    fn apply_argv(&self, id: &str) -> String {
        format!("run dat-worker-update {} --root {} worker update apply {id}",
            self.layout.home.join("releases/0.1.0/dev-agent-team/target/release/dat").display(), self.root.display())
    }

    async fn until_waiting_for(&self, n: u64) {
        self.until(&format!("waiting for {n}"), |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Draining && a.waiting_for == Some(n))).await;
    }

    async fn until_watching(&self) {
        for _ in 0..1000 {
            if self.up.running.watching.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the watch never started");
    }
}

async fn try_start(c: &mut Client, op: &str) -> String {
    c.send(&Msg::Start { id: op.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }).await;
    match c.recv().await {
        Some(Msg::Started { status, .. }) => status,
        other => panic!("{other:?}"),
    }
}

/// A start is admitted within 2 s (the daemon lifts a drain once it reads its session's end).
async fn until_admitted(c: &mut Client) {
    for n in 0..100 {
        let status = try_start(c, &format!("after{n}")).await;
        if !status.contains("updating:") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never admitted");
}

/// A start is refused `updating: <to>` within 2 s.
async fn until_refused(c: &mut Client, to: &str) {
    for n in 0..100 {
        let status = try_start(c, &format!("refused{n}")).await;
        if status.contains(&format!("updating: {to}")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never refused");
}

/// Op `op` ended `done`: never cancelled by the drain or the launch.
async fn until_done(d: &Handle, op: &str) {
    for _ in 0..1000 {
        match d.daemon.ops.status(op).unwrap() {
            Some(Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
            other => return assert_eq!(other, Some(Status::Done), "{op}"),
        }
    }
    panic!("{op} never ended");
}
