use super::*;

#[test]
fn every_new_run_records_its_host_choice() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n  off: {ssh: mrc@off.lan, root: ~/w, drain: true}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let start = |k: &str, choice: HostChoice| start_ticket(tmp.path(), &conn, k, &choice);
    start("H-1", HostChoice::Default).unwrap();
    assert_eq!((ctx_of(&conn, "H-1").host, ctx_of(&conn, "H-1").host_choice), (None, HostChoice::Default));
    assert!(placed(&conn, "H-1").is_empty(), "decided once the repo is known");
    start("H-2", HostChoice::Explicit(Host::Local)).unwrap();
    assert_eq!(ctx_of(&conn, "H-2").host, Some(Host::Local));
    start("H-3", HostChoice::Explicit(Host::Worker("desk".into()))).unwrap();
    assert_eq!(ctx_of(&conn, "H-3").worker.as_deref(), Some("desk"));
    assert_eq!(placed(&conn, "H-3"), [("desk".to_string(), "--on".to_string())]);
    let e = start("H-4", HostChoice::Explicit(Host::Worker("lab".into()))).unwrap_err().to_string();
    assert!(e.contains("unknown worker lab"), "{e}");
    let e = start("H-5", HostChoice::Explicit(Host::Worker("off".into()))).unwrap_err().to_string();
    assert!(e.contains("worker off is draining") && e.contains("dat worker drain off --undo"), "{e}");
    let e = start("H.6", HostChoice::Explicit(Host::Worker("desk".into()))).unwrap_err().to_string();
    assert!(e.contains("can't run on worker desk"), "{e}");
    assert!(conn.query_row("SELECT 1 FROM issues WHERE key IN ('H-4','H-5','H.6')", [], |_| Ok(())).is_err(), "a refused start writes nothing");
    // A failed start (already with the team) writes no second placement.
    assert!(start("H-3", HostChoice::Explicit(Host::Worker("desk".into()))).is_err());
    assert_eq!(placed(&conn, "H-3").len(), 1);
    // A review goes to a worker as an issue does.
    let info = crate::vcs::PrInfo { id: 7, state: "OPEN".into(), head: "h".into(), ..Default::default() };
    let desk = HostChoice::Explicit(Host::Worker("desk".into()));
    let key = start_run(tmp.path(), "t", &conn, &desk, |c| crate::review::enqueue_review_with_package(c, "calc", &info, "manual", None, None, &desk)).unwrap();
    assert_eq!(ctx_of(&conn, &key).host, Some(Host::Worker("desk".into())));
    assert_eq!(placed(&conn, &key), [("desk".to_string(), "--on".to_string())]);
    let info = crate::vcs::PrInfo { id: 8, ..info };
    let local = HostChoice::Explicit(Host::Local);
    let key = start_run(tmp.path(), "t", &conn, &local, |c| crate::review::enqueue_review_with_package(c, "calc", &info, "manual", None, None, &local)).unwrap();
    assert_eq!(ctx_of(&conn, &key).host, Some(Host::Local));
}

#[test]
fn start_run_waits_for_a_writer_instead_of_failing_busy() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n", "{}\n");
    let path = tmp.path().join("data/state.db");
    let conn = db::open(&path).unwrap();
    // A serve writing at the same moment: we wait for its lock instead of failing with SQLITE_BUSY.
    let other = db::open(&path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    other.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('X-1', 'DONE', '{}', 0, 0)", []).unwrap();
    let root = tmp.path().to_path_buf();
    let started = std::thread::spawn(move || {
        start_ticket(&root, &conn, "W-2", &HostChoice::Explicit(Host::Worker("desk".into()))).map(|_| conn)
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    other.execute_batch("COMMIT").unwrap();
    let conn = started.join().unwrap().unwrap();
    let (state, worker, package): (String, Option<String>, Option<String>) = conn.query_row(
        "SELECT state, json_extract(ctx, '$.worker'), json_extract(ctx, '$.package.id') FROM issues WHERE key = 'W-2'", [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
    assert_eq!((state.as_str(), worker.as_deref(), package.as_deref()), ("DETECTED", Some("desk"), Some("team")));
    assert_eq!(placed(&conn, "W-2").len(), 1);
}

#[test]
fn start_run_rechecks_the_worker_under_the_settings_lock() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    // `dat worker rm desk` holds the lock and removes the worker meanwhile.
    let rm = crate::settings::settings_lock(tmp.path()).unwrap();
    let root = tmp.path().to_path_buf();
    let started = std::thread::spawn(move || {
        start_ticket(&root, &conn, "W-3", &HostChoice::Explicit(Host::Worker("desk".into()))).map(|_| ())
    });
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!started.is_finished(), "start waits for the lock");
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "{}\n").unwrap();
    drop(rm);
    let e = started.join().unwrap().unwrap_err().to_string();
    assert!(e.contains("unknown worker desk"), "{e}");
}

#[test]
fn every_start_waits_for_the_settings_lock() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let lock = crate::settings::settings_lock(tmp.path()).unwrap();
    let root = tmp.path().to_path_buf();
    let started = std::thread::spawn(move || start_ticket(&root, &conn, "W-5", &HostChoice::Default).map(|_| ()));
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!started.is_finished(), "a Default start waits for the lock too (spec §3.3)");
    drop(lock);
    started.join().unwrap().unwrap();
}

#[tokio::test]
async fn disabled_packages_leave_existing_runs_untouched() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    let issue = serde_json::from_str(r#"{"key":"PKG-1","summary":"test"}"#).unwrap();
    enqueue(&conn, &issue, "test").unwrap();
    let info = crate::vcs::PrInfo { id: 7, title: "test".into(), ..Default::default() };
    let review = crate::review::enqueue_review(&conn, "repo", &info, "test").unwrap();
    let app = App {
        profile: profile::Profile { app_packages: vec![], ..profile::load(&root, "default").unwrap() },
        tracker: crate::tracker::Tracker::Local { dir: tmp.path().into() },
        creds: vec![], agents: Default::default(), model_override: None,
        conn: std::sync::Mutex::new(conn), running: Default::default(),
        sem: tokio::sync::Semaphore::new(1), active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
        cleaning: Default::default(), cleanup_turns: Default::default(), gateway: Arc::new(crate::mcp::Docker), local: None, root,
    };
    for key in ["PKG-1", review.as_str()] {
        let before = serde_json::to_value(app.load(key).unwrap().2).unwrap();
        app.step(key).await.unwrap();
        assert_eq!(serde_json::to_value(app.load(key).unwrap().2).unwrap(), before);
        assert_eq!(app.load(key).unwrap().0, IssueState::Detected);
    }
}

#[tokio::test]
async fn local_review_waits_for_my_verdict_before_the_pr() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    for k in ["LR-1", "LR-2", "LR-3"] {
        enqueue(&conn, &serde_json::from_str(&format!(r#"{{"key":"{k}","summary":"test"}}"#)).unwrap(), "test").unwrap();
    }
    let app = App {
        profile: profile::load(&root, "default").unwrap(),
        tracker: Tracker::Local { dir: tmp.path().into() },
        creds: vec![], agents: Default::default(), model_override: None,
        conn: Mutex::new(conn), running: Default::default(),
        sem: tokio::sync::Semaphore::new(1), active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
        cleaning: Default::default(), cleanup_turns: Default::default(), gateway: Arc::new(crate::mcp::Docker), local: None,
        root: tmp.path().into(),
    };
    let open = |key: &str| app.db(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM inbox WHERE team_id=?1 AND kind='local_review' AND state='open'", [key], |r| r.get::<_, u32>(0))?)).unwrap();
    let wait = |key: &str| {
        let (_, _, mut ctx) = app.load(key).unwrap();
        assert_eq!(app.before_pr(key, &mut ctx).unwrap(), IssueState::LocalReview);
        app.save_unchecked(key, IssueState::Detected, IssueState::LocalReview, None, &ctx).unwrap();
        assert_eq!(open(key), 1);
    };
    let review = |key: &str, verdict: &str| app.db(|c| {
        c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES (?1, ?2, 'review', 'answered', ?3, 0)",
            params![format!("{key}-review"), key, json!({"verdict": verdict, "summary": "rename x"}).to_string()])?;
        Ok(())
    }).unwrap();

    wait("LR-1");
    app.step("LR-1").await.unwrap();
    assert_eq!(app.load("LR-1").unwrap().0, IssueState::LocalReview, "nothing is pushed without me");
    review("LR-1", "approve");
    app.step("LR-1").await.unwrap();
    assert_eq!(app.load("LR-1").unwrap().0, IssueState::PrDraft);
    assert_eq!(open("LR-1"), 0);

    wait("LR-2");
    review("LR-2", "request_changes");
    app.step("LR-2").await.unwrap();
    let (state, _, ctx) = app.load("LR-2").unwrap();
    assert_eq!(state, IssueState::Planning);
    assert!(ctx.feedback[0].contains("rename x") && ctx.inbox.is_none() && open("LR-2") == 0);

    wait("LR-3");
    let id = app.load("LR-3").unwrap().2.inbox.unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='approve' WHERE id=?1", [&id])?; Ok(()) }).unwrap();
    app.step("LR-3").await.unwrap();
    assert_eq!(app.load("LR-3").unwrap().0, IssueState::PrDraft);
}
