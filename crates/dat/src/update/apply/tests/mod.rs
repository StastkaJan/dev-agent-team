use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;

use crate::update::engine::{Running, Updater};
use crate::update::layout::Install;
use crate::update::stage;
use crate::update::state::{self, Attempt, By, Mode, State, Step};
use crate::update::sys::{CONNECTOR_UNIT, DAEMON_UNIT};
use crate::update::testing::{FakeDocker, FakeFetch, FakeSystemd};
use crate::update::version::Release;
use crate::worker::daemon::{gate, socket_path, spawn_gated_with_release, Handle};
use crate::worker::ops::Status;
use crate::worker::proto::{Msg, REPAIR, UPDATING};
use crate::worker::status::SETUP_IMAGES;
use crate::worker::testing::{fake_job, Client};

mod commit;
mod rollback;
mod repair;

const ID: &str = "1-0a0b0c0d";

fn v(s: &str) -> Release {
    Release::parse(s).unwrap()
}

type Hook = Box<dyn Fn(&str) + Send + Sync>;
type Slot = Arc<Mutex<Option<Hook>>>;

/// What runs, as the fake units make it: a restarted daemon answers with the release `current` points at.
#[derive(Default)]
struct World {
    /// The release the daemon's hello names (`None`: nothing answers).
    daemon: Mutex<Option<String>>,
    /// The new connector writes `healthy-<id>` once the daemon answers the attempt's `to`.
    healthy: AtomicBool,
    /// A daemon restarted onto this release never answers.
    silent: Mutex<Option<String>>,
    /// Probes that answer nothing after each daemon restart, and what runs at each of them.
    slow: AtomicU32,
    pending: AtomicU32,
    on_wait: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

struct Fx {
    d: tempfile::TempDir,
    layout: Layout,
    root: PathBuf,
    docker: Arc<FakeDocker>,
    systemd: Arc<FakeSystemd>,
    world: Arc<World>,
    on_restart: Slot,
    on_stop: Slot,
    /// Runs at each log line.
    on_log: Slot,
    logs: Arc<Mutex<Vec<String>>>,
    to: String,
    from: String,
}

fn release_json(l: &Layout, ver: &str, rollback: bool) {
    let dir = l.release(&v(ver));
    std::fs::create_dir_all(&dir).unwrap();
    let info = json!({"version": ver, "proto": crate::worker::proto::VERSION, "min_updater": "0.1.0", "auto": true, "rollback_to_previous": rollback});
    std::fs::write(dir.join("release.json"), info.to_string()).unwrap();
}

/// Releases `previous` (if any) and `from` (current) installed with their `:dat-<v>` tags, the live tags on
/// `from`, and attempt `ID` from `from` to `to` in `applying`. A forward `to` is unpacked and staged
/// (`<image>:staging-ID`); a `to` equal to `previous` is a return (`back`, nothing staged).
fn fixture(previous: Option<&str>, from: &str, to: &str) -> Fx {
    let d = tempfile::tempdir().unwrap();
    let (home, root) = (d.path().join("home"), d.path().join("root"));
    std::fs::create_dir_all(&root).unwrap();
    let layout = Layout { home };
    let docker = Arc::new(FakeDocker::new());
    for r in previous.into_iter().chain([from]) {
        release_json(&layout, r, true);
        for i in SETUP_IMAGES {
            docker.put(&format!("{i}:dat-{r}"), r);
        }
    }
    for i in SETUP_IMAGES {
        docker.tag(&format!("{i}:dat-{from}"), i).unwrap();
    }
    let back = previous == Some(to);
    let mut staged = vec![];
    if !back {
        release_json(&layout, to, true);
        for i in SETUP_IMAGES {
            let t = format!("{i}:staging-{ID}");
            docker.put(&t, to);
            staged.push(t);
        }
    }
    layout.swap_current(&v(from)).unwrap();
    let s = State {
        root: Some(root.clone()), current: Some(from.into()), previous: previous.map(Into::into),
        attempt: Some(Attempt { id: ID.into(), to: to.into(), from: from.into(), step: Step::Applying, mode: Mode::Needed, by: By::Owner,
            started_at: 1, staged, back, waiting_for: None, last_error: None }),
        ..Default::default()
    };
    state::write(&layout, &s).unwrap();
    let world = Arc::new(World::default());
    *world.daemon.lock().unwrap() = Some(from.into());
    world.healthy.store(true, Ordering::SeqCst);
    let systemd = Arc::new(FakeSystemd::new(d.path().join("units")));
    let (on_restart, on_stop): (Slot, Slot) = (Arc::default(), Arc::default());
    {
        let (w, l, hook, to) = (world.clone(), layout.clone(), on_restart.clone(), to.to_string());
        *systemd.on_restart.lock().unwrap() = Some(Box::new(move |unit: &str| {
            if let Some(h) = hook.lock().unwrap().as_ref() {
                h(unit);
            }
            if unit == DAEMON_UNIT {
                let at = l.current().map(|r| r.to_string());
                let silent = at.is_some() && *w.silent.lock().unwrap() == at;
                *w.daemon.lock().unwrap() = if silent { None } else { at };
                w.pending.store(w.slow.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            let open = state::read(&l).unwrap().attempt.is_some_and(|a| a.id == ID && a.step == Step::Applying);
            if unit == CONNECTOR_UNIT && w.healthy.load(Ordering::SeqCst) && open && w.daemon.lock().unwrap().as_deref() == Some(to.as_str()) {
                std::fs::write(l.healthy(ID), b"").unwrap();
            }
        }));
    }
    {
        let (w, hook) = (world.clone(), on_stop.clone());
        *systemd.on_stop.lock().unwrap() = Some(Box::new(move |unit: &str| {
            if let Some(h) = hook.lock().unwrap().as_ref() {
                h(unit);
            }
            if unit == DAEMON_UNIT {
                *w.daemon.lock().unwrap() = None;
            }
        }));
    }
    Fx { d, layout, root, docker, systemd, world, on_restart, on_stop, on_log: Arc::default(), logs: Arc::default(), to: to.into(), from: from.into() }
}

/// The usual case: 0.1.0 → 0.2.0, no previous.
fn forward() -> Fx {
    fixture(None, "0.1.0", "0.2.0")
}

fn tuning() -> UpdateTuning {
    UpdateTuning { health: Duration::from_millis(300), ..UpdateTuning::fast() }
}

fn idle() -> BoxFut<'static, Option<u64>> {
    Box::pin(async { Ok(Some(0)) })
}

/// `drain::running` on the fixture's root: an in-process daemon's live count.
fn admin_running(root: PathBuf) -> impl Fn() -> BoxFut<'static, Option<u64>> + Send + Sync {
    move || {
        let r = root.clone();
        Box::pin(async move { crate::update::drain::running(&r).await })
    }
}

/// `probe_daemon` on the fixture's root: the release an in-process daemon's hello names.
fn hello_release(root: PathBuf) -> impl Fn() -> BoxFut<'static, Option<String>> + Send + Sync {
    move || {
        let r = root.clone();
        Box::pin(async move {
            Ok(match crate::worker::connector::probe_daemon(&r).await {
                crate::worker::connector::DaemonSeen::Speaks(_, rel) => rel,
                _ => None,
            })
        })
    }
}

/// What two runs reaching the same end share (tag ids differ between fixtures, so each tag is named by the
/// `:dat-<v>` tag whose image it points at).
#[derive(Debug, PartialEq)]
struct End {
    state: State,
    link: Option<Release>,
    tags: BTreeMap<String, String>,
    releases: Vec<String>,
}

impl Fx {
    fn state(&self) -> State {
        state::read(&self.layout).unwrap()
    }

    fn release_probe(&self) -> impl Fn() -> BoxFut<'static, Option<String>> + Send + Sync {
        let w = self.world.clone();
        move || {
            let w = w.clone();
            Box::pin(async move {
                if w.pending.load(Ordering::SeqCst) > 0 {
                    w.pending.fetch_sub(1, Ordering::SeqCst);
                    if let Some(f) = w.on_wait.lock().unwrap().as_ref() {
                        f();
                    }
                    return Ok(None);
                }
                Ok(w.daemon.lock().unwrap().clone())
            })
        }
    }

    async fn apply(&self) -> Applied {
        self.apply_with(&idle, &self.release_probe()).await
    }

    async fn apply_with(&self, running: &Probe<Option<u64>>, release: &Probe<Option<String>>) -> Applied {
        let (logs, hook) = (self.logs.clone(), self.on_log.clone());
        let log = move |l: &str| {
            logs.lock().unwrap().push(l.to_string());
            if let Some(h) = hook.lock().unwrap().as_ref() {
                h(l);
            }
        };
        let env = ApplyEnv { root: &self.root, layout: &self.layout, docker: &*self.docker, systemd: &*self.systemd, tuning: tuning(),
            running, daemon_release: release, log: &log };
        apply(&env, ID).await.unwrap()
    }

    fn calls(&self) -> Vec<String> {
        self.systemd.calls.lock().unwrap().clone()
    }

    fn id(&self, tag: &str) -> Option<String> {
        self.docker.id(tag).unwrap()
    }

    /// Every live tag points where release `r`'s `:dat-<r>` tags do, and those are all there.
    fn live_is(&self, r: &str) {
        let live: Vec<_> = SETUP_IMAGES.iter().map(|i| self.id(i)).collect();
        let kept: Vec<_> = SETUP_IMAGES.iter().map(|i| self.id(&format!("{i}:dat-{r}"))).collect();
        assert!(kept.iter().all(Option::is_some), ":dat-{r} tags all there: {kept:?}");
        assert_eq!(live, kept, "live tags on {r}");
    }

    fn tag_names(&self) -> Vec<String> {
        self.docker.tags.lock().unwrap().keys().cloned().collect()
    }

    fn staging(&self) -> Vec<String> {
        self.tag_names().into_iter().filter(|t| t.contains(":staging-")).collect()
    }

    fn releases(&self) -> Vec<String> {
        let mut n: Vec<_> = std::fs::read_dir(self.layout.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        n.sort();
        n
    }

    fn end(&self) -> End {
        let tags = self.docker.tags.lock().unwrap().clone();
        let name = |id: &str| tags.iter().find(|(t, (i, _))| i == id && t.contains(":dat-"))
            .map_or("?".to_string(), |(t, _)| t.rsplit_once(':').unwrap().1.to_string());
        End {
            state: State { root: None, ..self.state() },
            link: self.layout.current(),
            tags: tags.iter().map(|(t, (id, _))| (t.clone(), name(id))).collect(),
            releases: self.releases(),
        }
    }

    fn set(&self, f: impl FnOnce(&mut State)) {
        let mut s = self.state();
        f(&mut s);
        state::write(&self.layout, &s).unwrap();
    }

    fn logged(&self, what: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l.contains(what))
    }

    /// What a killed apply did in step 3 (before its swap).
    fn retagged(&self) {
        let staged = self.state().attempt.unwrap().staged;
        stage::promote(&*self.docker, &staged, Some(&v(&self.to))).unwrap();
        stage::live_from(&*self.docker, &v(&self.to)).unwrap();
    }

    fn hold(&self, op: &str) -> PathBuf {
        self.d.path().join(format!("hold-{op}"))
    }

    /// Starts agent job `op` on the in-process daemon; it runs until `end_op(op)`.
    async fn start_held(&self, op: &str) {
        let mut c = Client::hello(&socket_path(&self.root)).await;
        let mut job = fake_job(&[], 0);
        job.input["hold"] = json!(self.hold(op));
        c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
    }

    fn end_op(&self, op: &str) {
        std::fs::write(self.hold(op), b"").unwrap();
    }

    async fn daemon(&self, release: &str) -> Handle {
        spawn_gated_with_release(&self.root, self.layout.state_json(), release).await.unwrap()
    }

    fn updater(&self) -> Arc<Updater> {
        Arc::new(Updater {
            root: self.root.clone(),
            layout: self.layout.clone(),
            install: Install::Layout { layout: self.layout.clone(), version: v(&self.from) },
            docker: self.docker.clone(),
            systemd: self.systemd.clone(),
            fetch: Arc::new(FakeFetch::new()),
            keys: vec![],
            tuning: tuning(),
            now: Arc::new(|| 1),
            running: Running::default(),
        })
    }
}

async fn until_done(d: &Handle, op: &str) {
    for _ in 0..1000 {
        match d.daemon.ops.status(op).unwrap() {
            Some(Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
            other => return assert_eq!(other, Some(Status::Done), "{op}"),
        }
    }
    panic!("{op} never ended");
}

const RESTARTS: [&str; 2] = ["systemctl restart dat-worker.service", "systemctl restart dat-worker-connector.service"];
