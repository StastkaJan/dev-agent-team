use super::*;

#[tokio::test]
async fn a_worker_run_keeps_setup_output_without_a_restart() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    // The first Planning step: settled before its worktree exists, then made.
    let mut ctx = Ctx { repo: Some("calc".into()), worker: Some("w".into()), ..Default::default() };
    app.settle_remote("W-1", IssueState::Planning, &mut ctx).await.unwrap();
    app.ensure_worktree("W-1", &mut ctx).await.unwrap();
    app.save_ctx("W-1", &ctx).unwrap();
    // What a `setup:` gate leaves (vendor/, node_modules/): untracked, uncommitted.
    let wt = ctx.main.worktree.clone().unwrap();
    std::fs::create_dir_all(wt.join("vendor")).unwrap();
    std::fs::write(wt.join("vendor/autoload.php"), "<?php").unwrap();
    for state in [IssueState::Planning, IssueState::Chunks] {
        app.settle_remote("W-1", state, &mut ctx).await.unwrap();
        assert!(wt.join("vendor/autoload.php").exists(), "no restart, nothing discarded ({state:?})");
    }
    // A restarted serve while waiting doesn't touch the worker; its first worktree step
    // drops what the old serve left.
    let app2 = w.app();
    app2.settle_remote("W-1", IssueState::Escalated, &mut ctx).await.unwrap();
    assert!(wt.join("vendor/autoload.php").exists());
    app2.settle_remote("W-1", IssueState::Planning, &mut ctx).await.unwrap();
    assert!(!wt.join("vendor").exists(), "after a restart, as `recover` does here");
}

#[tokio::test]
async fn a_restarted_serve_leaves_a_review_checkout_as_it_is() {
    let w = WorkerRun::new().await;
    let app = w.app();
    w.with_pr();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    app.step(&key).await.unwrap(); // DETECTED → REVIEW_CONTEXT
    app.step(&key).await.unwrap(); // the pass: its checkout is made on `w`
    let (state, _, mut ctx) = app.load(&key).unwrap();
    assert_eq!(state, IssueState::ReviewLoop);
    let wt = ctx.main.worktree.clone().unwrap();
    assert!(wt.starts_with(w.worker.path()), "{}", wt.display());
    std::fs::write(wt.join("marker.txt"), "left by a reviewer's tool").unwrap();
    // A restarted serve: no `head`/`reset_to` on the checkout (the marker stays), and the
    // run counts as settled.
    let app2 = w.app();
    app2.settle_remote(&key, IssueState::ReviewLoop, &mut ctx).await.unwrap();
    assert!(wt.join("marker.txt").exists(), "a review checkout is left as it is");
    assert!(app2.settled.lock().unwrap().contains(&key));
}

#[tokio::test]
async fn a_review_pass_on_a_worker_reviews_the_laptops_diff_and_drafts_its_findings() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let head = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    for _ in 0..40 {
        app.step(&key).await.unwrap();
        if app.load(&key).unwrap().0 == IssueState::MyReview { break; }
    }
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!(state, IssueState::MyReview);
    let wt = ctx.main.worktree.clone().unwrap();
    assert!(wt.starts_with(w.worker.path()), "the checkout is the worker's: {}", wt.display());
    assert!(!w.laptop.path().join("data/worktrees").join(&key).exists(), "no laptop worktree");
    assert_eq!(crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]), head);
    // Every reviewer saw what this machine computes for the pinned pass: the same input, so
    // the same drafts as a local run.
    let snap = App::snapshot(&ctx).unwrap();
    let inputs: Vec<String> = app.db(|c| { let mut s = c.prepare("SELECT job_id FROM events WHERE kind='job_started' AND json_extract(json,'$.role')='code_reviewer'")?;
        let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?; Ok(rows) }).unwrap();
    assert!(!inputs.is_empty(), "a code_reviewer ran");
    for job in inputs {
        let dir = w.laptop.path().join("data/jobs").join(job);
        let input: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("input.json")).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("diff.patch")).unwrap(), snap.pass().diff);
        assert_eq!(input["revisions"]["head"].as_str(), Some(head.as_str()));
    }
    let r = ctx.review.unwrap();
    assert_eq!(r.findings.len(), 1, "one kept draft");
    assert_eq!(r.findings[0]["anchor"], "line");
}

#[tokio::test]
async fn a_writable_role_is_refused_on_a_pr_under_review() {
    let w = WorkerRun::new().await;
    let mut app = w.app();
    let mut ctx = w.started(&app).await;
    ctx.review = Some(Default::default());
    app.agents.get_mut("code_reviewer").unwrap().workspace.mode = "rw".into();
    let e = app.agent("W-1", &mut ctx, "code_reviewer", json!({})).await.unwrap_err().to_string();
    assert_eq!(e, "role code_reviewer would write to a PR under review; review roles are read-only");
    assert!(app.load("W-1").unwrap().2.remote_op.is_none(), "nothing was sent to the worker");
}

fn worker_grants(laptop: &std::path::Path) -> Vec<crate::mcp::WorkerGrant> {
    std::fs::read_dir(laptop.join("data/mcp/worker")).into_iter().flatten().flatten()
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()).collect()
}

#[tokio::test]
async fn a_live_mcp_role_runs_on_a_worker_through_the_laptops_gateway() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1,
        "mcp_calls": [{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "q"}}}]})).await.unwrap();
    assert!(out["mcp_replies"][0]["result"]["echo"].as_u64().is_some_and(|n| n > 0), "{out}");
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].headers.iter().any(|(n, v)| n == "authorization" && v.starts_with("Bearer ")));
    assert!(worker_grants(w.laptop.path()).is_empty(), "revoked at the job's end");
    assert_eq!(std::fs::read_dir(w.laptop.path().join("data/mcp/grants")).map_or(0, |d| d.count()), 0);
    assert!(app.load("W-1").unwrap().2.remote_op.is_none());
}

#[tokio::test]
async fn a_laptop_restart_keeps_a_live_mcp_jobs_grant() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    // The call comes well after the restart: the worker's job runs on meanwhile.
    let job = w.crash_mid_job(&app, &mut ctx, json!({"script_lines": 4, "gap_ms": 100,
        "mcp_calls": [{"server": "loki", "after_ms": 1500, "body": {"jsonrpc": "2.0", "id": 2, "method": "tools/call"}}]})).await;
    let r = app.load("W-1").unwrap().2.remote_op.unwrap();
    let grant = r.mcp_grant.clone().expect("recorded before Start");
    let before = crate::mcp::load_worker_grant(w.laptop.path(), &grant).unwrap();
    let ctx_text: String = app.db(|c| Ok(c.query_row("SELECT ctx FROM issues WHERE key = 'W-1'", [], |r| r.get(0))?)).unwrap();
    assert!(!ctx_text.contains(&before.key), "the run's record names the grant, never its key");
    assert!(before.expires.is_some(), "the job had started");
    app.remote("w").unwrap().drop_connection(); // the old serve is gone
    let app2 = w.app_mcp(&gw.url);
    let (state, _, mut ctx) = app2.load("W-1").unwrap();
    app2.settle_remote("W-1", state, &mut ctx).await.unwrap();
    let out = ctx.remote_op.clone().unwrap().outcome.unwrap().output.unwrap();
    assert!(out["mcp_replies"][0]["result"].is_object(), "answered after the restart: {out}");
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].headers.iter().any(|(n, v)| n == "authorization" && v == &format!("Bearer {}", before.key)), "the same key");
    assert_eq!(crate::mcp::load_worker_grant(w.laptop.path(), &grant).map(|g| g.expires).ok(), None, "acked: revoked");
    assert_eq!(r.job, job);
}

#[tokio::test]
async fn a_write_whose_reply_is_lost_is_not_resubmitted() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Hang).await;
    let app = Arc::new(w.app_mcp(&gw.url));
    let mut ctx = w.started(&app).await;
    let a = app.clone();
    let job = tokio::spawn(async move {
        a.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1,
            "mcp_calls": [{"server": "loki", "body": {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "write_it"}}}]})).await
    });
    for _ in 0..200 {
        if !gw.seen().is_empty() { break; }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(gw.seen().len(), 1, "the write reached the gateway");
    app.remote("w").unwrap().drop_connection(); // its reply can't come back now
    let out = job.await.unwrap().unwrap();
    assert_eq!(out["mcp_replies"][0]["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert!(out["mcp_replies"][0]["error"]["message"].as_str().unwrap().contains("outcome is unknown"));
    assert_eq!(gw.seen().len(), 1, "never resubmitted");
}

#[tokio::test]
async fn a_stopped_mcp_job_loses_its_grant_at_once() {
    let w = WorkerRun::new().await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    {
        let mut fut = Box::pin(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 50, "gap_ms": 100})));
        loop {
            tokio::select! {
                _ = &mut fut => panic!("the job ended before the stop"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            let running = app.load("W-1").unwrap().2.remote_op.is_some_and(|r| transcript(w.laptop.path(), &r.job).lines().count() >= 2);
            if running {
                break;
            }
        }
        assert!(!worker_grants(w.laptop.path()).is_empty(), "live while it runs");
        // A stop drops the step's future: `CancelGuard` cancels the op, and with it the grant.
    }
    assert!(worker_grants(w.laptop.path()).is_empty());
    assert_eq!(std::fs::read_dir(w.laptop.path().join("data/mcp/grants")).map_or(0, |d| d.count()), 0);
}

#[tokio::test]
async fn a_live_mcp_job_needs_a_fresh_dat_mcp_on_its_worker() {
    let mut w = WorkerRun::new().await;
    let bin = tempfile::tempdir().unwrap();
    w.reporting_images(bin.path()).await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let app = w.app_mcp(&gw.url);
    let mut ctx = w.started(&app).await;
    crate::worker::testing::laptop_with_images(w.laptop.path());
    let mut labels = crate::worker::stale::expected(w.laptop.path(), "w");
    labels.insert("dat/mcp".into(), "0123456789abcdef".into());
    crate::worker::testing::set_labels(bin.path(), &labels);
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    // The run needs no dat/mcp (no agents.yaml, no repo `mcp:`): only the live-MCP job does.
    app.host_ready("W-1", &mut ctx).await.unwrap();
    let e = app.agent_job("W-1", &mut ctx, "lead", json!({}), false).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some_and(|(_, why)|
        why == "images out of date on w (dat/mcp: this laptop's dat-mcp changed) — run `dat worker setup w`"), "{e:#}");
}

#[test]
fn a_job_needs_dat_mcp_exactly_when_it_makes_live_calls() {
    // `agent` is the job's final role (a package's, plus the repo's `mcp:` entries), the
    // one `mcp_prepare` gives tools to: prefetch alone makes no live call.
    let mut a = crate::worker::testing::agent();
    a.prefetch = Some("snap".into());
    assert_eq!(App::job_images(&a), [a.image.as_str()]);
    a.mcp = vec![("loki".into(), "q".into())];
    assert_eq!(App::job_images(&a), [a.image.as_str(), "dat/mcp"]);
}

#[tokio::test]
async fn a_prefetch_only_role_runs_on_a_worker_with_its_prefetch_in_the_input() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    let fake = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": {"lines": ["boom"]}})));
    app.gateway = fake.clone();
    let mut ctx = w.started(&app).await;
    app.agents.get_mut("lead").unwrap().prefetch = Some("snap".into());
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap();
    let job = out["_job"].as_str().unwrap();
    let read = |root: &std::path::Path| -> Value {
        serde_json::from_str(&std::fs::read_to_string(root.join("data/jobs").join(job).join("input.json")).unwrap()).unwrap()
    };
    assert_eq!(read(w.worker.path())["mcp_prefetch"], json!({"a": {"lines": ["boom"]}}), "the worker's job got the prefetch");
    assert_eq!(read(w.laptop.path())["mcp_prefetch"], read(w.worker.path())["mcp_prefetch"]);
    assert_eq!(fake.prefetches(), vec![("snap".to_string(), job.to_string(), "lead".to_string())]);
    let grants = w.laptop.path().join("data/mcp/grants");
    assert_eq!(std::fs::read_dir(&grants).map_or(0, |d| d.count()), 0, "a prefetch-only role gets no grant");
}

#[tokio::test]
async fn a_prefetch_over_one_mib_goes_to_the_worker_as_a_blob() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    // Over the 4 MiB line cap, so only the blob path can carry it.
    let big = "x".repeat(5 << 20);
    app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": big})));
    let mut ctx = w.started(&app).await;
    app.agents.get_mut("lead").unwrap().prefetch = Some("snap".into());
    // Only a `blob_put` makes the worker's blob dir (`blobs::Incoming::create`).
    let blobs = w.worker.path().join("data/worker/blobs");
    assert!(!blobs.exists(), "no blob before the job");
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap();
    let job = out["_job"].as_str().unwrap();
    let on_worker: Value = serde_json::from_str(&std::fs::read_to_string(
        w.worker.path().join("data/jobs").join(job).join("input.json")).unwrap()).unwrap();
    assert_eq!(on_worker["mcp_prefetch"]["a"].as_str().map(str::len), Some(5 << 20));
    let left: Vec<_> = std::fs::read_dir(&blobs).expect("the input went up as a blob").collect();
    assert!(left.is_empty(), "the job took its input blob: {left:?}");
}

#[tokio::test]
async fn a_job_gets_signed_executable_assets_and_stops_on_a_revoked_one() {
    let w = WorkerRun::new().await;
    let (_k, dir, cfg) = crate::knowledge::tests::setup(&["fmt-hook@1.0.0"]);
    let mut app = w.app();
    app.profile.dir = dir.clone();
    app.profile.knowledge = Some(cfg);
    let mut ctx = w.started(&app).await;
    let out = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap();
    let input: Value = serde_json::from_str(&std::fs::read_to_string(
        w.worker.path().join("data/jobs").join(out["_job"].as_str().unwrap()).join("input.json")).unwrap()).unwrap();
    assert_eq!(input["executable_assets"][0]["files"]["run.sh"], "echo hi\n");
    // ADR 0016: a revoked tag stops the run at its next job start
    std::fs::write(dir.join("revoked"), "fmt-hook@1.0.0\n").unwrap();
    let e = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap_err().to_string();
    assert_eq!(e, "executable assets not applied (ADR 0016): fmt-hook@1.0.0: tag fmt-hook@1.0.0 is revoked");
    let kinds: Vec<String> = app.db(|c| Ok(c.prepare("SELECT kind FROM events WHERE kind LIKE 'knowledge_%' ORDER BY rowid")?
        .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)).unwrap();
    assert_eq!(kinds, ["knowledge_asset_applied", "knowledge_asset_refused"]);
}

#[tokio::test]
async fn mcp_prepare_gives_tools_only_to_roles_with_live_calls() {
    let w = WorkerRun::new().await;
    w.mcp_yaml();
    let mut app = w.app();
    app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({"a": 1})));
    let mut a = crate::worker::testing::agent();
    a.model = "gpt-6.1-codex".into(); // prefetch needs no Claude model (spec §6.1)
    a.prefetch = Some("snap".into());
    let mut input = json!({});
    assert!(app.mcp_prepare(&a, "j1", &mut input).await.unwrap().is_none());
    assert_eq!(input["mcp_prefetch"], json!({"a": 1}));
    a.mcp = vec![("loki".into(), "q".into())];
    let (cfg, tools) = app.mcp_prepare(&a, "j2", &mut json!({})).await.unwrap().unwrap();
    assert_eq!(tools["loki"], ["q"]);
    assert!(cfg.servers.contains_key("loki"), "the config it loaded comes back with the tools");
}

#[tokio::test]
async fn publish_refuses_worker_history_without_the_runs_start() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let wt = ctx.main.worktree.clone().unwrap();
    // The worker replaces the run branch with a commit that has no parent.
    let git = crate::worker::testing::git;
    let rogue = git(&wt, &["commit-tree", "HEAD^{tree}", "-m", "rogue"]);
    git(&wt, &["reset", "-q", "--hard", &rogue]);
    let exec = app.executor(&ctx).unwrap();
    let repo = app.repo(&ctx).unwrap().clone();
    let e = app.publish("W-1", &mut ctx, "calc", &repo, &*exec).await.unwrap_err().to_string();
    assert!(e.contains("does not contain the run's start") && e.contains(&w.base), "{e}");
    assert_eq!(ctx.main.synced_sha.as_deref(), Some(rogue.as_str()), "fetched, but not published");
    let out = std::process::Command::new("git").arg("-C").arg(&w.src).args(["rev-parse", "--verify", "-q", "refs/heads/w-W-1"]).output().unwrap();
    assert!(!out.status.success(), "no PR branch was made");
}
