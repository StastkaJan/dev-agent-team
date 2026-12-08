use super::*;

#[tokio::test]
async fn a_settled_outcome_stands_in_only_for_the_same_call() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let job = w.crash_mid_job(&app, &mut ctx, json!({"script_lines": 4, "gap_ms": 100, "round": 1})).await;
    let app2 = w.app();
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    // The same role, another round: a new job.
    let out = app2.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1, "round": 2})).await.unwrap();
    assert_ne!(out["_job"], job.as_str());
    app2.db(|c| {
        let stale: String = c.query_row("SELECT json_extract(json, '$.error') FROM events WHERE job_id = ?1 AND kind = 'job_finished'", [&job], |r| r.get(0))?;
        assert!(stale.starts_with("stale"), "{stale}");
        Ok(())
    }).unwrap();
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new());
}

#[tokio::test]
async fn a_crash_after_the_jobs_end_was_recorded_records_it_once() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let input = json!({"script_lines": 2});
    let out = app.agent("W-1", &mut ctx, "lead", input.clone()).await.unwrap();
    let job = out["_job"].as_str().unwrap().to_string();
    let op: String = app.db(|c| Ok(c.query_row("SELECT json_extract(json, '$.op') FROM events WHERE job_id = ?1 AND kind = 'job_finished'", [&job], |r| r.get(0))?)).unwrap();
    // As if the serve died after `job_finished`, before the run forgot the op: ctx still
    // names it, and its stored result is still there.
    ctx.remote_op = Some(RemoteOp { op: op.clone(), job: job.clone(), role: "lead".into(), credential: "c1".into(), outcome: None,
        input: Some(input_digest(&input)), readonly_base: None, worker: None, mcp_grant: None });
    app.save_ctx("W-1", &ctx).unwrap();
    let stored = crate::runner::Outcome { output: Some(json!({"status": "done", "summary": "scripted"})), ..Default::default() };
    std::fs::write(w.laptop.path().join("data/workers/ops").join(format!("{op}.seq")),
        json!({"next": 2, "offset": 0, "result": {"ok": stored}}).to_string()).unwrap();
    let app2 = w.app();
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    let out = app2.agent("W-1", &mut ctx, "lead", input).await.unwrap();
    assert_eq!(out["_job"], job.as_str());
    app2.db(|c| {
        for kind in ["job_started", "job_finished"] {
            let n: u32 = c.query_row("SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = ?2", params![job, kind], |r| r.get(0))?;
            assert_eq!(n, 1, "{kind} once: quota counts the job once");
        }
        Ok(())
    }).unwrap();
    assert!(ctx.remote_op.is_none());
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new());
}

/// Spec §10 "Worker": a peer's commit is on the worker (bare clone, worktree), a Tests gate runs
/// with it (and its `files:` staged), and a moved branch makes the worker refresh it.
/// `ScriptedExecutor` skips the box, so it records the worker's gate and refresh calls (`calls.log`).
#[tokio::test]
async fn a_peered_run_on_a_worker_syncs_checks_out_refreshes_and_gates() {
    let w = WorkerRun::new().await;
    let lib = w.with_peer();
    let app = w.app();
    let mut ctx = w.started(&app).await;
    ctx.peers = vec![crate::peers::Peer { repo: "lib".into(), ..Default::default() }];
    app.ensure_peer_checkouts("W-1", &mut ctx).await.unwrap();
    let sha = crate::worker::testing::git(&lib, &["rev-parse", "master"]);
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(sha.as_str()));
    let bare = w.worker.path().join("data/repos/remote/lib.git");
    assert_eq!(crate::worker::testing::git(&bare, &["rev-parse", &sha]), sha, "the worker's bare clone has the peer's commit");
    let wt = w.worker.path().join("data/worktrees/peers/lib/W-1");
    assert_eq!(crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]), sha, "the peer's worktree is at that commit");

    let calls = || std::fs::read_to_string(w.worker.path().join("calls.log")).unwrap_or_default();
    app.run_gate("W-1", &mut ctx, GateKind::Tests).await.unwrap();
    assert_eq!(calls().lines().last(), Some("gate Tests peers=lib"), "the Tests gate ran with the peer");
    assert_eq!(std::fs::read_to_string(w.worker.path().join("data/worker/files-peers/W-1/lib/0")).unwrap(), "LIB=1\n",
        "the peer's files (file 0 of its manifest) are staged apart from the primary's");

    std::fs::write(lib.join("g"), "moved").unwrap();
    crate::worker::testing::git(&lib, &["add", "g"]);
    crate::worker::testing::git(&lib, &["commit", "-qm", "moved"]);
    let moved = crate::worker::testing::git(&lib, &["rev-parse", "master"]);
    app.refresh_peers("W-1", &mut ctx).await.unwrap();
    assert_eq!(ctx.peers[0].sha.as_deref(), Some(moved.as_str()));
    assert!(calls().ends_with(&format!("refresh_peer lib {moved}\n")), "{}", calls());
    assert_eq!(crate::worker::testing::git(&bare, &["rev-parse", &moved]), moved, "the worker has the commit before it moves the checkout");
}

/// Spec §7: a job in one writable repo reads another at that repo's last fetched-back
/// commit, which the worker's `/refs` copy has (the laptop holds it only under `refs/dat/run`).
#[tokio::test]
async fn a_worker_job_reads_a_writable_peer_at_its_synced_sha() {
    let w = WorkerRun::new().await;
    w.with_peer();
    let app = w.app();
    let mut ctx = w.started_with_writable_peer(&app).await;
    let primary_job = app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap()["_job"].as_str().unwrap().to_string();
    let synced = ctx.main.synced_sha.clone().unwrap();
    assert_ne!(synced, w.base);
    set_chunk_repo(&mut ctx, Some("lib".into()));
    let job = app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap()["_job"].as_str().unwrap().to_string();
    let input: Value = serde_json::from_str(&std::fs::read_to_string(w.laptop.path().join("data/jobs").join(&job).join("input.json")).unwrap()).unwrap();
    assert_eq!(input["peers"][0]["read"], format!("git -C /refs/calc show {synced}:<path>"), "{input}");
    let copy = w.worker.path().join("data/repos/refs/calc.git");
    assert_eq!(crate::worker::testing::git(&copy, &["show", &format!("{synced}:agent.txt")]), primary_job, "the worker's /refs has it");
}

/// Spec §5.3: a writable peer's commits come back into its own clone here, and publish
/// pushes them from here with that repo's lease (the local VCS: its source's branch).
#[tokio::test]
async fn a_writable_peer_on_a_worker_fetches_back_and_pushes() {
    let w = WorkerRun::new().await;
    let lib = w.with_peer();
    let app = w.app();
    let mut ctx = w.started_with_writable_peer(&app).await;
    let base = crate::worker::testing::git(&lib, &["rev-parse", "master"]);
    let st = ctx.peers[0].state.clone().unwrap();
    let wt = st.worktree.clone().unwrap();
    assert!(wt.starts_with(w.worker.path()), "the peer's worktree lives on the worker: {}", wt.display());
    assert_eq!(crate::worker::testing::git(&wt, &["symbolic-ref", "--short", "HEAD"]), "w-W-1", "on the run branch, not detached");
    assert_eq!((st.base_sha.as_deref(), st.synced_sha.as_deref()), (Some(base.as_str()), Some(base.as_str())));

    set_chunk_repo(&mut ctx, Some("lib".into()));
    let job = app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap()["_job"].as_str().unwrap().to_string();
    let head = crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]);
    let st = ctx.peers[0].state.clone().unwrap();
    assert_eq!(st.synced_sha.as_deref(), Some(head.as_str()));
    assert_eq!(crate::worker::testing::git(&lib, &["rev-parse", "refs/dat/run/W-1"]), head, "into the peer's own clone");
    assert_eq!(crate::worker::testing::git(&lib, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    assert_eq!(st.source.as_deref(), Some(lib.as_path()));
    assert_eq!(ctx.main.synced_sha.as_deref(), Some(w.base.as_str()), "the primary's is untouched");
    assert!(crate::worker::testing::git(&w.src, &["for-each-ref", "refs/dat/run/"]).is_empty(), "nothing in the primary's clone");

    ctx.peers[0].state.as_mut().unwrap().pr_title = Some("feat: lib".into());
    set_chunk_repo(&mut ctx, None);
    app.publish_repo("W-1", &mut ctx, "lib").await.unwrap();
    let st = ctx.peers[0].state.clone().unwrap();
    let pushed = crate::worker::testing::git(&lib, &["rev-parse", "refs/heads/w-W-1"]);
    assert_eq!((Some(pushed.clone()), st.pushed_sha.clone()), (st.synced_sha.clone(), Some(pushed.clone())));
    assert_eq!(crate::worker::testing::git(&lib, &["log", "-1", "--format=%s", "refs/heads/w-W-1"]), "feat: lib");
    assert_eq!(crate::worker::testing::git(&lib, &["rev-parse", "refs/heads/w-W-1~1"]), base, "squashed onto the base");
}

#[tokio::test]
async fn a_worker_run_syncs_code_runs_a_job_and_fetches_it_back() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let wt = ctx.main.worktree.clone().unwrap();
    assert!(wt.starts_with(w.worker.path()), "the worktree lives on the worker: {}", wt.display());
    assert_eq!(ctx.main.base_sha.as_deref(), Some(w.base.as_str()));
    assert_eq!(ctx.main.synced_sha, ctx.main.base_sha);
    assert!(App::untouched(&ctx));

    // The lead is rw, so on this machine it would get /refs of every repository: the daemon
    // refuses any, so this job passing shows none were sent.
    let out = app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
    assert_eq!(out["summary"], "scripted");
    let job = out["_job"].as_str().unwrap().to_string();
    let synced = ctx.main.synced_sha.clone().unwrap();
    assert_ne!(synced, w.base);
    assert_eq!(crate::worker::testing::git(&w.src, &["rev-parse", "refs/dat/run/W-1"]), synced);
    assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    assert_eq!(ctx.main.source.as_deref(), Some(w.src.as_path()), "the Code review pane reads the checkpoint there");
    assert!(ctx.remote_op.is_none());
    assert!(!App::untouched(&ctx));
    assert!(transcript(w.laptop.path(), &job).contains("step 0"), "the laptop has the worker's transcript");
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new(), "the outcome was acked");

    // A failed fetch-back leaves synced_sha where it was.
    let exec = app.executor(&ctx).unwrap();
    let mut broken = ctx.clone();
    broken.main.branch = Some("no-such-branch".into());
    assert!(app.fetch_back("W-1", &mut broken, &*exec, "calc").await.is_err());
    assert_eq!(broken.main.synced_sha.as_deref(), Some(synced.as_str()));

    let repo = app.repo(&ctx).unwrap().clone();
    exec.squash(&wt, &w.base, "feat: scripted").await.unwrap();
    app.publish("W-1", &mut ctx, "calc", &repo, &*exec).await.unwrap();
    assert_eq!(Some(crate::worker::testing::git(&w.src, &["rev-parse", "refs/heads/w-W-1"])), ctx.main.synced_sha);
    assert_eq!(crate::worker::testing::git(&w.src, &["log", "-1", "--format=%s", "refs/heads/w-W-1"]), "feat: scripted");
    app.db(|c| {
        let synced: u32 = c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'synced' AND json_extract(json, '$.worker') = 'w'", [], |r| r.get(0))?;
        assert_eq!(synced, 2, "the job's checkpoint and the squash");
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn self_review_on_a_worker_reads_through_the_executor_and_goes_back_to_planning_once() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let app = w.app();
    let mut ctx = w.started(&app).await;
    // The lead commits on the worker (agent.txt); the laptop has only the fetched-back ref.
    app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
    app.save_unchecked("W-1", IssueState::Planning, IssueState::CodeReview, None, &ctx).unwrap();
    let next = app.self_review("W-1", &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::Planning, "a major finding goes back once");
    let sr = ctx.self_review.clone().unwrap();
    assert_eq!(sr.head, ctx.main.synced_sha.clone().unwrap(), "the head the worker reported");
    assert_eq!((sr.auto_fixes, sr.findings.len()), (1, 1));
    // The reviewers' input diff came from the worker's worktree.
    let job = app.db(|c| Ok(c.query_row("SELECT job_id FROM events WHERE kind='job_started' AND json_extract(json,'$.role')='code_reviewer' LIMIT 1", [], |r| r.get::<_, String>(0))?)).unwrap();
    let input: Value = serde_json::from_str(&std::fs::read_to_string(w.laptop.path().join("data/jobs").join(&job).join("input.json")).unwrap()).unwrap();
    let diff = std::fs::read_to_string(w.laptop.path().join("data/jobs").join(&job).join("diff.patch")).unwrap();
    assert!(diff.contains("agent.txt"), "{diff}");
    assert_eq!(input["changed_files"], json!(["agent.txt"]));
    // Same head, findings still blocking: the one automatic fix is spent, so it waits for me.
    let next = app.self_review("W-1", &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::LocalReview);
}

#[tokio::test]
async fn a_failed_read_keeps_the_self_review_state() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let kept = crate::review::SelfReview { head: "h".into(), auto_fixes: 1, ..Default::default() };
    ctx.self_review = Some(kept.clone());
    ctx.main.pushed_sha = Some("not-a-sha".into()); // the worker refuses this base
    assert!(app.self_review("W-1", &mut ctx).await.is_err());
    assert_eq!(ctx.self_review.as_ref().map(|s| (s.head.clone(), s.auto_fixes)), Some((kept.head, 1)), "nothing taken before the reads");
}

#[tokio::test]
async fn a_self_review_diff_over_four_mib_comes_back_from_the_worker() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let ctx = w.started(&app).await;
    let wt = ctx.main.worktree.clone().unwrap();
    std::fs::write(wt.join("big.txt"), "y\n".repeat(3 << 20)).unwrap(); // 6 MiB of diff
    let exec = app.executor(&ctx).unwrap();
    exec.commit_all(&wt, "big").await.unwrap();
    let diff = exec.diff(&wt, ctx.main.base_sha.as_deref().unwrap(), false).await.unwrap();
    assert!(diff.len() > 6 << 20 && diff.contains("+++ b/big.txt"));
    assert_eq!(exec.changed_files(&wt, ctx.main.base_sha.as_deref().unwrap()).await.unwrap(), ["big.txt"]);
}

#[tokio::test]
async fn a_restarted_serve_resumes_the_job_left_running_on_the_worker() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let input = json!({"script_lines": 6, "gap_ms": 150});
    let job = {
        let mut fut = Box::pin(app.agent("W-1", &mut ctx, "lead", input.clone()));
        let job = loop {
            tokio::select! {
                _ = &mut fut => panic!("the job ended before the simulated restart"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                if transcript(w.laptop.path(), &r.job).lines().count() >= 2 {
                    break r.job;
                }
            }
        };
        std::mem::forget(fut); // a crash: no destructor runs, so the op isn't cancelled
        job
    };
    let app2 = w.app();
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    assert!(ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_some()), "followed to its end");
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new(), "acked once stored in ctx");
    // Settled once: the stored outcome is never resumed again.
    let before = serde_json::to_value(&ctx).unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    assert_eq!(serde_json::to_value(&ctx).unwrap(), before);
    let out = app2.agent("W-1", &mut ctx, "lead", input).await.unwrap();
    assert_eq!(out["_job"], job.as_str(), "the settled outcome stands in for the call");
    assert_eq!(transcript(w.laptop.path(), &job).lines().count(), 6, "every line once");
    assert!(ctx.remote_op.is_none());
    assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    app2.db(|c| {
        let resumed: u32 = c.query_row("SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = 'job_started' AND json_extract(json, '$.resumed')", [&job], |r| r.get(0))?;
        assert_eq!(resumed, 1);
        Ok(())
    }).unwrap();
}

/// A job that runs before the repo is known (the refiner) runs on the profile default
/// without placing the run: its op names its worker, so the run's recovery follows it there
/// after the default changed, and that worker's root can't change under it.
#[tokio::test]
async fn a_pre_repo_job_is_followed_on_its_own_worker_after_the_default_changes() {
    let w = WorkerRun::new().await;
    let local = w.laptop.path().join("config/local/t/profile.yaml");
    std::fs::write(&local, "workers:\n  w: {root: /unused, command: ['true']}\n  lab: {root: /lab, command: ['true']}\nrun_on: w\n").unwrap();
    std::fs::write(w.laptop.path().join("config/active_profile"), "t").unwrap();
    let mut app = w.app();
    app.agents.get_mut("lead").unwrap().workspace.mode = "none".into();
    let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let mut ctx = app.load("W-1").unwrap().2;
    app.save_unchecked("W-1", IssueState::Detected, IssueState::Triage, None, &ctx).unwrap();
    let input = json!({"script_lines": 6, "gap_ms": 150});
    let job = w.crash_mid_job(&app, &mut ctx, input.clone()).await;
    assert_eq!(app.load("W-1").unwrap().2.remote_op.and_then(|r| r.worker).as_deref(), Some("w"));
    // The refiner's worker keeps its root while the job runs there.
    let rev = crate::settings::workers_read(w.laptop.path()).unwrap()["revision"].clone();
    let rows = |w_root: &str| json!([
        {"name": "w", "root": w_root, "jobs": 1, "command": ["true"]},
        {"name": "lab", "root": "/lab", "jobs": 1, "command": ["true"]}]);
    let e = app.db(|c| crate::settings::workers_save(w.laptop.path(), c, json!({"profile": "t", "revision": rev, "workers": rows("/moved")})))
        .unwrap_err().to_string();
    assert!(e.contains("worker w has 1 unfinished run"), "{e}");
    // The default moves to lab (down); a restarted serve follows the op on w all the same.
    std::fs::write(&local, "workers:\n  w: {root: /unused, command: ['true']}\n  lab: {root: /lab, command: ['true']}\nrun_on: lab\n").unwrap();
    let mut app2 = w.app_giving_up_after(300);
    app2.agents.get_mut("lead").unwrap().workspace.mode = "none".into();
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    assert!(ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_some()), "followed to its end on w");
    let out = app2.agent("W-1", &mut ctx, "lead", input).await.unwrap();
    assert_eq!(out["_job"], job.as_str(), "the settled outcome stands in for the call");
    assert_eq!(transcript(w.laptop.path(), &job).lines().count(), 6, "every line once");
    // Nothing was decided: once the repo is known, its default applies.
    assert_eq!((ctx.host.clone(), ctx.worker.clone()), (None, None));
    assert_eq!(app2.run_host(&ctx), Host::Worker("lab".into()));
}

#[tokio::test]
async fn a_lost_worker_keeps_the_op_and_the_retry_follows_it() {
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(600);
    let mut ctx = w.started(&app).await;
    // Settled already in this serve: a pending op is followed all the same.
    app.settled.lock().unwrap().insert("W-1".into());
    let input = json!({"script_lines": 8, "gap_ms": 150});
    let hidden = w.worker.path().join("hidden.sock");
    let cut = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                if transcript(w.laptop.path(), &r.job).lines().count() >= 2 {
                    break;
                }
            }
        }
        // The worker's daemon runs on; this laptop just can't reach it.
        std::fs::rename(w.socket(), &hidden).unwrap();
        app.remote("w").unwrap().drop_connection();
    };
    let (out, ()) = tokio::join!(app.agent("W-1", &mut ctx, "lead", input.clone()), cut);
    let e = out.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::WorkerLost>().is_some(), "{e:#}");
    let r = ctx.remote_op.clone().expect("no verdict about the op: kept");
    assert!(r.outcome.is_none());
    assert_eq!(app.load("W-1").unwrap().2.remote_op.map(|r| r.op), Some(r.op.clone()));

    std::fs::rename(&hidden, w.socket()).unwrap();
    let (state, _, _) = app.load("W-1").unwrap();
    app.settle_remote("W-1", state, &mut ctx).await.unwrap();
    assert!(ctx.remote_op.as_ref().is_some_and(|r| r.outcome.is_some()));
    let out = app.agent("W-1", &mut ctx, "lead", input).await.unwrap();
    assert_eq!(out["_job"], r.job.as_str(), "the same job, not a second one");
    assert_eq!(transcript(w.laptop.path(), &r.job).lines().count(), 8, "every line once");
    let status = w.daemon.as_ref().unwrap().daemon.ops.status(&r.op).unwrap().map(|s| s.as_str().to_string());
    assert_eq!(status.as_deref(), Some("done"), "never cancelled");
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new());
}

/// A run parked in WAITING_HOST with its op still running there: Stop ends the run at once
/// and queues the op's cancel, which goes out once the worker answers again.
#[tokio::test]
async fn stopping_a_parked_run_cancels_its_op_when_the_worker_returns() {
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = w.started(&app).await;
    let hidden = w.worker.path().join("hidden.sock");
    let cut = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                if transcript(w.laptop.path(), &r.job).lines().count() >= 2 {
                    break;
                }
            }
        }
        std::fs::rename(w.socket(), &hidden).unwrap();
        app.remote("w").unwrap().drop_connection();
    };
    let (out, ()) = tokio::join!(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 400, "gap_ms": 150})), cut);
    assert!(out.unwrap_err().downcast_ref::<crate::worker::WorkerLost>().is_some());
    let op = ctx.remote_op.clone().expect("kept").op;
    app.save_unchecked("W-1", IssueState::Planning, IssueState::WaitingHost, Some(IssueState::Planning), &ctx).unwrap();
    app.db(|c| db::request_stop(c, "W-1")).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), app.step_cancellable("W-1")).await
        .expect("the stop doesn't wait for the worker").unwrap();
    let (state, _, saved) = app.load("W-1").unwrap();
    assert_eq!(state, IssueState::Done);
    assert_eq!(saved.stopped_op, Some(StoppedOp { op: op.clone(), worker: "w".into() }));
    let pending = w.laptop.path().join("data/workers/w/pending-cancels").join(&op);
    assert!(pending.exists(), "the cancel waits for the worker");
    let ops = &w.daemon.as_ref().unwrap().daemon.ops;
    let status = |ops: &crate::worker::ops::OpStore| ops.status(&op).unwrap().map(|s| s.as_str().to_string());
    assert_eq!(status(ops).as_deref(), Some("running"));
    std::fs::rename(&hidden, w.socket()).unwrap();
    app.remote("w").unwrap().conn().await.unwrap();
    let mut seen = None;
    for _ in 0..250 {
        seen = status(ops);
        if seen.as_deref() == Some("cancelled") && !pending.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(seen.as_deref(), Some("cancelled"), "delivered on reconnect");
    assert!(!pending.exists(), "settled by the worker's result");
}

/// The stop's handoff (its op's cancel durable, the run not yet DONE): a rename of the paired
/// worker there sees the unfinished run, a crash there leaves the stop to be done again,
/// and after it the rename sees the pending cancel. The cancel is never lost or stranded.
#[tokio::test]
async fn a_stop_interrupted_at_its_handoff_never_loses_or_strands_its_cancel() {
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = w.started(&app).await;
    let hidden = w.worker.path().join("hidden.sock");
    let cut = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                if transcript(w.laptop.path(), &r.job).lines().count() >= 2 {
                    break;
                }
            }
        }
        std::fs::rename(w.socket(), &hidden).unwrap();
        app.remote("w").unwrap().drop_connection();
    };
    let (out, ()) = tokio::join!(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 400, "gap_ms": 150})), cut);
    assert!(out.unwrap_err().downcast_ref::<crate::worker::WorkerLost>().is_some());
    let op = ctx.remote_op.clone().expect("kept").op;
    app.save_unchecked("W-1", IssueState::Planning, IssueState::WaitingHost, Some(IssueState::Planning), &ctx).unwrap();
    // `w` as a paired entry in the settings the app saves (its executor is the test's own).
    let laptop = w.laptop.path().to_path_buf();
    std::fs::write(laptop.join("config/active_profile"), "t").unwrap();
    std::fs::write(laptop.join("config/local/t/profile.yaml"), "workers:\n  w:\n    root: /unused\n    paired: \
        {key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=, direct: '127.0.0.1:9'}\n").unwrap();
    let rename = |laptop: &Path| -> Result<Value> {
        let conn = db::open(&laptop.join("data/state.db"))?;
        let v = crate::settings::workers_read(laptop)?;
        let mut rows = v["workers"].as_array().unwrap().clone();
        rows[0]["name"] = json!("w2");
        crate::settings::workers_save(laptop, &conn, json!({"profile": v["profile"], "revision": v["revision"], "workers": rows}))
    };
    let pending = laptop.join("data/workers/w/pending-cancels").join(&op);
    app.db(|c| db::request_stop(c, "W-1")).unwrap();
    // Paused at the handoff: a rename is refused, then the process "dies" there.
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let (l, s, p) = (laptop.clone(), seen.clone(), pending.clone());
    *STOP_HANDOFF.lock().unwrap() = Some((laptop.clone(), Box::new(move || {
        assert!(p.exists(), "the cancel is durable before DONE");
        *s.lock().unwrap() = format!("{:#}", rename(&l).unwrap_err());
        bail!("crashed at the handoff")
    })));
    assert!(app.step_cancellable("W-1").await.is_err());
    assert!(seen.lock().unwrap().contains("unfinished run"), "{}", seen.lock().unwrap());
    let (state, _, _) = app.load("W-1").unwrap();
    assert_eq!(state, IssueState::WaitingHost, "not DONE yet");
    assert!(pending.exists());
    // Restarted: the stop request is still there, and the stop completes.
    drop(app);
    let app = w.app_giving_up_after(300);
    tokio::time::timeout(std::time::Duration::from_secs(5), app.step_cancellable("W-1")).await.unwrap().unwrap();
    let (state, _, saved) = app.load("W-1").unwrap();
    assert_eq!((state, saved.stopped_op), (IssueState::Done, Some(StoppedOp { op: op.clone(), worker: "w".into() })));
    assert!(pending.exists(), "still waiting for w");
    let e = format!("{:#}", rename(&laptop).unwrap_err());
    assert!(e.contains("w has 1 cancel waiting to be delivered"), "{e}");
    // w answers again: the cancel reaches its job, and only then can it be renamed.
    let ops = &w.daemon.as_ref().unwrap().daemon.ops;
    std::fs::rename(&hidden, w.socket()).unwrap();
    app.remote("w").unwrap().conn().await.unwrap();
    let mut status = None;
    for _ in 0..250 {
        status = ops.status(&op).unwrap().map(|s| s.as_str().to_string());
        if status.as_deref() == Some("cancelled") && !pending.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(status.as_deref(), Some("cancelled"));
    assert!(!pending.exists());
    assert_eq!(rename(&laptop).unwrap()["workers"][0]["name"], json!("w2"));
}

/// Spec §3.6: a worktree creation whose result is unknown counts as work on the worker.
#[tokio::test]
async fn a_lost_prepare_counts_as_work() {
    let w = WorkerRun::new().await;
    let clean = w.app();
    assert_eq!(w.started(&clean).await.worktree_intent, None, "a clean prepare leaves no intent");
    let app = w.app_giving_up_after(300);
    let mut ctx = unmade_w2(&app);
    // The worker's prepare hides its socket and never answers (`ScriptedExecutor`).
    std::fs::write(w.worker.path().join(crate::worker::testing::LOSE_PREPARE), "").unwrap();
    let hidden = w.worker.path().join("hidden.sock");
    let cut = async {
        while !hidden.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        app.remote("w").unwrap().drop_connection();
    };
    let (made, ()) = tokio::join!(app.ensure_worktree("W-2", &mut ctx), cut);
    let e = made.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::WorkerLost>().is_some(), "{e:#}");
    let saved = app.load("W-2").unwrap().2;
    assert_eq!((saved.worktree_intent.clone(), saved.main.worktree.clone()), (Some(Host::Worker("w".into())), None));
    assert_eq!(has_work(&saved).as_deref(), Some("w"));
    std::fs::rename(&hidden, w.socket()).unwrap();
    app.ensure_worktree("W-2", &mut ctx).await.unwrap();
    let saved = app.load("W-2").unwrap().2;
    assert!(saved.main.worktree.is_some());
    assert_eq!(saved.worktree_intent, None);
}

/// A worker lost while the code is synced made no worktree: the run can still move.
#[tokio::test]
async fn a_lost_sync_leaves_the_run_free_to_move() {
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = unmade_w2(&app);
    std::fs::rename(w.socket(), w.worker.path().join("hidden.sock")).unwrap();
    app.remote("w").unwrap().drop_connection();
    let e = app.ensure_worktree("W-2", &mut ctx).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::WorkerLost>().is_some(), "{e:#}");
    let saved = app.load("W-2").unwrap().2;
    assert_eq!((saved.worktree_intent.clone(), has_work(&saved)), (None, None));
    app.db(|c| move_run(w.laptop.path(), "t", c, "W-2", "local")).unwrap();
}
