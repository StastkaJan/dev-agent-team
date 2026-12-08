use super::*;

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
