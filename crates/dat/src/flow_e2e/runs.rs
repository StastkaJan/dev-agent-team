use super::*;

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

/// ADR 0037: a repo with checks runs them once in `ReviewContext`; every reviewer reads them. With
/// `setup_host` they run only where the repo allows it, and the reason is read instead (ADR 0042).
#[tokio::test]
async fn a_review_runs_the_repos_checks_once_and_reviewers_read_them() {
    for (extra, want) in [("  commands: {test: 'npm test'}\n", "ran"), ("", "none"),
        ("  commands: {test: 'npm test', setup_host: 'npm ci'}\n", "not run"),
        ("  commands: {test: 'npm test', setup_host: 'npm ci', setup_host_in_reviews: true}\n", "ran")] {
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
            match want {
                "ran" => assert_eq!(checks, [json!({"name": "green", "ok": true, "tail": src.display().to_string()})], "{role}"),
                "none" => assert!(checks.is_empty(), "{role}: {checks:?}"),
                _ => assert!(checks.len() == 1 && checks[0]["ok"].is_null()
                    && checks[0]["tail"].as_str().unwrap().contains("setup_host_in_reviews"), "{role}: {checks:?}"),
            }
        }
        assert_eq!(app.load(&key).unwrap().2.review.unwrap().checks.is_empty(), want == "none");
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

/// `retry` on a run that escalated while it waited for the member brings its card back: without
/// one it would wait with an empty inbox.
#[tokio::test]
async fn a_retry_back_into_a_check_asks_again() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec);
    let issue: Issue = serde_json::from_value(json!({"key": "CALC-1", "summary": "Add add(a, b)"})).unwrap();
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", None, None, &HostChoice::Default, None)?; Ok("CALC-1".to_string()) }).unwrap();
    run_until(&app, "CALC-1", IssueState::LocalReview, 60, |s| matches!(s, IssueState::PlanReview).then_some("approve")).await;
    let open = |app: &App| app.db(|c| Ok(c.prepare("SELECT id, kind, title, body_json FROM inbox WHERE state='open'")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))))?
        .collect::<rusqlite::Result<Vec<_>>>()?)).unwrap();
    let answer = async |a: &str| {
        let id = open(&app).remove(0).0;
        app.db(|c| Ok(c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1", params![id, a])?)).unwrap();
        app.step("CALC-1").await.unwrap();
        app.load("CALC-1").unwrap().0
    };
    let asked = open(&app);
    assert_eq!(asked[0].1.0, "local_review");
    assert_eq!(answer("route: fastest").await, IssueState::Escalated, "a typo");
    assert_eq!(answer("retry").await, IssueState::LocalReview);
    let again = open(&app);
    assert_eq!(again.iter().map(|c| &c.1).collect::<Vec<_>>(), [&asked[0].1], "the same question, once");
    assert_eq!(answer("approve").await, IssueState::PrDraft);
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

/// Waiting doesn't bring back a login that was never there (or was revoked): the run says so and
/// the member gets one card for all waiting runs, closed once a login for that model exists.
#[tokio::test]
async fn a_missing_model_login_opens_one_card_until_it_is_connected() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec);
    let logins = std::mem::take(&mut app.creds);
    let enqueue = |key: &str| {
        let issue: Issue = serde_json::from_value(json!({"key": key, "summary": "Add add(a, b)"})).unwrap();
        start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
            |c| { enqueue_with_package(c, &issue, "manual", None, None, &HostChoice::Default, None)?; Ok(key.to_string()) }).unwrap();
    };
    let cards = |app: &App| app.db(|c| {
        let mut q = c.prepare("SELECT team_id, kind, title, json_extract(body_json, '$.reason') FROM inbox WHERE state='open'")?;
        let v = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }).unwrap();
    for key in ["CALC-1", "CALC-2"] {
        enqueue(key);
        run_until(&app, key, IssueState::WaitingQuota, 5, |_| None).await;
        let s = app.load(key).unwrap().2.suspension.unwrap();
        assert_eq!((s.kind, s.reason.as_str()), (dat_core::model::SuspensionKind::Quota, "no Claude login is connected"));
    }
    let open = cards(&app);
    assert_eq!(open.len(), 1, "one card for both runs: {open:?}");
    assert_eq!((open[0].0.as_str(), open[0].1.as_str(), open[0].2.as_str()), ("login:claude", "relogin", "Connect a Claude login"));
    assert!(open[0].3.starts_with("no Claude login is connected"), "{}", open[0].3);

    // Still missing: the card stays, and the run doesn't bounce between waiting and working.
    app.login_recheck().unwrap();
    for _ in 0..3 { app.step("CALC-1").await.unwrap(); }
    assert_eq!((cards(&app).len(), app.load("CALC-1").unwrap().0), (1, IssueState::WaitingQuota));

    app.creds = logins;
    app.login_recheck().unwrap();
    assert_eq!(cards(&app), []);
    app.step("CALC-1").await.unwrap();
    assert_eq!(app.load("CALC-1").unwrap().0, IssueState::Triage);
}

/// A login of the other provider can't run the job: the run waits for its own provider's.
#[tokio::test]
async fn another_providers_login_does_not_wake_a_waiting_run() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec);
    app.model_override = Some("gpt-6.1-sol".into());
    let issue: Issue = serde_json::from_value(json!({"key": "CALC-1", "summary": "Add add(a, b)"})).unwrap();
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", None, None, &HostChoice::Default, None)?; Ok("CALC-1".to_string()) }).unwrap();
    run_until(&app, "CALC-1", IssueState::WaitingQuota, 5, |_| None).await;
    let moves = |app: &App| app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='state'", [], |r| r.get::<_, i64>(0))?)).unwrap();
    let before = moves(&app);
    for _ in 0..4 { app.step("CALC-1").await.unwrap(); }
    assert_eq!((app.load("CALC-1").unwrap().0, moves(&app)), (IssueState::WaitingQuota, before));
    let titles = |app: &App| app.db(|c| Ok(c.prepare("SELECT title FROM inbox WHERE state='open'")?
        .query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?)).unwrap();
    assert_eq!(titles(&app), ["Connect a Codex login"]);

    // The role moves to a provider that has a login: the run goes on.
    app.model_override = Some("claude-sonnet-5-6".into());
    app.step("CALC-1").await.unwrap();
    assert_eq!(app.load("CALC-1").unwrap().0, IssueState::Triage);
}

/// A run waiting for quota whose login is then removed asks for one, once; so does a wait
/// stored before runs kept the role they wait with.
#[tokio::test]
async fn a_login_lost_during_the_wait_opens_the_card_once() {
    let (tmp, mut app, exec, _src) = root();
    app.local = Some(exec);
    app.db(|c| { for cr in &app.creds {
        db::save_cred_state(c, &db::CredState { id: cr.id.clone(), state: "exhausted".into(), until: Some(db::now() + 9000), ..Default::default() })?;
    } Ok(()) }).unwrap();
    let issue: Issue = serde_json::from_value(json!({"key": "CALC-1", "summary": "Add add(a, b)"})).unwrap();
    start_run(tmp.path(), "t", &app.conn.lock().unwrap(), &HostChoice::Default,
        |c| { enqueue_with_package(c, &issue, "manual", None, None, &HostChoice::Default, None)?; Ok("CALC-1".to_string()) }).unwrap();
    run_until(&app, "CALC-1", IssueState::WaitingQuota, 5, |_| None).await;
    let reason = |app: &App| app.load("CALC-1").unwrap().2.suspension.unwrap().reason;
    let open = |app: &App| app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM inbox WHERE state='open'", [], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!((reason(&app).as_str(), open(&app)), ("waiting for quota", 0));

    app.creds.clear();
    app.step("CALC-1").await.unwrap();
    assert_eq!((reason(&app).as_str(), open(&app)), ("no Claude login is connected", 1));
    app.db(|c| Ok(c.execute("UPDATE inbox SET state='closed'", [])?)).unwrap();
    for _ in 0..3 { app.step("CALC-1").await.unwrap(); }
    assert_eq!((app.load("CALC-1").unwrap().0, open(&app)), (IssueState::WaitingQuota, 0), "a dismissed card stays dismissed");

    app.db(|c| Ok(c.execute("UPDATE issues SET ctx = json_remove(ctx, '$.quota_role')", [])?)).unwrap();
    for _ in 0..4 { app.step("CALC-1").await.unwrap(); }
    assert_eq!((app.load("CALC-1").unwrap().0, open(&app)), (IssueState::WaitingQuota, 1));
}
