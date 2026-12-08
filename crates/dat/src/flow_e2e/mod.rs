//! Scripted-agent e2e (roadmap E1): a whole issue run and a whole review run through `App::step`
//! on the local tracker and local VCS, with canned role outputs from
//! `crates/dat/tests/fixtures/scripted/<track>.json`, scripted check answers, no network, no
//! model, no Docker. Each asserts its end state and that no run ever went to ESCALATED.
use super::*;
use crate::worker::testing::FakeExecutor;
use crate::executor::{BoxFut, GitOp, GitOut, LineSink, Reaped};

mod browser;
mod guardrails;
mod lead;
mod review;
mod routes;
mod runs;

/// `FakeExecutor` whose agent jobs answer from the track's fixture; it logs the roles it ran.
/// With `real`, checkouts and git go to that executor (a review pass checks the real head).
struct Scripted { outputs: Value, roles: Mutex<Vec<String>>, real: Option<Arc<dyn Executor>>, fail: Mutex<Option<&'static str>>,
    inputs: Mutex<Vec<(String, Value)>>, egress: Mutex<HashMap<String, Vec<String>>> }

impl Scripted {
    fn new(track: &str, real: Option<Arc<dyn Executor>>) -> Arc<Self> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/scripted/{track}.json"));
        Arc::new(Scripted { outputs: serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap(), roles: Default::default(), real, fail: Default::default(),
            inputs: Default::default(), egress: Default::default() })
    }
    /// `new` with some roles' outputs replaced.
    fn with(track: &str, real: Option<Arc<dyn Executor>>, outputs: Value) -> Arc<Self> {
        let mut s = Arc::try_unwrap(Self::new(track, real)).ok().unwrap();
        for (k, v) in outputs.as_object().unwrap() { s.outputs[k] = v.clone(); }
        Arc::new(s)
    }
    fn files(&self) -> &dyn Executor { self.real.as_deref().unwrap_or(&FakeExecutor) }
}

impl Executor for Scripted {
    fn worker(&self) -> Option<&str> { None }
    fn sync_code<'a>(&'a self, s: &'a SyncSpec) -> BoxFut<'a, ()> { self.files().sync_code(s) }
    fn fetch_commits<'a>(&'a self, s: &'a FetchSpec) -> BoxFut<'a, Option<String>> { self.files().fetch_commits(s) }
    fn prepare_worktree<'a>(&'a self, s: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> { self.files().prepare_worktree(s) }
    fn restart<'a>(&'a self, w: &'a Path, b: &'a str, s: &'a str) -> BoxFut<'a, ()> { self.files().restart(w, b, s) }
    fn forget<'a>(&'a self, k: &'a str) -> BoxFut<'a, ()> { self.files().forget(k) }
    fn agent_job<'a>(&'a self, mut s: JobSpec, o: &'a str, l: LineSink<'a>, k: crate::stack::Sink) -> BoxFut<'a, crate::runner::Outcome> {
        let role = s.agent.role.clone();
        self.roles.lock().unwrap().push(role.clone());
        self.inputs.lock().unwrap().push((role.clone(), s.input.clone()));
        self.egress.lock().unwrap().insert(role.clone(), s.agent.egress.clone());
        if let Some(kind) = *self.fail.lock().unwrap() {
            return Box::pin(async move { Err(connection_failure(kind).await) });
        }
        // A list answers the role's nth job with its nth item (the last one after that).
        let nth = self.roles.lock().unwrap().iter().filter(|r| **r == role).count() - 1;
        s.input["output"] = self.outputs.get(&role).map(|o| o.as_array().map_or(o, |a| &a[nth.min(a.len() - 1)])).cloned()
            .unwrap_or_else(|| json!({"status": "done", "summary": "s", "payload": {"verdict": "approve", "findings": []}}));
        // `_write: {path: text}` in a role's output: the job edits those files in its worktree.
        if let (Some(files), Some(wt)) = (s.input["output"].as_object_mut().and_then(|o| o.remove("_write")), s.worktree.as_ref()) {
            for (path, text) in files.as_object().into_iter().flatten() {
                let p = wt.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, text.as_str().unwrap_or_default()).unwrap();
            }
        }
        // `_lines`: the job's stream; `_out_of_turns`: it stops at its turn limit without an output.
        if let Some(lines) = s.input["output"].as_object_mut().and_then(|o| o.remove("_lines")) { s.input["lines"] = lines; }
        let out_of_turns = s.input["output"].as_object_mut().and_then(|o| o.remove("_out_of_turns")).is_some();
        let job = FakeExecutor.agent_job(s, o, l, k);
        Box::pin(async move {
            let mut out = job.await?;
            if out_of_turns { out.max_turns = true; out.output = None; }
            Ok(out)
        })
    }
    fn resume_job<'a>(&'a self, o: &'a str, j: &'a str, l: LineSink<'a>, k: crate::stack::Sink) -> BoxFut<'a, crate::runner::Outcome> { FakeExecutor.resume_job(o, j, l, k) }
    fn cancel<'a>(&'a self, o: &'a str) -> BoxFut<'a, ()> { FakeExecutor.cancel(o) }
    /// Tests are red right after the test author (new tests before any implementation), green otherwise;
    /// `_red_after_lead` in the outputs keeps every gate after a lead red.
    fn gate<'a>(&'a self, s: &'a GateSpec, g: GateKind, k: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        let red_lead = self.outputs.get("_red_after_lead").is_some() && g != GateKind::Setup;
        let red = self.roles.lock().unwrap().last().is_some_and(|r| (g == GateKind::Tests && (r == "test_author" || r == "test_reviewer"))
            || (red_lead && r == "lead"));
        let inner = FakeExecutor.gate(s, g, k);
        // `_green` in the outputs: "red" fails the Green gate, "error" makes the call itself fail.
        let green = (g == GateKind::Green).then(|| self.outputs["_green"].as_str()).flatten();
        let red = red || green == Some("red");
        Box::pin(async move {
            if green == Some("error") { anyhow::bail!("docker: Cannot connect to the Docker daemon"); }
            let mut r = inner.await?;
            if red { for x in &mut r { x.ok = false; x.output = "1 failing: add is not defined".into(); } }
            Ok(r)
        })
    }
    fn git<'a>(&'a self, w: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        if let Some(kind) = *self.fail.lock().unwrap() {
            return Box::pin(async move { Err(connection_failure(kind).await) });
        }
        self.files().git(w, op)
    }
    fn sweep<'a>(&'a self, k: &'a str, s: crate::stack::Sink) -> BoxFut<'a, ()> { FakeExecutor.sweep(k, s) }
    fn teardown<'a>(&'a self, k: &'a str) -> BoxFut<'a, ()> { FakeExecutor.teardown(k) }
    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> { FakeExecutor.reap(keep) }
}

/// The connection failures of roadmap E2, as the connectors report them.
async fn connection_failure(kind: &str) -> anyhow::Error {
    use reqwest::StatusCode;
    match kind {
        "timeout" => {
            // A listener that accepts and never answers.
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let http = reqwest::Client::builder().timeout(std::time::Duration::from_millis(100)).build().unwrap();
            let e = http.get(format!("http://{}/", l.local_addr().unwrap())).send().await.unwrap_err();
            anyhow::Error::new(e).context("bitbucket request")
        }
        "503" => crate::net::status_error(StatusCode::SERVICE_UNAVAILABLE, "bitbucket 503 Service Unavailable".into()),
        "429" => crate::net::status_error(StatusCode::TOO_MANY_REQUESTS, "bitbucket 429 Too Many Requests".into()),
        "bkt" => crate::net::cli_error("bkt api /2.0/x: Error".into(), "Error: Get \"https://api.bitbucket.org/2.0/x\": dial tcp: lookup api.bitbucket.org: no such host"),
        "401" => crate::net::status_error(StatusCode::UNAUTHORIZED, "bitbucket 401 Unauthorized".into()),
        k => panic!("{k}"),
    }
}

/// A laptop root with repo `calc` (local VCS, a real source repo) and the repo's own agents.
fn root() -> (tempfile::TempDir, App, Arc<Scripted>, PathBuf) {
    root_with("")
}

/// `root` with `extra` YAML lines (indented two spaces) on calc's repo entry.
fn root_with(extra: &str) -> (tempfile::TempDir, App, Arc<Scripted>, PathBuf) {
    root_profile("{}\n", extra)
}

/// `root_with` and the profile's own YAML.
fn root_profile(profile_yaml: &str, extra: &str) -> (tempfile::TempDir, App, Arc<Scripted>, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 2);
    profile::test_bundle(tmp.path(), profile_yaml, &format!("calc:\n  vcs: local\n  source: '{}'\n  base: master\n{extra}", src.display()));
    let mut app = super::tests::test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(),
        db::open(&tmp.path().join("data/state.db")).unwrap());
    app.agents = crate::config::load_agents(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))).unwrap();
    app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true, codex: false }];
    std::fs::write(tmp.path().join(".env"), "CLAUDE_TOKEN_C1=tok-test\n").unwrap();
    // The workflow packages, prompts and schemas are this checkout's.
    let top = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."));
    for d in ["packages", "prompts", "schemas", "skills"] {
        std::os::unix::fs::symlink(top.join(d), tmp.path().join(d)).unwrap();
    }
    std::os::unix::fs::symlink(top.join("profiles/default/templates"), tmp.path().join("profiles/default/templates")).unwrap();
    (tmp, app, Scripted::new("issue", None), src)
}

/// Steps `key` until it reaches `end` (answering each check card with `answer(state)`), at most
/// `max` steps; returns the states it passed through.
async fn run_until(app: &App, key: &str, end: IssueState, max: usize, answer: impl Fn(IssueState) -> Option<&'static str>) -> Vec<IssueState> {
    let mut seen = vec![];
    for _ in 0..max {
        // Time passes between steps: every poll timer is due.
        let mut ctx = app.load(key).unwrap().2;
        ctx.next_check = 0;
        app.save_ctx(key, &ctx).unwrap();
        app.step(key).await.unwrap();
        let (state, _, ctx) = app.load(key).unwrap();
        if seen.last() != Some(&state) { seen.push(state); }
        assert_ne!(state, IssueState::Escalated, "escalated: {:?}; path {seen:?}", ctx.note);
        if state == end { return seen; }
        if let (Some(card), Some(a)) = (ctx.inbox.as_ref(), answer(state)) {
            app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1 AND state='open'", params![card, a])?; Ok(()) }).unwrap();
        }
    }
    panic!("never reached {end:?}; path {seen:?}, last note {:?}", app.load(key).unwrap().2.note);
}

fn escalations(app: &App) -> i64 {
    app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='state' AND json_extract(json, '$.to')='ESCALATED'", [], |r| r.get(0))?)).unwrap()
}
