use super::*;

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
