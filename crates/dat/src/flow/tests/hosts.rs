use super::*;

#[tokio::test]
async fn stop_cancels_a_step_waiting_for_a_job_slot() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let tmp = tempfile::tempdir().unwrap();
    let conn = db::open(&tmp.path().join("state.db")).unwrap();
    let issue = serde_json::from_str(r#"{"key":"STOP-1","summary":"test"}"#).unwrap();
    enqueue(&conn, &issue, "test").unwrap();
    conn.execute("UPDATE issues SET state='TRIAGE'", []).unwrap();
    let app = App {
        profile: profile::load(&root, "default").unwrap(),
        agents: crate::config::load_agents(&root).unwrap(),
        tracker: Tracker::Local { dir: tmp.path().into() },
        creds: vec![], model_override: None, conn: Mutex::new(conn),
        running: Default::default(), sem: tokio::sync::Semaphore::new(0),
        active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
        cleaning: Default::default(), cleanup_turns: Default::default(), gateway: Arc::new(crate::mcp::Docker), local: None, root,
    };
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        app.db(|c| {
            db::event(c, Some("STOP-1"), Some("job-1"), "job_started", &json!({"role":"refiner"}))?;
            c.execute("INSERT INTO inbox (id, team_id, state, created_at) VALUES ('question', 'STOP-1', 'open', 0)", [])?;
            db::request_stop(c, "STOP-1")
        }).unwrap();
    };
    let run = async { app.step_cancellable("STOP-1").await.unwrap(); };
    tokio::time::timeout(std::time::Duration::from_secs(2), async { tokio::join!(run, stop); }).await.unwrap();
    let (state, _, ctx) = app.load("STOP-1").unwrap();
    assert_eq!(state, IssueState::Done);
    assert_eq!(ctx.note.as_deref(), Some("Stopped by user"));
    app.db(|c| {
        assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind='job_finished'", [], |r| r.get::<_, u32>(0))?, 1);
        assert_eq!(c.query_row("SELECT state FROM inbox WHERE id='question'", [], |r| r.get::<_, String>(0))?, "closed");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM stop_requests", [], |r| r.get::<_, u32>(0))?, 0);
        // A deliberate restart works after stopping.
        enqueue(c, &issue, "manual")
    }).unwrap();
    assert_eq!(app.load("STOP-1").unwrap().0, IssueState::Detected);
}

#[test]
fn cancelled_jobs_release_their_credential_slot() {
    let running = Mutex::new(HashMap::from([("credential".to_string(), 1)]));
    let reservation = RunningCredential { running: &running, id: "credential".into() };
    drop(reservation);
    assert_eq!(running.lock().unwrap()["credential"], 0);
}

#[test]
fn box_keep_splits_this_machine_from_workers() {
    let now = 1_000_000;
    let row = |k: &str, s: &str, w: Option<&str>, at: i64| (k.to_string(), s.to_string(), w.map(String::from), at);
    let (local, workers) = box_keep(&[row("L-1", "CHUNKS", None, now), row("L-2", "PR_DRAFT", None, now),
        row("R-1", "PLANNING", Some("desk"), now), row("R-2", "DONE", Some("desk"), now - 60),
        row("R-3", "CI_WAIT", Some("lab"), now), row("R-4", "DONE", Some("old"), now - 3 * 86_400)], now);
    assert_eq!(local, HashSet::from(["L-1", "R-1", "R-2", "R-3", "R-4"].map(String::from)),
        "boxes of worker runs are never reaped here (a shared Docker would show them)");
    assert_eq!(workers, BTreeMap::from([("desk".to_string(), vec!["R-1".to_string()]), ("lab".to_string(), vec![])]),
        "a worker with only long-finished runs isn't asked");
}

#[test]
fn the_startup_sweep_leaves_worker_runs_and_other_roots_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let ours = format!("{}\t{}", crate::runner::root_id(root).unwrap(), root.display());
    let b = |key: &str, root: &str, managed: bool, running: bool| crate::stack::BoxInfo {
        key: key.into(), root: root.into(), repo: String::new(), memory: 0, volume: String::new(), proxy_key: String::new(), managed, running,
    };
    let boxes = vec![b("L-1", &ours, true, true), b("R-1", &ours, true, true), b("T-1", "someone-else\t/other", true, true),
        b("U-1", "", true, true), b("L-2", &ours, true, false), b("L-3", &ours, false, true)];
    let remote = HashSet::from(["R-1".to_string()]);
    assert_eq!(startup_sweep_keys(root, boxes, &remote), ["L-1", "U-1"]);
}

#[test]
fn a_peered_run_checks_every_repo_for_the_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let stack = "stack: {compose: c.yml, service: app}";
    profile::test_bundle(tmp.path(), "{}\n", &format!(
        "atlas: {{vcs: local}}\npr: {{vcs: local, {stack}}}\nweb: {{vcs: local, commands: {{setup_host: npm ci}}}}\n"));
    let p = profile::load(tmp.path(), "t").unwrap();
    let peers = |names: &[&str]| names.iter().map(|n| crate::peers::Peer { repo: n.to_string(), ..Default::default() }).collect::<Vec<_>>();
    assert!(check_remote_peers(&p, &peers(&["pr"]), "desk").is_ok());
    let e = format!("{:#}", check_remote_peers(&p, &peers(&["pr", "web"]), "desk").unwrap_err());
    assert!(e.contains("peer web") && e.contains("setup_host"), "{e}");
    // The images the worker must have are the union over the run's repositories.
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), p, conn);
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    assert!(!app.run_images(&ctx).contains(crate::stack::BOX_IMAGE), "a primary without a stack needs no box image");
    ctx.peers = peers(&["pr"]);
    assert!(app.run_images(&ctx).contains(crate::stack::BOX_IMAGE) && app.run_images(&ctx).contains(crate::stack::EGRESS_IMAGE));
}

#[test]
fn workers_take_files_and_host_images_but_not_host_setup() {
    let repo = |y: &str| serde_yaml::from_str::<profile::Repo>(y).unwrap();
    assert!(check_remote_repo("calcstack", &repo("vcs: local\nstack: {compose: c.yml, service: app}"), "desk").is_ok());
    assert!(check_remote_repo("calc", &repo("vcs: local\ncommands: {test: x}"), "desk").is_ok());
    assert!(check_remote_repo("atlas", &repo("vcs: local\nstack: {compose: c.yml, service: app, files: [.env]}"), "desk").is_ok());
    assert!(check_remote_repo("atlas", &repo("vcs: local\nstack: {compose: c.yml, service: app, preload_images: [x, {image: y, context: ctx}]}"), "desk").is_ok());
    let e = check_remote_repo("web", &repo("vcs: local\ncommands: {setup_host: npm ci}"), "desk").unwrap_err().to_string();
    assert!(e.contains("setup_host") && e.contains("files:"), "{e}");
}

#[test]
fn run_keys_a_worker_cant_name_are_refused_at_placement() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n", "{}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let long = "W".repeat(65);
    for key in ["W.1", "W/1", long.as_str()] {
        let e = start_ticket(tmp.path(), &conn, key, &HostChoice::Explicit(Host::Worker("desk".into()))).unwrap_err().to_string();
        assert!(e.contains("can't run on worker desk") && e.contains(key), "{e}");
        let rows: u32 = conn.query_row("SELECT COUNT(*) FROM issues WHERE key = ?1", [key], |r| r.get(0)).unwrap();
        assert_eq!(rows, 0, "nothing enqueued for {key}");
    }
    // This machine takes them as before.
    start_ticket(tmp.path(), &conn, "W.1", &HostChoice::Default).unwrap();
    start_ticket(tmp.path(), &conn, "W/1", &HostChoice::Explicit(Host::Local)).unwrap();
}

#[test]
fn untouched_reads_the_synced_commit_on_a_worker() {
    let mut ctx = Ctx { worker: Some("desk".into()), main: RepoState { worktree: Some("/elsewhere/K-1".into()), base_sha: Some("b".into()), synced_sha: Some("b".into()), ..Default::default() }, ..Default::default() };
    assert!(App::untouched(&ctx));
    ctx.main.synced_sha = Some("c".into());
    assert!(!App::untouched(&ctx));
    ctx.main.synced_sha = None;
    assert!(App::untouched(&ctx));
}

fn two_worker_app(tmp: &Path) -> App {
    profile::test_bundle(tmp,
        "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/w}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\nrun_on: desk\n",
        "atlas: {vcs: local}\ncalc: {vcs: local}\n");
    std::fs::write(tmp.join("config/local/t/repos.yaml"), "atlas: {run_on: lab}\n").unwrap();
    let conn = db::open(&tmp.join("data/state.db")).unwrap();
    test_app(tmp, profile::load(tmp, "t").unwrap(), conn)
}

#[tokio::test]
async fn a_direction_to_an_escalated_team_run_buys_one_more_replan() {
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    let answer = |id: &str| app.db(|c| {
        c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES (?1, 'K-1', 'escalation', 'answered', 'redo c3', 0)", [id])?;
        Ok(())
    }).unwrap();
    // Built work (a PR), so the direction goes to the manager, not back to triage.
    let pr = Some(Pr { id: 1, url: "u".into() });
    let mut ctx = Ctx { repo: Some("calc".into()), planning_rounds: MAX_PLANNING_ROUNDS + 1, ..Default::default() };
    ctx.main.pr = pr;
    ctx.inbox = Some("e1".into());
    answer("e1");
    assert_eq!(app.waiting_for_me("K-1", IssueState::Escalated, &mut ctx).await.unwrap(), IssueState::Planning);
    assert_eq!(ctx.planning_rounds, MAX_PLANNING_ROUNDS - 1, "planning() may run once more");
}

#[tokio::test]
async fn a_default_host_is_resolved_once_the_repo_is_known() {
    use crate::host::{set_host, Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    // Before the repo is known, jobs run on the profile default; nothing is decided.
    let mut ctx = Ctx::default();
    assert_eq!(app.executor(&ctx).unwrap().worker(), Some("desk"));
    app.resolve_host("K-0", &mut ctx).unwrap();
    assert_eq!(ctx.host, None);
    for (key, repo, want, reason) in [("K-1", "atlas", "lab", "repo default"), ("K-2", "calc", "desk", "profile default")] {
        let mut ctx = Ctx { repo: Some(repo.into()), ..Default::default() };
        app.resolve_host(key, &mut ctx).unwrap();
        assert_eq!((ctx.host.clone(), ctx.worker.as_deref()), (Some(Host::Worker(want.into())), Some(want)));
        app.resolve_host(key, &mut ctx).unwrap(); // once only
        app.db(|c| { assert_eq!(placed(c, key), [(want.to_string(), reason.to_string())]); Ok(()) }).unwrap();
    }
    // An explicit host is never re-resolved.
    let mut ctx = Ctx { repo: Some("atlas".into()), host_choice: HostChoice::Explicit(Host::Local), ..Default::default() };
    set_host(&mut ctx, Host::Local);
    app.resolve_host("K-3", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Local));
    // A review run goes to its default worker as an issue does.
    let mut ctx = Ctx { repo: Some("calc".into()), review: Some(Default::default()), ..Default::default() };
    app.resolve_host("K-4", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    app.db(|c| { assert_eq!(placed(c, "K-4"), [("desk".to_string(), "profile default".to_string())]); Ok(()) }).unwrap();
}

/// A worker's root changes under the settings lock (`workers_save`): a default placement
/// waits for it, and places a run only on a worker the fresh config still has as loaded.
#[test]
fn default_placement_waits_for_the_settings_lock_and_rechecks_the_worker() {
    use crate::host::Host;
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    let lock = crate::settings::settings_lock(tmp.path()).unwrap();
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    std::thread::scope(|s| {
        let placing = s.spawn(|| app.resolve_host("K-1", &mut ctx));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!placing.is_finished(), "placement waits for the settings lock");
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"),
            "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/w}\n  lab: {ssh: mrc@lab.lan, root: ~/elsewhere}\nrun_on: desk\n").unwrap();
        drop(lock);
        let e = placing.join().unwrap().unwrap_err();
        assert!(crate::host::wait_cause(&e).is_some_and(|(h, _)| h == "lab"), "{e:#}");
    });
    assert_eq!(ctx.host, None);
    app.db(|c| { assert!(placed(c, "K-1").is_empty()); Ok(()) }).unwrap();
    // Once the serve reloads the settings, the run is placed.
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), app.conn.into_inner().unwrap());
    app.resolve_host("K-1", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("lab".into())));
}

/// Lock order is the settings lock, then `App::db`, everywhere: a run that `poll` (or
/// `poll_reviews`) starts waits for the settings lock without holding the db, so a step
/// placing a worker (settings lock, then db) can't deadlock with it.
#[test]
fn a_polled_start_waits_for_the_settings_lock_outside_the_db() {
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    let lock = crate::settings::settings_lock(tmp.path()).unwrap();
    let issue: Issue = serde_json::from_str(r#"{"key":"P-1","summary":"test"}"#).unwrap();
    std::thread::scope(|s| {
        let polled = s.spawn(|| app.start_default_run(|c| { enqueue(c, &issue, "trigger comment")?; Ok("P-1".into()) }));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!polled.is_finished(), "the start waits for the settings lock");
        // What a placing step does next while holding the settings lock: use the db.
        let (tx, rx) = std::sync::mpsc::channel();
        let app = &app;
        s.spawn(move || { let _ = app.db(|_| Ok(())); let _ = tx.send(()); });
        let free = rx.recv_timeout(std::time::Duration::from_secs(2)).is_ok();
        drop(lock);
        assert!(free, "the db is free while the start waits for the settings lock");
        assert_eq!(polled.join().unwrap().unwrap(), "P-1");
    });
    app.db(|c| { assert_eq!(c.query_row("SELECT state FROM issues WHERE key = 'P-1'", [], |r| r.get::<_, String>(0))?, "DETECTED"); Ok(()) }).unwrap();
}

/// Spec §3.3: a placement and its `placed` event are one write; a crash between them can't
/// leave a host that is never placed again.
#[test]
fn a_placement_is_saved_with_its_event_or_not_at_all() {
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    app.db(|c| {
        c.execute(r#"INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('K-1', 'TRIAGE', '{"repo":"atlas"}', 0, 0)"#, [])?;
        c.execute_batch("CREATE TRIGGER crash BEFORE INSERT ON events WHEN NEW.kind = 'placed' BEGIN SELECT RAISE(ABORT, 'crash'); END")?;
        Ok(())
    }).unwrap();
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    assert!(app.resolve_host("K-1", &mut ctx).is_err());
    let mut stored = app.load("K-1").unwrap().2;
    assert_eq!(stored.host, None, "no host without its placed event");
    app.db(|c| { c.execute_batch("DROP TRIGGER crash")?; Ok(()) }).unwrap();
    app.resolve_host("K-1", &mut stored).unwrap();
    assert_eq!(app.load("K-1").unwrap().2.worker.as_deref(), Some("lab"));
    app.db(|c| { assert_eq!(placed(c, "K-1"), [("lab".to_string(), "repo default".to_string())]); Ok(()) }).unwrap();
}

/// Spec §3.3 step 2: a re-triage onto another repo before any work re-resolves a `Default`
/// host to the new repo's default; work, or an explicit host, keeps the machine.
#[tokio::test]
async fn a_default_run_that_changes_repo_before_work_is_placed_again() {
    use crate::host::{set_host, Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    let mut ctx = Ctx { repo: Some("atlas".into()), ..Default::default() };
    app.resolve_host("K-1", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("lab".into())));
    App::switch_repo(&mut ctx, Some("atlas".into())); // same repo: nothing changes
    assert_eq!(ctx.host, Some(Host::Worker("lab".into())));
    App::switch_repo(&mut ctx, Some("calc".into()));
    assert_eq!((ctx.host.clone(), ctx.worker.clone(), ctx.repo.as_deref()), (None, None, Some("calc")));
    app.resolve_host("K-1", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    app.db(|c| { assert_eq!(placed(c, "K-1"), [("lab".into(), "repo default".into()), ("desk".into(), "profile default".into())]); Ok(()) }).unwrap();
    // A worktree that survives the switch (work was done) keeps its machine.
    ctx.main.worktree = Some("/elsewhere/K-1".into());
    App::switch_repo(&mut ctx, Some("atlas".into()));
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    // And one whose creation is in flight (its result unknown).
    ctx.main.worktree = None;
    ctx.worktree_intent = Some(Host::Worker("desk".into()));
    App::switch_repo(&mut ctx, Some("calc".into()));
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    // So does an explicit choice.
    let mut ctx = Ctx { repo: Some("atlas".into()), host_choice: HostChoice::Explicit(Host::Local), ..Default::default() };
    set_host(&mut ctx, Host::Local);
    App::switch_repo(&mut ctx, Some("calc".into()));
    assert_eq!(ctx.host, Some(Host::Local));
}

#[tokio::test]
async fn the_first_step_of_a_review_places_it() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let info = crate::vcs::PrInfo { id: 7, state: "OPEN".into(), head: "h".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    app.step(&key).await.unwrap();
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!((state, ctx.host), (IssueState::ReviewContext, Some(crate::host::Host::Local)));
}

/// The Inbox card of a run: its kind and body.
fn card(app: &App, id: &str) -> (String, Value) {
    let (kind, body): (String, String) = app.db(|c| Ok(c.query_row(
        "SELECT kind, body_json FROM inbox WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    (kind, serde_json::from_str(&body).unwrap())
}

/// Ages a run's wait past `host_wait`, with its probe due.
fn age_wait(app: &App, key: &str) {
    let mut ctx = app.load(key).unwrap().2;
    let wait = ctx.host_wait.clone().unwrap();
    ctx.host_wait = Some(crate::host::HostWait { wait_started_at: db::now() - 16 * 60, next_probe: 0, ..wait });
    app.save_ctx(key, &ctx).unwrap();
}

fn set_state(app: &App, key: &str, state: IssueState, ctx: &Ctx) {
    app.save_unchecked(key, IssueState::Detected, state, None, ctx).unwrap();
}

#[tokio::test]
async fn a_draining_default_waits_without_a_host() {
    let tmp = tempfile::tempdir().unwrap();
    let local = |drain: bool| format!("workers:\n  desk: {{ssh: mrc@desk.lan, root: ~/w, drain: {drain}}}\nrun_on: desk\n");
    profile::test_bundle(tmp.path(), &local(true), "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    for key in ["D-1", "D-2", "D-3"] {
        start_ticket(tmp.path(), &conn, key, &HostChoice::Default).unwrap();
    }
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    // A state that needs no worker doesn't wait for it: the host is placed later.
    for state in [IssueState::NeedsInfo, IssueState::Done] {
        let ctx = Ctx { repo: Some("calc".into()), ..app.load("D-3").unwrap().2 };
        set_state(&app, "D-3", state, &ctx);
        app.step("D-3").await.unwrap();
        let (now, _, ctx) = app.load("D-3").unwrap();
        assert_eq!((now, ctx.host, ctx.host_wait), (state, None, None));
    }
    let ctx = Ctx { repo: Some("calc".into()), ..app.load("D-1").unwrap().2 };
    set_state(&app, "D-1", IssueState::Planning, &ctx);
    app.step("D-1").await.unwrap();
    let (state, _, ctx) = app.load("D-1").unwrap();
    assert_eq!((state, ctx.host.clone()), (IssueState::WaitingHost, None));
    let wait = ctx.suspension.clone().unwrap();
    assert!(ctx.host_wait.is_some() && wait.reason.contains("draining") && wait.resume == IssueState::Planning, "{wait:?}");

    // Before the repo is known, a draining profile default takes no refiner job either; after
    // host_wait the Inbox has it, and `stop` ends the run.
    set_state(&app, "D-2", IssueState::Triage, &app.load("D-2").unwrap().2);
    app.step("D-2").await.unwrap();
    let (state, _, ctx) = app.load("D-2").unwrap();
    assert_eq!((state, ctx.host.clone()), (IssueState::WaitingHost, None));
    assert!(ctx.host_wait.is_some() && ctx.suspension.unwrap().reason.contains("draining"));
    age_wait(&app, "D-2");
    app.step("D-2").await.unwrap();
    let id = app.load("D-2").unwrap().2.inbox.expect("a host_wait card");
    let (kind, body) = card(&app, &id);
    assert_eq!((kind.as_str(), body["can_move"].as_bool(), body["host"].as_str()), ("host_wait", Some(true), Some("desk")));
    let title: String = app.db(|c| Ok(c.query_row("SELECT title FROM inbox WHERE id = ?1", [&id], |r| r.get(0))?)).unwrap();
    assert_eq!(title, "D-2: waiting for desk", "a draining worker answers");
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='stop' WHERE id=?1", [&id])?; Ok(()) }).unwrap();
    app.step("D-2").await.unwrap();
    let (state, _, ctx) = app.load("D-2").unwrap();
    assert_eq!((state, ctx.host_wait), (IssueState::Done, None));

    // desk takes runs again (a settings reload): the next probe places D-1 there and resumes.
    let mut ctx = app.load("D-1").unwrap().2;
    ctx.host_wait.as_mut().unwrap().next_probe = 0;
    app.save_ctx("D-1", &ctx).unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), local(false)).unwrap();
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    app.step("D-1").await.unwrap();
    let (state, _, ctx) = app.load("D-1").unwrap();
    assert_eq!((state, ctx.host, ctx.host_wait), (IssueState::Planning, Some(Host::Worker("desk".into())), None));
}

#[tokio::test]
async fn ci_failures_wait_for_evidence_and_resume_without_blind_retries() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let issue: Issue = serde_json::from_value(json!({"key": "CI-1", "summary": "test"})).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let mut ctx = Ctx { repo: Some("calc".into()), ..Default::default() };
    let unavailable = || Err(anyhow::anyhow!("not a GitLab job URL"));
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "abc", "https://buddy/fail", unavailable()).unwrap(), IssueState::CiWait);
    let first = ctx.inbox.clone().unwrap();
    assert!(card(&app, &first).1["reason"].as_str().unwrap().contains("not a GitLab job URL"));
    assert!(ctx.feedback.is_empty());
    assert!(ctx.main.ci_seen, "an unavailable log does not erase the known failed CI status");
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "abc", "https://buddy/fail", unavailable()).unwrap(), IssueState::CiWait);
    assert_eq!(ctx.inbox.as_deref(), Some(first.as_str()), "one card across repeated polls");
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "abc", "https://buddy/fail", Ok(" \n".into())).unwrap(), IssueState::CiWait);
    assert!(ctx.feedback.is_empty(), "empty logs never trigger speculative repairs");

    // Real evidence gets one repair per commit/execution; a new execution gets another.
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "abc", "https://buddy/fail", Ok("TS2322".into())).unwrap(), IssueState::Planning);
    assert!(ctx.feedback.last().unwrap().contains("TS2322"));
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "abc", "https://buddy/fail", Ok("TS2322".into())).unwrap(), IssueState::CiWait);
    assert_eq!(ctx.feedback.len(), 1);
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "def", "https://buddy/fail", Ok("TS2322".into())).unwrap(), IssueState::Planning);
    assert_eq!(ctx.feedback.len(), 2);

    // A waiting card accepts actual logs without needing a provider connection.
    assert_eq!(app.ci_failure("CI-1", &mut ctx, "def", "https://buddy/fail", unavailable()).unwrap(), IssueState::CiWait);
    let id = ctx.inbox.clone().unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='build failed: missing export' WHERE id=?1", [&id])?; Ok(()) }).unwrap();
    ctx.next_check = db::now() + 1000;
    assert_eq!(app.ci_wait("CI-1", &mut ctx).await.unwrap(), IssueState::Planning);
    assert!(ctx.feedback.last().unwrap().contains("missing export"));
    assert!(ctx.inbox.is_none());

    // A provider rerun passing resumes automatically and closes the waiting card.
    app.ci_failure("CI-1", &mut ctx, "def", "https://buddy/fail", unavailable()).unwrap();
    let id = ctx.inbox.clone().unwrap();
    ctx.main.pushed_sha = Some("def".into());
    ctx.next_check = 0;
    set_state(&app, "CI-1", IssueState::CiWait, &ctx);
    let next = app.ci_wait("CI-1", &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::Uat);
    assert!(ctx.inbox.is_none() && ctx.main.ci_fix.is_none());
    app.save_unchecked("CI-1", IssueState::CiWait, next, Some(IssueState::CiWait), &ctx).unwrap();
    assert_eq!(app.db(|c| Ok(c.query_row("SELECT state FROM inbox WHERE id=?1", [&id], |r| r.get::<_, String>(0))?)).unwrap(), "closed");
}

/// Spec §3.5 (pre-flight F1): a run whose repo isn't known yet waits for the profile default
/// without starting its wait again, so it reaches the Inbox after `host_wait`.
#[tokio::test]
async fn a_down_profile_default_reaches_the_inbox_before_triage() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {root: /unused, command: ['true']}\nrun_on: desk\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    start_ticket(tmp.path(), &conn, "T-1", &HostChoice::Default).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    set_state(&app, "T-1", IssueState::Triage, &app.load("T-1").unwrap().2);
    app.step("T-1").await.unwrap();
    let (state, _, ctx) = app.load("T-1").unwrap();
    assert_eq!((state, ctx.host.clone()), (IssueState::WaitingHost, None));
    let wait = ctx.host_wait.clone().unwrap();
    assert_eq!(ctx.suspension.as_ref().map(|s| s.resume), Some(IssueState::Triage));
    let mut ctx = ctx;
    ctx.host_wait.as_mut().unwrap().next_probe = 0;
    app.save_ctx("T-1", &ctx).unwrap();
    app.step("T-1").await.unwrap();
    let (state, _, ctx) = app.load("T-1").unwrap();
    let again = ctx.host_wait.unwrap();
    assert_eq!((state, again.wait_started_at), (IssueState::WaitingHost, wait.wait_started_at), "the same wait goes on");
    assert!(again.next_probe > 0);
    age_wait(&app, "T-1");
    app.step("T-1").await.unwrap();
    let id = app.load("T-1").unwrap().2.inbox.expect("a host_wait card");
    assert_eq!(card(&app, &id).0, "host_wait");
}

/// A placement that fails for good (a `Default` run whose repo default worker can't name its
/// key) escalates once: a state that needs no worker doesn't place it again, so the run
/// stays ESCALATED with one card and reads my answer.
#[tokio::test]
async fn a_failed_default_placement_escalates_once() {
    let tmp = tempfile::tempdir().unwrap();
    let app = two_worker_app(tmp.path());
    let open_cards = |key: &str| app.db(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM inbox WHERE team_id = ?1 AND state = 'open'", [key], |r| r.get::<_, i64>(0))?)).unwrap();
    for key in ["A.1", "A.2"] {
        app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES (?1, 'DETECTED', '{}', 0, 0)", [key])?; Ok(()) }).unwrap();
    }
    set_state(&app, "A.1", IssueState::Triage, &Ctx { repo: Some("atlas".into()), ..Default::default() });
    // Inside a host wait once the repo is known: the wait ends, and a retry resumes the
    // state the run waited in.
    let ctx = Ctx { repo: Some("atlas".into()), note: Some("down".into()),
        host_wait: Some(crate::host::HostWait { wait_started_at: db::now(), next_probe: 0 }), ..Default::default() };
    app.save_unchecked("A.2", IssueState::Detected, IssueState::WaitingHost, Some(IssueState::Planning), &ctx).unwrap();
    for key in ["A.1", "A.2"] {
        app.step(key).await.unwrap();
        app.step(key).await.unwrap();
        let (state, _, ctx) = app.load(key).unwrap();
        assert_eq!((state, ctx.host.clone(), open_cards(key)), (IssueState::Escalated, None, 1), "{key}");
        let (kind, body) = card(&app, ctx.inbox.as_deref().unwrap());
        assert!(kind == "escalation" && body["reason"].as_str().unwrap().contains("can't run on worker lab"), "{body}");
    }
    let (_, prev, ctx) = app.load("A.2").unwrap();
    assert_eq!((prev, ctx.host_wait), (Some(IssueState::Planning), None));
}

#[tokio::test]
async fn a_move_is_applied_between_steps() {
    use crate::host::{Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\nrun_on: desk\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let issue: Issue = serde_json::from_value(json!({"key": "M-1", "summary": "t"})).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    // Waiting for my answer, a refiner op on desk left by a crash.
    let mut ctx = app.load("M-1").unwrap().2;
    ctx.inbox = Some(app.inbox_add("M-1", "needs_info", "q", json!({})).unwrap());
    ctx.remote_op = Some(RemoteOp { op: "op1".into(), job: "M-1-refiner-x".into(), role: "refiner".into(), ..Default::default() });
    app.save_unchecked("M-1", IssueState::Detected, IssueState::NeedsInfo, None, &ctx).unwrap();
    app.db(|c| move_run(tmp.path(), "t", c, "M-1", "local")).unwrap();
    app.step("M-1").await.unwrap();
    let (state, _, ctx) = app.load("M-1").unwrap();
    assert_eq!(state, IssueState::NeedsInfo, "a move doesn't change state");
    assert_eq!((ctx.host, ctx.host_choice, ctx.remote_op.is_none()), (Some(Host::Local), HostChoice::Explicit(Host::Local), true));
    app.db(|c| {
        let moved: String = c.query_row("SELECT json FROM events WHERE kind = 'moved'", [], |r| r.get(0))?;
        assert_eq!(serde_json::from_str::<Value>(&moved)?, json!({"from": "desk", "to": "local"}));
        let err: String = c.query_row("SELECT json_extract(json, '$.error') FROM events WHERE kind = 'job_finished' AND job_id = 'M-1-refiner-x'", [], |r| r.get(0))?;
        assert_eq!(err, "moved to local");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get::<_, u32>(0))?, 0);
        Ok(())
    }).unwrap();
    // The op is cancelled on desk, the old host: deferred until desk is connected again.
    assert!(tmp.path().join("data/workers/desk/pending-cancels/op1").exists());
}

#[tokio::test]
async fn a_run_with_work_on_its_host_stays_there() {
    use crate::host::Host;
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let issue: Issue = serde_json::from_value(json!({"key": "M-2", "summary": "t"})).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let mut ctx = app.load("M-2").unwrap().2;
    crate::host::set_host(&mut ctx, Host::Worker("desk".into()));
    ctx.worktree_intent = Some(Host::Worker("desk".into())); // prepare_worktree sent, result unknown
    ctx.inbox = Some(app.inbox_add("M-2", "needs_info", "q", json!({})).unwrap());
    app.save_unchecked("M-2", IssueState::Detected, IssueState::NeedsInfo, None, &ctx).unwrap();
    let e = app.db(|c| move_run(tmp.path(), "t", c, "M-2", "local")).unwrap_err().to_string();
    assert!(e.contains("M-2 already has work on desk"), "{e}");
    // A request that got in before the intent was stored is refused when applied.
    app.db(|c| { c.execute("INSERT INTO move_requests (key, host, requested_at) VALUES ('M-2', 'local', 0)", [])?; Ok(()) }).unwrap();
    app.step("M-2").await.unwrap();
    let ctx = app.load("M-2").unwrap().2;
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    assert!(ctx.note.unwrap().contains("already has work on desk"));
    app.db(|c| {
        assert_eq!(c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get::<_, u32>(0))?, 0);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'move_refused'", [], |r| r.get::<_, u32>(0))?, 1);
        Ok(())
    }).unwrap();
    // Done runs and unknown hosts are refused at once. (Its own connection: a worker
    // target takes the settings lock, never inside `App::db`.)
    let other = db::open(&tmp.path().join("data/state.db")).unwrap();
    let e = move_run(tmp.path(), "t", &other, "M-2", "lab").unwrap_err().to_string();
    assert!(e.contains("unknown worker lab"), "{e}");
    app.db(|c| { c.execute("UPDATE issues SET state = 'DONE' WHERE key = 'M-2'", [])?; Ok(()) }).unwrap();
    let e = move_run(tmp.path(), "t", &other, "M-2", "local").unwrap_err().to_string();
    assert!(e.contains("M-2 is done"), "{e}");
}

#[test]
fn a_move_request_written_meanwhile_is_not_consumed() {
    let tmp = tempfile::tempdir().unwrap();
    let c = db::open(&tmp.path().join("state.db")).unwrap();
    c.execute("INSERT INTO move_requests (key, host, requested_at) VALUES ('M-6', 'desk', 7)", []).unwrap();
    let left = || c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get::<_, u32>(0)).unwrap();
    consume_move(&c, "M-6", &Host::Local, 7).unwrap(); // read as `local`, replaced by `desk`
    consume_move(&c, "M-6", &Host::Worker("desk".into()), 6).unwrap(); // an older read
    assert_eq!(left(), 1);
    consume_move(&c, "M-6", &Host::Worker("desk".into()), 7).unwrap();
    assert_eq!(left(), 0);
}

/// A move that would change nothing, or whose old op can't be cancelled, is refused with a
/// note and an event, and the request is consumed: the run never sticks silently.
#[tokio::test]
async fn a_move_that_goes_nowhere_or_cant_cancel_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    start_ticket(tmp.path(), &conn, "M-5", &HostChoice::Explicit(Host::Worker("desk".into()))).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let mut ctx = app.load("M-5").unwrap().2;
    ctx.inbox = Some(app.inbox_add("M-5", "needs_info", "q", json!({})).unwrap());
    // An op id no worker takes: its cancel fails.
    ctx.remote_op = Some(RemoteOp { op: "bad op".into(), job: "M-5-refiner-x".into(), role: "refiner".into(),
        worker: Some("desk".into()), ..Default::default() });
    set_state(&app, "M-5", IssueState::NeedsInfo, &ctx);
    let refused = |app: &App| -> u32 { app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'move_refused'", [], |r| r.get(0))?)).unwrap() };
    let requests = |app: &App| -> u32 { app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get(0))?)).unwrap() };
    // To desk, where it is: nothing to do, and its op is left alone.
    let other = db::open(&tmp.path().join("data/state.db")).unwrap();
    move_run(tmp.path(), "t", &other, "M-5", "desk").unwrap();
    app.step("M-5").await.unwrap();
    let ctx = app.load("M-5").unwrap().2;
    assert!(ctx.note.as_deref().unwrap().contains("already on desk"), "{:?}", ctx.note);
    assert_eq!((ctx.remote_op.is_some(), refused(&app), requests(&app)), (true, 1, 0));
    // To local: the cancel on desk fails, so the run stays with its op.
    app.db(|c| move_run(tmp.path(), "t", c, "M-5", "local")).unwrap();
    app.step("M-5").await.unwrap();
    let ctx = app.load("M-5").unwrap().2;
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    assert!(ctx.note.as_deref().unwrap().contains("move to local refused"), "{:?}", ctx.note);
    assert_eq!((ctx.remote_op.is_some(), refused(&app), requests(&app)), (true, 2, 0));
}

/// An unplaced run whose pre-repo op is on lab moves from lab, where that op is cancelled.
#[tokio::test]
async fn a_move_of_an_unplaced_run_starts_from_its_ops_worker() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  lab: {ssh: mrc@lab.lan, root: ~/w}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    start_ticket(tmp.path(), &conn, "M-4", &HostChoice::Default).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let mut ctx = app.load("M-4").unwrap().2;
    ctx.inbox = Some(app.inbox_add("M-4", "needs_info", "q", json!({})).unwrap());
    ctx.remote_op = Some(RemoteOp { op: "op4".into(), job: "M-4-refiner-x".into(), role: "refiner".into(),
        worker: Some("lab".into()), ..Default::default() });
    set_state(&app, "M-4", IssueState::NeedsInfo, &ctx);
    app.db(|c| move_run(tmp.path(), "t", c, "M-4", "local")).unwrap();
    app.step("M-4").await.unwrap();
    let moved: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind = 'moved'", [], |r| r.get(0))?)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&moved).unwrap(), json!({"from": "lab", "to": "local"}));
    assert!(tmp.path().join("data/workers/lab/pending-cancels/op4").exists());
}

/// Pre-flight F12: the move and the resume happen in the same step (`apply_move` runs
/// before `waiting_host`, and this machine needs no probe).
#[tokio::test]
async fn a_move_ends_a_host_wait() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\n",
        "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    start_ticket(tmp.path(), &conn, "M-3", &HostChoice::Explicit(Host::Worker("desk".into()))).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let mut ctx = app.load("M-3").unwrap().2;
    ctx.repo = Some("calc".into());
    ctx.host_wait = Some(crate::host::HostWait { wait_started_at: db::now() - 16 * 60, next_probe: db::now() + 60 });
    ctx.note = Some("unreachable: down".into());
    let id = app.inbox_add("M-3", "host_wait", "desk isn't answering", json!({})).unwrap();
    ctx.inbox = Some(id.clone());
    // An op recorded on lab: cancelled there, where it runs, not on the run's host.
    ctx.remote_op = Some(RemoteOp { op: "op3".into(), job: "M-3-refiner-x".into(), role: "refiner".into(),
        worker: Some("lab".into()), ..Default::default() });
    app.save_unchecked("M-3", IssueState::Detected, IssueState::WaitingHost, Some(IssueState::Planning), &ctx).unwrap();
    app.db(|c| move_run(tmp.path(), "t", c, "M-3", "local")).unwrap();
    app.step("M-3").await.unwrap();
    let (state, _, ctx) = app.load("M-3").unwrap();
    assert_eq!((state, ctx.host, ctx.host_wait, ctx.inbox), (IssueState::Planning, Some(Host::Local), None, None));
    let open: String = app.db(|c| Ok(c.query_row("SELECT state FROM inbox WHERE id = ?1", [&id], |r| r.get(0))?)).unwrap();
    assert_eq!(open, "closed");
    assert!(tmp.path().join("data/workers/lab/pending-cancels/op3").exists());
    assert!(!tmp.path().join("data/workers/desk/pending-cancels/op3").exists());
}
