//! Scripted-agent e2e (roadmap E1): a whole issue run and a whole review run through `App::step`
//! on the local tracker and local VCS, with canned role outputs from
//! `crates/dat/tests/fixtures/scripted/<track>.json`, scripted check answers, no network, no
//! model, no Docker. Each asserts its end state and that no run ever went to ESCALATED.
use super::*;
use crate::worker::testing::FakeExecutor;
use crate::executor::{BoxFut, GitOp, GitOut, LineSink, Reaped};

/// `FakeExecutor` whose agent jobs answer from the track's fixture; it logs the roles it ran.
/// With `real`, checkouts and git go to that executor (a review pass checks the real head).
struct Scripted { outputs: Value, roles: Mutex<Vec<String>>, real: Option<Arc<dyn Executor>> }

impl Scripted {
    fn new(track: &str, real: Option<Arc<dyn Executor>>) -> Arc<Self> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/scripted/{track}.json"));
        Arc::new(Scripted { outputs: serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap(), roles: Default::default(), real })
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
        s.input["output"] = self.outputs.get(&role).cloned()
            .unwrap_or_else(|| json!({"status": "done", "summary": "s", "payload": {"verdict": "approve", "findings": []}}));
        FakeExecutor.agent_job(s, o, l, k)
    }
    fn resume_job<'a>(&'a self, o: &'a str, j: &'a str, l: LineSink<'a>, k: crate::stack::Sink) -> BoxFut<'a, crate::runner::Outcome> { FakeExecutor.resume_job(o, j, l, k) }
    fn cancel<'a>(&'a self, o: &'a str) -> BoxFut<'a, ()> { FakeExecutor.cancel(o) }
    /// Tests are red right after the test author (new tests before any implementation), green otherwise.
    fn gate<'a>(&'a self, s: &'a GateSpec, g: GateKind, k: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        let red = g == GateKind::Tests && self.roles.lock().unwrap().last().is_some_and(|r| r == "test_author" || r == "test_reviewer");
        let inner = FakeExecutor.gate(s, g, k);
        Box::pin(async move {
            let mut r = inner.await?;
            if red { for x in &mut r { x.ok = false; x.output = "1 failing: add is not defined".into(); } }
            Ok(r)
        })
    }
    fn git<'a>(&'a self, w: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> { self.files().git(w, op) }
    fn sweep<'a>(&'a self, k: &'a str, s: crate::stack::Sink) -> BoxFut<'a, ()> { FakeExecutor.sweep(k, s) }
    fn teardown<'a>(&'a self, k: &'a str) -> BoxFut<'a, ()> { FakeExecutor.teardown(k) }
    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> { FakeExecutor.reap(keep) }
}

/// A laptop root with repo `calc` (local VCS, a real source repo) and the repo's own agents.
fn root() -> (tempfile::TempDir, App, Arc<Scripted>, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 2);
    profile::test_bundle(tmp.path(), "{}\n", &format!("calc: {{vcs: local, source: '{}', base: master}}\n", src.display()));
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

#[tokio::test]
async fn scripted_issue_run_reaches_done() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "CALC-1", "summary": "Add add(a, b)", "description": "Add a function add(a, b) to src/add.js."})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("CALC-1".to_string()) }).unwrap();
    let path = run_until(&app, "CALC-1", IssueState::PrMonitor, 60, |s| match s {
        IssueState::PlanReview | IssueState::LocalReview | IssueState::PrReady => Some("approve"),
        _ => None,
    }).await;
    // The forge merges the PR.
    let pr = std::fs::read_dir(tmp.path().join("data/local/prs/calc")).unwrap().map(|e| e.unwrap().path())
        .find(|p| p.file_stem().is_some_and(|s| s.to_string_lossy().parse::<u64>().is_ok()) && p.extension().is_some_and(|e| e == "json"))
        .expect("the run opened a PR");
    let mut rec: Value = serde_json::from_str(&std::fs::read_to_string(&pr).unwrap()).unwrap();
    rec["state"] = json!("MERGED");
    std::fs::write(&pr, rec.to_string()).unwrap();
    let tail = run_until(&app, "CALC-1", IssueState::Done, 5, |_| None).await;
    assert_eq!(escalations(&app), 0, "path {path:?} {tail:?}");
    let roles = exec.roles.lock().unwrap().clone();
    for r in ["refiner", "manager", "pr_writer"] { assert!(roles.iter().any(|x| x == r), "{r} never ran: {roles:?}"); }
}

#[tokio::test]
async fn scripted_review_run_reaches_review_watch() {
    let (tmp, mut app, _, src) = root();
    let exec = Scripted::new("review", Some(Arc::new(LocalExecutor::new(tmp.path(), app.profile.boxes.clone()))));
    app.local = Some(exec.clone());
    let g = |a: &[&str]| crate::worker::testing::git(&src, a);
    g(&["checkout", "-qb", "feature"]);
    std::fs::write(src.join("f"), "pr change\n").unwrap();
    g(&["add", "f"]);
    g(&["commit", "-qm", "pr"]);
    g(&["checkout", "-q", "master"]);
    let prs = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&prs).unwrap();
    std::fs::write(prs.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "t", "body": "b",
        "branch": "feature", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}).to_string()).unwrap();
    let repo = app.profile.repos["calc"].clone();
    let info = Vcs::for_repo(&app.root, &repo).unwrap().pr_info(&repo, "calc", 1).await.unwrap();
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    let path = run_until(&app, &key, IssueState::ReviewWatch, 30, |s| (s == IssueState::MyReview).then_some("post")).await;
    assert_eq!(escalations(&app), 0, "path {path:?}");
    assert!(!exec.roles.lock().unwrap().is_empty(), "no reviewer ran");
}
