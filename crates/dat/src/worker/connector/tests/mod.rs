use super::*;
use crate::worker::link::{self, Hello, Opened};
use crate::worker::proto::{self, Line, Msg, LINE_MAX};
use super::ctl::{self, CtlMsg};
use crate::executor::JobSpec;
use crate::worker::ops::Status;
use crate::worker::paircode::WorkerCode;
use crate::worker::testing::{fake_job, PairedWorker};
use dat_remote::endpoint::{Endpoints, Via};
use dat_remote::noise::Keypair;
use dat_remote::server::store::Records;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use crate::update::engine::{Running, UpdateTuning, Updater};
use crate::update::layout::{Install, Layout};
use crate::update::manifest::ReleaseInfo;
use crate::update::state::{self as ustate, Attempt, By, Mode, Repair, Step};
use crate::update::sys::{Docker as _, UPDATE_UNIT};
use crate::update::testing::{publish_release, tree, FakeDocker, FakeFetch, FakeSystemd, TestKey};
use crate::update::version::Release;
use crate::worker::daemon::{socket_path, spawn_gated_with_release, Handle};
use crate::update::compat::Side;
use crate::update::judge::Judge;
use crate::worker::{WorkerRefused, WorkerUpdating};

mod controllers;
mod judge;
mod links;
mod pairing;
mod probe;
mod relay;
mod update;

/// The RPC as a laptop speaks it over an `Opened`, line by line (as `testing::Client`).
struct LineClient {
    r: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    w: Box<dyn AsyncWrite + Send + Unpin>,
}

impl LineClient {
    /// `hello` as `client`, and its `ok`.
    async fn hello(o: Opened, client: &str) -> LineClient {
        let mut c = LineClient { r: BufReader::new(o.r), w: o.w };
        c.send(&Msg::hello(client)).await;
        assert!(matches!(c.recv().await, Some(Msg::Ok(_))));
        c
    }

    async fn send(&mut self, m: &Msg) {
        tokio::time::timeout(Duration::from_secs(20), proto::write_msg(&mut self.w, m)).await.expect("sent within 20 s").unwrap();
    }

    /// The next message, or `None` once the connection ended.
    async fn recv(&mut self) -> Option<Msg> {
        let line = tokio::time::timeout(Duration::from_secs(20), proto::read_line_capped(&mut self.r, LINE_MAX))
            .await
            .expect("no message within 20 s");
        match line {
            Ok(Line::Text(l)) => Some(proto::decode(&l).unwrap()),
            Ok(Line::Eof) | Err(_) => None,
            Ok(Line::TooLong) => panic!("a line over LINE_MAX"),
        }
    }

    /// Reads until the connection ends, within 5 s, ignoring messages.
    async fn recv_eventually_none(&mut self) -> bool {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Ok(Line::Text(_)) = proto::read_line_capped(&mut self.r, LINE_MAX).await {}
        })
        .await
        .is_ok()
    }

    async fn follow_to_end(&mut self, id: &str) -> (Vec<(u64, Value)>, Result<Value, String>) {
        let mut events = vec![];
        loop {
            match self.recv().await {
                Some(Msg::Event { id: e, seq, data }) if e == id => events.push((seq, data)),
                Some(Msg::Result { id: r, ok, err }) if r == id => {
                    return (events, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or(Value::Null)) });
                }
                Some(_) => {}
                None => panic!("connection closed before the result of {id}"),
            }
        }
    }

    async fn run(&mut self, id: &str, op: &str, args: Value) -> Result<Value, String> {
        self.send(&Msg::Start { id: id.into(), op: op.into(), args }).await;
        self.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        self.follow_to_end(id).await.1
    }
}

fn worker_key(w: &PairedWorker) -> [u8; 32] {
    w.key.public.clone().try_into().unwrap()
}

fn state_of(root: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(files::dir(root).join(STATE)).unwrap()).unwrap()
}

/// Polls `f` every 20 ms, up to 5 s.
async fn eventually(f: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the condition held within 5 s");
}

fn opts(replace: bool) -> cli::PairOpts {
    cli::PairOpts { replace, endpoints_only: false, direct: None, json: true }
}

/// `link::pair_client` within 30 s.
async fn pair(code: &WorkerCode, me: &Keypair, controller: &str) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(30), link::pair_client(code, me, controller)).await.expect("a pairing answer within 30 s")
}

async fn owner(root: &Path, replace: bool, answers: Vec<bool>) -> (WorkerCode, tokio::task::JoinHandle<Vec<CtlMsg>>) {
    crate::worker::testing::owner_confirms(root, replace, answers).await
}

/// The owner task's messages, within 30 s.
async fn seen(h: tokio::task::JoinHandle<Vec<CtlMsg>>) -> Vec<CtlMsg> {
    tokio::time::timeout(Duration::from_secs(30), h).await.expect("the owner's session ends").unwrap()
}

/// The owner's session, opened by hand, and a pairing code for it valid `secs` more.
async fn session(w: &PairedWorker, secs: i64) -> (ctl::PairSession, WorkerCode) {
    let s = tokio::time::timeout(Duration::from_secs(5), ctl::PairSession::open(w.root.path(), false)).await.unwrap().unwrap();
    let code = cli::make_code(w.root.path(), &opts(false), crate::db::now() - 300 + secs).unwrap();
    (s, code)
}

async fn next(s: &mut ctl::PairSession) -> CtlMsg {
    tokio::time::timeout(Duration::from_secs(10), s.next()).await.expect("a message within 10 s").unwrap().expect("the session is open")
}

/// A laptop attempting to pair in a task of its own (aborting it is the laptop leaving).
fn attempt(code: &WorkerCode, name: &str) -> tokio::task::JoinHandle<Result<Value>> {
    let (code, name) = (code.clone(), name.to_string());
    tokio::spawn(async move { pair(&code, &Keypair::generate(), &name).await })
}


const ID: &str = "1000-0a0b0c0d";
/// A build output line decision 6 calls a network cause: the build is retried, never failed.
const NET: &str = "Temporary failure resolving 'deb.debian.org'";

fn rel(s: &str) -> Release {
    Release::parse(s).unwrap()
}

/// A worker root whose asset home (in the same temp dir) has 0.1.0 and 0.2.0 installed, `current` → `at`, the live
/// tags on `at`'s images, state.json naming 0.1.0 current, and an updater running as release `own` over fakes.
struct UpFx {
    root: Option<tempfile::TempDir>,
    path: PathBuf,
    layout: Layout,
    docker: Arc<FakeDocker>,
    systemd: Arc<FakeSystemd>,
    fetch: Arc<FakeFetch>,
    key: TestKey,
    up: Arc<Updater>,
}

fn up_fx(own: &str, at: &str) -> UpFx {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    let layout = Layout { home: path.join("home") };
    let docker = Arc::new(FakeDocker::new());
    for r in ["0.1.0", "0.2.0"] {
        tree(&layout.asset_root(&rel(r)));
        let info = ReleaseInfo { version: r.into(), proto: proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
        std::fs::write(layout.release(&rel(r)).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        for c in crate::update::stage::contexts(&Install::Layout { layout: layout.clone(), version: rel(r) }).unwrap() {
            docker.put(&format!("{}:dat-{r}", c.image), &c.digest);
        }
    }
    for i in crate::worker::status::SETUP_IMAGES {
        docker.tag(&format!("{i}:dat-{at}"), i).unwrap();
    }
    layout.swap_current(&rel(at)).unwrap();
    let s = ustate::State { root: Some(path.clone()), current: Some("0.1.0".into()), ..Default::default() };
    ustate::write(&layout, &s).unwrap();
    let systemd = Arc::new(FakeSystemd::new(path.join("units")));
    let (fetch, key) = (Arc::new(FakeFetch::new()), TestKey::new());
    let up = updater(&path, &layout, &docker, &systemd, &fetch, &key, own);
    UpFx { root: Some(root), path, layout, docker, systemd, fetch, key, up }
}

/// An updater running as release `own` over the fixture's fakes.
fn updater(path: &Path, layout: &Layout, docker: &Arc<FakeDocker>, systemd: &Arc<FakeSystemd>, fetch: &Arc<FakeFetch>, key: &TestKey,
           own: &str) -> Arc<Updater> {
    Arc::new(Updater {
        root: path.to_path_buf(),
        layout: layout.clone(),
        install: Install::Layout { layout: layout.clone(), version: rel(own) },
        docker: docker.clone(),
        systemd: systemd.clone(),
        fetch: fetch.clone(),
        keys: vec![key.public.clone()],
        tuning: UpdateTuning::fast(),
        now: Arc::new(crate::db::now),
        running: Running::default(),
    })
}

/// An attempt from 0.1.0 to 0.2.0 by the owner, started now.
fn open_attempt(step: Step, mode: Mode) -> Attempt {
    Attempt { id: ID.into(), to: "0.2.0".into(), from: "0.1.0".into(), step, mode, by: By::Owner, started_at: crate::db::now(),
        staged: vec![], back: false, waiting_for: None, last_error: None }
}

impl UpFx {
    /// The release `own`'s updater, over the same fakes (the connector of another release).
    fn updater_of(&self, own: &str) -> Arc<Updater> {
        updater(&self.path, &self.layout, &self.docker, &self.systemd, &self.fetch, &self.key, own)
    }

    /// Release `r`'s side, as its asset root has it.
    fn side(&self, r: &str) -> Side {
        Side::of(&Install::Layout { layout: self.layout.clone(), version: rel(r) }, proto::SUPPORTED)
    }

    /// The worker on 0.2.0 (current, live tags), 0.1.0 retained as previous.
    fn on_020(&self) {
        self.set(|s| (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into())));
    }

    fn state(&self) -> ustate::State {
        ustate::read(&self.layout).unwrap()
    }

    fn set(&self, f: impl FnOnce(&mut ustate::State)) {
        let mut s = self.state();
        f(&mut s);
        ustate::write(&self.layout, &s).unwrap();
    }

    /// A gated in-process daemon on the worker root whose hello names `release`.
    async fn daemon(&self, release: &str) -> Handle {
        spawn_gated_with_release(&self.path, self.layout.state_json(), release).await.unwrap()
    }

    /// The connector, with this updater, beside `daemon`.
    async fn worker(&mut self, daemon: Handle) -> PairedWorker {
        PairedWorker::start_updating(self.root.take().unwrap(), daemon, self.up.clone()).await
    }

    fn runs(&self) -> Vec<String> {
        self.systemd.calls.lock().unwrap().iter().filter(|c| c.starts_with("run dat-worker-update")).cloned().collect()
    }

    /// A launched apply unit stays active.
    fn runs_stay_active(&self) {
        *self.systemd.on_run.lock().unwrap() = Some(Box::new(|sd: &FakeSystemd, unit: &str| {
            sd.active.lock().unwrap().insert(unit.to_string());
        }));
    }

    fn hold(&self, op: &str) -> PathBuf {
        self.path.join(format!("hold-{op}"))
    }

    /// Starts agent job `op` on daemon.sock (an SSH client), which runs until its hold file appears.
    async fn start_held(&self, op: &str) -> crate::worker::testing::Client {
        let mut c = crate::worker::testing::Client::hello(&socket_path(&self.path)).await;
        let mut job = fake_job(&[], 0);
        job.input["hold"] = json!(self.hold(op));
        c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
        assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
        c
    }

    async fn until(&self, what: &str, f: impl Fn(&ustate::State) -> bool) -> ustate::State {
        for _ in 0..500 {
            let s = self.state();
            if f(&s) {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never {what}: {:?}", self.state());
    }
}

/// The hello's refusal, if `e` is one.
fn refusal(e: &anyhow::Error) -> Option<&link::Refuse> {
    e.chain().find_map(|c| c.downcast_ref::<link::Refusal>()).map(|r| &r.0)
}

fn no_welcome(e: &anyhow::Error) -> bool {
    e.downcast_ref::<link::NoWelcome>().is_some()
}

/// Opens as `laptop` until the admission barrier lets it in; meanwhile every answer is `updating` to 0.2.0 or a
/// close without a welcome.
async fn open_when_ready(w: &PairedWorker, laptop: &Keypair) -> LineClient {
    for _ in 0..250 {
        match w.open(laptop, &w.endpoints(true, false)).await {
            Ok(o) => return LineClient::hello(o, "x").await,
            Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0") || no_welcome(&e) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("{e:#}"),
        }
    }
    panic!("never admitted");
}

/// Once the barrier opens, the update to 0.2.0 refuses the laptop: its start while the drain is set, or (with
/// nothing running the attempt moves on to `applying`) its hello (R2d decision 3(1)).
async fn refused_for_the_update(fx: &UpFx, w: &PairedWorker, laptop: &Keypair, id: &str) {
    for _ in 0..250 {
        match w.open(laptop, &w.endpoints(true, false)).await {
            Ok(o) => {
                let mut c = LineClient::hello(o, "x").await;
                return assert!(try_start(&mut c, id).await.contains("updating: 0.2.0"), "the re-sent drain refuses");
            }
            Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra == json!({"to": "0.2.0"}).as_object().unwrap().clone())
                && fx.state().attempt.is_some_and(|a| a.step == Step::Applying) => return,
            Err(e) if refusal(&e).is_some_and(|r| r.kind == "updating" && r.extra["to"] == "0.2.0") || no_welcome(&e) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("{e:#}"),
        }
    }
    panic!("never refused for the update");
}

/// A `start`'s status (an `updating:` refusal is `error: updating: …`).
async fn try_start(c: &mut LineClient, id: &str) -> String {
    c.send(&Msg::Start { id: id.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }).await;
    match c.recv().await {
        Some(Msg::Started { status, .. }) => status,
        other => panic!("{other:?}"),
    }
}

async fn until_done(d: &Handle, op: &str) {
    for _ in 0..500 {
        match d.daemon.ops.status(op).unwrap() {
            Some(Status::Running) => tokio::time::sleep(Duration::from_millis(20)).await,
            other => return assert_eq!(other, Some(Status::Done), "{op}"),
        }
    }
    panic!("{op} never ended");
}
