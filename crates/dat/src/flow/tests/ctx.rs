use super::*;

#[test]
fn missing_tests_go_to_the_test_author() {
    use serde_json::json;
    let fs = [json!({"id": "a", "fix_by": "test_author"}), json!({"id": "b"}), json!({"id": "c", "fix_by": "implementer"})];
    let ids = |r: Vec<(&str, Vec<serde_json::Value>)>| r.into_iter()
        .map(|(role, f)| (role.to_string(), f.iter().map(|f| f["id"].as_str().unwrap().to_string()).collect::<Vec<_>>()))
        .collect::<Vec<_>>();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(ids(super::route_findings(&fs, "implementer")),
        [("test_author".to_string(), s(&["a"])), ("implementer".to_string(), s(&["b", "c"]))]);
    // The test review loop: everything is already the test author's, in one job.
    assert_eq!(ids(super::route_findings(&fs, "test_author")), [("test_author".to_string(), s(&["a", "b", "c"]))]);
    assert!(super::route_findings(&fs[1..], "implementer").iter().all(|(r, _)| *r == "implementer"));
}

#[test]
fn replan_carries_finished_chunks() {
    let mut ctx = super::Ctx { chunk_idx: 2, ..Default::default() };
    ctx.plan = Some(serde_json::json!({"chunks": [{"id": "c1"}, {"id": "c2"}, {"id": "c3"}]}));
    ctx.done_chunks = vec![serde_json::json!({"id": "old"})];
    let ids: Vec<_> = super::done_chunks(&ctx).iter().map(|c| c["id"].to_string()).collect();
    assert_eq!(ids, ["\"old\"", "\"c1\"", "\"c2\""]);
    ctx.chunk_idx = 0; // plan-review corrections: nothing built yet
    assert_eq!(super::done_chunks(&ctx).len(), 1);
}

/// ADR 0021: each lead action allowed and refused by the invariants.
#[test]
fn chunk_lead_actions_are_held_to_the_invariants() {
    use super::{lead_allows, AuthorRole, ChunkLead, LeadAction, LeadStep, ReplanKind};
    use serde_json::json;
    let behaviour = json!({"id": "c1"});
    let refactor = json!({"id": "c1", "refactor": true});
    let none = ChunkLead::default();
    let retry = |step| LeadAction::Retry { step, note: "n".into() };
    let route = |role| LeadAction::Route { role, findings: vec![json!({"id": "f"})] };
    // Invariant 2: nothing reaches the implementer before the tests are approved.
    for step in ["write_tests", "review_tests"] {
        assert!(lead_allows(&retry(LeadStep::Implement), &behaviour, step, &none).unwrap_err().contains("approved"));
        assert!(lead_allows(&route(AuthorRole::Implementer), &behaviour, step, &none).is_err());
        assert!(lead_allows(&route(AuthorRole::TestAuthor), &behaviour, step, &none).is_ok());
    }
    assert!(lead_allows(&retry(LeadStep::Implement), &behaviour, "review_code", &none).is_ok());
    assert!(lead_allows(&route(AuthorRole::Implementer), &behaviour, "tests_approved", &none).is_ok());
    assert!(lead_allows(&retry(LeadStep::Implement), &json!({"tests": false}), "write_tests", &none).is_ok(), "no tests to approve");
    // A step is retried once per chunk.
    let retried = ChunkLead { retried: vec![LeadStep::WriteTests], ..Default::default() };
    assert!(lead_allows(&retry(LeadStep::WriteTests), &behaviour, "write_tests", &retried).is_err());
    assert!(lead_allows(&retry(LeadStep::WriteTests), &behaviour, "write_tests", &none).is_ok());
    assert!(lead_allows(&LeadAction::Route { role: AuthorRole::TestAuthor, findings: vec![] }, &behaviour, "review_code", &none).is_err());
    // Only refactor → behaviour.
    let reclassify = LeadAction::Reclassify { reason: "r".into() };
    assert!(lead_allows(&reclassify, &refactor, "write_tests", &none).is_ok());
    assert!(lead_allows(&reclassify, &behaviour, "write_tests", &none).is_err());
    for a in [LeadAction::RequestReplan { kind: ReplanKind::MergeNext, reason: "r".into() }, LeadAction::Escalate { reason: "r".into() }] {
        assert!(lead_allows(&a, &behaviour, "write_tests", &none).is_ok());
    }
    // There is no action that passes a chunk, and no retry of a review (invariants 1, 3).
    for p in [json!({"action": "done"}), json!({"action": "expect_red"}), json!({"action": "retry", "step": "review_code", "note": "n"})] {
        assert!(serde_json::from_value::<LeadAction>(p).is_err());
    }
    let a: LeadAction = serde_json::from_value(json!({"action": "request_replan", "kind": "merge_next", "reason": "r", "note": ""})).unwrap();
    assert_eq!(a, LeadAction::RequestReplan { kind: ReplanKind::MergeNext, reason: "r".into() });
}

#[test]
fn a_uat_skill_falls_back_to_the_local_profile_per_repo_first() {
    let tmp = tempfile::tempdir().unwrap();
    let w = |p: &str, t: &str| { let f = tmp.path().join(p); std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, t).unwrap(); };
    assert_eq!(local_skill(tmp.path(), "vp", "dbg"), None);
    w("dbg/SKILL.md", "shared");
    assert_eq!(local_skill(tmp.path(), "vp", "dbg").as_deref(), Some("shared"));
    w("vp/dbg/SKILL.md", "vp only");
    assert_eq!(local_skill(tmp.path(), "vp", "dbg").as_deref(), Some("vp only"));
    assert_eq!(local_skill(tmp.path(), "vp", "../dbg"), None);
}

#[test]
fn old_records_round_trip_value_equal() {
    for f in ["local", "worker", "peered", "review"] {
        let text = std::fs::read_to_string(format!("{}/tests/fixtures/ctx/{f}.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let old: Value = serde_json::from_str(&text).unwrap();
        let ctx: Ctx = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(&ctx).unwrap(), old, "{f}");
    }
}

#[test]
fn ctx_and_repo_state_keys_do_not_overlap() {
    // A later Ctx field named like a RepoState field would shadow it in the flattened record.
    let own = ["package", "instructions", "lead_output", "issue", "repo", "acceptance", "fields", "answers", "brief", "plan",
        "feedback", "chunk_idx", "chunk_step", "chunk_repo", "existing_pr", "planning_rounds", "next_check", "inbox", "sticky", "note",
        "review", "self_review", "worker", "host", "host_choice", "host_wait", "worktree_intent", "remote_op", "stopped_op",
        "put_back", "put_back_paths", "offline_since", "peers", "peers_fixed", "peers_green", "peers_stale", "done_chunks", "route", "suspension"];
    let repo = ["worktree", "source", "branch", "base_sha", "baseline_ok", "chunk_base", "synced_sha", "pushed_sha", "remote_tip",
        "publishing", "pr", "pr_body", "pr_title", "pr_commented", "pr_seen", "ci_since", "ci_seen", "ci_waived", "ci_fix", "linked", "merged", "closed"];
    let ctx = Ctx {
        route: Some(Route::Quick),
        suspension: Suspension::of(IssueState::WaitingQuota, None, &json!({})),
        chunk_repo: Some("pr".into()),
        stopped_op: Some(StoppedOp::default()),
        put_back: BTreeMap::from([("r".to_string(), 1)]),
        put_back_paths: BTreeMap::from([("r".to_string(), vec!["f".to_string()])]),
        peers: vec![Peer::default()],
        peers_fixed: true,
        peers_green: BTreeMap::from([("p".to_string(), "s".to_string())]),
        peers_stale: true,
        main: RepoState {
            worktree: Some("w".into()), source: Some("s".into()), branch: Some("b".into()), base_sha: Some("b".into()),
            baseline_ok: Some(true), chunk_base: Some("c".into()), synced_sha: Some("s".into()), pushed_sha: Some("p".into()),
            remote_tip: Some("r".into()), publishing: Some("p".into()), pr: Some(Pr { id: 1, url: "u".into() }),
            pr_body: Some("b".into()), pr_title: Some("t".into()), pr_commented: true, pr_seen: vec!["c".into()], ci_since: 1, ci_seen: true, ci_waived: true,
            ci_fix: Some(("a".into(), "b".into())), linked: true, merged: true, closed: true,
        },
        ..Default::default()
    };
    let v = serde_json::to_value(&ctx).unwrap();
    let keys: std::collections::BTreeSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys.len(), own.len() + repo.len());
    assert_eq!(keys, own.iter().chain(repo.iter()).copied().collect());
    let state = serde_json::to_value(&ctx.main).unwrap();
    assert_eq!(state.as_object().unwrap().len(), repo.len());
}

#[test]
fn a_writable_peer_holds_its_own_state() {
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    ctx.main.branch = Some("feat/A-1".into());
    ctx.peers = vec![
        Peer { repo: "pr".into(), ..Default::default() },
        Peer { repo: "web".into(), state: Some(RepoState { branch: Some("feat/A-1".into()), ..Default::default() }), ..Default::default() },
    ];
    assert_eq!(ctx.repos().iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["atlas", "web"]);
    assert!(ctx.has_writable_peers());
    let v = serde_json::to_value(&ctx).unwrap();
    assert_eq!(v["branch"], "feat/A-1");
    assert!(v["peers"][0].get("state").is_none() && v["peers"][0].get("rw").is_none());
    assert_eq!(v["peers"][1]["state"]["branch"], "feat/A-1");
}

#[test]
fn the_pr_body_and_comment_name_the_peers_tested_with() {
    let peers = vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("b".repeat(40)), ..Default::default() }];
    let green = std::collections::BTreeMap::from([("pr".to_string(), "a".repeat(40))]);
    assert_eq!(with_tested_with("Body", &peers, &green), format!("Body\n\n### Tested with\n\n- pr @ master ({})\n", "a".repeat(12)));
    assert_eq!(with_tested_with("Body", &[], &green), "Body");
}

#[test]
fn linked_body_is_exact() {
    let pr = |r: &str| (r.to_string(), Pr { id: 1, url: format!("local://{r}/pr/1") });
    let repos = [pr("atlas"), pr("pr"), pr("web")];
    let order = ["pr".to_string(), "atlas".to_string()];
    let tested = format!("### Tested with\n\n- db @ master ({})\n", "a".repeat(12));
    assert_eq!(linked_body("Body", "atlas", &repos, Some((&order, "pr's API goes first.")), &tested), format!("Body\n\n\
        ### Related MRs\n\n- pr: local://pr/pr/1\n- web: local://web/pr/1\n\n\
        ### Merge order\n\n1. pr\n2. atlas\n\npr's API goes first.\n\n\
        ### Tested with\n\n- db @ master ({})\n", "a".repeat(12)));
    assert_eq!(linked_body("Body", "atlas", &repos[..2], None, ""), "Body\n\n### Related MRs\n\n- pr: local://pr/pr/1\n");
}

#[test]
fn done_closes_the_current_inbox_card_too() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(dat_core::schema::SCHEMA).unwrap();
        c.execute_batch("INSERT INTO issues (key, state, created_at, updated_at) VALUES ('T-1', 'PLANNING', 0, 0);
            INSERT INTO inbox (id, team_id, kind, state, created_at) VALUES
            ('current', 'T-1', 'local_review', 'open', 0),
        ('old', 'T-1', 'needs_info', 'open', 0),
        ('pr', 'T-1', 'pr_ready', 'open', 0),
        ('other', 'T-2', 'local_review', 'open', 0);").unwrap();
    let ctx = super::Ctx { inbox: Some("current".into()), ..Default::default() };
    let state = |id: &str| c.query_row("SELECT state FROM inbox WHERE id=?1", [id], |r| r.get::<_, String>(0)).unwrap();
    super::write_state(&c, "T-1", IssueState::Planning, IssueState::LocalReview, None, &ctx, None).unwrap();
    assert_eq!(state("old"), "closed");
    assert_eq!(state("current"), "open");
    assert_eq!(state("pr"), "open");
    super::write_state(&c, "T-1", IssueState::LocalReview, IssueState::Done, None, &ctx, None).unwrap();
    assert_eq!(state("current"), "closed");
    assert_eq!(state("pr"), "closed");
    assert_eq!(state("other"), "open");
}

#[test]
fn input_digest_ignores_gate_output() {
    use serde_json::json;
    let a = super::input_digest(&json!({"chunk": 1, "brief": "b", "failing": "t1 failed in 3.1s"}));
    let b = super::input_digest(&json!({"chunk": 1, "brief": "b", "failing": "t1 failed in 2.9s"}));
    assert_eq!(a, b, "a restarted step's re-run gates still find the kept outcome");
    assert_ne!(a, super::input_digest(&json!({"chunk": 2, "brief": "b", "failing": ""})));
}

/// Grill round 4: a stack service may have left a root-owned file since the last gate,
/// which `git add -A` can't read: the box is swept before the job-start snapshot.
#[tokio::test]
async fn the_job_start_snapshot_comes_after_a_sweep() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "shell:\n  vcs: local\n  stack: {compose: c.yml, service: app, agent_shell: true}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let ctx = Ctx { repo: Some("shell".into()), main: RepoState { worktree: Some(tmp.path().join("wt")), ..Default::default() }, ..Default::default() };
    let ws = crate::config::Workspace { mode: "ro".into(), writable: vec!["tests/qa".into()], ..Default::default() };
    let exec = Recording(Mutex::new(vec![]));
    let base = app.readonly_base("S-1", &ctx, &exec, &tmp.path().join("wt"), "f00d", &ws).await.unwrap();
    assert_eq!(base.as_deref(), Some("7ree"));
    assert_eq!(*exec.0.lock().unwrap(), ["sweep S-1", "git SnapshotTree"]);
}

/// Grill round 4 (Codex R3-N1): a resumed op of a `mode: ro` role puts back to the base it
/// took when it started (saved with the op), never to a snapshot taken after its job ran.
#[test]
fn a_resumed_op_keeps_its_readonly_base() {
    let ws = |mode: &str| crate::config::Workspace { mode: mode.into(), ..Default::default() };
    let r = RemoteOp { op: "o".into(), readonly_base: Some("7ree".into()), ..Default::default() };
    assert_eq!(kept_readonly_base(Some(&r), &ws("ro")), Some(Some("7ree".into())));
    assert_eq!(kept_readonly_base(None, &ws("ro")), None, "a new job takes it now");
    assert_eq!(kept_readonly_base(Some(&r), &ws("rw")), None, "a checkpoint can be taken again");
    // Saved before the field existed: no base, so no put-back, rather than a wrong one.
    let old: RemoteOp = serde_json::from_str(r#"{"op":"o","job":"j","role":"qa","credential":"c","outcome":null}"#).unwrap();
    assert_eq!(kept_readonly_base(Some(&old), &ws("ro")), Some(None));
    let saved: RemoteOp = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
    assert_eq!(saved.readonly_base.as_deref(), Some("7ree"), "it is saved with the op");
}

#[test]
fn readonly_specs_per_mode() {
    let ws = |mode: &str, ro: &[&str], w: &[&str]| crate::config::Workspace { mode: mode.into(),
        readonly: ro.iter().map(|s| s.to_string().into()).collect(), writable: w.iter().map(|s| s.to_string().into()).collect(), ..Default::default() };
    assert_eq!(super::readonly_specs(&ws("rw", &["tests/"], &[])), ["tests"]);
    assert_eq!(super::readonly_specs(&ws("ro", &[], &["tests/qa/"])), [":/", ":(exclude)tests/qa"]);
    assert!(super::readonly_specs(&ws("rw", &[], &[])).is_empty());
    assert!(super::readonly_specs(&ws("none", &["x"], &[])).is_empty());
}

/// Glob layouts spec §4: `Glob(g)` → `:(glob)g`; `AllBut(g)` → `:/` + `:(exclude,glob)g`,
/// the same files as the test author's normalised `mode: ro, writable: [Glob]`.
#[test]
fn readonly_specs_for_globs() {
    use crate::config::{Workspace, WsPath};
    let g = || "**/*_test.go".to_string();
    let ws = |mode: &str, readonly: Vec<WsPath>, writable: Vec<WsPath>| Workspace { mode: mode.into(), readonly, writable };
    assert_eq!(super::readonly_specs(&ws("rw", vec![WsPath::Glob(g())], vec![])), [":(glob)**/*_test.go"]);
    assert_eq!(super::readonly_specs(&ws("rw", vec![WsPath::AllBut(g())], vec![])), [":/", ":(exclude,glob)**/*_test.go"]);
    assert_eq!(super::readonly_specs(&ws("ro", vec![], vec![WsPath::Glob(g()), "qa".into()])),
        [":/", ":(exclude,glob)**/*_test.go", ":(exclude)qa"]);
    // Fail closed: what no pathspec can exclude stays read-only.
    assert_eq!(super::readonly_specs(&ws("ro", vec![], vec![WsPath::AllBut(g())])), [":/"]);
}

/// Glob layouts spec §5.2: no mount stops a glob role, so its read-only files are put back
/// after every job, `agent_shell` or not; a directory role's only with `agent_shell`.
#[tokio::test]
async fn put_back_runs_without_agent_shell_only_for_glob_roles() {
    use crate::config::{Workspace, WsPath};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "go:\n  vcs: local\n  layout: {src: '.', tests: '**/*_test.go'}\nplain:\n  vcs: local\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let wt = tmp.path().join("wt");
    let base = async |repo: &str, ws: &Workspace| {
        let ctx = Ctx { repo: Some(repo.into()), main: RepoState { worktree: Some(wt.clone()), ..Default::default() }, ..Default::default() };
        let exec = Recording(Mutex::new(vec![]));
        let b = app.readonly_base("S-1", &ctx, &exec, &wt, "f00d", ws).await.unwrap();
        (b, exec.0.into_inner().unwrap())
    };
    let go = app.profile.repos["go"].clone();
    let implementer = go.workspace(&Workspace { mode: "rw".into(), readonly: vec!["{tests}".into()], writable: vec![] }).unwrap();
    assert_eq!(base("go", &implementer).await, (Some("f00d".into()), vec![]), "the checkpoint");
    let author = go.workspace(&Workspace { mode: "rw".into(), readonly: vec!["{src}".into()], writable: vec![] }).unwrap();
    assert_eq!(author.writable, [WsPath::Glob("**/*_test.go".into())]);
    assert_eq!(base("go", &author).await, (Some("7ree".into()), vec!["sweep S-1".into(), "git SnapshotTree".into()]), "the job start");
    let dirs = Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] };
    assert_eq!(base("plain", &dirs).await, (None, vec![]), "a mount keeps a directory");
    let qa = Workspace { mode: "ro".into(), readonly: vec![], writable: vec!["tests/qa".into()] };
    assert_eq!(base("plain", &qa).await, (None, vec![]));
}

/// Grill round 1, F: a glob role's failed put-back discards the job's work (back to its
/// checkpoint) before the error, so a retry's snapshot can't adopt it; a directory role's
/// failure stays as it was.
#[tokio::test]
async fn a_failed_put_back_discards_a_glob_jobs_work() {
    use crate::config::{Workspace, WsPath};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "plain:\n  vcs: local\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let wt = tmp.path().join("wt");
    let author = Workspace { mode: "ro".into(), readonly: vec![], writable: vec![WsPath::Glob("**/*_test.go".into())] };
    let exec = Recording(Mutex::new(vec!["fail put_back".into()]));
    let e = app.put_back_or_discard("S-1", &exec, &wt, "7ree", "test_author", &author, Some(&"c".repeat(40))).await.unwrap_err();
    assert!(format!("{e:#}").contains("discarded"), "{e:#}");
    assert!(exec.0.lock().unwrap().iter().any(|r| r.starts_with("git ResetTo")), "{:?}", exec.0.lock().unwrap());
    let dirs = Workspace { mode: "ro".into(), readonly: vec![], writable: vec!["tests/qa".into()] };
    let exec = Recording(Mutex::new(vec!["fail put_back".into()]));
    assert!(app.put_back_or_discard("S-1", &exec, &wt, "7ree", "qa", &dirs, Some(&"c".repeat(40))).await.is_err());
    assert!(!exec.0.lock().unwrap().iter().any(|r| r.starts_with("git ResetTo")), "a directory role as before");
}

/// Grill round 1, L: a gate finding names the tests directory, never a glob.
#[test]
fn gate_findings_name_no_glob() {
    let repo = |l: &str| serde_yaml::from_str::<profile::Repo>(&format!("vcs: local\nlayout: {l}")).unwrap();
    assert_eq!(super::tests_file(&repo("{src: '.', tests: '**/*_test.go'}")), "tests");
    assert_eq!(super::tests_file(&repo("{src: app, tests: spec}")), "spec");
}

/// Grill round 2, item 4: a run saved before `remote_tip` that published its own branch
/// (`pushed_sha` only) keeps leasing against that branch after a rebase clears `pushed_sha`.
#[test]
fn a_rebase_keeps_a_legacy_runs_lease() {
    let (c, onto) = ("c".repeat(40), "d".repeat(40));
    let mut legacy: Ctx = serde_json::from_value(json!({"pushed_sha": c, "base_sha": "b".repeat(40), "branch": "dat-K-1"})).unwrap();
    assert_eq!(legacy.main.remote_tip, None);
    super::rebased(&mut legacy.main, &onto, false);
    assert_eq!((legacy.main.pushed_sha.as_deref(), legacy.main.remote_tip.as_deref(), legacy.main.base_sha.as_deref()), (None, Some(c.as_str()), Some(onto.as_str())));
    assert_eq!(super::push_lease(&legacy.main, false).as_deref(), Some(c.as_str()));
    // A continued PR's branch holds `onto`; a run that never pushed still must not find one.
    let mut pr = Ctx { existing_pr: Some(json!({"branch": "feature/x"})), main: RepoState { remote_tip: Some(c.clone()), ..Default::default() }, ..Default::default() };
    super::rebased(&mut pr.main, &onto, true);
    assert_eq!(pr.main.remote_tip.as_deref(), Some(onto.as_str()));
    let mut fresh = Ctx::default();
    super::rebased(&mut fresh.main, &onto, false);
    assert_eq!(super::push_lease(&fresh.main, false), None);
}

/// Grill round 2, item 5: a push that went through before a crash lost the ctx save is
/// recognised on the retry from the recorded intent: the lease becomes what was pushed. A
/// remote tip that isn't the intended commit changes nothing.
#[test]
fn an_interrupted_push_is_adopted_from_its_intent() {
    let (old, pushed) = ("a".repeat(40), "c".repeat(40));
    let mut ctx = Ctx { main: RepoState { remote_tip: Some(old.clone()), publishing: Some(pushed.clone()), ..Default::default() }, ..Default::default() };
    let saved: Ctx = serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
    assert_eq!(saved.main.publishing.as_deref(), Some(pushed.as_str()), "the intent is saved with the run");
    super::adopt_interrupted_push(&mut ctx.main, Some(&"e".repeat(40)));
    assert_eq!((ctx.main.remote_tip.as_deref(), ctx.main.publishing.is_none()), (Some(old.as_str()), true), "someone else's commit: no adoption");
    ctx.main.publishing = Some(pushed.clone());
    super::adopt_interrupted_push(&mut ctx.main, Some(&pushed));
    assert_eq!((ctx.main.remote_tip.as_deref(), ctx.main.publishing.is_none()), (Some(pushed.as_str()), true));
    let mut none = Ctx { main: RepoState { remote_tip: Some(old.clone()), ..Default::default() }, ..Default::default() };
    super::adopt_interrupted_push(&mut none.main, Some(&pushed));
    assert_eq!(none.main.remote_tip.as_deref(), Some(old.as_str()), "no intent, nothing to adopt");
}

/// Grill round 1, A/B: the push lease is what the run knows, never a tracking ref.
#[test]
fn the_push_lease_is_what_the_run_knows() {
    assert_eq!(super::push_lease(&RepoState::default(), false), None, "a new branch must not exist");
    assert_eq!(super::push_lease(&RepoState { remote_tip: Some("a".into()), pushed_sha: Some("b".into()), ..Default::default() }, false).as_deref(), Some("a"));
    // Saved before `remote_tip`: the last push, else a continued PR's base.
    assert_eq!(super::push_lease(&RepoState { pushed_sha: Some("b".into()), ..Default::default() }, false).as_deref(), Some("b"));
    assert_eq!(super::push_lease(&RepoState { base_sha: Some("c".into()), ..Default::default() }, true).as_deref(), Some("c"));
    assert_eq!(super::push_lease(&RepoState { base_sha: Some("c".into()), ..Default::default() }, false), None);
    let old: Ctx = serde_json::from_value(json!({"pushed_sha": "b"})).unwrap();
    assert_eq!(old.main.remote_tip, None);
}

/// Glob layouts spec §5.2: a glob role whose changes were put back is told in its next job.
#[test]
fn a_put_back_is_noted_for_the_roles_next_job() {
    let mut ctx = Ctx::default();
    let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(!super::note_put_back(&mut ctx, "implementer", 0, &[]), "nothing to note");
    assert!(super::note_put_back(&mut ctx, "implementer", 2, &[]));
    assert!(!super::note_put_back(&mut ctx, "implementer", 2, &[]), "unchanged");
    assert_eq!(ctx.put_back.get("implementer"), Some(&2));
    let saved: Ctx = serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
    assert_eq!(saved.put_back.get("implementer"), Some(&2), "it is saved with the run");
    assert!(super::put_back_note(2, &[]).starts_with("2 file(s) outside your own"));
    assert!(super::put_back_note(2, &[]).contains("or a stack service's"), "neutral: a service may have made them (Grill round 1, I)");
    // The guard's (redacted) names go with the count, and the note says dat's guard
    // put them back and that dat, not the role, stages and commits.
    assert!(super::note_put_back(&mut ctx, "implementer", 2, &names(&[".gitignore"])), "names changed");
    let saved: Ctx = serde_json::from_value(serde_json::to_value(&ctx).unwrap()).unwrap();
    assert_eq!(saved.put_back_paths.get("implementer"), Some(&names(&[".gitignore"])));
    let note = super::put_back_note(1, &names(&[".gitignore"]));
    assert!(note.contains("put back by dat's guard") && note.contains(": .gitignore."), "{note}");
    // Round 6, M2: the count may include the git put-back's files, which have no names.
    let note = super::put_back_note(3, &names(&[".gitignore"]));
    assert!(note.contains("ended, including: .gitignore."), "{note}");
    assert!(note.contains("dat stages and commits") && note.contains("not a git index"), "{note}");
    let many: Vec<String> = (0..25).map(|i| format!("f{i}_test.go")).collect();
    assert!(super::put_back_note(25, &many).contains("f19_test.go and 5 more"), "{}", super::put_back_note(25, &many));
    assert!(super::note_put_back(&mut ctx, "implementer", 0, &[]), "a clean job clears it");
    assert!(ctx.put_back.is_empty() && ctx.put_back_paths.is_empty());
    let v = serde_json::to_value(&ctx).unwrap();
    assert!(v.get("put_back").is_none() && v.get("put_back_paths").is_none(), "absent when empty");
}

#[test]
fn recover_removes_only_this_roots_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let id = crate::runner::root_id(root).unwrap();
    let path = root.display();
    let ps = format!("a\t{id}\t{path}\nb\t\t{path}/\nc\t\t\nd\tsomeone-else\t{path}\ne\t\t/another/root\nf\t\trelative/path\n");
    assert_eq!(super::jobs_to_recover(root, &ps), ["a", "b", "c"]);
}

/// One run's damaged checkout is that run's problem: the others are still put back and dat starts.
#[test]
fn a_damaged_checkout_escalates_only_its_run() {
    let tmp = tempfile::tempdir().unwrap();
    super::profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\n");
    let app = super::test_app(tmp.path(), super::profile::load(tmp.path(), "t").unwrap(), super::db::open(&tmp.path().join("data/state.db")).unwrap());
    let wt = |key: &str| tmp.path().join("data/worktrees").join(key);
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    super::sh_git(&src, &["init", "-q", "-b", "main"]);
    std::fs::write(src.join("a"), "committed").unwrap();
    super::sh_git(&src, &["add", "."]);
    super::sh_git(&src, &["commit", "-qm", "init"]);
    for key in ["BAD-1", "BAD-2", "OK-1", "ROW-1"] {
        let issue: super::Issue = serde_json::from_value(serde_json::json!({"key": key, "summary": "s"})).unwrap();
        app.db(|c| super::enqueue(c, &issue, "test")).unwrap();
        crate::git::prepare(&src, &wt(key), &format!("w-{key}"), "main").unwrap();
        std::fs::write(wt(key).join("a"), "half-written").unwrap();
        let mut ctx = super::Ctx { repo: Some("calc".into()), ..Default::default() };
        ctx.main.worktree = Some(wt(key));
        let state = if key == "BAD-2" { IssueState::LocalReview } else { IssueState::Planning };
        app.save_unchecked(key, IssueState::Detected, state, None, &ctx).unwrap();
        if key.starts_with("BAD") { std::fs::write(src.join(".git/worktrees").join(key).join("HEAD"), "garbage").unwrap(); }
    }
    app.db(|c| Ok(c.execute("UPDATE issues SET ctx='not json' WHERE key='ROW-1'", [])?)).unwrap();

    for _ in 0..2 { app.reset_checkouts().unwrap(); } // dat restarted twice
    let (state, prev, ctx) = app.load("BAD-1").unwrap();
    assert_eq!((state, prev), (IssueState::Escalated, Some(IssueState::Planning)));
    assert!(ctx.suspension.unwrap().reason.contains("is damaged"));
    let cards: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM inbox WHERE state='open'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(cards, 1, "one card, however often dat restarts");
    assert_eq!(app.load("BAD-2").unwrap().0, IssueState::LocalReview, "still waits for its answer");
    assert_eq!(app.load("OK-1").unwrap().0, IssueState::Planning);
    assert_eq!(std::fs::read_to_string(wt("OK-1").join("a")).unwrap(), "committed");
}

/// Asking a tracker that never answers happens beside the loop, one pass at a time.
#[tokio::test]
async fn polls_run_beside_the_loop_one_at_a_time() {
    let tmp = tempfile::tempdir().unwrap();
    super::profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\n");
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jira = |base: String| super::Tracker::Jira { http: reqwest::Client::new(), base, email: "e".into(), token: "t".into(), me: "m".into() };
    let mut app = super::test_app(tmp.path(), super::profile::load(tmp.path(), "t").unwrap(), super::db::open(&tmp.path().join("data/state.db")).unwrap());
    app.tracker = jira(format!("http://{}", silent.local_addr().unwrap()));
    let app = std::sync::Arc::new(app);
    let mut polling = None;
    app.poll_beside(&mut polling);
    let first = polling.as_ref().unwrap().id();
    let (_held, _) = silent.accept().await.unwrap(); // it asked, and waits
    app.poll_beside(&mut polling);
    assert_eq!(polling.as_ref().unwrap().id(), first, "the pass that waits is the only one");
    polling.as_ref().unwrap().abort();
    let _ = polling.as_mut().unwrap().await;
    app.poll_beside(&mut polling);
    assert_ne!(polling.as_ref().unwrap().id(), first, "the next one runs once it ended");
    polling.unwrap().abort();
}

#[test]
fn boxes_only_live_in_gate_states() {
    use IssueState::*;
    for s in [Planning, Chunks, CodeReview, Verify] { assert!(needs_box(s), "{s:?}"); }
    for s in [Detected, Triage, NeedsInfo, PlanReview, LocalReview, PrDraft, CiWait, Uat, PrReady, PrMonitor, Done, Escalated, WaitingQuota,
              ReviewContext, ReviewLoop, MyReview, ReviewWatch] { assert!(!needs_box(s), "{s:?}"); }
}

#[test]
fn laptop_only_states_never_need_the_worker() {
    use IssueState::*;
    // Spec §5.6's `settle_remote` table: `MY_REVIEW`, `REVIEW_WATCH` and `WAITING_HOST` never
    // contact the worker; `REVIEW_CONTEXT` and `REVIEW_LOOP` settle a pending op first
    // (`a_restarted_serve_leaves_a_review_checkout_as_it_is`).
    for s in [MyReview, ReviewWatch, WaitingHost, WaitingQuota, NeedsInfo, PlanReview, LocalReview, Escalated, Done, CiWait, Uat, PrReady, PrMonitor, Detected] {
        assert!(worker_free(s), "{s:?}");
    }
    for s in [Triage, Planning, Chunks, CodeReview, Verify, PrDraft, ReviewContext, ReviewLoop] {
        assert!(!worker_free(s), "{s:?}");
    }
    let lost = anyhow::Error::new(crate::worker::WorkerLost { worker: "w".into(), secs: 900, last: "refused".into() });
    assert_eq!(crate::host::wait_cause(&lost), Some(("w".into(), "unreachable for 900 s: refused".into())), "the name once, in the note's prefix");
    let mismatch = anyhow::Error::new(crate::worker::VersionMismatch { worker: "w".into(), theirs: crate::worker::proto::Range::exact(0) });
    assert!(crate::host::wait_cause(&mismatch).is_none(), "a protocol mismatch escalates at once");
    assert!(crate::host::wait_cause(&anyhow::anyhow!("run key")).is_none());
    // A failed probe waits, unless the worker speaks another protocol (spec §3.5).
    let failed = probe_failed("w", anyhow::anyhow!("connection refused"));
    assert_eq!(crate::host::wait_cause(&failed).map(|c| c.0), Some("w".into()));
    let mismatch = probe_failed("w", anyhow::Error::new(crate::worker::VersionMismatch { worker: "w".into(), theirs: crate::worker::proto::Range::exact(0) }));
    assert!(crate::host::wait_cause(&mismatch).is_none() && mismatch.is::<crate::worker::VersionMismatch>());
    // Each text names the worker once: the note is "waiting for w: <why>".
    let offline = || anyhow::Error::new(crate::worker::WorkerOffline { worker: "w".into(), why: "relay: host offline".into() });
    assert_eq!(probe_failed("w", offline()).to_string(), "worker w is offline (relay: host offline)");
    assert_eq!(crate::host::wait_cause(&offline()), Some(("w".into(), "offline (relay: host offline)".into())));
    let updating = anyhow::Error::new(crate::worker::WorkerUpdating { worker: "w".into(), why: "updating dat to X".into(), op: None });
    assert_eq!(crate::host::wait_cause(&updating.context("worker w: agent job")), Some(("w".into(), "updating dat to X".into())));
}

#[test]
fn reaper_flag_clears_after_a_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = AtomicBool::new(true);
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _pass = ClearOnDrop(&flag);
        panic!("reaper pass blew up");
    }));
    assert!(r.is_err());
    assert!(!flag.load(Ordering::SeqCst));
}
