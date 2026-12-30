use super::*;

#[tokio::test]
async fn a_red_peer_baseline_goes_back_to_planning() {
    let (_tmp, app, rec, mut ctx) = switch_app().await;
    rec.0.lock().unwrap().insert(0, "fail gate".into());
    let e = app.chunks("P-1", &mut ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("pr: setup failed:"), "{e}");
    // Setup passes, Tests red: back to the manager, naming the repo.
    rec.0.lock().unwrap()[0] = "fail tests".into();
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    assert_eq!(ctx.feedback, ["pr's tests already fail at the run's base, before any change (its Tests baseline is red); plan with that in mind"]);
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().baseline_ok, Some(false));
    // The step died after the red save, before PLANNING was: stepping again still goes there.
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    let (_tmp, app, rec, mut ctx) = switch_app().await;
    rec.0.lock().unwrap().insert(0, "fail tests".into());
    app.make_writable("P-1", &mut ctx).await.unwrap(); // saved red, then the crash
    rec.0.lock().unwrap().remove(0);
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    assert_eq!(ctx.feedback.len(), 1, "told once");
    // Planned and approved again, the chunks run: a known red baseline doesn't bounce twice.
    ctx.feedback.clear();
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
}

#[tokio::test]
async fn a_switch_interrupted_after_the_branch_resumes() {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    let (sha, wt, branch) = (ctx.peers[0].sha.clone().unwrap(), crate::peers::worktree(tmp.path(), "pr", "P-1"), app.profile.branch("P-1"));
    // The branch was made, then the step died before `state` was saved.
    git::start_run_branch(&wt, &branch, &sha).unwrap();
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().branch.as_deref(), Some(branch.as_str()));
    assert_eq!(sh_git(&wt, &["symbolic-ref", "--short", "HEAD"]), branch);
    // Died after `state` was saved, before the baseline: only the baseline runs again.
    ctx.peers[0].state.as_mut().unwrap().baseline_ok = None;
    rec.0.lock().unwrap().clear();
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert_eq!(log_of(&rec, "gate "), ["gate Setup target=pr", "gate Tests target=pr"]);
    assert!(log_of(&rec, "refresh_peer").is_empty());
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().baseline_ok, Some(true));
}

#[tokio::test]
async fn readonly_answer_replans_without_the_repo() {
    let (_tmp, app, _rec, mut ctx) = switch_app().await;
    ctx.peers[0].rw = true;
    ctx.inbox = Some(answered(&app, "P-1", "plan_review", "readonly: pr"));
    assert_eq!(app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap(), IssueState::Planning);
    assert!(ctx.peers[0].readonly && !ctx.peers[0].rw);
    assert_eq!(ctx.feedback, ["Requester: pr stays read-only; don't change it"]);
    ctx.inbox = Some(answered(&app, "P-1", "plan_review", "readonly: nope"));
    assert_eq!(app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap_err().to_string(), "nope is not a peer of this run");
    // The manager sees why, and a chunk there goes back to it.
    let pr = crate::peers::Peer { repo: "pr".into(), readonly: true, ..Default::default() };
    let (r, ctx, rec, _t) = plan_with(vec![pr], vec![plan_of(json!([chunk("1", Some("pr"))])), plan_of(json!([chunk("1", None)]))]).await;
    assert!(r.is_ok(), "{r:?}");
    let inputs = manager_inputs(&rec);
    assert_eq!(inputs[0]["repos"][1]["role"], "peer (read-only, by request)");
    assert_eq!(inputs[1]["feedback"], json!(["Plan rejected: chunk 1 targets pr, which the requester keeps read-only"]));
    // Approved, nothing is switched.
    let (_tmp, app, rec, mut sw) = switch_app().await;
    sw.peers[0].readonly = true;
    sw.plan = ctx.plan;
    app.make_writable("P-1", &mut sw).await.unwrap();
    assert!(sw.peers[0].state.is_none() && log_of(&rec, "refresh_peer").is_empty());
}

#[tokio::test]
async fn readonly_is_refused_for_a_peer_with_commits() {
    let (tmp, app, _rec, mut ctx) = switch_app().await;
    app.make_writable("P-1", &mut ctx).await.unwrap();
    let wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    std::fs::write(wt.join("g"), "work").unwrap();
    sh_git(&wt, &["add", "g"]);
    sh_git(&wt, &["commit", "-qm", "work"]);
    ctx.inbox = Some(answered(&app, "P-1", "plan_review", "readonly: pr"));
    let e = app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, crate::peers::cant_drop("pr"));
    assert!(!ctx.peers[0].readonly && ctx.peers[0].state.is_some());
}

#[tokio::test]
async fn readonly_after_a_red_setup_at_the_switch_detaches_the_peer() {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    let (sha, wt) = (ctx.peers[0].sha.clone().unwrap(), crate::peers::worktree(tmp.path(), "pr", "P-1"));
    rec.0.lock().unwrap().insert(0, "fail gate".into());
    assert!(app.make_writable("P-1", &mut ctx).await.unwrap_err().to_string().starts_with("pr: setup failed:"));
    assert!(ctx.peers[0].state.is_some(), "switched, no commits yet");
    ctx.inbox = Some(answered(&app, "P-1", "escalation", "readonly: pr"));
    assert_eq!(app.waiting_for_me("P-1", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Planning);
    assert!(ctx.peers[0].readonly && ctx.peers[0].state.is_none());
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(sha.as_str()));
    assert_eq!(sh_git(&wt, &["rev-parse", "HEAD"]), sha);
    assert!(std::process::Command::new("git").arg("-C").arg(&wt).args(["symbolic-ref", "-q", "HEAD"]).status().unwrap().code() == Some(1), "detached");
}

#[tokio::test]
async fn peers_rw_marks_a_peer_the_run_already_has() {
    let (tmp, app, _pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let sha = ctx.peers[0].sha.clone();
    rec.0.lock().unwrap().clear();
    ctx.inbox = Some(answered(&app, "P-1", "plan_review", "peers: pr:rw"));
    app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap();
    assert!(ctx.peers[0].rw && !ctx.peers[0].readonly);
    assert_eq!(ctx.peers[0].sha, sha, "its checkout is kept");
    assert!(log_of(&rec, "teardown").is_empty(), "a pre-mark moves nothing");
}

#[tokio::test]
async fn a_remote_branch_from_an_earlier_run_is_adopted_as_the_lease() {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    let (pr, origin, branch) = (tmp.path().join("pr"), tmp.path().join("pr-origin.git"), app.profile.branch("P-1"));
    sh_git(tmp.path(), &["clone", "-q", "--bare", &pr.display().to_string(), &origin.display().to_string()]);
    sh_git(&pr, &["remote", "add", "origin", &origin.display().to_string()]);
    // Not on this run's base: refused before anything moves.
    let older = sh_git(&pr, &["rev-parse", "master~1"]);
    let aside = sh_git(&pr, &["commit-tree", "-p", &older, "-m", "aside", "master~1^{tree}"]);
    sh_git(&pr, &["push", "-q", "origin", &format!("{aside}:refs/heads/{branch}")]);
    let e = app.make_writable("P-1", &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, format!("branch {branch} already exists on pr's remote at {aside}, not on this run's base"));
    assert!(ctx.peers[0].state.is_none() && log_of(&rec, "refresh_peer").is_empty());
    // An ancestor of the base: built on, it is the lease.
    sh_git(&pr, &["push", "-q", "-f", "origin", &format!("{older}:refs/heads/{branch}")]);
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().remote_tip.as_deref(), Some(older.as_str()));
}

#[tokio::test]
async fn rw_premark_switches_at_first_approval() {
    let (_tmp, app, _rec, mut ctx) = switch_app().await;
    ctx.plan = Some(json!({"chunks": [chunk("1", None)]}));
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert!(ctx.peers[0].state.is_none(), "not targeted, not pre-marked: read-only");
    ctx.peers[0].rw = true;
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert!(ctx.peers[0].state.is_some(), "`:rw` switches even when the plan doesn't target it");
}

#[tokio::test]
async fn the_plan_card_names_the_mr_repos() {
    let (_tmp, app, _rec, mut ctx) = switch_app().await;
    let both = ctx.plan.clone().unwrap();
    let card = app.plan_review_card(&ctx, &both).unwrap();
    assert_eq!(card["repos"], "MRs in: atlas, pr");
    assert!(card["how"].as_str().unwrap().ends_with("; `readonly: <repo>` keeps a peer read-only (no MR there)"), "{card}");
    let primary = json!({"chunks": [chunk("1", None)]});
    let card = app.plan_review_card(&ctx, &primary).unwrap();
    assert_eq!(card["repos"], "MRs in: atlas · running only: pr");
    assert!(!card["how"].as_str().unwrap().contains("readonly"));
    ctx.peers[0].rw = true;
    assert_eq!(app.plan_review_card(&ctx, &primary).unwrap()["repos"], "MRs in: atlas, pr");
    let single = Ctx { repo: Some("atlas".into()), ..Default::default() };
    assert!(app.plan_review_card(&single, &json!({"size": "big", "chunks": [chunk("1", None)]})).unwrap().get("repos").is_none());
}

#[tokio::test]
async fn a_light_package_cannot_make_a_peer_writable() {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    crate::packages::create(tmp.path(), "light", "m").unwrap();
    ctx.package = Some(crate::packages::Selection { id: "light".into(), version: 1, subagents: false, claude: true, codex: false });
    let e = app.make_writable("P-1", &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, "writable peers need a team package; answer `readonly: pr`");
    assert!(ctx.peers[0].state.is_none() && log_of(&rec, "refresh_peer").is_empty());
}

#[tokio::test]
async fn an_existing_pr_run_cannot_make_a_peer_writable() {
    let (_tmp, app, rec, mut ctx) = switch_app().await;
    ctx.existing_pr = Some(json!({"id": 7, "branch": "feature/x"}));
    let e = app.make_writable("P-1", &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, "this run continues an existing MR, so pr can't get one; answer `readonly: pr`");
    assert!(ctx.peers[0].state.is_none() && log_of(&rec, "refresh_peer").is_empty());
    // The manager hears it when it plans a chunk there.
    let pr = crate::peers::Peer { repo: "pr".into(), ..Default::default() };
    let (r, _, rec, _t) = plan_with_ctx(vec![pr], vec![plan_of(json!([chunk("1", Some("pr"))])), plan_of(json!([chunk("1", None)]))],
        |c| c.existing_pr = Some(json!({"id": 7, "branch": "feature/x"}))).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(manager_inputs(&rec)[1]["feedback"], json!(["Plan rejected: this run continues an existing MR, so pr can't get one; answer `readonly: pr`"]));
}

#[tokio::test]
async fn an_rw_peer_on_an_existing_pr_run_is_refused_at_plan_check_and_readonly_recovers() {
    let rw = crate::peers::Peer { repo: "pr".into(), rw: true, ..Default::default() };
    let continues = |c: &mut Ctx| c.existing_pr = Some(json!({"id": 7, "branch": "feature/x"}));
    let atlas = || plan_of(json!([chunk("1", None)]));
    // Not targeted, only pre-marked: still refused when the plan is checked; insisting escalates.
    let (r, _, rec, _t) = plan_with_ctx(vec![rw.clone()], vec![atlas(), atlas()], continues).await;
    let refusal = "this run continues an existing MR, so pr can't get one; answer `readonly: pr`";
    assert_eq!(r.unwrap_err().to_string(), format!("manager's plan was rejected twice: {refusal}"));
    assert_eq!(manager_inputs(&rec)[1]["feedback"], json!([format!("Plan rejected: {refusal}")]));
    // `readonly: pr` answered at the escalation keeps it read-only; the next plan goes through.
    let (_tmp, app, _rec, mut ctx) = switch_app().await;
    continues(&mut ctx);
    ctx.peers[0].rw = true;
    ctx.inbox = Some(answered(&app, "P-1", "escalation", "readonly: pr"));
    assert_eq!(app.waiting_for_me("P-1", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Planning);
    assert!(ctx.peers[0].readonly && !ctx.peers[0].rw);
    let (r, ctx, _, _t) = plan_with_ctx(ctx.peers.clone(), vec![atlas()], continues).await;
    assert!(r.is_ok(), "{r:?}");
    assert!(ctx.peers[0].state.is_none());
    // A single-repo run's `readonly:` text stays plan feedback.
    let (_tmp, app, _rec, _) = switch_app().await;
    let mut single = Ctx { repo: Some("atlas".into()), host: Some(Host::Local), inbox: Some(answered(&app, "P-2", "plan_review", "readonly: pr")), ..Default::default() };
    assert_eq!(app.waiting_for_me("P-2", IssueState::PlanReview, &mut single).await.unwrap(), IssueState::Planning);
    assert_eq!(single.feedback, ["Requester's plan review: readonly: pr"]);
}

#[tokio::test]
async fn a_worker_run_makes_a_peer_writable_in_the_workers_clone() {
    let (_tmp, app, rec, mut ctx) = switch_app().await;
    rec.0.lock().unwrap().insert(0, "as worker".into());
    let (sha, branch) = (ctx.peers[0].sha.clone().unwrap(), app.profile.branch("P-1"));
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert_eq!(log_of(&rec, "prepare_peer_worktrees"), [format!("prepare_peer_worktrees pr@{sha}:{branch} reset keep=")], "the switch resets the worker's cached branch");
    let st = ctx.peers[0].state.clone().unwrap();
    assert_eq!((st.base_sha.as_deref(), st.synced_sha.as_deref()), (Some(sha.as_str()), Some(sha.as_str())), "the laptop has the base");
    assert_eq!(st.worktree, Some(crate::peers::worktree_beside(&ctx.main.worktree.clone().unwrap(), "pr", "P-1")), "the worker's path");
}

#[tokio::test]
async fn a_writable_peers_worktree_survives_the_stale_sweep() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = writable_peered(tmp.path(), &app).await;
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert!(crate::peers::worktree(tmp.path(), "pr", "P-1").is_dir());
}

#[tokio::test]
async fn a_peers_answer_cannot_drop_a_writable_peer() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = writable_peered(tmp.path(), &app).await;
    let card = app.inbox_add("P-1", "plan_review", "plan", json!({})).unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='peers: none' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
    ctx.inbox = Some(card);
    let before = ctx.peers.clone();
    let e = app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, "pr has commits for this run (writable); it can't be dropped. Answer `readonly: pr` before the plan is approved, or stop the run");
    assert_eq!(ctx.peers, before);
}

#[tokio::test]
async fn a_refiner_repick_keeps_a_writable_peer() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = writable_peered(tmp.path(), &app).await;
    let before = ctx.peers.clone();
    assert_eq!(app.refiner_peers("P-1", &mut ctx, &json!([])).await.unwrap(), None);
    assert_eq!(ctx.peers, before);
    let dropped: Vec<String> = app.db(|c| Ok(c.prepare("SELECT json_extract(json,'$.repo') FROM events WHERE kind='peers_dropped'")?
        .query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?)).unwrap();
    assert_eq!(dropped, ["pr"]);
    // Another branch for it is refused too.
    assert_eq!(app.refiner_peers("P-1", &mut ctx, &json!([{"repo": "pr", "ref": "other"}])).await.unwrap(), None);
    assert_eq!(ctx.peers, before);
}

#[test]
fn agents_read_a_writable_peer_at_its_branch() {
    let state = RepoState { branch: Some("feat/P-1".into()), ..Default::default() };
    let ctx = Ctx { peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("c".repeat(40)), state: Some(state), ..Default::default() }], ..Default::default() };
    let mut input = json!({"chunk": 1});
    add_peer_context(&mut input, &ctx, false);
    assert_eq!(input["peers"][0]["read"], "git -C /refs/pr show feat/P-1:<path>");
}

#[tokio::test]
async fn a_changed_peer_set_reruns_writable_baselines() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = writable_peered(tmp.path(), &app).await;
    let mut want = ctx.peers.clone();
    want.push(crate::peers::Peer { repo: "atlas".into(), ..Default::default() });
    app.set_peers("P-1", &mut ctx, want).await.unwrap();
    assert_eq!(ctx.peers.len(), 2);
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().baseline_ok, None);
}

#[tokio::test]
async fn the_first_checkout_resolves_the_ref_and_makes_a_detached_peer_worktree() {
    let (tmp, app, pr, _rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let head = crate::worker::testing::git(&pr, &["rev-parse", "master"]);
    assert_eq!((ctx.peers[0].r#ref.as_str(), ctx.peers[0].sha.as_deref()), ("master", Some(head.as_str())));
    let wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    assert_eq!(crate::git::head(&wt).unwrap(), head);
    assert_eq!(app.gate_spec("P-1", &ctx).unwrap().peers[0].wt, wt);
    let mut gone = peered_ctx(tmp.path());
    gone.peers[0].r#ref = "nope".into();
    let e = app.ensure_peer_checkouts("P-2", &mut gone).await.unwrap_err().to_string();
    assert!(e.contains("peer pr: branch nope not found") && e.contains("peers: pr@<branch>"), "{e}");
}

#[tokio::test]
async fn a_moved_or_dirty_peer_is_refreshed_and_a_still_one_is_not() {
    let (tmp, app, pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert!(refreshes(&rec).is_empty(), "nothing moved and the worktree is clean");
    // The branch moves: refreshed to the new head.
    std::fs::write(pr.join("moved.txt"), "x").unwrap();
    sh_git(&pr, &["add", "moved.txt"]);
    sh_git(&pr, &["commit", "-qm", "move"]);
    let new = crate::worker::testing::git(&pr, &["rev-parse", "master"]);
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(new.as_str()));
    assert_eq!(refreshes(&rec), [format!("refresh_peer pr {new}")]);
    let ev: i64 = app.db(|c| Ok(c.query_row("SELECT count(*) FROM events WHERE kind='peer_updated'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(ev, 1);
    // Same sha, but something in the box changed the worktree: refreshed too.
    std::fs::write(crate::peers::worktree(tmp.path(), "pr", "P-1").join("left-by-a-service"), "x").unwrap();
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(refreshes(&rec).len(), 2);
}

/// A refresh that fails part-way (its checkout may have moved) forgets the peer's commit:
/// the next refresh point redoes the whole refresh, even when nothing moved since.
#[tokio::test]
async fn a_failed_refresh_is_redone_at_the_next_refresh_point() {
    let (tmp, app, pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    std::fs::write(pr.join("moved.txt"), "x").unwrap();
    sh_git(&pr, &["add", "moved.txt"]);
    sh_git(&pr, &["commit", "-qm", "move"]);
    let new = crate::worker::testing::git(&pr, &["rev-parse", "master"]);
    rec.0.lock().unwrap().insert(0, "fail refresh_peer".into());
    let e = app.refresh_peers("P-1", &mut ctx).await.unwrap_err().to_string();
    assert!(e.contains("build failed"), "{e}");
    assert_eq!(ctx.peers[0].sha, None, "the commit the box has is unknown");
    // As if the checkout step had moved the worktree before the failure.
    sh_git(&crate::peers::worktree(tmp.path(), "pr", "P-1"), &["checkout", "-q", "--detach", &new]);
    rec.0.lock().unwrap().clear();
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(refreshes(&rec), [format!("refresh_peer pr {new}")]);
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(new.as_str()));
}

/// F29: a sha-less peer whose worktree already exists (its branch changed) is moved through
/// the executor's refresh, never under a running box by a bare checkout.
#[tokio::test]
async fn an_existing_peer_worktree_without_a_sha_goes_through_the_refresh() {
    let (tmp, app, pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    sh_git(&pr, &["checkout", "-qb", "feat"]);
    std::fs::write(pr.join("feat.txt"), "x").unwrap();
    sh_git(&pr, &["add", "feat.txt"]);
    sh_git(&pr, &["commit", "-qm", "feat"]);
    let feat = crate::worker::testing::git(&pr, &["rev-parse", "feat"]);
    ctx.peers[0] = crate::peers::Peer { repo: "pr".into(), r#ref: "feat".into(), sha: None, ..Default::default() };
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(feat.as_str()));
    assert_eq!(refreshes(&rec), [format!("refresh_peer pr {feat}")]);
}

/// With an origin, a gone branch fails the fetch: at the first checkout that still asks for
/// another branch; an origin that can't be reached is the fetch's own error (F20).
#[tokio::test]
async fn a_branch_gone_from_origin_asks_for_another_and_an_unreachable_origin_says_why() {
    let (tmp, app, pr, _rec) = peered_app();
    let clone = tmp.path().join("pr-clone");
    sh_git(tmp.path(), &["clone", "-q", &pr.display().to_string(), &clone.display().to_string()]);
    std::fs::write(tmp.path().join("profiles/t/repos.yaml"), format!(
        "atlas: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n\
         pr: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n",
        tmp.path().join("atlas").display(), clone.display())).unwrap();
    let mut app = app;
    app.profile = profile::load(tmp.path(), "t").unwrap();
    let mut gone = peered_ctx(tmp.path());
    gone.peers[0].r#ref = "nope".into();
    let e = app.ensure_peer_checkouts("P-1", &mut gone).await.unwrap_err().to_string();
    assert!(e.contains("peer pr: branch nope not found") && e.contains("peers: pr@<branch>"), "{e}");
    sh_git(&clone, &["remote", "set-url", "origin", &tmp.path().join("unreachable").display().to_string()]);
    let mut ctx = peered_ctx(tmp.path());
    let e = app.ensure_peer_checkouts("P-2", &mut ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("git fetch origin") && !e.contains("not found;"), "{e}");
}

/// D6 filled the ref with the base branch: naming the peer again without a ref is no change.
#[tokio::test]
async fn restating_a_peer_without_a_ref_changes_nothing() {
    let (tmp, app, _pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let before = ctx.peers.clone();
    ctx.main.baseline_ok = Some(true);
    app.set_peers("P-1", &mut ctx, vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }]).await.unwrap();
    assert_eq!(ctx.peers, before);
    assert_eq!(ctx.main.baseline_ok, Some(true));
    assert!(!rec.0.lock().unwrap().iter().any(|c| c.starts_with("teardown")));
    // Another branch is a change.
    app.set_peers("P-1", &mut ctx, vec![crate::peers::Peer { repo: "pr".into(), r#ref: "feat".into(), sha: None, ..Default::default() }]).await.unwrap();
    assert_eq!(ctx.peers[0].sha, None);
}

/// A peer worktree git can't read is refreshed, and why is logged.
#[tokio::test]
async fn an_unreadable_peer_worktree_is_logged_and_refreshed() {
    let (tmp, app, _pr, rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    std::fs::remove_dir_all(crate::peers::worktree(tmp.path(), "pr", "P-1")).unwrap();
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(refreshes(&rec).len(), 1);
    let ev: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='peer_status_failed'", [], |r| r.get(0))?)).unwrap();
    assert!(ev.contains("\"repo\":\"pr\"") && ev.contains("error"), "{ev}");
}

/// Peers are removed from the run: their worktrees go; a worker run has none to check out.
#[tokio::test]
async fn dropped_peers_lose_their_worktrees() {
    let (tmp, app, _pr, _rec) = peered_app();
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    assert!(wt.is_dir());
    ctx.peers.clear();
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert!(!wt.exists());
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert!(app.gate_spec("P-1", &ctx).unwrap().peers.is_empty());
}

#[test]
fn peers_refresh_only_at_the_refresh_points() {
    let src = [include_str!("../chunk_lead.rs"), include_str!("../chunks.rs"), include_str!("../cleanup.rs"), include_str!("../ctx.rs"), include_str!("../gates.rs"), include_str!("../hosts.rs"), include_str!("../job.rs"), include_str!("../mod.rs"), include_str!("../peer_checkouts.rs"), include_str!("../planning.rs"), include_str!("../pr.rs"), include_str!("../remote_ops.rs"), include_str!("../review_loop.rs"), include_str!("../serve.rs"), include_str!("../start.rs"), include_str!("../step.rs"), include_str!("../store.rs"), include_str!("../triage.rs"), include_str!("../uat.rs"), include_str!("../../review/context.rs"), include_str!("../../review/findings.rs"), include_str!("../../review/mod.rs"), include_str!("../../review/my_review.rs"), include_str!("../../review/requests.rs"), include_str!("../../review/rounds.rs"), include_str!("../../review/self_review.rs"), include_str!("../../review/watch.rs")].concat();
    let needle = concat!("self.refresh_", "peers(key, ctx).await?");
    assert_eq!(src.matches(needle).count(), 4, "chunk start, light round, self review, rebase");
}
