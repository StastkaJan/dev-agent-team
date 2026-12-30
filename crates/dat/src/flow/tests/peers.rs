use super::*;

#[test]
fn a_start_with_peers_fixes_them_in_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let issue = Issue {
        key: "P-1".into(), summary: "s".into(), description: String::new(), labels: vec![], comments: vec![],
        url: String::new(), status: String::new(), priority: String::new(), priority_rank: None,
        created: String::new(), updated: String::new(), due: String::new(), issue_type: String::new(),
    };
    enqueue_with_package(&conn, &issue, "manual", None, None, &HostChoice::Default, Some(vec![crate::peers::parse_arg("pr@x").unwrap()])).unwrap();
    let ctx = ctx_of(&conn, "P-1");
    assert!(ctx.peers_fixed);
    assert_eq!(ctx.peers, vec![crate::peers::Peer { repo: "pr".into(), r#ref: "x".into(), sha: None, ..Default::default() }]);
}

#[test]
fn peers_go_to_a_worker_like_any_run() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "run_on: desk\nworkers:\n  desk: {root: /unused, command: ['true']}\n",
        "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    app.db(|c| { c.execute("INSERT INTO issues (key, state, content_hash, ctx, created_at, updated_at) VALUES ('P-2','PLANNING','h','{}',0,0)", [])?; Ok(()) }).unwrap();
    let peers = vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }];
    // The default is a worker: a peered run goes there, with the default's reason.
    let mut ctx = Ctx { repo: Some("atlas".into()), peers: peers.clone(), ..Default::default() };
    app.resolve_host("P-2", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    let reason: String = app.db(|c| Ok(c.query_row("SELECT json_extract(json,'$.reason') FROM events WHERE kind='placed'", [], |r| r.get(0))?)).unwrap();
    assert!(!reason.contains("peers"), "{reason}");
    // `--on desk` with a peer: the worker, as the start placed it.
    let mut ctx = Ctx { repo: Some("atlas".into()), peers, host_choice: HostChoice::Explicit(Host::Worker("desk".into())), ..Default::default() };
    crate::host::set_host(&mut ctx, Host::Worker("desk".into()));
    app.resolve_host("P-2", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
}

#[test]
fn a_peered_run_moves_like_any_run() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {root: /unused, command: ['true']}\n", "atlas: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let desk = Host::Worker("desk".into());
    let peered = Ctx { host: Some(Host::Local), peers: vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }], ..Default::default() };
    assert!(app.check_move("P-3", IssueState::Planning, &peered, &desk).is_ok());
    let on_desk = Ctx { host: Some(desk.clone()), ..peered.clone() };
    assert!(app.check_move("P-3", IssueState::Planning, &on_desk, &Host::Local).is_ok());
    // Work already on the machine still stops a move, peers or not.
    let worked = Ctx { main: RepoState { worktree: Some(tmp.path().join("wt")), ..Default::default() }, ..on_desk };
    assert!(app.check_move("P-3", IssueState::Planning, &worked, &Host::Local).unwrap_err().to_string().contains("already has work"));
}

#[tokio::test]
async fn a_peers_answer_at_plan_review_replans_with_the_new_peers() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n",
        "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let mut app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let rec = Arc::new(Recording(Mutex::new(vec![])));
    app.local = Some(rec.clone());
    let card = app.inbox_add("P-3", "plan_review", "plan", json!({})).unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='peers: none' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
    let mut ctx = Ctx { repo: Some("atlas".into()), inbox: Some(card), host: Some(Host::Local), peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("a".repeat(40)), ..Default::default() }], main: RepoState { worktree: Some(tmp.path().join("wt")), baseline_ok: Some(true), ..Default::default() }, ..Default::default() };
    let next = app.waiting_for_me("P-3", IssueState::PlanReview, &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::Planning);
    assert!(ctx.peers.is_empty() && ctx.peers_fixed && ctx.main.baseline_ok.is_none() && ctx.peers_green.is_empty());
    assert!(ctx.feedback.last().unwrap().contains("Requester changed the peers to: none"), "{:?}", ctx.feedback);
    assert!(rec.0.lock().unwrap().iter().any(|c| c == "teardown P-3"), "the old box (with the old peers) goes");

    let card = app.inbox_add("P-3", "plan_review", "plan", json!({})).unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='peers: atlas' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
    ctx.inbox = Some(card);
    let e = app.waiting_for_me("P-3", IssueState::PlanReview, &mut ctx).await.unwrap_err().to_string();
    assert!(e.contains("atlas is the run's own repository"), "{e}");
}

/// A root whose default machine is worker `desk`; repos `atlas` and `pr` have compose stacks.
/// The run `P-4` exists in TRIAGE; this machine's executor is the recording fake.
fn desk_default_app() -> (tempfile::TempDir, App, Arc<Recording>) {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "run_on: desk\nworkers:\n  desk: {root: /unused, command: ['true']}\n",
        "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let mut app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    app.db(|c| { c.execute("INSERT INTO issues (key, state, content_hash, ctx, created_at, updated_at) VALUES ('P-4','TRIAGE','h','{}',0,0)", [])?; Ok(()) }).unwrap();
    let rec = Arc::new(Recording(Mutex::new(vec![])));
    app.local = Some(rec.clone());
    (tmp, app, rec)
}

#[tokio::test]
async fn peers_answers_work_in_every_waiting_state() {
    let (_tmp, app, _) = desk_default_app();
    let local = |repo: Option<&str>, card: String| Ctx { repo: repo.map(String::from), host: Some(Host::Local), inbox: Some(card), ..Default::default() };
    let mut ctx = local(Some("atlas"), answered(&app, "P-4", "needs_info", "peers: pr@feat/x"));
    assert_eq!(app.waiting_for_me("P-4", IssueState::NeedsInfo, &mut ctx).await.unwrap(), IssueState::Triage);
    assert_eq!(ctx.peers, vec![crate::peers::Peer { repo: "pr".into(), r#ref: "feat/x".into(), sha: None, ..Default::default() }]);
    assert!(ctx.peers_fixed && ctx.answers.is_empty(), "a peers answer is no answer to the refiner's questions");
    let mut ctx = local(Some("atlas"), answered(&app, "P-4", "escalation", "Peers: pr"));
    assert_eq!(app.waiting_for_me("P-4", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Planning);
    let mut ctx = local(None, answered(&app, "P-4", "escalation", "peers: pr"));
    assert_eq!(app.waiting_for_me("P-4", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Triage, "repo unknown: re-triage");
    let mut ctx = local(None, answered(&app, "P-4", "escalation", "peers: nope"));
    let e = app.waiting_for_me("P-4", IssueState::Escalated, &mut ctx).await.unwrap_err().to_string();
    assert!(e.contains("nope is not a configured repository"), "{e}");
    // Other answers are as before; LOCAL_REVIEW takes no peers answer.
    let mut ctx = local(Some("atlas"), answered(&app, "P-4", "plan_review", "approve"));
    assert_eq!(app.waiting_for_me("P-4", IssueState::PlanReview, &mut ctx).await.unwrap(), IssueState::Chunks);
    let mut ctx = local(Some("atlas"), answered(&app, "P-4", "local_review", "peers: pr"));
    assert_eq!(app.waiting_for_me("P-4", IssueState::LocalReview, &mut ctx).await.unwrap(), IssueState::Planning);
    assert!(ctx.peers.is_empty() && ctx.feedback[0].contains("changes requested: peers: pr"));
}

#[tokio::test]
async fn a_peers_answer_to_an_escalation_grants_a_light_package_another_attempt() {
    let (_tmp, app, _) = desk_default_app();
    let light = |id: &str| Some(crate::packages::Selection { id: id.into(), version: 1, subagents: false, claude: true, codex: false });
    let at_cap = |id: &str| Ctx { repo: Some("atlas".into()), host: Some(Host::Local), package: light(id),
        planning_rounds: MAX_PLANNING_ROUNDS, inbox: Some(answered(&app, "P-4", "escalation", "peers: pr")), ..Default::default() };
    let mut ctx = at_cap("light");
    assert_eq!(app.waiting_for_me("P-4", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Planning);
    assert_eq!(ctx.planning_rounds, 0, "the same reset as any other answer to an escalation");
    // The team package gets one more replan, as for any other answer.
    let mut ctx = at_cap("team");
    app.waiting_for_me("P-4", IssueState::Escalated, &mut ctx).await.unwrap();
    assert_eq!(ctx.planning_rounds, MAX_PLANNING_ROUNDS - 1);
}

#[tokio::test]
async fn a_peers_answer_leaves_a_worker_run_where_it_is() {
    let (_tmp, app, _) = desk_default_app();
    let desk = Host::Worker("desk".into());
    let on_desk = |choice: HostChoice, card: String| {
        let mut c = Ctx { repo: Some("atlas".into()), host_choice: choice, inbox: Some(card), ..Default::default() };
        crate::host::set_host(&mut c, desk.clone());
        c
    };
    for choice in [HostChoice::Default, HostChoice::Explicit(desk.clone())] {
        let mut ctx = on_desk(choice, answered(&app, "P-4", "needs_info", "peers: pr"));
        assert_eq!(app.waiting_for_me("P-4", IssueState::NeedsInfo, &mut ctx).await.unwrap(), IssueState::Triage);
        assert_eq!((ctx.host.clone(), ctx.peers.len()), (Some(desk.clone()), 1));
    }
    assert!(app.db(|c| Ok(placed(c, "P-4"))).unwrap().is_empty(), "nothing is placed again");
}

#[tokio::test]
async fn the_refiners_peers_leave_a_worker_run_where_it_is() {
    let (_tmp, app, _) = desk_default_app();
    let desk = Host::Worker("desk".into());
    let pick = json!([{"repo": "pr"}, {"repo": "atlas"}]);
    let on_desk = |choice: HostChoice| {
        let mut c = Ctx { repo: Some("atlas".into()), host_choice: choice, ..Default::default() };
        crate::host::set_host(&mut c, desk.clone());
        c
    };
    for choice in [HostChoice::Default, HostChoice::Explicit(desk.clone())] {
        let mut ctx = on_desk(choice);
        assert_eq!(app.refiner_peers("P-4", &mut ctx, &pick).await.unwrap(), None, "no question for a worker run");
        assert_eq!(ctx.peers, vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }]);
        assert_eq!(ctx.host, Some(desk.clone()));
    }
    let dropped: Vec<String> = app.db(|c| Ok(c.prepare("SELECT json_extract(json,'$.repo') FROM events WHERE kind='peers_dropped'")?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).unwrap();
    assert_eq!(dropped, ["atlas", "atlas"]);
    // A fixed set ignores the pick.
    let mut ctx = Ctx { peers_fixed: true, ..on_desk(HostChoice::Default) };
    assert_eq!(app.refiner_peers("P-4", &mut ctx, &pick).await.unwrap(), None);
    assert!(ctx.peers.is_empty() && ctx.host == Some(desk));
}

#[tokio::test]
async fn a_changed_refiner_pick_rebuilds_the_box() {
    let (tmp, app, rec) = desk_default_app();
    let pr = crate::peers::Peer { repo: "pr".into(), r#ref: "x".into(), sha: Some("a".repeat(40)), ..Default::default() };
    let mut ctx = Ctx { repo: Some("atlas".into()), host: Some(Host::Local), peers: vec![pr.clone()], peers_green: BTreeMap::from([("pr".to_string(), "a".repeat(40))]), main: RepoState { worktree: Some(tmp.path().join("wt")), baseline_ok: Some(true), ..Default::default() }, ..Default::default() };
    assert_eq!(app.refiner_peers("P-4", &mut ctx, &json!([{"repo": "pr", "ref": "x"}])).await.unwrap(), None);
    assert_eq!((ctx.peers.clone(), ctx.main.baseline_ok, ctx.peers_green.len()), (vec![pr.clone()], Some(true), 1), "the same set: nothing changes");
    assert!(!rec.0.lock().unwrap().iter().any(|c| c.starts_with("teardown")));
    assert_eq!(app.refiner_peers("P-4", &mut ctx, &json!([])).await.unwrap(), None);
    assert!(ctx.peers.is_empty() && ctx.main.baseline_ok.is_none() && ctx.peers_green.is_empty());
    assert!(rec.0.lock().unwrap().iter().any(|c| c == "teardown P-4"), "the box with the old peers goes (D1)");
}

#[test]
fn a_peered_plan_always_waits_for_review_and_shows_its_peers() {
    let (_tmp, app, _) = desk_default_app();
    let plan = json!({"size": "small", "chunks": [{"title": "c"}]});
    let single = Ctx { repo: Some("atlas".into()), ..Default::default() };
    assert_eq!(app.plan_review_card(&single, &plan), None, "a small single-repo plan goes on");
    let peered = Ctx { peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "x".into(), sha: None, ..Default::default() }], ..single };
    let card = app.plan_review_card(&peered, &plan).unwrap();
    assert_eq!(card["peers"], "pr @ x");
    assert!(card["how"].as_str().unwrap().contains("`peers: none`"), "{card}");
    // The peers clause only where another repo could be a peer.
    let big = json!({"size": "big", "chunks": [{"title": "c"}]});
    let single = Ctx { repo: Some("atlas".into()), ..Default::default() };
    assert!(app.plan_review_card(&single, &big).unwrap()["how"].as_str().unwrap().contains("`peers: none`"));
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\nplain: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let alone = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let card = alone.plan_review_card(&single, &big).unwrap();
    assert_eq!(card["how"], "answer `approve`, or give corrections", "no other repo can be a peer: as before");
}

/// ADR 0004: a package's `checks` replace the built-in plan check and `review_before_pr`
/// where it declares them, never below the profile's floor; without `checks` nothing changes.
#[test]
fn package_checks_drive_the_plan_and_local_review_over_the_floor() {
    use crate::packages::{PlanApprove, RunChecks, Selection};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "checks_floor: {remote_review: true}\n", "atlas: {vcs: local}\n");
    let pkg = |id: &str, engine: &str, extra: Value| {
        let dir = tmp.path().join("packages").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["triage.md", "work.md", "review.md"] { std::fs::write(dir.join(f), "x").unwrap(); }
        let mut v = json!({"manifest": 1, "id": id, "version": 1, "name": id, "description": "d", "engine": engine, "capabilities": ["ticket"]});
        if engine == "single_agent" { v["model"] = json!("m"); }
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        std::fs::write(dir.join("package.json"), v.to_string()).unwrap();
    };
    let run = |id: &str| Ctx { repo: Some("atlas".into()), package: Some(Selection { id: id.into(), version: 1, subagents: false, claude: true, codex: false }), ..Default::default() };
    pkg("plain", "single_agent", json!({}));
    pkg("lax", "single_agent", json!({"checks": {"local_review": false}}));
    pkg("unwatched", "single_agent", json!({"checks": {"remote_review": false}}));
    pkg("team", "team", json!({"routes": ["full"], "checks": {"plan_approve": "always"}}));
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let builtin = RunChecks { plan_approve: PlanApprove::BigOnly, local_review: true, remote_review: true };
    assert_eq!(app.checks(&run("plain")).unwrap(), builtin, "no `checks`: as before");
    assert_eq!(app.checks(&Ctx::default()).unwrap(), builtin);
    let mut lax = run("lax");
    assert_eq!(app.before_pr("L-1", &mut lax).unwrap(), IssueState::PrDraft, "the package drops the local review");
    assert!(app.checks(&run("unwatched")).unwrap_err().to_string().contains("below the team's check floor"));
    // `plan_approve: always`: even a small plan waits; the built-in check lets it go on.
    let small = json!({"size": "small", "chunks": [{"title": "c"}]});
    assert!(app.plan_review_card(&run("team"), &small).is_some());
    assert_eq!(app.plan_review_card(&run("plain"), &small), None);
}

#[tokio::test]
async fn gates_record_their_peers_and_a_failure_after_a_move_says_so() {
    let (tmp, app, _pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let green = app.run_gate("P-1", &mut ctx, GateKind::Green).await.unwrap();
    for r in &green { app.gate_event("P-1", &ctx, r).unwrap(); }
    let sha = ctx.peers[0].sha.clone().unwrap();
    assert_eq!(ctx.peers_green.get("pr"), Some(&sha));
    let ev: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='gate' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))?)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&ev).unwrap()["peers"]["pr"], sha.as_str());
    ctx.peers[0].sha = Some("f".repeat(40)); // the peer moved since
    rec.0.lock().unwrap().insert(0, "fail gate".into());
    let red = app.run_gate("P-1", &mut ctx, GateKind::Green).await.unwrap();
    assert!(red[0].output.starts_with(&format!("pr moved {}→ffffffffffff since the last green gate\n", &sha[..12])), "{}", red[0].output);
    assert_eq!(ctx.peers_green.get("pr"), Some(&sha), "a red gate keeps the last green shas");
}

#[tokio::test]
async fn gate_events_name_the_repo_only_with_writable_peers() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let last = |app: &App| -> Value {
        let ev: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='gate' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))?)).unwrap();
        serde_json::from_str(&ev).unwrap()
    };
    let r = GateResult { name: "lint".into(), ok: true, output: String::new() };
    app.gate_event_in("P-1", &ctx, "pr", &r).unwrap();
    assert!(last(&app).get("repo").is_none(), "a read-only peer leaves the event as it was");
    ctx.peers[0].state = Some(Default::default());
    app.gate_event_in("P-1", &ctx, "pr", &r).unwrap();
    assert_eq!(last(&app)["repo"], "pr");
    app.gate_event("P-1", &ctx, &r).unwrap();
    assert_eq!(last(&app)["repo"], ctx.repo.as_deref().unwrap(), "the plain form names the primary");
    let primary = ctx.repo.clone().unwrap();
    assert_eq!(app.gate_spec_for("P-1", &ctx, &primary).unwrap().target, None);
    assert_eq!(app.gate_spec_for("P-1", &ctx, "pr").unwrap().target.as_deref(), Some("pr"));
    assert!(app.gate_spec_for("P-1", &ctx, "nope").is_err());
}

#[tokio::test]
async fn a_peers_green_gate_does_not_record_the_peer_shas() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert!(!app.run_gate_in("P-1", &mut ctx, "pr", GateKind::Green).await.unwrap().is_empty());
    assert!(ctx.peers_green.is_empty(), "only the primary's gate says what the peers were at");
    app.run_gate("P-1", &mut ctx, GateKind::Green).await.unwrap();
    assert!(!ctx.peers_green.is_empty());
}

#[test]
fn agents_are_told_where_to_read_each_peer() {
    let sha = "c".repeat(40);
    let ctx = Ctx { peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some(sha.clone()), ..Default::default() }], ..Default::default() };
    let mut input = json!({"chunk": 1});
    add_peer_context(&mut input, &ctx, false);
    assert_eq!(input["peers"], json!([{"repo": "pr", "ref": "master", "sha": sha, "path": "/peers/pr", "read": format!("git -C /refs/pr show {sha}:<path>")}]));
    let note = input["peers_note"].as_str().unwrap();
    assert!(note.contains("`path` (/peers/<repo>, read-only)") && note.contains("committed") && !note.contains("no new mount"), "{note}");
    // In a peer chunk the primary has no /peers checkout: only its `read` command.
    let ctx = Ctx { repo: Some("atlas".into()), chunk_repo: Some("pr".into()),
        main: RepoState { branch: Some("dat/P-1".into()), ..Default::default() }, ..ctx };
    let mut input = json!({"chunk": 1});
    add_peer_context(&mut input, &ctx, false);
    assert_eq!(input["peers"], json!([{"repo": "atlas", "branch": "dat/P-1", "read": "git -C /refs/atlas show dat/P-1:<path>"}]));
    let mut plain = json!({"chunk": 1});
    add_peer_context(&mut plain, &Ctx::default(), false);
    assert_eq!(plain, json!({"chunk": 1}), "a run without peers gets nothing new");
}
