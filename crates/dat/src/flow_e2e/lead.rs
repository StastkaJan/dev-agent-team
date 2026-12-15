use super::*;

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

/// EX-119: a re-plan turned a review comment with a false premise into a chunk; the test author
/// returns `blocked`. The chunk lead (not a person) sees it and asks for a `revise` re-plan: the
/// manager gets the block reason and keeps the finished chunks.
#[tokio::test]
async fn a_test_author_blocked_by_a_wrong_chunk_goes_back_to_the_manager() {
    let (tmp, mut app, _, _) = root();
    let chunk = |id: &str| json!({"id": id, "title": "t", "spec": "s", "acceptance": ["a"], "files": ["calc.js"], "tests": true});
    let done = json!({"status": "done", "summary": "s", "payload": {}});
    let blocked = json!({"status": "blocked", "summary": "chunk needs re-planning: blob_path is unique, there is never a second version", "payload": {}});
    let exec = Scripted::with("issue", None, json!({
        "manager": [plan(json!([chunk("c11"), chunk("c12")])), plan(json!([chunk("c13")]))],
        "test_author": [done, blocked, done],
        "chunk_lead": chunk_lead(json!({"action": "request_replan", "kind": "revise", "reason": "c12's premise is false"}))}));
    app.local = Some(exec.clone());
    start_team(&app, tmp.path(), "TB-1");
    run_until(&app, "TB-1", IssueState::CodeReview, 80, approve_plan).await;
    let inputs = exec.inputs.lock().unwrap().clone();
    let leads: Vec<&Value> = inputs.iter().filter(|(r, _)| r == "chunk_lead").map(|(_, i)| i).collect();
    assert_eq!(leads.len(), 1);
    assert_eq!(leads[0]["point"], "blocked");
    let managers: Vec<&Value> = inputs.iter().filter(|(r, _)| r == "manager").map(|(_, i)| i).collect();
    assert_eq!(managers.len(), 2);
    let feedback = managers[1]["feedback"].to_string();
    assert!(feedback.contains("revise") && feedback.contains("blob_path is unique"), "{feedback}");
    assert_eq!(managers[1]["done_chunks"][0]["id"], "c11", "the finished chunk is kept");
    assert_eq!(app.load("TB-1").unwrap().2.plan.unwrap()["chunks"][0]["id"], "c13");
}
