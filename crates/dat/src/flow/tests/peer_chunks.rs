use super::*;

#[test]
fn chunk_repos_are_checked() {
    let merged = RepoState { merged: true, branch: Some("b".into()), ..Default::default() };
    let ctx = Ctx { repo: Some("atlas".into()), peers: vec![
        crate::peers::Peer { repo: "pr".into(), ..Default::default() },
        crate::peers::Peer { repo: "old".into(), state: Some(merged), ..Default::default() },
        crate::peers::Peer { repo: "shut".into(), state: Some(RepoState { closed: true, ..Default::default() }), ..Default::default() }], ..Default::default() };
    let plan = |chunks: Value, order: Value| json!({"chunks": chunks, "merge_order": order});
    assert_eq!(chunk_repo_of(&ctx, &chunk("1", None)), "atlas", "the primary by default");
    assert_eq!(chunk_repo_of(&ctx, &chunk("1", Some("pr"))), "pr");
    let ok = plan(json!([chunk("1", Some("pr")), chunk("2", None)]), json!(["pr", "atlas"]));
    check_plan_repos(&ctx, &ok).unwrap();
    assert_eq!(plan_repos(&ctx, &ok), ["atlas", "pr"], "primary first, then peers order");
    assert_eq!(plan_repos(&ctx, &plan(json!([chunk("1", Some("pr"))]), json!(null))), ["pr"]);
    let err = |p: Value| check_plan_repos(&ctx, &p).unwrap_err().to_string();
    assert_eq!(err(plan(json!([chunk("1", Some("nope"))]), json!(null))), "chunk 1 targets nope, which is not in this run (repos: atlas, pr, old, shut)");
    assert_eq!(err(plan(json!([chunk("3", Some("old"))]), json!(null))), "chunk 3 targets old, whose MR is merged");
    assert_eq!(err(plan(json!([chunk("4", Some("shut"))]), json!(null))), "chunk 4 targets shut, whose MR is closed");
    assert!(err(plan(json!([chunk("1", None)]), json!(["pr"]))).starts_with("merge_order: pr is not a repo the plan changes"));
    assert!(err(plan(json!([chunk("1", None)]), json!(["atlas", "atlas"]))).starts_with("merge_order: atlas is listed twice"));
}

#[tokio::test]
async fn a_plan_targeting_an_unknown_repo_goes_back_to_the_manager() {
    let bad = plan_of(json!([chunk("1", Some("nope"))]));
    let good = plan_of(json!([chunk("1", None)]));
    let (r, ctx, rec, _t) = plan_with(vec![], vec![bad.clone(), good]).await;
    assert!(r.is_ok(), "{r:?}");
    let inputs = manager_inputs(&rec);
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1]["feedback"], json!(["Plan rejected: chunk 1 targets nope, which is not in this run (repos: atlas)"]));
    assert!(ctx.feedback.is_empty(), "feedback is cleared once a plan is taken");
    // Twice wrong: the run stops.
    let (r, _, rec, _t) = plan_with(vec![], vec![bad.clone(), bad]).await;
    assert!(r.unwrap_err().to_string().contains("rejected twice"));
    assert_eq!(manager_inputs(&rec).len(), 2);
}

#[tokio::test]
async fn a_peer_chunk_is_planned() {
    let pr = crate::peers::Peer { repo: "pr".into(), ..Default::default() };
    let (r, ctx, rec, _t) = plan_with(vec![pr], vec![plan_of(json!([chunk("1", Some("pr"))]))]).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(manager_inputs(&rec).len(), 1);
    assert_eq!(ctx.plan.unwrap()["chunks"][0]["repo"], "pr");
}

fn writes(rec: &Recording) -> Vec<String> {
    rec.0.lock().unwrap().iter().filter(|e| e.starts_with("git ") && e.contains(" in ")).cloned().collect()
}

#[tokio::test]
async fn a_refactor_chunk_without_new_tests_skips_the_test_review() {
    let (tmp, app, rec, mut ctx) = peer_chunk_app().await;
    let peer_wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    let mut c = chunk("1", Some("pr"));
    c["refactor"] = json!(true);
    rec.0.lock().unwrap().push("empty diff".into());
    app.chunk("P-1", &mut ctx, &c).await.unwrap();
    let log = rec.0.lock().unwrap().clone();
    let jobs: Vec<&String> = log.iter().filter(|e| e.starts_with("job ")).collect();
    let at = |r: &str| format!("job {r} in {}", peer_wt.display());
    assert_eq!(jobs, [&at("test_author"), &at("implementer"), &at("chunk_reviewer")], "{log:?}");
    let skipped = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind='tests_unchanged'", [], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!(skipped, 1);
}

#[tokio::test]
async fn a_peer_chunk_runs_its_jobs_in_the_peer_worktree() {
    let (tmp, app, rec, mut ctx) = peer_chunk_app().await;
    let peer_wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    let mut c = chunk("1", Some("pr"));
    c["tests"] = json!(false);
    app.chunk("P-1", &mut ctx, &c).await.unwrap();
    assert_eq!(ctx.chunk_repo.as_deref(), Some("pr"));
    let log = rec.0.lock().unwrap().clone();
    let jobs: Vec<&String> = log.iter().filter(|e| e.starts_with("job ")).collect();
    assert_eq!(jobs, [&format!("job implementer in {}", peer_wt.display()), &format!("job chunk_reviewer in {}", peer_wt.display())]);
    let gates: Vec<&String> = log.iter().filter(|e| e.starts_with("gate ")).collect();
    assert_eq!(gates, ["gate Tests target=pr", "gate Green target=pr"]);
    assert!(writes(&rec).iter().any(|w| w.starts_with("git CommitAll") && w.ends_with(&format!(" in {}", peer_wt.display()))), "{log:?}");
    assert_eq!(ctx.peers[0].state.as_ref().unwrap().chunk_base.as_deref(), Some("f00d"));
    assert_eq!(ctx.main.chunk_base, None, "the primary's chunk base is the primary's");
    // The job is told which repo it changes, and the run's repos.
    let input: Value = serde_json::from_slice(&std::fs::read(std::fs::read_dir(tmp.path().join("data/jobs")).unwrap()
        .flatten().map(|e| e.path()).find(|p| p.to_string_lossy().contains("implementer")).unwrap().join("input.json")).unwrap()).unwrap();
    assert_eq!(input["repo"], "pr");
    assert_eq!(input["repos"].as_array().unwrap().iter().map(|r| r["repo"].as_str().unwrap()).collect::<Vec<_>>(), ["atlas", "pr"]);
    let gate: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='gate' ORDER BY rowid DESC LIMIT 1", [], |r| r.get(0))?)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&gate).unwrap()["repo"], "pr");
    // CHUNKS ends: the work repo is the primary again.
    ctx.plan = Some(json!({"chunks": [c]}));
    ctx.chunk_idx = 1;
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    assert_eq!(ctx.chunk_repo, None);
}

#[test]
fn put_back_is_cleared_when_the_chunk_repo_changes() {
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    let noted = |ctx: &mut Ctx| {
        ctx.put_back = BTreeMap::from([("implementer".to_string(), 2)]);
        ctx.put_back_paths = BTreeMap::from([("implementer".to_string(), vec!["tests/a".to_string()])]);
    };
    noted(&mut ctx);
    enter_chunk_repo(&mut ctx, &chunk("1", None));
    assert_eq!((ctx.chunk_repo.clone(), ctx.put_back.len(), ctx.put_back_paths.len()), (None, 1, 1), "the same repo keeps its note");
    enter_chunk_repo(&mut ctx, &chunk("2", Some("pr")));
    assert_eq!((ctx.chunk_repo.as_deref(), ctx.put_back.len(), ctx.put_back_paths.len()), (Some("pr"), 0, 0));
    noted(&mut ctx);
    enter_chunk_repo(&mut ctx, &chunk("3", Some("pr")));
    assert_eq!(ctx.put_back.len(), 1);
    enter_chunk_repo(&mut ctx, &chunk("4", Some("atlas")));
    assert_eq!((ctx.chunk_repo.clone(), ctx.put_back.len()), (None, 0), "the primary by name is the primary");
}

/// A peer chunk's put-back note never reaches the next primary job: not after CHUNKS ends,
/// not after a replan. A single-repo run keeps its notes as before.
#[tokio::test]
async fn a_peer_chunks_put_back_note_stays_in_the_peer() {
    let (_tmp, app, _rec, mut ctx) = peer_chunk_app().await;
    let noted = |ctx: &mut Ctx| ctx.put_back = BTreeMap::from([("implementer".to_string(), 2)]);
    // CHUNKS ends inside a peer chunk's repo.
    ctx.chunk_repo = Some("pr".into());
    noted(&mut ctx);
    ctx.plan = Some(json!({"chunks": []}));
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    assert!(ctx.chunk_repo.is_none() && ctx.put_back.is_empty());
    // A replan from a peer chunk.
    ctx.chunk_repo = Some("pr".into());
    noted(&mut ctx);
    ctx.planning_rounds = MAX_PLANNING_ROUNDS; // the next round bails right after clearing
    assert!(app.planning("P-1", &mut ctx).await.is_err());
    assert!(ctx.chunk_repo.is_none() && ctx.put_back.is_empty());
    // Single-repo: the note stays.
    noted(&mut ctx);
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    assert_eq!(ctx.put_back.len(), 1);
}

#[tokio::test]
async fn a_peer_chunks_guard_touches_only_the_peer_worktree() {
    let (tmp, app, rec, mut ctx) = peer_chunk_app().await;
    let peer_wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
    let mut c = chunk("1", Some("pr"));
    c["tests"] = json!(false);
    app.chunk("P-1", &mut ctx, &c).await.unwrap();
    app.discard_work("P-1", &ctx, &*rec).await.unwrap();
    let w = writes(&rec);
    assert!(w.iter().any(|e| e.starts_with("git PutBack")), "the implementer's read-only paths go back: {w:?}");
    assert!(w.iter().any(|e| e.starts_with("git ResetTo")), "{w:?}");
    assert!(w.iter().all(|e| e.ends_with(&format!(" in {}", peer_wt.display()))), "the primary's worktree is untouched: {w:?}");
}

#[test]
fn a_peer_chunk_can_read_the_primarys_branch() {
    let writable = |repo: &str| crate::peers::Peer { repo: repo.into(), r#ref: "master".into(), sha: Some("c".repeat(40)),
        state: Some(RepoState { branch: Some("feat/P-1".into()), ..Default::default() }), ..Default::default() };
    let mut ctx = Ctx { repo: Some("atlas".into()), peers: vec![writable("pr"), writable("lib")], chunk_repo: Some("pr".into()), ..Default::default() };
    ctx.main.branch = Some("feat/P-1".into());
    let mut input = json!({"chunk": 1});
    add_peer_context(&mut input, &ctx, false);
    let read: Vec<(&str, &str)> = input["peers"].as_array().unwrap().iter().map(|p| (p["repo"].as_str().unwrap(), p["read"].as_str().unwrap())).collect();
    assert_eq!(read, [("atlas", "git -C /refs/atlas show feat/P-1:<path>"), ("lib", "git -C /refs/lib show feat/P-1:<path>")],
        "the primary and the other writable repo at their run branch; the chunk's own repo is /work");
    // In a primary chunk: the peers, as before.
    ctx.chunk_repo = None;
    let mut input = json!({"chunk": 1});
    add_peer_context(&mut input, &ctx, false);
    assert_eq!(input["peers"].as_array().unwrap().iter().map(|p| p["repo"].as_str().unwrap()).collect::<Vec<_>>(), ["pr", "lib"]);
}

#[test]
fn crashed_shells_are_stopped_in_every_writable_worktree() {
    let mut ctx = Ctx { repo: Some("atlas".into()), peers: vec![
        crate::peers::Peer { repo: "pr".into(), state: Some(RepoState { worktree: Some("/d/peers/pr/K-1".into()), ..Default::default() }), ..Default::default() },
        crate::peers::Peer { repo: "ro".into(), ..Default::default() }], ..Default::default() };
    ctx.main.worktree = Some("/d/K-1".into());
    assert_eq!(writable_worktrees(&ctx), [PathBuf::from("/d/K-1"), PathBuf::from("/d/peers/pr/K-1")], "a read-only peer's is the box's own");
}

#[tokio::test]
async fn the_manager_sees_the_runs_repos() {
    let pr = crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), ..Default::default() };
    let (r, _, rec, _t) = plan_with(vec![pr], vec![plan_of(json!([chunk("1", None)]))]).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(manager_inputs(&rec)[0]["repos"], json!([
        {"repo": "atlas", "role": "primary", "ref": "master"},
        {"repo": "pr", "role": "peer (read-only)", "ref": "master"}]));
    let (r, _, rec, _t) = plan_with(vec![], vec![plan_of(json!([chunk("1", None)]))]).await;
    assert!(r.is_ok(), "{r:?}");
    assert!(manager_inputs(&rec)[0].get("repos").is_none());
    // `--peer pr:rw` before the switch: not read-only to the manager.
    let rw = crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), rw: true, ..Default::default() };
    let (_, _, rec, _t) = plan_with(vec![rw], vec![plan_of(json!([chunk("1", None)]))]).await;
    assert_eq!(manager_inputs(&rec)[0]["repos"][1]["role"], "peer (writable once the plan is approved)");
    // A frozen repo says so in its role.
    let frozen = |merged, closed| crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), state: Some(RepoState { merged, closed, ..Default::default() }), ..Default::default() };
    let (_, _, rec, _t) = plan_with(vec![frozen(true, false)], vec![plan_of(json!([chunk("1", None)]))]).await;
    assert_eq!(manager_inputs(&rec)[0]["repos"][1]["role"], "peer (writable), merged");
    let (_, _, rec, _t) = plan_with(vec![frozen(false, true)], vec![plan_of(json!([chunk("1", None)]))]).await;
    assert_eq!(manager_inputs(&rec)[0]["repos"][1]["role"], "peer (writable), closed");
}

/// On a worker the peer's commit goes there before its checkout moves, and the clean check is
/// the executor's git op (the worktree is the worker's, not this machine's).
#[tokio::test]
async fn refresh_peers_asks_the_worker_if_the_peer_is_clean() {
    let (tmp, app, pr, rec) = peered_app();
    rec.0.lock().unwrap().insert(0, "as worker".into());
    let mut ctx = peered_ctx(tmp.path());
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let sha = ctx.peers[0].sha.clone().unwrap();
    let log = |rec: &Recording| rec.0.lock().unwrap().iter().skip(1).cloned().collect::<Vec<_>>();
    assert_eq!(log(&rec), [format!("sync_code pr {sha}"), format!("prepare_peer_worktrees pr@{sha} keep=")]);
    assert!(!crate::peers::worktree(tmp.path(), "pr", "P-1").exists(), "the worktree is the worker's, not made here");
    rec.0.lock().unwrap().truncate(1);
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(log(&rec), ["git IsClean"], "an unmoved, clean peer: only the question");
    // The peer's branch moves: its commit goes to the worker, then the move.
    std::fs::write(pr.join("g"), "1").unwrap();
    crate::worker::testing::git(&pr, &["add", "g"]);
    crate::worker::testing::git(&pr, &["commit", "-qm", "g"]);
    let new = crate::worker::testing::git(&pr, &["rev-parse", "HEAD"]);
    rec.0.lock().unwrap().truncate(1);
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(log(&rec), ["git IsClean".to_string(), format!("sync_code pr {new}"), format!("refresh_peer pr {new}")]);
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(new.as_str()));
    // A peer already checked out keeps its worktree when another is added.
    ctx.peers.push(crate::peers::Peer { repo: "atlas".into(), ..Default::default() });
    rec.0.lock().unwrap().truncate(1);
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let added = ctx.peers[1].sha.clone().unwrap();
    assert_eq!(log(&rec), [format!("sync_code atlas {added}"), format!("prepare_peer_worktrees atlas@{added} keep=pr")]);
}

/// A worker keeps its peer worktrees until told otherwise, and the runner mounts every one it
/// finds: a change that only drops peers (down to `peers: none`) still prunes them there,
/// once, even though no peer needs a new checkout.
#[tokio::test]
async fn dropping_a_peer_prunes_its_worktree_on_the_worker() {
    let (tmp, app, _pr, rec) = peered_app();
    rec.0.lock().unwrap().insert(0, "as worker".into());
    let mut ctx = peered_ctx(tmp.path());
    ctx.peers.push(crate::peers::Peer { repo: "atlas".into(), ..Default::default() });
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    let keep = vec![ctx.peers[0].clone()];
    app.set_peers("P-1", &mut ctx, keep).await.unwrap();
    rec.0.lock().unwrap().truncate(1);
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert_eq!(log_of(&rec, "prepare_peer_worktrees"), ["prepare_peer_worktrees  keep=pr"], "atlas's worktree goes, pr's stays");
    rec.0.lock().unwrap().truncate(1);
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    assert!(log_of(&rec, "prepare_peer_worktrees").is_empty(), "once");
    // `peers: none`: a refresh point with no peers left still prunes.
    app.set_peers("P-1", &mut ctx, vec![]).await.unwrap();
    rec.0.lock().unwrap().truncate(1);
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert_eq!(log_of(&rec, "prepare_peer_worktrees"), ["prepare_peer_worktrees  keep="]);
    assert!(!ctx.peers_stale);
}

#[tokio::test]
async fn refresh_skips_a_writable_peer() {
    let (tmp, app, pr, rec) = peered_app();
    let mut ctx = writable_peered(tmp.path(), &app).await;
    let before = ctx.peers[0].clone();
    std::fs::write(pr.join("moved.txt"), "x").unwrap();
    sh_git(&pr, &["add", "moved.txt"]);
    sh_git(&pr, &["commit", "-qm", "move"]);
    let dirty = crate::peers::worktree(tmp.path(), "pr", "P-1").join("mine.txt");
    std::fs::write(&dirty, "x").unwrap();
    app.refresh_peers("P-1", &mut ctx).await.unwrap();
    assert!(refreshes(&rec).is_empty());
    assert!(dirty.exists());
    assert_eq!(ctx.peers[0], before);
}

#[tokio::test]
async fn approving_a_plan_with_a_peer_chunk_makes_it_writable() {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    let (sha, wt, branch) = (ctx.peers[0].sha.clone().unwrap(), crate::peers::worktree(tmp.path(), "pr", "P-1"), app.profile.branch("P-1"));
    ctx.inbox = Some(answered(&app, "P-1", "plan_review", "approve"));
    assert_eq!(app.waiting_for_me("P-1", IssueState::PlanReview, &mut ctx).await.unwrap(), IssueState::Chunks);
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    let st = ctx.peers[0].state.clone().unwrap();
    assert_eq!((st.branch.as_deref(), st.base_sha.as_deref(), st.baseline_ok), (Some(branch.as_str()), Some(sha.as_str()), Some(true)));
    assert_eq!((st.worktree.as_deref(), st.remote_tip), (Some(wt.as_path()), None));
    assert_eq!(ctx.peers[0].r#ref, "master", "the MR targets the peer's ref");
    assert_eq!(sh_git(&wt, &["symbolic-ref", "--short", "HEAD"]), branch, "on the branch, not detached");
    assert_eq!(sh_git(&wt, &["rev-parse", "HEAD"]), sha);
    assert_eq!(log_of(&rec, "refresh_peer"), [format!("refresh_peer pr {sha}")], "the box's project stopped and up again");
    let gates: Vec<Value> = app.db(|c| {
        let mut q = c.prepare("SELECT json FROM events WHERE kind='gate' ORDER BY rowid")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.iter().map(|j| serde_json::from_str(j).unwrap()).collect())
    }).unwrap();
    assert!(gates.iter().any(|g| g["name"] == "setup" && g["repo"] == "pr"), "{gates:?}");
    assert!(gates.iter().any(|g| g["name"] == "baseline" && g["repo"] == "pr" && g["ok"] == true), "{gates:?}");
    // Done once: CHUNKS again switches nothing.
    rec.0.lock().unwrap().clear();
    app.make_writable("P-1", &mut ctx).await.unwrap();
    assert!(rec.0.lock().unwrap().is_empty(), "{:?}", rec.0.lock().unwrap());
}

#[tokio::test]
async fn a_red_peer_gate_before_review_replans_naming_it() {
    let (_tmp, app, rec, mut ctx) = switch_app().await;
    app.make_writable("P-1", &mut ctx).await.unwrap();
    rec.0.lock().unwrap().clear();
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::CodeReview);
    let greens = log_of(&rec, "gate Green");
    assert_eq!(greens[greens.len() - 2..], ["gate Green target=-", "gate Green target=pr"], "every writable repo, primary first, at the end");
    // Every chunk is done; both repos' gates are red.
    rec.0.lock().unwrap().insert(0, "fail gate".into());
    assert_eq!(app.chunks("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    assert_eq!(ctx.feedback, ["[atlas] Before code review, green failed:\nboom", "[pr] Before code review, green failed:\nboom"], "one entry per red repo");
}

/// A run after its chunks, ready for self-review: both repos writable, one commit past their base.
async fn review_app(findings: bool) -> (tempfile::TempDir, App, Arc<Recording>, Ctx) {
    let (tmp, mut app, rec, ctx) = rebase_app().await;
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for role in ["code_reviewer", "verifier"] {
        let mut a = crate::worker::testing::agent();
        a.role = role.into();
        (a.prompt, a.output_schema) = (top.join(format!("prompts/{role}.md")), top.join(format!("schemas/{role}.json")));
        app.agents.insert(role.into(), a);
    }
    if findings { rec.0.lock().unwrap().push("findings".into()); }
    (tmp, app, rec, ctx)
}

fn reviewer_job_dir(tmp: &Path, app: &App) -> std::path::PathBuf {
    let job = app.db(|c| Ok(c.query_row("SELECT job_id FROM events WHERE kind='job_started' AND json_extract(json,'$.role')='code_reviewer' LIMIT 1", [], |r| r.get::<_, String>(0))?)).unwrap();
    tmp.join("data/jobs").join(job)
}

fn reviewer_input(tmp: &Path, app: &App) -> Value {
    serde_json::from_str(&std::fs::read_to_string(reviewer_job_dir(tmp, app).join("input.json")).unwrap()).unwrap()
}

#[tokio::test]
async fn self_review_sees_every_writable_repo_labelled() {
    let (tmp, app, rec, mut ctx) = review_app(false).await;
    assert_eq!(app.self_review("P-1", &mut ctx).await.unwrap(), IssueState::LocalReview);
    let diffs = log_of(&rec, "git Diff");
    assert!(diffs[0].contains(r#"prefix: Some("atlas")"#) && diffs[1].contains(r#"prefix: Some("pr")"#), "{diffs:?}");
    let input = reviewer_input(tmp.path(), &app);
    assert_eq!(input["diff"], "/job/diff.patch");
    assert_eq!(std::fs::read_to_string(reviewer_job_dir(tmp.path(), &app).join("diff.patch")).unwrap(), "=== atlas ===\ndiff\n=== pr ===\ndiff");
    assert_eq!(input["changed_files"], json!(["atlas/a.txt", "pr/a.txt"]));
    assert_eq!(ctx.self_review.unwrap().head, "atlas=f00d,pr=f00d");
}

#[tokio::test]
async fn a_peer_blocker_replans_naming_the_repo() {
    let (_tmp, app, _rec, mut ctx) = review_app(true).await;
    assert_eq!(app.self_review("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    let f = ctx.self_review.as_ref().unwrap().findings[0].clone();
    assert_eq!((f["id"].as_str(), f["repo"].as_str(), f["file"].as_str()), (Some("pr:self-1"), Some("pr"), Some("f")));
    assert_eq!(ctx.feedback, ["Review of your branch found problems; fix them:\n- [pr] f:1: f can overflow"]);
}

#[tokio::test]
async fn single_repo_finding_ids_are_unchanged() {
    let (_tmp, app, _rec, mut ctx) = review_app(true).await;
    ctx.peers.clear();
    assert_eq!(app.self_review("P-1", &mut ctx).await.unwrap(), IssueState::Planning);
    let f = ctx.self_review.as_ref().unwrap().findings[0].clone();
    assert_eq!((f["id"].as_str(), f["repo"].is_null(), f["file"].as_str()), (Some("self-1"), true, Some("pr/f")));
    assert_eq!(ctx.feedback, ["Review of your branch found problems; fix them:\n- pr/f:1: f can overflow"]);
}

#[tokio::test]
async fn a_round_that_changes_only_a_peer_is_reviewed_again() {
    let (_tmp, app, rec, mut ctx) = review_app(false).await;
    ctx.self_review = Some(crate::review::SelfReview { head: "atlas=f00d,pr=f00d".into(), done: true, ..Default::default() });
    app.self_review("P-1", &mut ctx).await.unwrap();
    assert!(log_of(&rec, "job code_reviewer").is_empty(), "same heads, already reviewed");
    ctx.self_review = Some(crate::review::SelfReview { head: "atlas=f00d,pr=0ld".into(), done: true, ..Default::default() });
    app.self_review("P-1", &mut ctx).await.unwrap();
    assert!(!log_of(&rec, "job code_reviewer").is_empty(), "the peer moved");
}

#[tokio::test]
async fn deferred_nits_record_the_chunk_repo() {
    let (_tmp, app, _rec, mut ctx) = review_app(false).await;
    ctx.chunk_repo = Some("pr".into());
    app.defer_nits("P-1", &ctx, "reviewer", &[json!({"id": "n", "severity": "nit"})]).unwrap();
    let repo: String = app.db(|c| Ok(c.query_row("SELECT repo FROM findings", [], |r| r.get(0))?)).unwrap();
    assert_eq!(repo, "pr");
}

#[tokio::test]
async fn a_peer_conflict_at_rebase_names_the_repo_and_worktree() {
    let (tmp, app, rec, mut ctx) = rebase_app().await;
    rec.0.lock().unwrap().insert(0, "conflict rebase".into());
    let e = app.rebase("P-1", &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, format!("atlas: master moved and conflicts with this run's changes in: a.txt, b.txt. Resolve in {} (branch {}), then `retry`.",
        ctx.main.worktree.as_ref().unwrap().display(), ctx.main.branch.as_ref().unwrap()));
    // The primary is up to date; only the peer conflicts.
    ctx.main.base_sha = Some(sh_git(&tmp.path().join("atlas"), &["rev-parse", "HEAD"]));
    let e = app.rebase("P-1", &mut ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("pr: master moved and conflicts with this run's changes in: a.txt, b.txt. Resolve in "), "{e}");
    let st = ctx.peers[0].state.as_ref().unwrap();
    assert!(e.ends_with(&format!("{} (branch {}), then `retry`.", st.worktree.as_ref().unwrap().display(), st.branch.as_ref().unwrap())), "{e}");
}

#[tokio::test]
async fn a_gone_peer_target_escalates() {
    let (tmp, app, _rec, mut ctx) = rebase_app().await;
    let origin = tmp.path().join("pr-origin.git");
    sh_git(tmp.path(), &["clone", "-q", "--bare", "pr", origin.to_str().unwrap()]);
    sh_git(&tmp.path().join("pr"), &["remote", "add", "origin", origin.to_str().unwrap()]);
    ctx.peers[0].r#ref = "gone".into();
    let e = app.rebase("P-1", &mut ctx).await.unwrap_err().to_string();
    assert!(e.starts_with("pr: its MR target gone no longer exists;"), "{e}");
}

#[tokio::test]
async fn rebase_moves_every_writable_repo_then_runs_every_gate() {
    let (tmp, app, rec, mut ctx) = rebase_app().await;
    assert_eq!(app.rebase("P-1", &mut ctx).await.unwrap(), None);
    for (name, st) in [("atlas", &ctx.main), ("pr", ctx.peers[0].state.as_ref().unwrap())] {
        assert_eq!(st.base_sha, Some(sh_git(&tmp.path().join(name), &["rev-parse", "HEAD"])), "{name}");
    }
    assert_eq!(log_of(&rec, "gate Green"), ["gate Green target=-", "gate Green target=pr"]);
    // Nothing moves on a retry: still green everywhere, and a red gate plans again.
    rec.0.lock().unwrap().clear();
    assert_eq!(app.rebase("P-1", &mut ctx).await.unwrap(), None);
    assert_eq!(log_of(&rec, "gate Green"), ["gate Green target=-", "gate Green target=pr"]);
}

#[tokio::test]
async fn a_retry_after_a_peer_conflict_is_green_before_the_push() {
    let (tmp, app, rec, mut ctx) = rebase_app().await;
    // The primary is rebased, then the peer conflicts.
    ctx.peers[0].state.as_mut().unwrap().base_sha = Some(sh_git(&tmp.path().join("pr"), &["rev-parse", "HEAD~1"]));
    rec.0.lock().unwrap().insert(0, "conflict rebase".into());
    // Conflicts hit the primary first in the mock; make it current so only the peer conflicts.
    ctx.main.base_sha = Some(sh_git(&tmp.path().join("atlas"), &["rev-parse", "HEAD"]));
    app.rebase("P-1", &mut ctx).await.unwrap_err();
    // Resolved; on retry nothing moves, yet the gate runs, and red goes to planning.
    ctx.peers[0].state.as_mut().unwrap().base_sha = Some(sh_git(&tmp.path().join("pr"), &["rev-parse", "HEAD"]));
    rec.0.lock().unwrap()[0] = "fail gate".into();
    assert_eq!(app.rebase("P-1", &mut ctx).await.unwrap(), Some(IssueState::Planning));
    assert_eq!(ctx.feedback.len(), 2, "{:?}", ctx.feedback);
    assert!(ctx.feedback[0].starts_with("[atlas] After rebasing onto the newest base, green failed"), "{:?}", ctx.feedback);
}

#[tokio::test]
async fn a_gone_peer_target_escalates_before_the_primary_is_rebased() {
    let (tmp, app, _rec, mut ctx) = rebase_app().await;
    let origin = tmp.path().join("pr-origin.git");
    sh_git(tmp.path(), &["clone", "-q", "--bare", "pr", origin.to_str().unwrap()]);
    sh_git(&tmp.path().join("pr"), &["remote", "add", "origin", origin.to_str().unwrap()]);
    ctx.peers[0].r#ref = "gone".into();
    let before = ctx.main.base_sha.clone();
    app.rebase("P-1", &mut ctx).await.unwrap_err();
    assert_eq!(ctx.main.base_sha, before);
}

#[tokio::test]
async fn single_repo_rebase_text_is_unchanged() {
    let (tmp, app, rec, mut ctx) = rebase_app().await;
    ctx.peers.clear();
    rec.0.lock().unwrap().insert(0, "conflict rebase".into());
    let e = app.rebase("P-1", &mut ctx).await.unwrap_err().to_string();
    assert_eq!(e, format!("master moved and conflicts with this run's changes in: a.txt, b.txt. Rebase {} onto master, resolve, then `retry`.", ctx.main.branch.as_ref().unwrap()));
    rec.0.lock().unwrap()[0] = "fail gate".into();
    assert_eq!(app.rebase("P-1", &mut ctx).await.unwrap(), Some(IssueState::Planning));
    assert_eq!(ctx.feedback, ["After rebasing onto the newest master, green failed:\nboom"]);
    let _ = tmp;
}
