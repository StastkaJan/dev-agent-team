use super::*;

#[tokio::test]
async fn a_probe_answers_within_its_limit() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let r = app.remote("w").unwrap();
    r.probe(std::time::Duration::from_secs(5)).await.unwrap();
    let hidden = w.worker.path().join("hidden.sock");
    std::fs::rename(w.socket(), &hidden).unwrap();
    r.drop_connection();
    let t = std::time::Instant::now();
    assert!(r.probe(std::time::Duration::from_millis(300)).await.is_err());
    assert!(t.elapsed() < std::time::Duration::from_secs(2), "no reconnect loop");
    std::fs::rename(&hidden, w.socket()).unwrap();
    r.probe(std::time::Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn an_unreachable_worker_makes_the_run_wait_then_resume_where_it_was() {
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let ctx = w.started(&app).await; // W-1 on w, with a worktree
    app.save_unchecked("W-1", IssueState::Detected, IssueState::Chunks, Some(IssueState::Planning), &ctx).unwrap();
    let hidden = w.worker.path().join("hidden.sock");
    std::fs::rename(w.socket(), &hidden).unwrap();
    app.remote("w").unwrap().drop_connection();
    app.step("W-1").await.unwrap();
    let (state, _, ctx) = app.load("W-1").unwrap();
    assert_eq!(state, IssueState::WaitingHost);
    let wait = ctx.host_wait.clone().unwrap();
    assert_eq!(ctx.suspension.as_ref().map(|s| s.resume), Some(IssueState::Chunks));
    assert!(ctx.note.unwrap().contains("waiting for w"));
    // Within the minute: no probe, nothing changes.
    app.step("W-1").await.unwrap();
    assert_eq!(app.load("W-1").unwrap().2.host_wait.unwrap().next_probe, wait.next_probe);
    // After host_wait: the Inbox, and no picker (the run has a worktree there).
    let mut ctx = app.load("W-1").unwrap().2;
    ctx.host_wait = Some(crate::host::HostWait { wait_started_at: db::now() - 16 * 60, next_probe: 0, ..wait.clone() });
    app.save_ctx("W-1", &ctx).unwrap();
    app.step("W-1").await.unwrap();
    let ctx = app.load("W-1").unwrap().2;
    let id = ctx.inbox.clone().expect("a host_wait card");
    let (kind, body): (String, String) = app.db(|c| Ok(c.query_row("SELECT kind, body_json FROM inbox WHERE id = ?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!((kind.as_str(), body["can_move"].as_bool(), body["move_blocked"].as_str()), ("host_wait", Some(false), Some("already has work on w")));
    // Retry: a new wait, which resumes exactly CHUNKS (not prev_state PLANNING) once w answers.
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='retry' WHERE id=?1", [&id])?; Ok(()) }).unwrap();
    std::fs::rename(&hidden, w.socket()).unwrap();
    app.step("W-1").await.unwrap();
    let (state, _, ctx) = app.load("W-1").unwrap();
    assert_eq!((state, ctx.host_wait, ctx.inbox), (IssueState::Chunks, None, None));
}

/// A drained worker refuses a new job's start (spec §6.5): the run waits with the worker's
/// text, forgets the op that was never created (no `job_lost`, no discarded work), and
/// after the update the stage's fresh start runs exactly once.
#[tokio::test]
async fn a_drain_refuses_a_new_job_which_waits_and_then_runs_once() {
    use crate::worker::proto::Msg;
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = w.started(&app).await;
    let conn = crate::worker::daemon::connector_socket_path(w.worker.path());
    let hold = || async {
        let mut admin = crate::worker::testing::Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
        assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
        admin
    };
    let agent_ops = || std::fs::read_dir(w.worker.path().join("data/worker/ops")).map(|d| d.flatten()
        .filter(|e| std::fs::read_to_string(e.path().join("meta.json")).is_ok_and(|m| m.contains(r#""op":"agent_job""#))).count()).unwrap_or(0);
    let ops_before = agent_ops();
    let admin = hold().await;
    let e = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap_err();
    assert_eq!(crate::host::wait_cause(&e).map(|c| c.1), Some("updating dat to 0.1.0-alpha.7, waiting for 0 jobs".into()), "{e:#}");
    let saved = app.load("W-1").unwrap().2;
    assert!(saved.remote_op.is_none() && ctx.remote_op.is_none(), "no op was created: nothing to resume");
    let lost: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'job_lost'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(lost, 0);
    assert_eq!(agent_ops(), ops_before);
    // A step with the drain held parks the run in WAITING_HOST with the worker's text (its
    // first chunk's first op is refused).
    ctx.plan = Some(json!({"chunks": [{"title": "c1"}]}));
    app.save_unchecked("W-1", IssueState::Detected, IssueState::Chunks, Some(IssueState::Planning), &ctx).unwrap();
    app.step("W-1").await.unwrap();
    let (state, _, saved) = app.load("W-1").unwrap();
    assert_eq!(state, IssueState::WaitingHost, "{:?}", saved.note);
    assert!(saved.note.as_deref().is_some_and(|n| n.contains("updating dat to 0.1.0-alpha.7")), "{:?}", saved.note);
    assert!(saved.host_wait.is_some());
    assert_eq!(saved.suspension.map(|s| s.resume), Some(IssueState::Chunks));
    assert!(saved.remote_op.is_none());
    drop(admin);
    let mut ok = None;
    for _ in 0..50 {
        match app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await {
            Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            r => {
                ok = Some(r);
                break;
            }
        }
    }
    ok.expect("the drain lifted").unwrap();
    assert_eq!(agent_ops(), ops_before + 1, "the stage's fresh start ran exactly once");
}

/// Claude I1: each minute of a drain, a waiting run starts its stage again and is refused.
/// Nothing ran, so no cycle leaves a job behind: no `job_started` (so no failed
/// `job_finished` closing it), no job directory, no credential marked used.
#[tokio::test]
async fn refused_starts_during_a_drain_leave_no_jobs() {
    use crate::worker::proto::Msg;
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = w.started(&app).await;
    let conn = crate::worker::daemon::connector_socket_path(w.worker.path());
    let mut admin = crate::worker::testing::Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
    assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
    let jobs_dir = w.laptop.path().join("data/jobs");
    let dirs = || std::fs::read_dir(&jobs_dir).map(|d| d.count()).unwrap_or(0);
    let before = dirs();
    // `lead` writes: its checkpoint (a git op) is refused before the job; `code_reviewer`
    // doesn't: the agent op's own start is refused.
    for role in ["lead", "code_reviewer", "code_reviewer", "code_reviewer"] {
        let e = app.agent("W-1", &mut ctx, role, json!({"script_lines": 1})).await.unwrap_err();
        assert!(crate::worker::refused_op(&e).is_some(), "{e:#}");
    }
    let count = |kind: &str| app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = ?1", [kind], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!((count("job_started"), count("job_finished")), (0, 0), "no job ran, so none is shown, failed or not");
    assert_eq!(dirs(), before, "no job directory per refusal");
    let used: Option<i64> = app.db(|c| Ok(db::cred_state(c, "c1")?.last_used_at)).unwrap();
    assert_eq!(used, None, "the credential wasn't used");
    drop(admin);
}

/// Claude F2: an op saved before its start reached the worker (the connection was lost
/// meanwhile) is followed by `settle_op`, whose `start` a drain refuses: the worker never
/// created the op, so the run forgets it quietly (no `job_lost`, no discarded work) and
/// waits; after the update the stage starts afresh.
#[tokio::test]
async fn a_drain_refusing_a_pending_ops_resume_forgets_the_op() {
    use crate::worker::proto::Msg;
    let w = WorkerRun::new().await;
    let app = w.app_giving_up_after(300);
    let mut ctx = w.started(&app).await;
    ctx.remote_op = Some(RemoteOp { op: "op-never-started".into(), job: "W-1-lead-gone".into(), role: "lead".into(), credential: "c1".into(),
        outcome: None, input: None, readonly_base: None, worker: Some("w".into()), mcp_grant: None });
    app.save_ctx("W-1", &ctx).unwrap();
    let conn = crate::worker::daemon::connector_socket_path(w.worker.path());
    let mut admin = crate::worker::testing::Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
    assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
    let e = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some(), "a wait: {e:#}");
    assert!(ctx.remote_op.is_none() && app.load("W-1").unwrap().2.remote_op.is_none(), "the op was never created: forgotten");
    let count = |kind: &str| app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = ?1", [kind], |r| r.get::<_, i64>(0))?)).unwrap();
    assert_eq!(count("job_lost"), 0);
    drop(admin);
    let mut ok = None;
    for _ in 0..50 {
        match app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await {
            Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            r => {
                ok = Some(r);
                break;
            }
        }
    }
    ok.expect("the drain lifted").unwrap();
    assert_eq!(count("job_lost"), 0, "no job was lost: none had started");
}

#[tokio::test]
async fn a_worker_with_old_images_makes_the_run_wait_until_setup_rebuilds_them() {
    let mut w = WorkerRun::new().await;
    let bin = tempfile::tempdir().unwrap();
    w.reporting_images(bin.path()).await;
    let app = w.app();
    let ctx = w.started(&app).await; // W-1 on w, with a worktree
    app.save_unchecked("W-1", IssueState::Detected, IssueState::Chunks, Some(IssueState::Planning), &ctx).unwrap();
    // This laptop now has image contexts; the worker's dat/agent-base is another build,
    // and it has no dat/egress, which calc (no `stack:`) doesn't need.
    crate::worker::testing::laptop_with_images(w.laptop.path());
    let mut labels = crate::worker::stale::expected(w.laptop.path(), "w");
    labels.insert("dat/agent-base".into(), "0123456789abcdef".into());
    labels.remove("dat/egress");
    crate::worker::testing::set_labels(bin.path(), &labels);
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    app.step("W-1").await.unwrap();
    let (state, _, ctx) = app.load("W-1").unwrap();
    let why = "images out of date on w (dat/agent-base) — run `dat worker setup w`";
    assert_eq!(state, IssueState::WaitingHost);
    assert_eq!(ctx.suspension.as_ref().map(|s| (s.resume, s.reason.as_str())), Some((IssueState::Chunks, why)));
    assert_eq!(ctx.note.as_deref(), Some(format!("waiting for w: {why}").as_str()));
    // Setup rebuilt dat/agent-base; the next probe resumes the run.
    labels.insert("dat/agent-base".into(), crate::worker::stale::expected(w.laptop.path(), "w")["dat/agent-base"].clone());
    crate::worker::testing::set_labels(bin.path(), &labels);
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    let mut ctx = app.load("W-1").unwrap().2;
    ctx.host_wait.as_mut().unwrap().next_probe = 0;
    app.save_ctx("W-1", &ctx).unwrap();
    app.step("W-1").await.unwrap();
    let (state, _, ctx) = app.load("W-1").unwrap();
    assert_eq!((state, ctx.host_wait), (IssueState::Chunks, None));
}

#[tokio::test]
async fn an_op_already_on_the_worker_is_settled_whatever_its_images() {
    let mut w = WorkerRun::new().await;
    let bin = tempfile::tempdir().unwrap();
    w.reporting_images(bin.path()).await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    crate::worker::testing::laptop_with_images(w.laptop.path());
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    let e = app.host_ready("W-1", &mut ctx).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some_and(|(_, why)| why.starts_with("images out of date on w (")), "{e:#}");
    ctx.remote_op = Some(RemoteOp { op: "op-1".into(), job: "W-1-lead-x".into(), role: "lead".into(), credential: "c1".into(),
        outcome: None, input: None, readonly_base: None, worker: Some("w".into()), mcp_grant: None });
    app.host_ready("W-1", &mut ctx).await.unwrap();
}

#[tokio::test]
async fn a_job_checks_its_own_image_too() {
    let mut w = WorkerRun::new().await;
    let bin = tempfile::tempdir().unwrap();
    w.reporting_images(bin.path()).await;
    let mut app = w.app();
    // The run's needed set (no agents.yaml) has no dat/agent-playwright; this role uses it.
    app.agents.get_mut("lead").unwrap().image = "dat/agent-playwright".into();
    let mut ctx = w.started(&app).await;
    crate::worker::testing::laptop_with_images(w.laptop.path());
    let mut labels = crate::worker::stale::expected(w.laptop.path(), "w");
    labels.insert("dat/agent-playwright".into(), "0123456789abcdef".into());
    crate::worker::testing::set_labels(bin.path(), &labels);
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    app.host_ready("W-1", &mut ctx).await.unwrap();
    let e = app.agent_job("W-1", &mut ctx, "lead", json!({}), false).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some_and(|(_, why)| why == "images out of date on w (dat/agent-playwright) — run `dat worker setup w`"), "{e:#}");
}

#[tokio::test]
async fn no_job_starts_on_a_worker_whose_images_are_old() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let jobs = |app: &App| app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'job_started'", [], |r| r.get::<_, i64>(0))?)).unwrap();
    let dirs = || std::fs::read_dir(w.laptop.path().join("data/jobs")).map_or(0, |d| d.count());
    let (before, dirs_before) = (jobs(&app), dirs());
    crate::worker::testing::laptop_with_images(w.laptop.path());
    tokio::time::sleep(crate::worker::remote::IMAGES_FRESH).await;
    // Placed already, its step's probe passed long ago: the job itself checks. The test
    // daemon has no Docker: its images can't be judged, which waits too.
    let e = app.agent_job("W-1", &mut ctx, "lead", json!({}), false).await.unwrap_err();
    assert!(crate::host::wait_cause(&e).is_some_and(|(h, why)| h == "w" && why.starts_with("couldn't check the images on w")), "{e:#}");
    assert_eq!(jobs(&app), before, "no job started");
    assert_eq!(dirs(), dirs_before, "no job directory left");
    assert!(ctx.remote_op.is_none(), "no op recorded");
}

#[tokio::test]
async fn a_daemon_restart_redoes_the_job_from_its_checkpoint() {
    let mut w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let daemon = w.daemon.take().unwrap();
    let (laptop, worker, dat) = (w.laptop.path().to_path_buf(), w.worker.path().to_path_buf(), w.dat.clone());
    let app_ref = &app;
    let restart = async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Some(r) = app_ref.load("W-1").unwrap().2.remote_op {
                if transcript(&laptop, &r.job).lines().count() >= 2 {
                    break;
                }
            }
        }
        daemon.kill();
        WorkerRun::spawn_daemon(&worker, &dat).await
    };
    let (out, d2) = tokio::join!(app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 8, "gap_ms": 150})), restart);
    w.daemon = Some(d2);
    let out = out.unwrap();
    let job = out["_job"].as_str().unwrap().to_string();
    app.db(|c| {
        let count = |kind: &str| c.query_row("SELECT COUNT(*) FROM events WHERE job_id = ?1 AND kind = ?2", params![job, kind], |r| r.get::<_, u32>(0));
        assert_eq!(count("job_started")?, 2, "started again after the restart");
        let lost: String = c.query_row("SELECT json_extract(json, '$.error') FROM events WHERE job_id = ?1 AND kind = 'job_finished' ORDER BY seq LIMIT 1", [&job], |r| r.get(0))?;
        assert_eq!(lost, "worker restarted");
        Ok(())
    }).unwrap();
    assert_eq!(crate::worker::testing::git(&w.src, &["show", "refs/dat/run/W-1:agent.txt"]), job);
    // Two ops appended to one transcript, each line of each once: the redo's eight last.
    let lines: Vec<String> = transcript(w.laptop.path(), &job).lines().map(String::from).collect();
    assert!(lines.len() >= 10, "{lines:?}");
    for (i, l) in lines[lines.len() - 8..].iter().enumerate() {
        assert!(l.contains(&format!("step {i}")), "{l}");
    }
    assert_eq!(unacked_ops(w.laptop.path()), Vec::<String>::new(), "the restarted op's verdict was acked too");
}

#[tokio::test]
async fn worker_agents_get_the_profiles_repositories_as_their_own_refs() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
    let copy = w.worker.path().join("data/repos/refs/calc.git");
    assert_eq!(crate::worker::testing::git(&copy, &["rev-parse", "refs/remotes/origin/master"]), w.base,
        "a repository without an origin shows its local branches");
    assert!(copy.join("shallow").is_file(), "tips only");
}

#[tokio::test]
async fn a_repository_left_out_of_a_workers_refs_says_why() {
    let w = WorkerRun::new().await;
    let base = w.base.clone();
    let script: String = (0..=crate::executor::MAX_REF_BRANCHES).map(|i| format!("update refs/heads/b{i} {base}\n")).collect();
    crate::worker::tunnel::update_refs(&w.src.join(".git"), &script).unwrap();
    let app = w.app();
    let mut ctx = w.started(&app).await;
    app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
    assert!(!w.worker.path().join("data/repos/refs/calc.git").exists());
    let reason: String = app.db(|c| Ok(c.query_row(
        "SELECT json_extract(json, '$.reason') FROM events WHERE kind = 'refs_skipped' AND json_extract(json, '$.repo') = 'calc'", [], |r| r.get(0))?)).unwrap();
    assert!(reason.contains("more than 1000 branches"), "{reason}");
}

#[tokio::test]
async fn a_stopped_worker_run_acks_its_op() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let issue: Issue = serde_json::from_str(r#"{"key":"S-1","summary":"test"}"#).unwrap();
    enqueue(&conn, &issue, "test").unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    // A result stored for the op after its cancel went out (a cancel racing the follow).
    let seq = tmp.path().join("data/workers/ops/op-s.seq");
    std::fs::create_dir_all(seq.parent().unwrap()).unwrap();
    std::fs::write(&seq, r#"{"next":3,"offset":10,"result":{"err":"cancelled"}}"#).unwrap();
    let (_, _, mut ctx) = app.load("S-1").unwrap();
    ctx.worker = Some("w".into());
    ctx.remote_op = Some(RemoteOp { op: "op-s".into(), job: "S-1-lead-x".into(), role: "lead".into(), credential: "c1".into(), ..Default::default() });
    app.save_ctx("S-1", &ctx).unwrap();
    app.db(|c| db::request_stop(c, "S-1")).unwrap();
    app.step_cancellable("S-1").await.unwrap();
    let (state, _, ctx) = app.load("S-1").unwrap();
    assert_eq!(state, IssueState::Done);
    assert!(ctx.remote_op.is_none());
    assert_eq!(ctx.stopped_op, Some(StoppedOp { op: "op-s".into(), worker: "w".into() }));
    assert!(!seq.exists(), "acked");
    // An op that names its own worker, on a run that doesn't.
    let issue: Issue = serde_json::from_str(r#"{"key":"S-2","summary":"test"}"#).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let (_, _, mut ctx) = app.load("S-2").unwrap();
    ctx.remote_op = Some(RemoteOp { op: "op-t".into(), worker: Some("w".into()), ..Default::default() });
    app.save_ctx("S-2", &ctx).unwrap();
    app.db(|c| db::request_stop(c, "S-2")).unwrap();
    app.step_cancellable("S-2").await.unwrap();
    let (_, _, ctx) = app.load("S-2").unwrap();
    assert_eq!(ctx.stopped_op, Some(StoppedOp { op: "op-t".into(), worker: "w".into() }));
}

/// The card's title follows the wait's reason (spec §11), as its body does.
#[test]
fn a_host_wait_title_says_why() {
    assert_eq!(host_wait_title("K-1", "desk", "updating dat to 0.1.0-alpha.7, waiting for 1 job"), "K-1: desk is updating");
    assert_eq!(host_wait_title("K-1", "desk", "being updated by its owner (installing dat there)"), "K-1: desk is updating");
    assert_eq!(host_wait_title("K-1", "desk", "unreachable for 900 s: refused"), "K-1: desk isn't answering");
    assert_eq!(host_wait_title("K-1", "desk", "unreachable: timed out"), "K-1: desk isn't answering");
    assert_eq!(host_wait_title("K-1", "desk", "offline (relay unreachable)"), "K-1: desk isn't answering");
    assert_eq!(host_wait_title("K-1", "desk", "draining: it takes no new runs"), "K-1: waiting for desk");
}

/// A cancel that can't be made durable (its pending-cancel path is unwritable) keeps the
/// run from being DONE: the op and the stop request stay, a rename of the worker is
/// refused, and once the path is writable the stop completes with the marker written.
#[tokio::test]
async fn a_stop_whose_cancel_cant_be_queued_waits_and_retries() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let issue: Issue = serde_json::from_str(r#"{"key":"S-3","summary":"test"}"#).unwrap();
    enqueue(&conn, &issue, "test").unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let (_, _, mut ctx) = app.load("S-3").unwrap();
    ctx.worker = Some("w".into());
    ctx.remote_op = Some(RemoteOp { op: "op-f".into(), job: "S-3-lead-x".into(), role: "lead".into(), worker: Some("w".into()), ..Default::default() });
    app.save_unchecked("S-3", IssueState::Detected, IssueState::WaitingHost, Some(IssueState::Planning), &ctx).unwrap();
    // `w` paired in the saved settings, for the rename (the app keeps its loaded entry).
    std::fs::write(tmp.path().join("config/active_profile"), "t").unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  w:\n    root: /unused\n    paired: \
        {key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=, direct: '127.0.0.1:9'}\n").unwrap();
    let rename = |root: &Path| -> Result<Value> {
        let conn = db::open(&root.join("data/state.db"))?;
        let v = crate::settings::workers_read(root)?;
        let mut rows = v["workers"].as_array().unwrap().clone();
        rows[0]["name"] = json!("w2");
        crate::settings::workers_save(root, &conn, json!({"profile": v["profile"], "revision": v["revision"], "workers": rows}))
    };
    // The marker can't be written: its directory is a file.
    let dir = tmp.path().join("data/workers/w/pending-cancels");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, "").unwrap();
    app.db(|c| db::request_stop(c, "S-3")).unwrap();
    let e = tokio::time::timeout(std::time::Duration::from_secs(5), app.step_cancellable("S-3")).await
        .expect("no wait for the worker").unwrap_err();
    assert!(format!("{e:#}").contains("op-f"), "{e:#}");
    let (state, _, saved) = app.load("S-3").unwrap();
    assert_eq!(state, IssueState::WaitingHost, "not DONE without a durable cancel");
    assert_eq!(saved.remote_op.map(|r| r.op).as_deref(), Some("op-f"));
    assert!(saved.note.unwrap_or_default().contains("couldn't queue the cancel of op-f on w"));
    let stops: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM stop_requests WHERE key='S-3'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(stops, 1, "the stop is retried");
    assert!(format!("{:#}", rename(tmp.path()).unwrap_err()).contains("unfinished run"));
    // Writable again: the stop completes, the cancel queued.
    std::fs::remove_file(&dir).unwrap();
    app.step_cancellable("S-3").await.unwrap();
    let (state, _, saved) = app.load("S-3").unwrap();
    assert_eq!((state, saved.remote_op.is_none()), (IssueState::Done, true));
    assert!(dir.join("op-f").exists());
    assert!(format!("{:#}", rename(tmp.path()).unwrap_err()).contains("w has 1 cancel waiting to be delivered"));
}
