use super::*;

#[test]
fn review_to_feedback() {
    let r = json!({"verdict": "request_changes", "summary": " Use one guard ",
        "comments": [{"file": "src/calc.js", "line": 12, "text": "duplicate check"}, {"file": "tests/a.js", "text": "x"}]});
    assert_eq!(review_feedback(&r),
        "Requester's code review — changes requested: Use one guard\n- src/calc.js:12: duplicate check\n- tests/a.js:?: x");
}

#[test]
fn review_comments_name_their_repo() {
    let r = json!({"summary": "s", "comments": [{"repo": "lib", "file": "a.rs", "line": 3, "text": "t"}, {"file": "b.rs", "line": 1, "text": "u"}]});
    assert_eq!(review_feedback(&r), "Requester's code review — changes requested: s\n- [lib] a.rs:3: t\n- b.rs:1: u");
}

#[test]
fn worker_gates_carry_file_names_and_sizes_never_contents() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 1);
    std::fs::write(src.join(".gitignore"), ".env.local\n").unwrap();
    std::fs::write(src.join(".env.local"), "TOKEN=sekrit").unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
        &format!("atlas: {{vcs: local, source: '{}', base: master, stack: {{dockerfile: Dockerfile, files: [.env.local]}}}}\n", src.display()));
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let mut ctx = Ctx { repo: Some("atlas".into()), main: RepoState { worktree: Some(tmp.path().join("wt")), ..Default::default() }, ..Default::default() };
    assert!(app.gate_spec("A-1", &ctx).unwrap().files.is_empty(), "a run here resolves its own files");
    ctx.worker = Some("w".into());
    let spec = app.gate_spec("A-1", &ctx).unwrap();
    assert_eq!(spec.files.iter().map(|f| (f.rel.as_str(), f.size)).collect::<Vec<_>>(), [(".env.local", 12)]);
    let sent = serde_json::to_string(&spec).unwrap();
    assert!(!sent.contains("sekrit") && !sent.contains(&src.display().to_string()), "{sent}");
}

#[test]
fn worker_gates_ship_the_from_file_not_the_checkout_copy() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 1);
    std::fs::write(src.join(".gitignore"), ".env.local\n").unwrap();
    std::fs::write(src.join(".env.local"), "TOKEN=sekrit-checkout").unwrap();
    let from = tmp.path().join("box.env");
    std::fs::write(&from, "T=scoped").unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
        &format!("atlas: {{vcs: local, source: '{}', base: master, stack: {{dockerfile: Dockerfile, files: [{{path: .env.local, from: '{}'}}]}}}}\n", src.display(), from.display()));
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let ctx = Ctx { repo: Some("atlas".into()), worker: Some("w".into()), main: RepoState { worktree: Some(tmp.path().join("wt")), ..Default::default() }, ..Default::default() };
    let spec = app.gate_spec("A-1", &ctx).unwrap();
    assert_eq!(spec.files.iter().map(|f| (f.rel.as_str(), f.size)).collect::<Vec<_>>(), [(".env.local", 8)]);
}

#[test]
fn a_finished_review_leaves_its_cleanup_in_the_same_write() {
    let (tmp, src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let mut ctx = Ctx { repo: Some("calc".into()), review: Some(crate::review::Review { gen: 3, ..Default::default() }), main: RepoState { source: Some(src.clone()), worktree: Some(tmp.path().join("data/worktrees/calc-pr1")), ..Default::default() }, ..Default::default() };
    crate::host::set_host(&mut ctx, Host::Worker("w".into()));
    app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('calc-pr1','REVIEW_WATCH','{}',0,0)", [])?; Ok(()) }).unwrap();
    app.save_unchecked("calc-pr1", IssueState::ReviewWatch, IssueState::Done, None, &ctx).unwrap();
    let rows = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].gen, rows[0].host.as_str(), rows[0].root.as_str(), rows[0].source.as_deref()), (3, "w", "/unused", Some(src.as_path())));
    // An issue run keeps its worktree: no row.
    let issue = Ctx { main: RepoState { worktree: Some("/w".into()), ..Default::default() }, ..Default::default() };
    app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('T-1','PR_MONITOR','{}',0,0)", [])?; Ok(()) }).unwrap();
    app.save_unchecked("T-1", IssueState::PrMonitor, IssueState::Done, None, &issue).unwrap();
    assert_eq!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().len(), 1);
}

#[test]
fn a_cleanup_row_records_the_worker_its_op_runs_on() {
    let (tmp, src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let mut ctx = Ctx { repo: Some("calc".into()), review: Some(crate::review::Review { gen: 1, ..Default::default() }), remote_op: Some(RemoteOp { op: "op-1".into(), worker: Some("w".into()), ..Default::default() }), main: RepoState { source: Some(src), ..Default::default() }, ..Default::default() };
    crate::host::set_host(&mut ctx, Host::Local);
    app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('calc-pr1','REVIEW_LOOP','{}',0,0)", [])?; Ok(()) }).unwrap();
    app.save_unchecked("calc-pr1", IssueState::ReviewLoop, IssueState::Done, None, &ctx).unwrap();
    let rows = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!((rows[0].host.as_str(), rows[0].op.as_deref(), rows[0].op_worker.as_deref()), ("local", Some("op-1"), Some("w")));
    assert_eq!(app.db(|c| db::cleanups_on(c, "calc-pr1", Some("local"))).unwrap().len(), 1);
    assert!(app.db(|c| db::cleanups_on(c, "calc-pr1", Some("w"))).unwrap().is_empty());
}

#[tokio::test]
async fn done_runs_left_with_a_checkout_are_swept() {
    let (tmp, _src, _head) = review_root();
    let app = Arc::new(test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap()));
    let wt = |k: &str| { let p = tmp.path().join("data/worktrees").join(k); std::fs::create_dir_all(&p).unwrap(); p };
    let old = db::now() - KEEP_DONE_SECS - 1;
    let review = Ctx { review: Some(Default::default()), main: RepoState { worktree: Some(wt("calc-pr1")), ..Default::default() }, ..Default::default() };
    let stale = Ctx { main: RepoState { worktree: Some(wt("T-1")), ..Default::default() }, ..Default::default() };
    let fresh = Ctx { main: RepoState { worktree: Some(wt("T-2")), ..Default::default() }, ..Default::default() };
    app.db(|c| {
        // A review that ended before cleanups existed: swept at once, however recent.
        for (k, ctx, at) in [("calc-pr1", &review, db::now()), ("T-1", &stale, old), ("T-2", &fresh, db::now())] {
            c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES (?1,'DONE',?2,?3,?3)",
                params![k, serde_json::to_string(ctx)?, at])?;
        }
        Ok(())
    }).unwrap();
    app.clone().run_cleanups().await;
    assert!(!wt_exists(&tmp, "calc-pr1") && !wt_exists(&tmp, "T-1"));
    assert!(wt_exists(&tmp, "T-2"), "a recent issue run keeps its worktree");
    assert!(app.load("T-1").unwrap().2.main.worktree.is_none(), "forgotten in the ctx, so queued once");
    assert!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    fn wt_exists(tmp: &tempfile::TempDir, k: &str) -> bool { tmp.path().join("data/worktrees").join(k).exists() }
}

#[tokio::test]
async fn old_job_dirs_of_finished_runs_are_pruned() {
    let (tmp, _src, _head) = review_root();
    let app = Arc::new(test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap()));
    let old = db::now() - KEEP_JOBS_SECS - 1;
    app.db(|c| {
        for (k, state, at) in [("T-1", "DONE", old), ("T-2", "DONE", db::now()), ("T-3", "IMPLEMENT", old)] {
            c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES (?1,?2,'{}',?3,?3)", params![k, state, at])?;
        }
        Ok(())
    }).unwrap();
    let jobs = tmp.path().join("data/jobs");
    let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(KEEP_JOBS_SECS as u64 + 60);
    for (j, age) in [("T-1-implementer-aa", aged), ("T-1-scout-new", std::time::SystemTime::now()), ("T-2-implementer-bb", aged),
                     ("T-3-implementer-cc", aged), ("T-12-scout-dd", aged), ("gone-scout-ee", aged)] {
        std::fs::create_dir_all(jobs.join(j)).unwrap();
        std::fs::File::open(jobs.join(j)).unwrap().set_modified(age).unwrap();
    }
    app.clone().run_cleanups().await;
    let mut left: Vec<String> = std::fs::read_dir(&jobs).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    left.sort();
    // T-1 DONE long ago and T-12 / gone without a live run: pruned once old. T-2 DONE
    // recently and T-3 still going keep theirs, however old.
    assert_eq!(left, ["T-1-scout-new", "T-2-implementer-bb", "T-3-implementer-cc"]);
}

#[tokio::test]
async fn a_stopped_reviews_cleanup_row_records_its_op() {
    let (tmp, src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let mut ctx = Ctx { repo: Some("calc".into()), review: Some(crate::review::Review { gen: 1, ..Default::default() }), remote_op: Some(RemoteOp { op: "op-1".into(), worker: Some("w".into()), ..Default::default() }), main: RepoState { source: Some(src), ..Default::default() }, ..Default::default() };
    crate::host::set_host(&mut ctx, Host::Worker("w".into()));
    app.db(|c| {
        c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('calc-pr1','REVIEW_LOOP',?1,0,0)",
            [serde_json::to_string(&ctx)?])?;
        db::request_stop(c, "calc-pr1")
    }).unwrap();
    app.step_cancellable("calc-pr1").await.unwrap();
    let (state, _, ctx) = app.load("calc-pr1").unwrap();
    assert_eq!(state, IssueState::Done);
    assert!(ctx.remote_op.is_none(), "acked and cleared");
    // A crash right after DONE still leaves the op to the cleanup, on its worker.
    let rows = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!((rows.len(), rows[0].op.as_deref(), rows[0].op_worker.as_deref()), (1, Some("op-1"), Some("w")));
}

#[test]
fn inbox_items_of_one_kind_added_within_a_second_get_their_own_ids() {
    let (tmp, _src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let ids: Vec<String> = (0..3).map(|_| app.inbox_add("K-1", "pr_review", "t", json!({})).unwrap()).collect();
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3, "{ids:?}");
    // Only an id conflict is retried; any other failure surfaces as itself.
    app.db(|c| Ok(c.execute_batch("CREATE UNIQUE INDEX one_title ON inbox (title) WHERE kind = 'other'")?)).unwrap();
    app.inbox_add("K-1", "other", "u", json!({})).unwrap();
    let e = format!("{:#}", app.inbox_add("K-1", "other", "u", json!({})).unwrap_err());
    assert!(e.contains("UNIQUE constraint failed: inbox.title"), "{e}");
}

#[tokio::test]
async fn a_reused_review_key_gets_a_new_generation() {
    let (tmp, _src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    let (_, _, mut ctx) = app.load(&key).unwrap();
    ctx.review.as_mut().unwrap().gen = 2;
    app.db(|c| db::add_cleanup(c, &db::Cleanup { key: key.clone(), gen: 4, host: "local".into(), root: String::new(), source: None, op: None, op_worker: None })).unwrap();
    app.save_unchecked(&key, IssueState::ReviewWatch, IssueState::Done, None, &ctx).unwrap();
    let again = enqueue_pr(&app, &HostChoice::Default).await;
    assert_eq!(again, key);
    assert_eq!(app.load(&key).unwrap().2.review.unwrap().gen, 4, "the next pass is generation 5");
}

#[tokio::test]
async fn a_finished_review_is_cleaned_up_on_its_worker_even_after_an_outage() {
    let mut w = WorkerRun::new().await;
    w.with_pr();
    let app = Arc::new(w.app_giving_up_after(300));
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    while app.load(&key).unwrap().0 != IssueState::MyReview { app.step(&key).await.unwrap(); }
    let wt = app.load(&key).unwrap().2.main.worktree.unwrap();
    app.db(|c| { db::request_stop(c, &key)?; Ok(()) }).unwrap();
    app.step_cancellable(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::Done);
    w.daemon.take().unwrap().kill();
    app.clone().run_cleanups().await;
    let row = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!(row.len(), 1, "kept for the next pass");
    assert!(wt.exists());
    w.daemon = Some(WorkerRun::spawn_daemon(w.worker.path(), &w.dat).await);
    app.db(|c| { c.execute("UPDATE cleanup SET next_at = 0", [])?; Ok(()) }).unwrap();
    app.clone().run_cleanups().await;
    assert!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    assert!(!wt.exists(), "the worker's checkout is gone");
    assert!(crate::worker::testing::git(&w.src, &["for-each-ref", &format!("refs/dat/{key}/")]).is_empty(), "and the pinned refs");
}

#[tokio::test]
async fn a_key_reused_after_a_stop_finishes_the_old_cleanup_before_its_checkout() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    while app.load(&key).unwrap().0 != IssueState::MyReview { app.step(&key).await.unwrap(); }
    app.db(|c| { db::request_stop(c, &key)?; Ok(()) }).unwrap();
    app.step_cancellable(&key).await.unwrap(); // DONE, cleanup row for generation 1 pending
    let again = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    app.step(&again).await.unwrap();
    app.step(&again).await.unwrap(); // REVIEW_CONTEXT: the old cleanup first, then the checkout
    let (state, _, ctx) = app.load(&again).unwrap();
    assert_eq!(state, IssueState::ReviewLoop);
    assert_eq!(ctx.review.as_ref().unwrap().gen, 2);
    assert!(ctx.main.worktree.unwrap().exists(), "the old forget ran before, not after, the new checkout");
    assert!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    assert!(crate::worker::testing::git(&w.src, &["for-each-ref", "--format=%(refname)", &format!("refs/dat/{key}/1/")]).is_empty());
}

#[tokio::test]
async fn a_reloaded_serve_shares_the_cleanup_turns_of_the_one_before() {
    let (tmp, _src, _head) = review_root();
    let open = || test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    // `dat serve` rebuilds `App` on a settings change; the process-wide state goes along.
    let shared = ServeShared::default();
    let (mut old, mut new) = (open(), open());
    shared.give(&mut old);
    shared.give(&mut new);
    new.db(|c| db::add_cleanup(c, &db::Cleanup { key: "calc-pr1".into(), gen: 1, host: "local".into(), ..Default::default() })).unwrap();
    let held = old.cleanup_turn("calc-pr1", true).await.unwrap();
    let ms = std::time::Duration::from_millis;
    assert!(tokio::time::timeout(ms(200), new.finish_cleanups("calc-pr1", Some(&Host::Local))).await.is_err(),
        "a new run waits for the old serve's cleanup of the key");
    // The loop doesn't wait for a busy key: it comes back next pass.
    let new = Arc::new(new);
    tokio::time::timeout(ms(200), new.clone().run_cleanups()).await.expect("the loop skips a busy key");
    assert_eq!(new.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().len(), 1);
    drop(held);
    new.finish_cleanups("calc-pr1", Some(&Host::Local)).await.unwrap();
    assert!(new.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    assert!(shared.cleanup_turns.lock().unwrap().is_empty(), "no entry outlives its holders");
}
