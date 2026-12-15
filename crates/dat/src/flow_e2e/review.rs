use super::*;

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

/// Plan review (workflows.md): every plan on the full route is reviewed, a re-plan that goes
/// straight to the chunks too (EX-119's re-plan after code review had none). Blocking findings
/// the manager doesn't resolve can't proceed silently: with no plan card they escalate.
#[tokio::test]
async fn a_plan_without_a_plan_card_is_reviewed_and_open_blocking_findings_escalate() {
    let (tmp, mut app, _, _) = root();
    let exec = Scripted::with("issue", None, json!({
        "manager": {"status": "done", "summary": "plan", "payload": {"approach": "a", "size": "small",
            "chunks": [{"id": "c12", "title": "order", "spec": "add ORDER BY so the newest of several versions per blob_path wins",
                "acceptance": ["newest wins"], "files": ["calc.js"], "tests": true}]}},
        "plan_reviewer": {"status": "done", "summary": "s", "payload": {"findings": [
            {"id": "f1", "chunk": "c12", "category": "premise", "severity": "blocking",
             "claim": "blob_path is unique, so there are never several versions", "suggestion": "drop c12"}]}}}));
    app.local = Some(exec.clone());
    let issue: Issue = serde_json::from_value(json!({"key": "PN-1", "summary": "Add add(a, b)"})).unwrap();
    let selection = crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false };
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", Some(selection), None, &HostChoice::Default, None)?; Ok("PN-1".to_string()) }).unwrap();
    let mut state = IssueState::Detected;
    for _ in 0..30 {
        app.step("PN-1").await.unwrap();
        state = app.load("PN-1").unwrap().0;
        assert_ne!(state, IssueState::PlanReview, "a small plan has no plan card");
        if matches!(state, IssueState::Escalated | IssueState::Chunks) { break; }
    }
    assert_eq!(state, IssueState::Escalated);
    let roles = exec.roles.lock().unwrap().clone();
    assert_eq!(roles.iter().filter(|r| *r == "plan_reviewer").count(), 2, "{roles:?}");
    let note = app.load("PN-1").unwrap().2.note.unwrap_or_default();
    assert!(note.contains("blob_path is unique"), "{note}");
}
