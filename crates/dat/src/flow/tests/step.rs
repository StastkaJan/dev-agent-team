use super::*;

#[test]
fn hosts_lists_this_machine_first_with_the_default() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(),
        "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, drain: true}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\nrun_on: lab\n", "calc: {vcs: local}\n");
    let p = profile::load(tmp.path(), "t").unwrap();
    assert_eq!(hosts_json(tmp.path(), &p, None), json!({
        "default": {"host": "lab", "reason": "profile default"},
        "hosts": [{"name": "local", "drain": false, "reviews": true},
                  {"name": "desk", "drain": true, "reviews": true},
                  {"name": "lab", "drain": false, "reviews": true}]}));
    assert_eq!(hosts_json(tmp.path(), &p, Some("calc"))["default"], json!({"host": "lab", "reason": "profile default"}));
    // The last check found lab's images out of date: it shows why it takes no run.
    crate::worker::stale::save(tmp.path(), "lab", &["dat/agent-base".into()]);
    assert_eq!(hosts_json(tmp.path(), &p, None)["hosts"][2], json!({"name": "lab", "drain": false, "reviews": true,
        "unavailable": "images out of date on lab (dat/agent-base) — run `dat worker setup lab`"}));
    // Only images a run there needs count: calc has no `stack:`, so no dat/egress.
    crate::worker::stale::save(tmp.path(), "lab", &["dat/egress".into()]);
    assert!(hosts_json(tmp.path(), &p, Some("calc"))["hosts"][2].get("unavailable").is_none());
    crate::worker::stale::save(tmp.path(), "lab", &[]);
    assert!(hosts_json(tmp.path(), &p, None)["hosts"][2].get("unavailable").is_none(), "rebuilt");
}

#[tokio::test]
async fn quota_back_resumes_a_review_without_prev_at_its_context() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    let mut app = test_app(tmp.path(), profile::load(&root, "e2e").unwrap(), conn);
    app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true, codex: false }];
    let dir = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "state": "OPEN"}).to_string()).unwrap();
    let info = crate::vcs::PrInfo { id: 1, state: "OPEN".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    let (_, _, ctx) = app.load(&key).unwrap();
    app.save_unchecked(&key, IssueState::Detected, IssueState::WaitingQuota, None, &ctx).unwrap();
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewContext, "not TRIAGE: a review has no triage");
}

/// ADR 0004 / 0034: a WAITING_HOST row written before the suspension record (its resume in
/// `host_wait`, apart from `prev_state`) loads with one, and resumes the state it stored.
#[tokio::test]
async fn an_old_host_wait_row_loads_its_suspension_and_resumes_its_state() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(&root, "e2e").unwrap(), conn);
    let info = crate::vcs::PrInfo { id: 1, state: "OPEN".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    let mut old = serde_json::to_value(app.load(&key).unwrap().2).unwrap();
    old["host_wait"] = json!({"resume_state": "REVIEW_LOOP", "wait_started_at": 1, "next_probe": 2, "why": "draining"});
    app.db(|c| { c.execute("UPDATE issues SET state='WAITING_HOST', prev_state='REVIEW_CONTEXT', ctx=?2 WHERE key=?1",
        params![key, old.to_string()])?; Ok(()) }).unwrap();
    let (state, prev, ctx) = app.load(&key).unwrap();
    let s = ctx.suspension.clone().unwrap();
    assert_eq!((state, prev, s.kind, s.reason.as_str(), s.resume, s.since),
        (IssueState::WaitingHost, Some(IssueState::ReviewLoop), dat_core::model::SuspensionKind::Host, "draining", IssueState::ReviewLoop, 0));
    assert_eq!(ctx.host_wait, Some(crate::host::HostWait { wait_started_at: 1, next_probe: 2 }));
    // Saved again, the record is stored and stays; leaving the wait drops it and the host wait.
    app.save_unchecked(&key, state, state, prev, &ctx).unwrap();
    let raw: String = app.db(|c| Ok(c.query_row("SELECT ctx FROM issues WHERE key=?1", [&key], |r| r.get(0))?)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["suspension"]["resume"], "REVIEW_LOOP");
    app.save_unchecked(&key, state, s.resume, prev, &ctx).unwrap();
    let (_, _, ctx) = app.load(&key).unwrap();
    assert_eq!((ctx.suspension, ctx.host_wait), (None, None));
}

#[test]
fn the_repo_question_lists_the_repos_and_says_how_to_add_a_missing_one() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\nweb: {vcs: local}\n");
    let q = repo_question(&profile::load(tmp.path(), "t").unwrap());
    assert!(q.starts_with("Which repo? One of: calc, web."), "{q}");
    assert!(q.contains("add it to `profiles/t/repos.yaml`"), "{q}");
}

#[tokio::test]
async fn a_review_pass_is_pinned_then_checked_out_detached_then_activated() {
    let (tmp, src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap(); // DETECTED → REVIEW_CONTEXT
    app.step(&key).await.unwrap(); // the pass
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!(state, IssueState::ReviewLoop);
    let r = ctx.review.clone().unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.pending.is_none()), (1, head.as_str(), true));
    assert_eq!(crate::worker::testing::git(&src, &["rev-parse", &format!("refs/dat/{key}/1/head")]), head);
    let wt = ctx.main.worktree.clone().unwrap();
    assert_eq!(git::head(&wt).unwrap(), head);
    assert!(crate::worker::testing::git(&wt, &["status", "--porcelain", "--branch"]).contains("HEAD (no branch)"), "detached");
    assert_eq!(ctx.main.source.as_deref(), Some(src.as_path()));
    assert!(ctx.worktree_intent.is_none());
    let pass: Value = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='review_pass'", [], |r| r.get::<_, String>(0))?))
        .map(|s| serde_json::from_str(&s).unwrap()).unwrap();
    assert_eq!((pass["gen"].as_u64(), pass["head"].as_str()), (Some(1), Some(head.as_str())));
    // ADR 0018 tiers for the Guided view, from the pinned commits; no trace for someone else's PR.
    assert!(!ctx.tiers.is_empty(), "{:?}", ctx.tiers_missing);
    assert!(ctx.tiers_missing.iter().any(|m| m.starts_with("trace: not available")), "{:?}", ctx.tiers_missing);
}

#[tokio::test]
async fn a_retry_finishes_the_same_pending_pass() {
    let (tmp, src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap();
    // A non-git directory where the checkout goes: prepare fails after the pass is recorded.
    let wt = tmp.path().join("data/worktrees").join(&key);
    std::fs::create_dir_all(&wt).unwrap();
    let (state, _, mut ctx) = app.load(&key).unwrap();
    // A reviewer's op of an earlier pass: ended once, never used by this one.
    ctx.remote_op = Some(RemoteOp { op: "op-old".into(), job: "job-old".into(), role: "code_reviewer".into(), ..Default::default() });
    app.save_ctx(&key, &ctx).unwrap();
    assert!(app.review_context(&key, &mut ctx).await.is_err());
    let saved = app.load(&key).unwrap().2;
    assert!(saved.remote_op.is_none());
    let pending = saved.review.unwrap().pending.unwrap();
    assert_eq!((pending.gen, pending.head.as_str()), (1, head.as_str()));
    // The retry finishes generation 1 at the pinned head.
    std::fs::remove_dir(&wt).unwrap();
    let (_, _, mut ctx) = app.load(&key).unwrap();
    assert_eq!(app.review_context(&key, &mut ctx).await.unwrap(), IssueState::ReviewLoop);
    let r = ctx.review.unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.info.head.as_str()), (1, head.as_str(), head.as_str()));
    assert_eq!(crate::worker::testing::git(&src, &["rev-parse", &format!("refs/dat/{key}/1/head")]), head);
    assert_eq!(state, IssueState::ReviewContext);
    let ended: Vec<String> = app.db(|c| Ok(c.prepare("SELECT json FROM events WHERE kind='job_finished' AND job_id='job-old'")?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).unwrap();
    assert_eq!(ended.len(), 1, "{ended:?}");
    assert!(ended[0].contains("stale: a new review pass"), "{ended:?}");
}

#[tokio::test]
async fn a_pending_pass_the_pr_moved_past_is_replaced_by_a_new_generation() {
    let (tmp, src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap();
    let wt = tmp.path().join("data/worktrees").join(&key);
    std::fs::create_dir_all(&wt).unwrap();
    let (_, _, mut ctx) = app.load(&key).unwrap();
    assert!(app.review_context(&key, &mut ctx).await.is_err());
    let pending = app.load(&key).unwrap().2.review.unwrap().pending.unwrap();
    assert_eq!((pending.gen, pending.head.as_str()), (1, head.as_str()));
    // The PR moves between the pending pass's record and its activation.
    let g = |a: &[&str]| crate::worker::testing::git(&src, a);
    g(&["checkout", "-q", "feature"]);
    std::fs::write(src.join("f"), "moved").unwrap();
    g(&["commit", "-qam", "moved"]);
    let moved = g(&["rev-parse", "HEAD"]);
    g(&["checkout", "-q", "master"]);
    std::fs::remove_dir(&wt).unwrap();
    let (_, _, mut ctx) = app.load(&key).unwrap();
    assert_eq!(app.review_context(&key, &mut ctx).await.unwrap(), IssueState::ReviewLoop);
    let r = ctx.review.clone().unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.info.head.as_str()), (2, moved.as_str(), moved.as_str()), "a pass for the PR's head");
    assert!(r.pending.is_none());
    assert_eq!(git::head(&ctx.main.worktree.clone().unwrap()).unwrap(), moved);
    assert_eq!(g(&["rev-parse", &format!("refs/dat/{key}/2/head")]), moved);
    assert!(g(&["for-each-ref", "--format=%(refname)", &format!("refs/dat/{key}/1/")]).is_empty(), "old generation's refs dropped");
    app.save_unchecked(&key, IssueState::ReviewContext, IssueState::ReviewLoop, Some(IssueState::ReviewContext), &ctx).unwrap();
    let pass: Value = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='review_pass'", [], |r| r.get::<_, String>(0))?))
        .map(|s| serde_json::from_str(&s).unwrap()).unwrap();
    assert_eq!((pass["gen"].as_u64(), pass["head"].as_str()), (Some(2), Some(moved.as_str())));
}

#[tokio::test]
async fn a_review_pass_is_logged_once_with_the_save_that_activates_it() {
    let (tmp, _src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap(); // DETECTED → REVIEW_CONTEXT
    let passes = || app.db(|c| Ok(c.prepare("SELECT json FROM events WHERE kind='review_pass'")?
        .query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?)).unwrap();
    // The pass is activated, then the step dies before its save: nothing is logged.
    let (_, _, mut ctx) = app.load(&key).unwrap();
    assert_eq!(app.review_context(&key, &mut ctx).await.unwrap(), IssueState::ReviewLoop);
    assert!(passes().is_empty());
    // The retry finishes the same pending pass and logs it once, with the REVIEW_LOOP save.
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewLoop);
    let logged = passes();
    assert_eq!(logged.len(), 1, "{logged:?}");
    let pass: Value = serde_json::from_str(&logged[0]).unwrap();
    assert_eq!((pass["gen"].as_u64(), pass["head"].as_str()), (Some(1), Some(head.as_str())));
}

#[test]
fn flow_raises_timeout_for_shell_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "shell:\n  vcs: local\n  commands: {test: vendor/bin/codecept run}\n  \
        stack: {compose: c.yml, service: app, agent_shell: true}\nplain: {vcs: local, stack: {compose: c.yml, service: app}}\nbare: {vcs: local}\nchecks: {vcs: local, image: 'node:20', commands: {typecheck: 'yarn ts-check'}}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let issue: Issue = serde_json::from_str(r#"{"key":"S-1","summary":"test"}"#).unwrap();
    enqueue(&conn, &issue, "test").unwrap();
    let set_state = |c: &Connection, s: IssueState| c.execute("UPDATE issues SET state=?1 WHERE key='S-1'", [state_str(s)]).unwrap();
    set_state(&conn, IssueState::Chunks);
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(wt.join("c.yml"), "services:\n  app: {image: php}\n  db: {image: mariadb}\n").unwrap();
    let ctx = |repo: &str| Ctx { repo: Some(repo.into()), main: RepoState { worktree: Some(wt.clone()), ..Default::default() }, ..Default::default() };
    let agent = |mode: &str, readonly: &[&str], writable: &[&str]| Agent {
        subagents: false, role: "r".into(), image: "i".into(), model: "sonnet".into(), prompt: "p.md".into(),
        tools: vec!["Read".into(), "Bash".into()],
        workspace: crate::config::Workspace { mode: mode.into(), readonly: readonly.iter().map(|s| s.to_string().into()).collect(),
            writable: writable.iter().map(|s| s.to_string().into()).collect() },
        egress: vec!["api.anthropic.com".into()], timeout_secs: 1200, max_turns: 10, output_schema: "s.json".into(),
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    };

    let mut a = agent("rw", &["tests"], &[]);
    let (spec, note) = app.box_shell("S-1", &ctx("shell"), &mut a, false).unwrap();
    let spec = spec.expect("an implementer in Chunks of an agent_shell repo");
    assert_eq!(a.timeout_secs, 2700);
    assert_eq!((spec.readonly, spec.whole_ro, spec.writable), (vec!["tests".into()], false, vec![]));
    assert_eq!((spec.gate.key.as_str(), spec.gate.wt.as_path()), ("S-1", wt.as_path()));
    assert!(note.contains("dat-box") && note.contains("codecept") && note.contains("services: app, db"), "{note}");
    // A longer timeout stays.
    let mut a = agent("rw", &[], &[]);
    a.timeout_secs = 4000;
    app.box_shell("S-1", &ctx("shell"), &mut a, false).unwrap();
    assert_eq!(a.timeout_secs, 4000);
    // qa: the whole tree, apart from what it may write.
    let mut a = agent("ro", &[], &["tests/qa"]);
    let spec = app.box_shell("S-1", &ctx("shell"), &mut a, false).unwrap().0.unwrap();
    assert_eq!((spec.whole_ro, spec.writable), (true, vec!["tests/qa".into()]));

    let unchanged = |repo: &str, remote: bool| {
        let mut a = agent("rw", &["tests"], &[]);
        let (spec, note) = app.box_shell("S-1", &ctx(repo), &mut a, remote).unwrap();
        assert!(spec.is_none() && a.timeout_secs == 1200, "{repo} remote={remote}");
        note
    };
    let note = unchanged("plain", false);
    assert!(note.contains("gate_failure") && !note.contains("dat-box"), "{note}");
    assert_eq!(unchanged("bare", false), "");
    let mut a = agent("rw", &[], &[]);
    let (spec, note) = app.box_shell("S-1", &ctx("checks"), &mut a, false).unwrap();
    assert!(spec.is_some() && note.contains("dat-box -- 'typecheck'") && note.contains("node:20"));
    // Worker jobs get one too (the daemon serves it), without the laptop's checkout.
    let mut a = agent("rw", &["tests"], &[]);
    let on_worker = Ctx { worker: Some("desk".into()), ..ctx("shell") };
    let (spec, note) = app.box_shell("S-1", &on_worker, &mut a, true).unwrap();
    let spec = spec.expect("a worker job of an agent_shell repo");
    assert!(a.timeout_secs == 2700 && note.contains("dat-box"), "{note}");
    assert!(spec.gate.repo.source.is_none() && spec.gate.files.is_empty());
    // No box in this state.
    app.db(|c| { set_state(c, IssueState::ReviewLoop); Ok(()) }).unwrap();
    assert!(!unchanged("shell", false).contains("dat-box"));
    // A role without Bash gets no note (it gets `NO_SHELL` in its prompt instead, ADR 0037).
    app.db(|c| { set_state(c, IssueState::Chunks); Ok(()) }).unwrap();
    let mut a = agent("ro", &[], &[]);
    a.tools = vec!["Read".into(), "Grep".into()];
    let (spec, note) = app.box_shell("S-1", &ctx("plain"), &mut a, false).unwrap();
    assert!(spec.is_none() && note.is_empty(), "{note}");
    assert!(!has_bash(&a) && NO_SHELL.contains("don't call Bash"));
    // A role without a workspace gets no note.
    let mut a = agent("none", &[], &[]);
    assert_eq!(app.box_shell("S-1", &ctx("plain"), &mut a, false).unwrap().1, "");
}

#[test]
fn models_used_skips_jobs_without_a_model_breakdown() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    db::event(&conn, Some("M-1"), Some("j1"), "job_finished", &json!({"models": {"opus": {"input": 1, "output": 2, "cache_read": 0, "cache_write": 0, "cost_usd": 0.5}}})).unwrap();
    db::event(&conn, Some("M-1"), Some("j2"), "job_finished", &json!({"models": null})).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    assert_eq!(app.models_used("M-1").unwrap()["opus"]["jobs"], 1);
}

#[tokio::test]
async fn runs_pinned_to_a_worker_use_its_executor() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker, jobs: 2}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
    let desk = HostChoice::Explicit(Host::Worker("desk".into()));
    start_run(tmp.path(), "t", &conn, &desk, |c| { enqueue_with_package(c, &issue, "test", None, None, &desk, None)?; Ok("W-1".into()) }).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let (_, _, ctx) = app.load("W-1").unwrap();
    assert_eq!(ctx.worker.as_deref(), Some("desk"));
    assert_eq!(app.executor(&ctx).unwrap().worker(), Some("desk"));
    assert!(Arc::ptr_eq(&app.remote("desk").unwrap(), &app.remote("desk").unwrap()), "one connection manager per worker");
    assert_eq!(app.executor(&Ctx::default()).unwrap().worker(), None);
    let lost = Ctx { worker: Some("gone".into()), ..Default::default() };
    assert!(app.executor(&lost).err().unwrap().to_string().contains("config/local/t/profile.yaml"));
    assert!(check_worker(&app.profile, "gone").is_err() && check_worker(&app.profile, "desk").is_ok());
    app.db(|c| {
        let machine: String = c.query_row("SELECT json_extract(json, '$.machine') FROM events WHERE kind = 'placed'", [], |r| r.get(0))?;
        assert_eq!(machine, "desk");
        Ok(())
    }).unwrap();
}
