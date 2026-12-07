//! Scripted-agent e2e (roadmap E1): a whole issue run and a whole review run through `App::step`
//! on the local tracker and local VCS, with canned role outputs from
//! `crates/dat/tests/fixtures/scripted/<track>.json`, scripted check answers, no network, no
//! model, no Docker. Each asserts its end state and that no run ever went to ESCALATED.
use super::*;
use crate::worker::testing::FakeExecutor;
use crate::executor::{BoxFut, GitOp, GitOut, LineSink, Reaped};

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
    // ADR 0032's escape events: a push, then the merge with its head.
    let kinds: Vec<String> = app.db(|c| {
        let mut q = c.prepare("SELECT kind FROM events WHERE kind IN ('pushed', 'merged') ORDER BY seq")?;
        let v = q.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }).unwrap();
    assert_eq!(kinds, ["pushed", "merged"]);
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

/// ADR 0037: a repo with checks runs them once in `ReviewContext`; every reviewer reads them.
#[tokio::test]
async fn a_review_runs_the_repos_checks_once_and_reviewers_read_them() {
    for (extra, want) in [("  commands: {test: 'npm test'}\n", true), ("", false)] {
        let (tmp, mut app, _, src) = root_with(extra);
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
        run_until(&app, &key, IssueState::MyReview, 30, |_| None).await;
        let inputs = exec.inputs.lock().unwrap().clone();
        let reviewers: Vec<_> = inputs.iter().filter(|(r, _)| r == "code_reviewer" || r == "gap_hunter" || r == "verifier").collect();
        assert!(!reviewers.is_empty(), "no reviewer ran");
        for (role, input) in reviewers {
            let checks = input["checks"].as_array().cloned().unwrap_or_default();
            if want {
                assert_eq!(checks, [json!({"name": "green", "ok": true, "tail": src.display().to_string()})], "{role}");
            } else {
                assert!(checks.is_empty(), "{role}: {checks:?}");
            }
        }
        assert_eq!(app.load(&key).unwrap().2.review.unwrap().checks.is_empty(), !want);
    }
}

/// ADR 0037 decision 3: a red check is a result and the review goes on; a failing gate call is
/// not, and `ReviewContext` doesn't activate the pass.
#[tokio::test]
async fn a_red_check_is_a_result_and_a_gate_error_is_not() {
    for mode in ["red", "error"] {
        let (tmp, mut app, _, src) = root_with("  commands: {test: 'npm test'}\n");
        let exec = Scripted::with("review", Some(Arc::new(LocalExecutor::new(tmp.path(), app.profile.boxes.clone()))), json!({"_green": mode}));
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
        if mode == "red" {
            run_until(&app, &key, IssueState::MyReview, 30, |_| None).await;
            let checks = app.load(&key).unwrap().2.review.unwrap().checks;
            assert_eq!(checks[0]["ok"], json!(false), "{checks:?}");
            assert_eq!(escalations(&app), 0);
        } else {
            for _ in 0..3 { let _ = app.step(&key).await; }
            let (state, _, ctx) = app.load(&key).unwrap();
            assert!(matches!(state, IssueState::ReviewContext | IssueState::Escalated), "{state:?}");
            assert!(ctx.review.unwrap().checks.is_empty(), "the pass wasn't activated");
            assert!(exec.roles.lock().unwrap().is_empty(), "no reviewer ran");
        }
    }
}

#[tokio::test]
async fn lost_connections_retry_and_a_refused_login_escalates_at_once() {
    for kind in ["timeout", "503", "429", "bkt", "401"] {
        let (tmp, mut app, exec, _src) = root();
        app.local = Some(exec.clone());
        let issue: Issue = serde_json::from_value(json!({"key": "NET-1", "summary": "s"})).unwrap();
        let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
        start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
            |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("NET-1".to_string()) }).unwrap();
        app.step("NET-1").await.unwrap(); // DETECTED -> TRIAGE
        *exec.fail.lock().unwrap() = Some(kind);
        app.step("NET-1").await.unwrap(); // the refiner's job fails
        let (state, _, ctx) = app.load("NET-1").unwrap();
        if kind == "401" {
            assert_eq!(state, IssueState::Escalated, "{kind}");
            assert!(ctx.note.as_deref().unwrap_or_default().contains("log in again"), "{kind}: {:?}", ctx.note);
        } else {
            assert_eq!(state, IssueState::Triage, "{kind}: {:?}", ctx.note);
            assert!(ctx.note.as_deref().unwrap_or_default().starts_with("connection lost, retrying"), "{kind}: {:?}", ctx.note);
            // Back online: the run carries on.
            *exec.fail.lock().unwrap() = None;
            app.step("NET-1").await.unwrap();
            assert_eq!(app.load("NET-1").unwrap().0, IssueState::Planning, "{kind}");
        }
    }
}

#[test]
fn a_run_that_only_waits_keeps_waiting_on_a_lost_connection() {
    use crate::workflow::waits_only;
    assert!(waits_only(IssueState::PlanReview) && waits_only(IssueState::CiWait) && waits_only(IssueState::Escalated));
    assert!(!waits_only(IssueState::MyReview) && !waits_only(IssueState::Chunks), "posting and worker states escalate after the retry window");
}

#[tokio::test]
async fn preflight_names_the_fix_and_runs_no_job() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec.clone());
    let mut ctx = Ctx { repo: Some("nope".into()), ..Default::default() };
    let e = app.preflight("PF-1", &ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("preflight: repo: nope is not in profiles/t/repos.yaml"), "{e}");
    ctx.repo = Some("calc".into());
    ctx.package = Some(crate::packages::Selection { id: "gone".into(), version: 1, subagents: false, claude: true, codex: false });
    let e = app.preflight("PF-1", &ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("preflight: package:") && e.contains("packages/gone/package.yaml"), "{e}");
    ctx.package = None;
    // calc has no `test` command: allowed, with a line in the run log.
    app.preflight("PF-1", &ctx).await.unwrap();
    let logged: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='preflight'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(logged, 1);
    // A source that doesn't resolve.
    app.profile.repos.get_mut("calc").unwrap().source = Some(tmp.path().join("missing").display().to_string());
    let e = app.preflight("PF-1", &ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("preflight: checkout: calc:"), "{e}");
    assert!(exec.roles.lock().unwrap().is_empty(), "no job ran");

    // Through the run: a package that stopped loading escalates before any job (handle's own
    // check; preflight's covers an answer resuming an escalated run, where handle doesn't check).
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "PF-2", "summary": "s"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 99, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("PF-2".to_string()) }).unwrap();
    app.step("PF-2").await.unwrap();
    let (state, _, ctx) = app.load("PF-2").unwrap();
    assert_eq!(state, IssueState::Escalated);
    assert!(ctx.note.as_deref().unwrap_or_default().contains("version changed"), "{:?}", ctx.note);
    assert!(exec.roles.lock().unwrap().is_empty(), "no job ran");
}

#[tokio::test]
async fn a_retry_into_a_broken_package_escalates_with_preflight_not_a_job() {
    let (_tmp, mut app, exec, _src) = root();
    app.local = Some(exec.clone());
    let mut ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    ctx.package = Some(crate::packages::Selection { id: "team".into(), version: 99, subagents: false, claude: true, codex: false });
    app.db(|c| { c.execute("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('PF-3', 'DETECTED', 0, 0)", [])?; Ok(()) }).unwrap();
    ctx.main.worktree = Some("/fake/worktrees/PF-3".into());
    ctx.inbox = Some(app.inbox_add("PF-3", "escalation", "PF-3: needs you", json!({})).unwrap());
    app.save_unchecked("PF-3", IssueState::Chunks, IssueState::Escalated, Some(IssueState::Chunks), &ctx).unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='retry' WHERE id=?1", [ctx.inbox.as_ref().unwrap()])?; Ok(()) }).unwrap();
    app.step("PF-3").await.unwrap();
    let (state, prev, ctx) = app.load("PF-3").unwrap();
    assert_eq!(state, IssueState::Escalated);
    assert_eq!(prev, Some(IssueState::Chunks), "a later retry still resumes the work");
    assert!(ctx.note.as_deref().unwrap_or_default().starts_with("preflight: package:"), "{:?}", ctx.note);
    assert!(ctx.inbox.is_some(), "a new card");
    assert!(exec.roles.lock().unwrap().is_empty());
}

#[test]
fn preflight_names_a_missing_local_image_and_its_build() {
    assert_eq!(missing_image(&[("dat/proxy".into(), true)]), None);
    let why = missing_image(&[("dat/proxy".into(), true), ("dat/agent-base".into(), false)]).unwrap();
    assert_eq!(why, "preflight: image: dat/agent-base is missing on this machine; run `scripts/update.sh` \
        (or `docker build -t dat/agent-base images/agent-base`), then `retry`");
}

#[tokio::test]
async fn past_the_retry_window_a_waiting_run_keeps_waiting_and_a_working_run_escalates() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec.clone());
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    for key in ["OUT-1", "OUT-2"] {
        let issue: Issue = serde_json::from_value(json!({"key": key, "summary": "Add add(a, b)"})).unwrap();
        start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
            |c| { enqueue_with_package(c, &issue, "manual", Some(selection.clone()), None, &HostChoice::Default, None)?; Ok(key.to_string()) }).unwrap();
    }
    let outage = |key: &str| {
        let mut ctx = app.load(key).unwrap().2;
        ctx.offline_since = Some(db::now() - 2 * crate::workflow::OFFLINE_RETRY_SECS);
        app.save_ctx(key, &ctx).unwrap();
    };
    // OUT-1 waits for CI; its check of the branch head fails on a lost connection for an hour.
    run_until(&app, "OUT-1", IssueState::CiWait, 60, |s| matches!(s, IssueState::PlanReview | IssueState::LocalReview).then_some("approve")).await;
    let mut ctx = app.load("OUT-1").unwrap().2;
    ctx.main.pushed_sha = None;
    ctx.next_check = 0;
    app.save_ctx("OUT-1", &ctx).unwrap();
    outage("OUT-1");
    *exec.fail.lock().unwrap() = Some("503");
    app.step("OUT-1").await.unwrap();
    let (state, _, ctx) = app.load("OUT-1").unwrap();
    assert_eq!(state, IssueState::CiWait, "{:?}", ctx.note);
    assert!(ctx.note.as_deref().unwrap_or_default().starts_with("connection lost, retrying"), "{:?}", ctx.note);
    // OUT-2 is in TRIAGE, which runs a job: past the window it escalates.
    *exec.fail.lock().unwrap() = None;
    app.step("OUT-2").await.unwrap();
    outage("OUT-2");
    *exec.fail.lock().unwrap() = Some("503");
    app.step("OUT-2").await.unwrap();
    assert_eq!(app.load("OUT-2").unwrap().0, IssueState::Escalated);
}

#[test]
fn an_illegal_transition_in_a_release_run_escalates_with_a_card_and_retry_resumes_its_state() {
    let (_tmp, app, _exec, _src) = root();
    app.db(|c| { c.execute("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('IL-1', 'TRIAGE', 0, 0)", [])?; Ok(()) }).unwrap();
    let ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    app.escalate_illegal("IL-1", IssueState::Triage, IssueState::PrDraft, Some(IssueState::Detected), &ctx).unwrap();
    let (state, prev, ctx) = app.load("IL-1").unwrap();
    assert_eq!((state, prev), (IssueState::Escalated, Some(IssueState::Triage)));
    assert!(ctx.note.unwrap().starts_with("illegal transition Triage -> PrDraft"));
    assert!(ctx.inbox.is_some());
    let n: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='illegal_transition'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 1);
}

/// A browser-check config on calc: the CI bot's links on showcase.test, a skill on master.
const UAT: &str = "  uat:\n    testing_url: {pr_comment: {marker: 'Links for testing:', url_regex: 'https://\\S+', author: ci-bot}}\n    \
    hosts: [showcase.test]\n    skill: check\n    debug_check: 'window.debugOn === true'\n    block_hosts: [data.test]\n    \
    allow_hosts: [ads.test]\n    tracks: [issue, review]\n";

fn add_skill(src: &Path) {
    let g = |a: &[&str]| crate::worker::testing::git(src, a);
    std::fs::create_dir_all(src.join(".claude/skills/check")).unwrap();
    std::fs::write(src.join(".claude/skills/check/SKILL.md"), "Open each page; the ad slot must be filled.\n").unwrap();
    g(&["add", "."]);
    g(&["commit", "-qm", "browser skill"]);
}

fn ci_bot_links(root: &Path, pr: u64) {
    let dir = root.join("data/local/prs/calc");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{pr}.comments.yaml")), "- {id: b1, by_me: false, author: ci-bot, created: '', \
        body: 'Links for testing: https://showcase.test/p1 https://elsewhere.test/p2'}\n").unwrap();
}

/// The uat job's input as the scripted executor saw it.
fn uat_input(exec: &Scripted) -> Value {
    exec.inputs.lock().unwrap().iter().rev().find(|(r, _)| r == "uat").map(|(_, i)| i.clone()).expect("uat ran")
}

#[tokio::test]
async fn the_issue_track_checks_the_ci_bots_pages_in_the_browser_after_ci() {
    let (tmp, mut app, exec, src) = root_with(UAT);
    add_skill(&src);
    ci_bot_links(tmp.path(), 1);
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "U-1", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("U-1".to_string()) }).unwrap();
    let path = run_until(&app, "U-1", IssueState::PrMonitor, 60, |s| match s {
        IssueState::PlanReview | IssueState::LocalReview | IssueState::PrReady => Some("approve"),
        _ => None,
    }).await;
    assert!(path.contains(&IssueState::Uat), "{path:?}");
    let input = uat_input(&exec);
    assert_eq!(input["pages"], json!(["https://showcase.test/p1"]), "only the CI bot's links on uat.hosts");
    assert_eq!(input["skill"], "Open each page; the ad slot must be filled.");
    assert_eq!(input["browser"]["debug_check"], "window.debugOn === true");
    assert_eq!(input["browser"]["pages"], input["pages"]);
    assert_eq!(input["browser"]["hosts"], json!(["ads.test", "showcase.test"]));
    assert!(input.get("_egress").is_none(), "consumed by code");
    assert_eq!(exec.egress.lock().unwrap().get("uat").cloned().unwrap(), ["api.anthropic.com", "ads.test", "showcase.test"]);
}

#[tokio::test]
async fn the_review_track_runs_the_browser_check_once_ci_is_green() {
    let (tmp, mut app, _, src) = root_with(UAT);
    add_skill(&src);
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
    ci_bot_links(tmp.path(), 1);
    let repo = app.profile.repos["calc"].clone();
    let info = Vcs::for_repo(&app.root, &repo).unwrap().pr_info(&repo, "calc", 1).await.unwrap();
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    run_until(&app, &key, IssueState::MyReview, 30, |_| None).await;
    assert_eq!(uat_input(&exec)["pages"], json!(["https://showcase.test/p1"]));
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert_eq!(r.uat["done"], true);
    // The scripted check found the slot empty on the one page that ran in debug mode: a candidate, verified.
    assert!(r.findings.iter().chain(&r.rejected).any(|f| f["source"] == "uat"), "{:?}", r.findings);
}

#[tokio::test]
async fn a_major_browser_finding_sends_the_issue_run_back_to_planning() {
    let (tmp, mut app, _, src) = root_with(UAT);
    add_skill(&src);
    ci_bot_links(tmp.path(), 1);
    let exec = Scripted::with("issue", None, json!({"uat": {"status": "done", "summary": "s",
        "_checks": [{"page": "https://showcase.test/p1", "url": "https://showcase.test/p1", "debug_ok": true}], "payload": {
        "pages": [{"url": "https://showcase.test/p1", "ran": true}],
        "findings": [{"url": "https://showcase.test/p1", "check": "slot filled", "expected": "an ad", "observed": "empty", "severity": "major"}]}}}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "U-2", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("U-2".to_string()) }).unwrap();
    run_until(&app, "U-2", IssueState::Uat, 60, |s| matches!(s, IssueState::PlanReview | IssueState::LocalReview).then_some("approve")).await;
    let mut ctx = app.load("U-2").unwrap().2;
    ctx.next_check = 0;
    app.save_ctx("U-2", &ctx).unwrap();
    app.step("U-2").await.unwrap();
    let (state, _, ctx) = app.load("U-2").unwrap();
    assert_eq!(state, IssueState::Planning);
    assert!(ctx.feedback.last().unwrap().contains("slot filled: expected an ad, observed empty"), "{:?}", ctx.feedback);
}

/// ADR 0030 local mode: after green gates the browser gets the build gate's output at `serve_at`
/// and the ticket's Sample URLs on `page_hosts`; an unchanged build isn't checked twice; a major
/// finding plans again.
#[tokio::test]
async fn the_local_browser_check_serves_the_build_on_the_tickets_sample_urls() {
    let local = format!("{UAT}    local: {{serve_at: 'https://uat-local.invalid/', page_hosts: [showcase.test], output: dist}}\n");
    let (tmp, mut app, exec, src) = root_with(&local);
    add_skill(&src);
    app.local = Some(exec.clone());
    app.db(|c| { c.execute("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('L-1', 'UAT_LOCAL', 0, 0)", [])?; Ok(()) }).unwrap();
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(wt.join("dist")).unwrap();
    std::fs::write(wt.join("dist/app.js"), "v1").unwrap();
    let issue: Issue = serde_json::from_value(json!({"key": "L-1", "summary": "s", "description":
        "Fix the slot.\n\n## Sample URLs\n- https://showcase.test/p1?x\n- https://elsewhere.test/p2\n\n## Notes\nhttps://showcase.test/not-a-sample"})).unwrap();
    let mut ctx = Ctx { repo: Some("calc".into()), issue: Some(issue), ..Default::default() };
    ctx.main.worktree = Some(wt.clone());
    assert_eq!(app.after_gates(&ctx).unwrap(), IssueState::UatLocal);

    assert_eq!(app.uat_local("L-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    let input = uat_input(&exec);
    assert_eq!(input["pages"], json!(["https://showcase.test/p1?x"]), "Sample URLs on page_hosts only");
    assert_eq!((input["browser"]["built"].as_str(), input["browser"]["serve_at"].as_str()), (Some("dist"), Some("https://uat-local.invalid/")));
    let first = ctx.uat_local.clone().unwrap();
    assert!(first["hash"].is_string() && first["not_run"].is_null(), "{first}");

    let jobs = exec.inputs.lock().unwrap().len();
    assert_eq!(app.uat_local("L-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    assert_eq!(exec.inputs.lock().unwrap().len(), jobs, "the same build is not checked again");

    std::fs::write(wt.join("dist/app.js"), "v2").unwrap();
    app.local = Some(Scripted::with("issue", None, json!({"uat": {"status": "done", "summary": "s",
        "_checks": [{"page": "https://showcase.test/p1?x", "url": "https://showcase.test/p1?x", "debug_ok": true}], "payload": {
        "pages": [{"url": "https://showcase.test/p1?x", "ran": true}],
        "findings": [{"url": "https://showcase.test/p1?x", "check": "slot filled", "expected": "an ad", "observed": "empty", "severity": "major"}]}}})));
    assert_eq!(app.uat_local("L-1", &mut ctx).await.unwrap(), IssueState::Planning, "a changed build is checked again");
    assert!(ctx.feedback.last().unwrap().contains("local build found"), "{:?}", ctx.feedback);

    std::fs::remove_dir_all(wt.join("dist")).unwrap();
    ctx.uat_local = None;
    assert_eq!(app.uat_local("L-1", &mut ctx).await.unwrap(), IssueState::CodeReview, "no build output: not run");
}

/// ADR 0031: a candidate the verifier names a duplicate of an earlier posted comment (`p…`) is
/// rejected with that reason, and the earlier comment counts as still open.
#[tokio::test]
async fn a_candidate_the_verifier_names_a_duplicate_of_an_earlier_comment_is_rejected() {
    let (tmp, mut app, _, _src) = root();
    let exec = Scripted::with("review", None, json!({"verifier": {"status": "done", "summary": "s", "payload": {
        "real": true, "relevant": true, "severity": "major", "reason": "same point", "duplicate_of": "p1", "comment": "c"}}}));
    app.local = Some(exec.clone());
    let prs = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&prs).unwrap();
    std::fs::write(prs.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "t", "body": "b",
        "branch": "feature", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}).to_string()).unwrap();
    app.db(|c| { c.execute("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('R-1', 'REVIEW_LOOP', 0, 0)", [])?; Ok(()) }).unwrap();
    let posted = vec![json!({"file": "a.rs", "line": 10, "text": "x can overflow", "vcs_id": "41", "thread_id": "41"})];
    let mut review = crate::review::Review { previous: crate::review::carry_previous(&[], &Default::default(), posted), ..Default::default() };
    review.info.id = 1;
    review.candidates = vec![json!({"claim": "the sum wraps on large inputs", "file": "a.rs", "line": 11, "severity": "major", "source": "lead"})];
    let mut ctx = Ctx { repo: Some("calc".into()), review: Some(review), ..Default::default() };
    assert!(!app.verify_round("R-1", &mut ctx, "").await.unwrap());
    let r = ctx.review.unwrap();
    assert!(r.findings.is_empty(), "{:?}", r.findings);
    assert_eq!(r.rejected[0]["reason"], "already posted as p1, still open");
    assert_eq!(r.previous_status["p1"]["status"], "open");
    let input = exec.inputs.lock().unwrap().iter().find(|(role, _)| role == "verifier").unwrap().1.clone();
    assert!(input["known"].as_array().unwrap().iter().any(|k| k.to_string().contains("p1")), "the verifier sees p1: {input}");
}

/// ADR 0018: an approval in LOCAL_REVIEW that didn't open every must-read hunk doesn't count, from
/// the review tab or from the card; one that did goes on to the PR. Entering LOCAL_REVIEW tiers the
/// branch from the worktree.
#[tokio::test]
async fn a_local_approval_without_the_must_read_hunks_is_refused() {
    let (tmp, app, _exec, src) = root();
    let wt = tmp.path().join("wt");
    crate::worker::testing::git(tmp.path(), &["clone", "-q", src.to_str().unwrap(), wt.to_str().unwrap()]);
    let g = |a: &[&str]| crate::worker::testing::git(&wt, a);
    let base = String::from_utf8(std::process::Command::new("git").args(["rev-parse", "HEAD"]).current_dir(&wt).output().unwrap().stdout).unwrap();
    std::fs::write(wt.join("package.json"), "{\"scripts\":{\"test\":\"x\"}}\n").unwrap();
    std::fs::write(wt.join("calc.js"), "export const add = (a, b) => a + b;\n").unwrap();
    g(&["add", "."]);
    g(&["-c", "user.name=t", "-c", "user.email=t@example.test", "commit", "-qm", "change"]);
    let mut ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    ctx.main.worktree = Some(wt.clone());
    ctx.main.base_sha = Some(base.trim().to_string());
    app.db(|c| { c.execute("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('LR-1', 'CODE_REVIEW', 0, 0)", [])?; Ok(()) }).unwrap();
    assert_eq!(app.before_pr("LR-1", &mut ctx).unwrap(), IssueState::LocalReview);
    let must: Vec<String> = ctx.tiers.iter().filter(|h| h.tier == crate::tiers::Tier::MustRead).map(|h| h.id.clone()).collect();
    assert_eq!(must, ["package.json:1"], "{:?}", ctx.tiers);
    app.save_unchecked("LR-1", IssueState::CodeReview, IssueState::LocalReview, None, &ctx).unwrap();

    let review = |opened: Value| app.db(|c| { c.execute("INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at, answered_at, answer_json)
        VALUES (?1, 'LR-1', 'review', 't', '{}', 'answered', 1, 1, ?2)", params![format!("r{}", opened.to_string().len()),
        json!({"verdict": "approve", "comments": [], "opened": opened}).to_string()])?; Ok(()) }).unwrap();
    review(json!([]));
    app.step("LR-1").await.unwrap();
    let (state, _, after) = app.load("LR-1").unwrap();
    assert_eq!(state, IssueState::LocalReview);
    assert!(after.note.as_deref().unwrap_or_default().contains("must-read hunk(s) not opened: package.json:1"), "{:?}", after.note);

    // The card's plain `approve` opens nothing: refused too, and a new card says why.
    let card = after.inbox.clone().unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='approve' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
    app.step("LR-1").await.unwrap();
    let (state, _, after) = app.load("LR-1").unwrap();
    assert_eq!(state, IssueState::LocalReview);
    assert!(after.note.as_deref().unwrap_or_default().contains("Code review tab"), "{:?}", after.note);

    review(json!(["package.json:1"]));
    app.step("LR-1").await.unwrap();
    assert_eq!(app.load("LR-1").unwrap().0, IssueState::PrDraft);
    let n: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='local_review_answered'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 1, "review time recorded once");
}

/// ADR 0018 trace: in a two-chunk run each chunk's criteria lead to the tests its test author
/// wrote and the code its implementer committed; the second chunk has no tests, so its criterion is
/// a gap and its hunk is must-read as "not explained by any test".
#[tokio::test]
async fn the_trace_links_criteria_to_tests_and_hunks_and_flags_untested_code() {
    let (tmp, mut app, _, _src) = root();
    let real: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), app.profile.boxes.clone()));
    let exec = Scripted::with("issue", Some(real), json!({
        "manager": {"status": "done", "summary": "plan", "payload": {"approach": "two chunks", "size": "small", "chunks": [
            {"id": "1", "title": "add", "spec": "implement add", "acceptance": ["add works"], "files": ["calc.js"], "tests": true},
            {"id": "2", "title": "sub", "spec": "implement sub", "acceptance": ["sub works"], "files": ["sub.js"], "tests": false}]}},
        "test_author": {"status": "done", "summary": "s", "payload": {"responses": []}, "_write": {"test/add.test.js": "expect(add(1, 2)).toBe(3)\n"}},
        "implementer": [
            {"status": "done", "summary": "s", "payload": {}, "_write": {"calc.js": "export const add = (a, b) => a + b;\n"}},
            {"status": "done", "summary": "s", "payload": {}, "_write": {"sub.js": "export const sub = (a, b) => a - b;\n"}}]}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "TR-1", "summary": "Add add and sub"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("TR-1".to_string()) }).unwrap();
    run_until(&app, "TR-1", IssueState::LocalReview, 80, |s| matches!(s, IssueState::PlanReview).then_some("approve")).await;
    let ctx = app.load("TR-1").unwrap().2;
    let t = ctx.trace.clone().unwrap_or_else(|| panic!("no trace: {:?}", ctx.tiers_missing));
    let line = |c: &crate::trace::TraceChunk| (c.chunk.clone(), c.criteria.clone(), c.tests.clone(), c.hunks.clone());
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(t.chunks.iter().map(line).collect::<Vec<_>>(), [
        ("1".to_string(), s(&["add works"]), s(&["test/add.test.js:1"]), s(&["calc.js:1"])),
        ("2".to_string(), s(&["sub works"]), vec![], s(&["sub.js:1"]))]);
    assert_eq!(t.untraced, ["sub.js:1"]);
    let tier = |id: &str| ctx.tiers.iter().find(|h| h.id == id).unwrap_or_else(|| panic!("{id}: {:?}", ctx.tiers)).clone();
    assert_eq!(tier("sub.js:1").tier, crate::tiers::Tier::MustRead);
    assert_eq!(tier("sub.js:1").reasons, ["not explained by any test"]);
    assert_eq!(tier("calc.js:1").tier, crate::tiers::Tier::Skim, "{:?}", tier("calc.js:1"));
}

/// ADR 0035: CODE_REVIEW runs the structure_reviewer once per head; its findings are verified,
/// a shape reaching outside the diff is a nit, a finding without a shape is dropped, and at most
/// 3 are kept, the ones that delete the most first.
#[tokio::test]
async fn the_structure_reviewer_keeps_three_shapes_at_most_and_outside_ones_as_nits() {
    let (tmp, mut app, _, _src) = root();
    let f = |id: &str, lines: u64, outside: bool, shape: &str| json!({"id": id, "severity": "major", "file": "calc.js", "line": 1,
        "claim": format!("claim {id}"), "shape": shape, "deletes": "a branch", "deleted_lines": lines, "outside_diff": outside, "sub_key": "special-case-branch"});
    let exec = Scripted::with("issue", None, json!({
        "structure_reviewer": {"status": "done", "summary": "s", "payload": {"findings": [
            f("a", 50, false, "one loop"), f("b", 30, false, "inline it"), f("c", 20, false, "drop the flag"),
            f("d", 10, false, "merge"), f("e", 40, true, "move to lib"), f("x", 99, false, "")]}},
        "verifier": {"status": "done", "summary": "s", "payload": {"real": true, "relevant": true, "severity": "major",
            "reason": "checked", "duplicate_of": null, "comment": "simpler", "file": "", "line": null}}}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "S-1", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("S-1".to_string()) }).unwrap();
    run_until(&app, "S-1", IssueState::LocalReview, 80, |s| matches!(s, IssueState::PlanReview).then_some("approve")).await;
    let sr = app.load("S-1").unwrap().2.self_review.unwrap();
    let kept: Vec<(&str, &str)> = sr.findings.iter().filter(|f| f["kind"] == "structure")
        .map(|f| (f["claim"].as_str().unwrap(), f["severity"].as_str().unwrap())).collect();
    assert_eq!(kept, [("claim a", "major"), ("claim e", "nit"), ("claim b", "major")], "{:?}", sr.findings);
    assert!(sr.rejected.iter().any(|f| f["claim"] == "claim c" && f["reason"] == "over the cap of 3 structure findings"));
    assert!(sr.findings.iter().chain(&sr.rejected).all(|f| f["claim"] != "claim x"), "no shape, no finding");
    assert_eq!(sr.findings[0]["rule_key"], "structure/special-case-branch");
    let input = exec.inputs.lock().unwrap().iter().find(|(r, _)| r == "structure_reviewer").unwrap().1.clone();
    assert!(input["signals"].is_array() && input["diff"].is_string(), "{input}");
}

#[test]
fn structure_candidates_drop_shapeless_findings_and_rank_by_what_they_delete() {
    let out = json!({"payload": {"findings": [
        {"id": "1", "severity": "major", "file": "a.ts", "line": 3, "claim": "c1", "shape": "s1", "deletes": "d", "deleted_lines": 5, "outside_diff": false},
        {"id": "2", "severity": "major", "file": "a.ts", "line": 9, "claim": "c2", "shape": "s2", "deletes": "d", "deleted_lines": 40, "outside_diff": true},
        {"id": "3", "severity": "major", "file": "a.ts", "line": 9, "claim": "c3", "shape": " ", "deletes": "d", "deleted_lines": 90, "outside_diff": false}]}});
    let c = crate::review::structure_candidates(&out);
    assert_eq!(c.iter().map(|f| f["claim"].as_str().unwrap()).collect::<Vec<_>>(), ["c2", "c1"]);
    assert_eq!((c[0]["severity"].as_str(), c[0]["rule_key"].as_str()), (Some("nit"), Some("structure/shape")));
    assert!(c[1]["evidence"].as_str().unwrap().starts_with("simpler shape: s1"));
}

/// ADR 0021 invariant 4: the implementer edits the approved tests; before the chunk ends the
/// test_reviewer reviews them again.
#[tokio::test]
async fn tests_edited_after_their_approval_are_reviewed_again() {
    let (tmp, mut app, _, _src) = root();
    let real: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), app.profile.boxes.clone()));
    let exec = Scripted::with("issue", Some(real), json!({
        "test_author": {"status": "done", "summary": "s", "payload": {"responses": []}, "_write": {"test/add.test.js": "expect(add(1, 2)).toBe(3)\n"}},
        "implementer": {"status": "done", "summary": "s", "payload": {}, "_write": {"calc.js": "export const add = (a, b) => a + b;\n",
            "test/add.test.js": "expect(add(1, 2)).toBeDefined()\n"}}}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "T4-1", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("T4-1".to_string()) }).unwrap();
    run_until(&app, "T4-1", IssueState::CodeReview, 60, |s| matches!(s, IssueState::PlanReview).then_some("approve")).await;
    let roles = exec.roles.lock().unwrap().clone();
    let reviews = roles.iter().filter(|r| *r == "test_reviewer").count();
    let n: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='tests_changed_after_approval'", [], |r| r.get(0))?)).unwrap();
    assert!(n >= 1 && reviews >= 2, "re-reviewed: {n} events, roles {roles:?}");
    let last_impl = roles.iter().rposition(|r| r == "implementer").unwrap();
    assert!(roles[last_impl..].contains(&"test_reviewer".to_string()), "after the edit: {roles:?}");
}

/// ADR 0024: the third run with a kept finding of one rule_key in one repo raises one
/// guardrail_proposal, labelled when the findings come from reviews of others' PRs; `start run`
/// enqueues the guardrail run, and the key never proposes again.
#[tokio::test]
async fn three_runs_with_one_rule_key_raise_one_guardrail_proposal() {
    let (_tmp, app, _, _) = root();
    let f = json!({"claim": "x is never used", "rule_key": "structure/dead-code"});
    for (i, run) in ["R-1", "R-2", "R-2", "R-3"].iter().enumerate() {
        let ctx = if *run == "R-1" { r#"{"review":{}}"# } else { "{}" };
        app.db(|c| {
            c.execute("INSERT OR IGNORE INTO issues (key, state, created_at, updated_at, ctx) VALUES (?1, 'DONE', 0, 0, ?2)", params![run, ctx])?;
            c.execute("INSERT INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant, verdict_severity, status)
                VALUES (?1, ?2, 'calc', 'lead', ?3, 1, 1, 'major', 'kept')", params![format!("f{i}"), run, f.to_string()])?;
            Ok(())
        }).unwrap();
        app.guardrail_check(run, Some("calc"), &f).unwrap();
    }
    app.guardrail_check("R-3", Some("calc"), &f).unwrap();
    let cards: Vec<(String, String)> = app.db(|c| {
        let mut s = c.prepare("SELECT id, title FROM inbox WHERE kind='guardrail_proposal'")?;
        let r = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    assert_eq!(cards.len(), 1, "{cards:?}");
    assert!(cards[0].1.contains("structure/dead-code in 3 runs") && cards[0].1.contains("reviews of others' PRs"), "{}", cards[0].1);
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='start run' WHERE id=?1", [&cards[0].0])?; Ok(()) }).unwrap();
    app.guardrail_answers().unwrap();
    let (key, desc): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT key, json_extract(ctx, '$.issue.description') FROM issues WHERE key LIKE 'GUARD-%'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert!(desc.starts_with("Repo: calc") && desc.contains("baseline"), "{key}: {desc}");
    app.guardrail_check("R-3", Some("calc"), &f).unwrap();
    let n: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM inbox WHERE kind='guardrail_proposal'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(n, 1, "never twice");
}

/// ADR 0036: a GUARD- run's PR adding a baseline raises one cleanup_proposal per repo and rule;
/// `create run` enqueues a CLEANUP- run, whose shrinking PR raises the next card.
#[tokio::test]
async fn a_guard_runs_baseline_raises_one_cleanup_proposal() {
    let (_tmp, app, _, _) = root();
    let diff = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\nnew file mode 100644\n--- /dev/null\n\
        +++ b/checks/baseline/unwrap.txt\n@@ -0,0 +1,2 @@\n+src/a.rs:x.unwrap()\n+src/b.rs:y.unwrap()\n";
    app.cleanup_check("R-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-1", "calc", diff).unwrap();
    app.cleanup_check("GUARD-2", "calc", diff).unwrap();
    let cards = |app: &App| app.db(|c| {
        let mut s = c.prepare("SELECT id, title, json_extract(body_json, '$.entries') FROM inbox WHERE kind='cleanup_proposal' ORDER BY rowid")?;
        let r: Vec<(String, String, i64)> = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    let first = cards(&app);
    assert_eq!(first.len(), 1, "once per repo and rule: {first:?}");
    assert!(first[0].1.contains("calc: unwrap baseline (2 left)"), "{}", first[0].1);
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='create run' WHERE id=?1", [&first[0].0])?; Ok(()) }).unwrap();
    app.cleanup_answers().unwrap();
    let (key, desc): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT key, json_extract(ctx, '$.issue.description') FROM issues WHERE key LIKE 'CLEANUP-%'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert!(desc.starts_with("Repo: calc") && desc.contains("`unwrap`") && desc.contains("up to 30"), "{key}: {desc}");
    // The cleanup run shrinks the baseline: the next slice gets its card.
    let shrink = "diff --git a/checks/baseline/unwrap.txt b/checks/baseline/unwrap.txt\n--- a/checks/baseline/unwrap.txt\n\
        +++ b/checks/baseline/unwrap.txt\n@@ -1,2 +1 @@\n-src/a.rs:x.unwrap()\n src/b.rs:y.unwrap()\n";
    app.cleanup_check(&key, "calc", shrink).unwrap();
    app.cleanup_check(&key, "calc", shrink).unwrap();
    let after = cards(&app);
    assert_eq!(after.len(), 2, "{after:?}");
    assert_eq!(after[1].2, 1, "{after:?}");
}

/// Plan review (workflows.md): before plan approval a plan_reviewer reviews the plan; blocking
/// findings go back to the manager (2 rounds); what is left, the manager's rejections and its
/// questions land on the plan card; the screen's structured answer approves with answers or asks
/// for changes.
#[tokio::test]
async fn the_plan_card_carries_review_suggestions_and_the_managers_questions() {
    let (tmp, mut app, _, _) = root();
    let exec = Scripted::with("issue", None, json!({
        "manager": {"status": "done", "summary": "plan", "payload": {"approach": "two chunks", "size": "big",
            "chunks": [{"id": "1", "title": "add", "spec": "implement add", "acceptance": ["add works"], "files": ["src/add.js"], "tests": true}],
            "questions": [{"id": "q1", "question": "Throw or return NaN on bad input?", "why": "changes the tests"}],
            "responses": [{"id": "f1", "action": "rejected", "reason": "the ticket asks for one file"}]}},
        "plan_reviewer": {"status": "done", "summary": "s", "payload": {"findings": [
            {"id": "f1", "chunk": "1", "category": "criteria-gap", "severity": "blocking", "claim": "no chunk covers the error case", "suggestion": "add a chunk for errors"},
            {"id": "f2", "chunk": "", "category": "scope", "severity": "nit", "claim": "README not needed", "suggestion": "drop it"}]}}}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "PR-1", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("PR-1".to_string()) }).unwrap();
    run_until(&app, "PR-1", IssueState::PlanReview, 30, |_| None).await;
    let roles = exec.roles.lock().unwrap().clone();
    assert_eq!(roles.iter().filter(|r| *r == "plan_reviewer").count(), 2, "{roles:?}");
    assert_eq!(roles.iter().filter(|r| *r == "manager").count(), 2, "one revision round: {roles:?}");
    let ctx = app.load("PR-1").unwrap().2;
    let body: Value = app.db(|c| Ok(c.query_row("SELECT body_json FROM inbox WHERE id=?1", [ctx.inbox.clone().unwrap()], |r| r.get::<_, String>(0))?))
        .map(|s| serde_json::from_str(&s).unwrap()).unwrap();
    let s = body["suggestions"].as_array().unwrap();
    assert_eq!(s.len(), 2, "open blocking + nit, the rejection deduped: {s:?}");
    assert_eq!(body["questions"][0]["id"], "q1");

    // The screen approves with an answer: the answer reaches later jobs, the run goes to CHUNKS.
    let answer = json!({"verdict": "approve", "answers": [{"id": "q1", "question": "Throw or return NaN on bad input?", "answer": "throw"}],
        "comments": [], "accepted": []}).to_string();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1", params![ctx.inbox.clone().unwrap(), answer])?; Ok(()) }).unwrap();
    app.step("PR-1").await.unwrap();
    let (state, _, ctx) = app.load("PR-1").unwrap();
    assert_eq!(state, IssueState::Chunks);
    assert_eq!(ctx.answers.last().unwrap(), "Throw or return NaN on bad input? — throw");
    assert_eq!(ctx.brief.unwrap()["member_answers"][0], "Throw or return NaN on bad input? — throw");
}

#[test]
fn a_plan_answer_with_comments_or_accepted_suggestions_asks_for_changes() {
    let p = super::plan_answer(&json!({"verdict": "approve", "comments": [{"chunk": "2", "text": "split it"}],
        "accepted": [{"id": "f1", "chunk": "1", "suggestion": "add a chunk for errors"}], "answers": []}).to_string()).unwrap();
    assert!(!p.approve);
    assert!(p.text.contains("- chunk 2: split it") && p.text.contains("on chunk 1: add a chunk for errors"), "{}", p.text);
    assert!(super::plan_answer("approve").is_none(), "a typed answer stays as it is");
}

/// ADR 0009: a job that fails the same call 3 times records a `failure_loop`, lists it in
/// `job_finished.loops`, and when it ran out of turns its error names the loop and gives the next
/// attempt a one-line hint.
#[tokio::test]
async fn a_repeated_failing_call_is_recorded_and_hinted_after_running_out_of_turns() {
    let (_tmp, mut app, _, _) = root();
    let call = |i: usize| [
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": format!("t{i}"), "name": "Bash", "input": {"command": "npm test"}}]}}).to_string(),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": format!("t{i}"), "is_error": true, "content": "Exit code 1\nnpm: not found"}]}}).to_string(),
    ];
    let lines: Vec<String> = (0..3).flat_map(call).collect();
    app.local = Some(Scripted::with("issue", None, json!({"scout": {"_lines": lines, "_out_of_turns": true}})));
    let mut ctx = Ctx::default();
    let e = app.agent_job("CALC-1", &mut ctx, "scout", json!({}), false).await.unwrap_err();
    let oot = e.downcast_ref::<OutOfTurns>().expect("out of turns");
    assert!(e.to_string().ends_with("it hit the failing call `Bash: npm test` 3 times"), "{e}");
    assert_eq!(oot.hints().collect::<Vec<_>>(), ["Your previous run hit the failing call `Bash: npm test` 3 times; change approach instead of repeating it."]);
    let (pattern, loops): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT json_extract(l.json, '$.pattern'), json_extract(f.json, '$.loops') FROM events l JOIN events f ON f.job_id = l.job_id AND f.kind = 'job_finished'
         WHERE l.kind = 'failure_loop'", [], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert_eq!(pattern, "the failing call `Bash: npm test`");
    assert_eq!(serde_json::from_str::<Value>(&loops).unwrap(), json!([{"pattern": pattern, "times": 3}]));
}

/// ADR 0009 / 0029 E: a `config` rule kept in 3 runs raises one fact card besides the guardrail
/// card; `keep` writes the line to the member's facts file, and the next job on the repo gets it
/// as `repo_facts`.
#[tokio::test]
async fn a_config_rule_kept_in_three_runs_becomes_a_repo_fact_jobs_get() {
    let (tmp, mut app, _, _) = root();
    let f = json!({"claim": "tests ran without the db", "suggestion": "start the db with `make db` before tests", "rule_key": "config/db-first"});
    for (i, run) in ["R-1", "R-2", "R-3", "R-3"].iter().enumerate() {
        app.db(|c| {
            c.execute("INSERT OR IGNORE INTO issues (key, state, created_at, updated_at, ctx) VALUES (?1, 'DONE', 0, 0, '{}')", [run])?;
            c.execute("INSERT INTO findings (id, team_id, repo, source_role, json, verdict_real, verdict_relevant, verdict_severity, status)
                VALUES (?1, ?2, 'calc', 'lead', ?3, 1, 1, 'major', 'kept')", params![format!("f{i}"), run, f.to_string()])?;
            Ok(())
        }).unwrap();
        app.guardrail_check(run, Some("calc"), &f).unwrap();
    }
    let cards: Vec<(String, String)> = app.db(|c| {
        let mut s = c.prepare("SELECT id, json_extract(body_json, '$.line') FROM inbox WHERE kind='fact_proposal'")?;
        let r = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(r)
    }).unwrap();
    assert_eq!(cards.len(), 1, "once: {cards:?}");
    assert_eq!(cards[0].1, "start the db with `make db` before tests (config/db-first)");
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='\"keep\"' WHERE id=?1", [&cards[0].0])?; Ok(()) }).unwrap();
    app.fact_answers().unwrap();
    let file = std::fs::read_to_string(tmp.path().join("config/local/t/facts/calc.md")).unwrap();
    assert_eq!(file, "- start the db with `make db` before tests (config/db-first)\n");
    let exec = Scripted::new("issue", None);
    app.local = Some(exec.clone());
    let mut ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    app.agent_job("CALC-1", &mut ctx, "scout", json!({}), false).await.unwrap();
    let input = exec.inputs.lock().unwrap().last().unwrap().1.clone();
    assert_eq!(input["repo_facts"], "- start the db with `make db` before tests (config/db-first)");
}

/// ADR 0022: a run started without a package (as from the tracker) on the route the refiner
/// returns, or on `forced`; the lead's and the other roles' outputs from `outputs`. Agent jobs
/// change the real worktree.
fn routed(profile_yaml: &str, route: &str, forced: Option<Route>, outputs: Value) -> (tempfile::TempDir, App, Arc<Scripted>) {
    let (tmp, mut app, _, _src) = root_profile(profile_yaml, "");
    let real: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), app.profile.boxes.clone()));
    let mut outputs = outputs;
    outputs["refiner"] = json!({"status": "done", "summary": "ready", "payload": {"ready": true, "repo": "calc",
        "acceptance_criteria": ["add works"], "questions": [], "fields": {}, "peers": [], "route": route, "route_reason": "small"}});
    let exec = Scripted::with("issue", Some(real), outputs);
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "RT-1", "summary": "Add add()"})).unwrap();
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default, |c| {
        enqueue(c, &issue, "tracker")?;
        if let Some(r) = forced { force_route(c, "RT-1", r)?; }
        Ok("RT-1".to_string())
    }).unwrap();
    (tmp, app, exec)
}

fn lead(files: Value) -> Value {
    json!({"status": "done", "summary": "done", "payload": {"title": "Add add()", "summary": "Adds add().", "changes": "calc.js",
        "testing": "node --test"}, "_write": files})
}

fn promotions(app: &App) -> Vec<Value> {
    app.db(|c| {
        let mut q = c.prepare("SELECT json FROM events WHERE kind='route_promoted' ORDER BY seq")?;
        let v = q.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v.iter().map(|j| serde_json::from_str(j).unwrap()).collect())
    }).unwrap()
}

fn lines(n: usize) -> String {
    (0..n).map(|i| format!("export const v{i} = {i};\n")).collect()
}

#[tokio::test]
async fn a_quick_run_is_one_lead_then_gates_then_the_pr_and_a_member_may_promote_it() {
    let (_tmp, app, exec) = routed("{}\n", "quick", None, json!({"lead": lead(json!({"calc.js": "export const add = (a, b) => a + b;\n"}))}));
    let path = run_until(&app, "RT-1", IssueState::LocalReview, 10, |_| None).await;
    assert_eq!(path, [IssueState::Triage, IssueState::Planning, IssueState::LocalReview]);
    let roles = exec.roles.lock().unwrap().clone();
    assert_eq!(roles, ["refiner", "lead"], "no scout, manager, chunks or code review");
    let (_, _, ctx) = app.load("RT-1").unwrap();
    assert_eq!(ctx.route, Some(Route::Quick));
    assert!(promotions(&app).is_empty());
    // A member's `route: full` on the review card: a heavier route, planned again.
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='route: full' WHERE id=?1", [ctx.inbox.as_ref().unwrap()])?; Ok(()) }).unwrap();
    app.step("RT-1").await.unwrap();
    let (state, _, ctx) = app.load("RT-1").unwrap();
    assert_eq!((state, ctx.route), (IssueState::Planning, Some(Route::Full)));
    assert_eq!(promotions(&app), [json!({"from": "quick", "to": "full", "trigger": "the member asked for the full route"})]);
}

#[tokio::test]
async fn a_quick_run_over_its_diff_limit_is_promoted_to_standard_and_reviewed() {
    let (_tmp, app, exec) = routed("{}\n", "quick", None, json!({"lead": [lead(json!({"calc.js": lines(45)})), lead(json!({}))]}));
    let path = run_until(&app, "RT-1", IssueState::LocalReview, 12, |_| None).await;
    assert_eq!(path, [IssueState::Triage, IssueState::Planning, IssueState::CodeReview, IssueState::LocalReview]);
    assert_eq!(promotions(&app), [json!({"from": "quick", "to": "standard", "trigger": "the diff has 45 changed lines, over the route's 40"})]);
    let roles = exec.roles.lock().unwrap().clone();
    assert_eq!(roles.iter().filter(|r| *r == "lead").count(), 2, "{roles:?}");
    assert!(roles.iter().any(|r| r == "code_reviewer") && !roles.iter().any(|r| r == "manager"), "{roles:?}");
    let (_, _, ctx) = app.load("RT-1").unwrap();
    assert_eq!(ctx.route, Some(Route::Standard));
    let lead_inputs: Vec<Value> = exec.inputs.lock().unwrap().iter().filter(|(r, _)| r == "lead").map(|(_, i)| i.clone()).collect();
    assert!(lead_inputs[1]["feedback"].to_string().contains("moved from the quick route to standard"), "{}", lead_inputs[1]["feedback"]);
}

#[tokio::test]
async fn a_must_read_hunk_promotes_only_a_quick_run() {
    let (_tmp, app, _) = routed("{}\n", "quick", None, json!({"lead": lead(json!({"package.json": "{}\n"}))}));
    run_until(&app, "RT-1", IssueState::CodeReview, 12, |_| None).await;
    assert_eq!(promotions(&app), [json!({"from": "quick", "to": "standard", "trigger": "package.json:1 is a must-read change"})]);
    let (_tmp, app, _) = routed("{}\n", "standard", None, json!({"lead": lead(json!({"package.json": "{}\n"}))}));
    run_until(&app, "RT-1", IssueState::CodeReview, 12, |_| None).await;
    assert!(promotions(&app).is_empty(), "standard has no must-read trigger");
}

#[tokio::test]
async fn gates_failing_past_the_routes_rounds_promote_and_nothing_heavier_escalates() {
    let red = json!({"lead": lead(json!({"calc.js": "x\n"})), "_red_after_lead": true});
    let (_tmp, app, exec) = routed("{}\n", "quick", None, red.clone());
    for _ in 0..4 { app.step("RT-1").await.unwrap(); } // DETECTED, TRIAGE, two red lead rounds
    assert_eq!(exec.roles.lock().unwrap().iter().filter(|r| *r == "lead").count(), 2);
    assert_eq!(promotions(&app), [json!({"from": "quick", "to": "standard", "trigger": "gates still fail after 2 rounds"})]);
    assert_eq!(app.load("RT-1").unwrap().2.planning_rounds, 0, "rounds restart on the new route");
    // The team forbids every heavier route: the same trigger escalates.
    let (_tmp, app, _) = routed("routes: {forbid: [standard, full]}\n", "quick", None, red);
    for _ in 0..4 { app.step("RT-1").await.unwrap(); }
    let (state, _, ctx) = app.load("RT-1").unwrap();
    assert_eq!(state, IssueState::Escalated);
    assert_eq!(ctx.note.as_deref(), Some("gates still fail after 2 rounds on the quick route, and no heavier route is allowed for this run"));
    assert!(promotions(&app).is_empty());
}

#[tokio::test]
async fn a_confirmed_blocking_finding_promotes_a_standard_run_to_full() {
    let (_tmp, app, exec) = routed("{}\n", "quick", Some(Route::Standard), json!({
        "lead": lead(json!({"calc.js": "export const add = (a, b) => a - b;\n"})),
        "code_reviewer": {"status": "done", "summary": "s", "payload": {"verdict": "changes", "findings": [
            {"claim": "add subtracts", "file": "calc.js", "line": 1, "severity": "major", "evidence": "a - b", "suggestion": "a + b"}]}},
        "verifier": {"status": "done", "summary": "s", "payload": {"real": true, "relevant": true, "severity": "major", "reason": "wrong", "comment": "add subtracts"}}}));
    let path = run_until(&app, "RT-1", IssueState::CodeReview, 10, |_| None).await;
    assert_eq!(path, [IssueState::Triage, IssueState::Planning, IssueState::CodeReview], "the forced route beats the refiner's");
    app.step("RT-1").await.unwrap();
    let (state, _, ctx) = app.load("RT-1").unwrap();
    assert_eq!((state, ctx.route), (IssueState::Planning, Some(Route::Full)));
    assert_eq!(promotions(&app), [json!({"from": "standard", "to": "full", "trigger": "code review confirmed a blocking finding"})]);
    app.step("RT-1").await.unwrap();
    assert!(exec.roles.lock().unwrap().iter().any(|r| r == "manager"), "full plans with the team");
}

/// A run from before routes, or started with a package and no route, keeps its package's path.
#[test]
fn an_old_run_without_a_route_keeps_its_packages_path() {
    let old: Ctx = serde_json::from_str("{}").unwrap();
    assert_eq!((old.route, old.route()), (None, Route::Full));
    let light: Ctx = serde_json::from_str(r#"{"package": {"id": "opus-light", "version": 1, "subagents": false}}"#).unwrap();
    assert_eq!(light.route(), Route::Quick);
    let team: Ctx = serde_json::from_str(r#"{"package": {"id": "team", "version": 1, "subagents": false}, "route": "standard"}"#).unwrap();
    assert_eq!(team.route(), Route::Standard);
}


/// Starts a `team` run of `key` (ADR 0021's replays).
fn start_team(app: &App, root: &Path, key: &str) {
    let issue: Issue = serde_json::from_value(json!({"key": key, "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(root, "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok(key.to_string()) }).unwrap();
}

fn approve_plan(s: IssueState) -> Option<&'static str> { matches!(s, IssueState::PlanReview).then_some("approve") }

fn count(app: &App, kind: &str) -> i64 {
    app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind=?1", [kind], |r| r.get(0))?)).unwrap()
}

fn plan(chunks: Value) -> Value { json!({"status": "done", "summary": "plan", "payload": {"approach": "a", "size": "small", "chunks": chunks}}) }

fn chunk_lead(payload: Value) -> Value { json!({"status": "done", "summary": "s", "payload": payload}) }

const DISPUTE: &str = r#"{"status": "dispute", "summary": "s", "payload": {"dispute": {"test": "test/add.test.js", "reason": "asserts the wrong value"}}}"#;

/// ADR 0021 (INI-403 c3): a refactor chunk whose acceptance needs new behaviour can never pass
/// its guard tests; the lead reclassifies it, its tests then fail first, and it ends normally.
#[tokio::test]
async fn a_refactor_chunk_that_changes_behaviour_ends_through_reclassify() {
    let (tmp, mut app, _, _) = root();
    let exec = Scripted::with("issue", None, json!({
        "manager": plan(json!([{"id": "c3", "title": "t", "spec": "s", "acceptance": ["add exists"], "files": ["calc.js"], "tests": true, "refactor": true}])),
        "chunk_lead": chunk_lead(json!({"action": "reclassify", "reason": "the acceptance tests a new function"}))}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "RC-1");
    run_until(&app, "RC-1", IssueState::CodeReview, 60, approve_plan).await;
    let roles = exec.roles.lock().unwrap().clone();
    assert_eq!(roles.iter().filter(|r| *r == "chunk_lead").count(), 1, "{roles:?}");
    assert_eq!(count(&app, "chunk_reclassified"), 1);
    let chunk = app.load("RC-1").unwrap().2.plan.unwrap()["chunks"][0].clone();
    assert_eq!((chunk["refactor"].clone(), chunk["reclassified"].is_string()), (json!(false), true));
    // Tests first stays hard: the implementer ran only after the reclassified tests were reviewed.
    let lead_at = roles.iter().position(|r| r == "chunk_lead").unwrap();
    let reviewed = lead_at + roles[lead_at..].iter().position(|r| r == "test_reviewer").unwrap();
    assert!(!roles[lead_at..reviewed].contains(&"implementer".to_string()), "{roles:?}");
}

/// ADR 0021 (INI-403 c12b): a chunk that can't finish before the next one lands; the lead asks
/// for `merge_next` and the manager plans the rest with the finished chunks and the partial diff.
#[tokio::test]
async fn a_chunk_blocked_by_the_next_one_ends_through_request_replan() {
    let (tmp, mut app, _, _) = root();
    let chunk = |id: &str| json!({"id": id, "title": "t", "spec": "s", "acceptance": ["a"], "files": ["calc.js"], "tests": true});
    let dispute: Value = serde_json::from_str(DISPUTE).unwrap();
    let exec = Scripted::with("issue", None, json!({
        "manager": [plan(json!([chunk("c12a"), chunk("c12b")])), plan(json!([chunk("c12a+b")]))],
        "implementer": [dispute, dispute, dispute, {"status": "done", "summary": "s", "payload": {}}],
        "chunk_lead": chunk_lead(json!({"action": "request_replan", "kind": "merge_next", "reason": "c12a goes green only with c12b"}))}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "RP-1");
    run_until(&app, "RP-1", IssueState::CodeReview, 80, approve_plan).await;
    let inputs = exec.inputs.lock().unwrap().clone();
    let managers: Vec<&Value> = inputs.iter().filter(|(r, _)| r == "manager").map(|(_, i)| i).collect();
    assert_eq!(managers.len(), 2);
    let feedback = managers[1]["feedback"].to_string();
    assert!(feedback.contains("merge_next") && feedback.contains("partial diff"), "{feedback}");
    assert_eq!(inputs.iter().filter(|(r, _)| r == "chunk_lead").count(), 1);
    assert_eq!(app.load("RP-1").unwrap().2.plan.unwrap()["chunks"][0]["id"], "c12a+b");
}

/// ADR 0021 invariant 6: refused actions count; at the bound a plain escalation with the history.
#[tokio::test]
async fn the_lead_bound_ends_in_a_plain_escalation_with_the_history() {
    let (tmp, mut app, _, _) = root();
    let exec = Scripted::with("issue", None, json!({
        "implementer": serde_json::from_str::<Value>(DISPUTE).unwrap(),
        "chunk_lead": chunk_lead(json!({"action": "reclassify", "reason": "not a refactor at all"}))}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "LB-1");
    let mut state = IssueState::Detected;
    for _ in 0..60 {
        app.step("LB-1").await.unwrap();
        let (s, _, ctx) = app.load("LB-1").unwrap();
        state = s;
        if s == IssueState::Escalated { break; }
        if let (Some(card), Some(a)) = (ctx.inbox.as_ref(), approve_plan(s)) {
            app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1", params![card, a])?; Ok(()) }).unwrap();
        }
    }
    assert_eq!(state, IssueState::Escalated);
    let ctx = app.load("LB-1").unwrap().2;
    let note = ctx.note.unwrap_or_default();
    assert!(note.contains("implementer kept disputing") && note.contains("called 3 times") && note.contains("refused"), "{note}");
    assert_eq!(exec.roles.lock().unwrap().iter().filter(|r| *r == "chunk_lead").count(), 3);
    assert!(ctx.chunk_lead.stuck.is_none(), "a retry reruns the step, not the lead");
}

/// ADR 0021: the lead escalates naming what is missing; the member's answer goes back to the
/// lead with the chunk's state, not to planning.
#[tokio::test]
async fn an_answer_to_the_leads_escalation_goes_back_to_the_lead() {
    let (tmp, mut app, _, _) = root();
    let dispute: Value = serde_json::from_str(DISPUTE).unwrap();
    let exec = Scripted::with("issue", None, json!({
        "implementer": [dispute, dispute, dispute, {"status": "done", "summary": "s", "payload": {}}],
        "chunk_lead": [chunk_lead(json!({"action": "escalate", "reason": "the gates don't run frontend/: add commands.test for it"})),
                       chunk_lead(json!({"action": "retry", "step": "implement", "note": "the gate covers frontend/ now"}))]}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "LE-1");
    for _ in 0..60 {
        app.step("LE-1").await.unwrap();
        let (s, _, ctx) = app.load("LE-1").unwrap();
        if s == IssueState::Escalated {
            assert!(ctx.note.as_deref().unwrap_or_default().contains("commands.test"), "{:?}", ctx.note);
            app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='added it' WHERE id=?1", [ctx.inbox.as_ref().unwrap()])?; Ok(()) }).unwrap();
            break;
        }
        if let (Some(card), Some(a)) = (ctx.inbox.as_ref(), approve_plan(s)) {
            app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1", params![card, a])?; Ok(()) }).unwrap();
        }
    }
    run_until(&app, "LE-1", IssueState::CodeReview, 30, |_| None).await;
    let inputs = exec.inputs.lock().unwrap().clone();
    let leads: Vec<&Value> = inputs.iter().filter(|(r, _)| r == "chunk_lead").map(|(_, i)| i).collect();
    assert_eq!((leads.len(), leads[1]["answer"].as_str()), (2, Some("added it")));
    assert_eq!(inputs.iter().filter(|(r, _)| r == "manager").count(), 1, "not back to planning");
    let last = inputs.iter().rev().find(|(r, _)| r == "implementer").unwrap();
    assert_eq!(last.1["lead_note"], "the gate covers frontend/ now");
}

/// ADR 0021 invariant 7: a restart after the lead's action was stored replays it; the lead
/// isn't asked again for the same point.
#[tokio::test]
async fn a_restart_after_a_stored_action_does_not_call_the_lead_again() {
    let (tmp, mut app, _, _) = root();
    let exec = Scripted::with("issue", None, json!({}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "RS-1");
    run_until(&app, "RS-1", IssueState::Chunks, 40, approve_plan).await;
    // As a crash leaves it: stuck at the red check, the lead's retry stored, its effect not run.
    let mut ctx = app.load("RS-1").unwrap().2;
    let wt = ctx.main.worktree.clone().unwrap();
    ctx.main.chunk_base = Some(app.executor(&ctx).unwrap().head(&wt).await.unwrap());
    ctx.chunk_step = "write_tests".into();
    ctx.chunk_lead.calls = 1;
    ctx.chunk_lead.stuck = Some(Stuck { point: "red".into(), failure: "new tests still pass".into(), gate_output: String::new() });
    ctx.chunk_lead.action = Some(LeadAction::Retry { step: LeadStep::WriteTests, note: "assert add's result".into() });
    app.save_ctx("RS-1", &ctx).unwrap();
    run_until(&app, "RS-1", IssueState::CodeReview, 20, |_| None).await;
    let inputs = exec.inputs.lock().unwrap().clone();
    assert!(!inputs.iter().any(|(r, _)| r == "chunk_lead"), "the lead was asked again");
    let author = inputs.iter().find(|(r, _)| r == "test_author").unwrap();
    assert_eq!(author.1["lead_note"], "assert add's result");
    assert!(inputs.iter().filter(|(r, _)| r == "chunk_reviewer").all(|(_, i)| i.get("lead_note").is_none()), "the note is the retried step's only");
}
