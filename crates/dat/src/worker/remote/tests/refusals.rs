use super::*;

/// An older worker's parse failure of a glob job says what to do; other failures, and the
/// same text for a job without globs, pass unchanged.
#[test]
fn a_glob_job_refused_by_an_older_worker_says_update_it() {
    let e = glob_refused(remote_error("desk", "bad agent_job args"), true, "desk");
    let s = format!("{e:#}");
    assert!(s.starts_with("this job's repository uses a glob layout; worker desk runs an older dat") && s.contains("`dat worker setup desk`")
        && s.ends_with("worker desk: bad agent_job args"), "{s}");
    assert!(crate::worker::settled_err(&e) && !crate::worker::escalates(&e), "still a verdict about the op, as before");
    assert_eq!(format!("{:#}", glob_refused(remote_error("desk", "bad agent_job args"), false, "desk")), "worker desk: bad agent_job args");
    assert_eq!(format!("{:#}", glob_refused(remote_error("desk", "boom"), true, "desk")), "worker desk: boom");
}

/// The admin session's drain, held (needed mode) until `admin` is dropped.
async fn hold_drain(worker: &Path, to: &str) -> crate::worker::testing::Client {
    let mut admin = crate::worker::testing::Client::admin(&daemon::connector_socket_path(worker), json!({"drain": {"to": to}})).await;
    assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"drain": "held"}))));
    assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
    admin
}

fn pending_cancels(laptop: &Path) -> usize {
    std::fs::read_dir(laptop.join("data/workers/w/pending-cancels")).map_or(0, |d| d.count())
}

#[tokio::test]
async fn an_updating_start_is_a_wait_on_the_same_connection_with_no_cancel_queued() {
    let (laptop, worker, d, r) = pair().await;
    let r = Arc::new(r);
    let running = {
        let r = r.clone();
        tokio::spawn(async move { r.call("long1", "agent_job", &serde_json::to_value(job(&lines(30), 50)).unwrap(), |_, _| Ok(())).await })
    };
    assert_eq!(status_becomes(&d, "long1", "running").await, "running");
    let before = r.live_conn().unwrap();
    let admin = hold_drain(worker.path(), "0.1.0-alpha.7").await;
    let e = r.git(Path::new("/x"), GitOp::Head).await.unwrap_err();
    let u = e.downcast_ref::<crate::worker::WorkerUpdating>().unwrap_or_else(|| panic!("a typed wait: {e:#}"));
    assert!(u.op.is_some() && u.why == "updating dat to 0.1.0-alpha.7, waiting for 1 job", "{u}");
    assert!(!crate::worker::settled_err(&e) && crate::worker::refused_op(&e).is_some());
    assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()), "the connection stayed up");
    assert_eq!(pending_cancels(laptop.path()), 0, "nothing to cancel");
    assert!(running.await.unwrap().is_ok(), "the running op's follow was never interrupted");
    drop(admin);
}

#[tokio::test]
async fn forbidden_escalates_without_a_cancel_or_a_reconnect() {
    let (laptop, worker, _d, r) = pair().await;
    let principal = crate::worker::proto::key_principal(&[9u8; 32]);
    let mut other = crate::worker::testing::Client::via(&daemon::connector_socket_path(worker.path()), &principal).await;
    other.send(&Msg::Start { id: "theirs".into(), op: "agent_job".into(), args: serde_json::to_value(job(&lines(30), 50)).unwrap() }).await;
    other.recv().await;
    let before = {
        r.probe(Duration::from_secs(5)).await.unwrap();
        r.live_conn().unwrap()
    };
    let e = r.call("theirs", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::Forbidden>().is_some() && crate::worker::escalates(&e), "{e:#}");
    assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()));
    assert!(!laptop.path().join("data/workers/w/pending-cancels/theirs").exists());
    // `call_once` too.
    let e = r.call_once("theirs", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::Forbidden>().is_some(), "{e:#}");
    assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()));
    assert_eq!(pending_cancels(laptop.path()), 0);
}

/// Only the daemon's own placements are refusals: a job whose failure text says "is
/// forbidden:" (kubectl's) failed like any other, a verdict about its op.
#[tokio::test]
async fn forbidden_in_a_jobs_own_failure_is_an_ordinary_failure() {
    let (_laptop, _worker, _d, r) = pair().await;
    let mut spec = job(&lines(1), 0);
    spec.input["fail_with"] = json!("Error from server (Forbidden): pods is forbidden: User \"x\" cannot list pods");
    let e = r.call("kube", "agent_job", &serde_json::to_value(spec).unwrap(), |_, _| Ok(())).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::Forbidden>().is_none() && crate::worker::settled_err(&e), "{e:#}");
    assert!(format!("{e:#}").contains("pods is forbidden"), "{e:#}");
}

#[test]
fn refusals_match_only_the_daemons_anchored_placements() {
    let started = |s: &str| start_refused("w", "op1", s).map(|e| e.to_string());
    assert_eq!(started("error: updating: 0.1.0-alpha.7, waiting for 2 jobs").as_deref(), Some("w is updating dat to 0.1.0-alpha.7, waiting for 2 jobs"));
    assert!(start_refused("w", "op1", "error: forbidden: op op1 belongs to another laptop").is_some_and(|e| e.is::<crate::worker::Forbidden>()));
    let e = start_refused("w", "op1", "error: repair: 0.2.0 needs a manual repair on w: its owner runs it").unwrap();
    let r = e.downcast_ref::<crate::worker::WorkerRefused>().unwrap();
    assert_eq!((r.kind.as_str(), r.op.as_deref(), r.text.as_str()), ("update_failed", Some("op1"), "0.2.0 needs a manual repair on w: its owner runs it"));
    assert!(crate::worker::escalates(&e) && crate::worker::forgets(Some("op1"), &e));
    for s in ["running", "done", "error: unknown op", "error: agent_job: pods is forbidden: User x", "error: git: updating: nothing",
              "forbidden: x", "updating: x", " error: forbidden: x", "repair: x", "error: git: repair: x"] {
        assert_eq!(started(s), None, "{s}");
    }
    assert!(result_forbidden("w", "forbidden: op o1 belongs to another laptop").is_some_and(|e| e.is::<crate::worker::Forbidden>()));
    for s in ["agent failed: pods is forbidden: User x", "follow refused: x", "updating: x", "error: forbidden: x"] {
        assert!(result_forbidden("w", s).is_none(), "{s}");
    }
}

#[tokio::test]
async fn escalations_leave_conn_at_once_and_waits_end_as_worker_lost() {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let laptop = tempfile::tempdir().unwrap();
    let w = crate::worker::testing::PairedWorker::start(true).await; // this laptop isn't admitted
    let (url, room) = w.relay.clone().unwrap();
    let p = crate::profile::Paired { key: B64.encode(&w.key.public), relay: Some(url), room: Some(room), direct: None };
    let exec = |p: crate::profile::Paired, give_up: Duration| RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: p }), 1).unwrap()
        .with_timing(Timing { base: Duration::from_millis(50), max: Duration::from_millis(100), give_up });
    let r = exec(p.clone(), Duration::from_secs(600));
    let t = Instant::now();
    let e = r.conn().await.err().unwrap();
    assert!(e.is::<crate::worker::Unpaired>(), "{e:#}");
    assert!(t.elapsed() < Duration::from_secs(5), "no retries for an escalation");
    // A room nobody owns: WorkerOffline, retried, then WorkerLost carrying it.
    let gone = crate::profile::Paired { room: Some("AAAAAAAAAAAAAAAAAAAAAA".into()), ..p.clone() };
    let e = exec(gone, Duration::from_millis(400)).conn().await.err().unwrap();
    let lost = e.downcast_ref::<WorkerLost>().unwrap_or_else(|| panic!("waits end as WorkerLost: {e:#}"));
    assert!(lost.last.contains("offline"), "{}", lost.last);
    // Admitted, then removed a moment ago: the daemon's tombstone (`forbidden: … was just
    // revoked`) is a wait, not an escalation.
    let me = crate::worker::paired::laptop_key(laptop.path()).unwrap();
    w.admit(&me, "laptop").await;
    crate::worker::connector::cli::cancel_principal(w.root.path(), &crate::worker::proto::key_principal(&me.public)).await.unwrap();
    let e = exec(p, Duration::from_millis(400)).conn().await.err().unwrap();
    let lost = e.downcast_ref::<WorkerLost>().unwrap_or_else(|| panic!("the tombstone waits: {e:#}"));
    assert!(lost.last.contains("was just revoked"), "{}", lost.last);
}

/// A finished agent op whose result is spilled, fetched while a drain is held: the refused
/// op is the `blob_get`, so the agent op and its verdict are kept for the resume.
#[tokio::test]
async fn a_spilled_result_is_fetched_during_a_drain_and_the_op_is_kept() {
    let (laptop, worker, d, r) = pair().await;
    let r = Arc::new(r);
    // `FakeExecutor` returns `input.output`: over BLOB_INLINE_MAX, so the daemon spills it.
    // 10 lines 200 ms apart: the drain is certainly set while the job still runs.
    let mut spec = job(&lines(10), 200);
    spec.input["output"] = json!({"big": "b".repeat(1_200_000)});
    let follow = {
        let r = r.clone();
        tokio::spawn(async move { r.agent_job(spec, "big-op", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await })
    };
    assert_eq!(status_becomes(&d, "big-op", "running").await, "running");
    let mut admin = hold_drain(worker.path(), "x").await;
    assert_eq!(admin.recv().await, Some(Msg::Running(1)), "the drain was set while big-op ran");
    // The job ends; fetching its spilled result is a new op, refused like any other (R1a decision 3).
    let e = follow.await.unwrap().unwrap_err();
    assert_eq!(d.daemon.ops.status("big-op").unwrap().map(|s| s.as_str()), Some("done"));
    let refused = crate::worker::refused_op(&e).unwrap_or_else(|| panic!("a start-time refusal: {e:#}")).to_string();
    assert_ne!(refused, "big-op", "the refused op is the blob_get, not the agent op");
    assert!(!crate::worker::forgets(Some("big-op"), &e), "Flow keeps the agent op");
    assert!(laptop.path().join("data/workers/ops/big-op.seq").exists(), "its verdict is kept for the resume");
    assert_eq!(pending_cancels(laptop.path()), 0);
    // After the update the resume fetches the result without starting the job again.
    drop(admin);
    let mut out = None;
    for _ in 0..50 {
        match r.resume_job("big-op", "job-1", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await {
            Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(Duration::from_millis(50)).await,
            o => {
                out = Some(o);
                break;
            }
        }
    }
    assert_eq!(out.expect("the drain lifted").unwrap().output.unwrap()["big"].as_str().map(str::len), Some(1_200_000));
}

/// Uploads made before the agent op's own start (a big input's `blob_put`, a shell's
/// `box_files`) refused by a drain: the agent op was never created either, so the error
/// names it and Flow forgets it. Not retried (a drain is a wait), nothing to cancel.
#[tokio::test]
async fn an_upload_refused_before_the_agent_start_names_the_agent_op() {
    let (laptop, worker, _d, r) = pair().await;
    let admin = hold_drain(worker.path(), "0.1.0-alpha.7").await;
    let mut big = job(&lines(1), 0);
    big.input["pad"] = json!("p".repeat(proto::BLOB_INLINE_MAX + 1));
    let e = r.agent_job(big, "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
    assert_eq!(crate::worker::refused_op(&e), Some("op-big"), "{e:#}");
    assert!(crate::worker::forgets(Some("op-big"), &e));
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
    let shell = crate::worker::testing::shell_job(&wt, vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }]);
    let e = r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
    assert_eq!(crate::worker::refused_op(&e), Some("op-shell"), "{e:#}");
    let ops = std::fs::read_dir(worker.path().join("data/worker/ops")).map_or(0, |d| d.count());
    assert_eq!(ops, 0, "no op was created");
    assert_eq!(pending_cancels(laptop.path()), 0);
    drop(admin);
}

/// The same for a `repair:` refusal (a broken update state on the worker): the upload's refusal names the
/// never-started agent op, so Flow forgets it, and after the repair the job starts fresh with its own args.
#[tokio::test]
async fn an_upload_refused_for_a_repair_names_the_agent_op() {
    let (laptop, worker, gate) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let state = gate.path().join("state.json");
    std::fs::write(&state, "{not json").unwrap();
    let _d = daemon::spawn_gated(worker.path(), state.clone()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
    let mut big = job(&lines(1), 0);
    big.input["pad"] = json!("p".repeat(proto::BLOB_INLINE_MAX + 1));
    let e = r.agent_job(big.clone(), "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
    assert!(e.downcast_ref::<crate::worker::WorkerRefused>().is_some(), "{e:#}");
    assert_eq!(crate::worker::refused_op(&e), Some("op-big"), "{e:#}");
    assert!(crate::worker::forgets(Some("op-big"), &e));
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(laptop.path().join(".env.local"), "A=1\n").unwrap();
    let files = vec![ShippedFile { rel: ".env.local".into(), size: 0, mode: 0, src: laptop.path().join(".env.local") }];
    let shell = crate::worker::testing::shell_job(&wt, files.clone());
    let e = r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap_err();
    assert_eq!(crate::worker::refused_op(&e), Some("op-shell"), "{e:#}");
    assert!(crate::worker::forgets(Some("op-shell"), &e));
    let ops = std::fs::read_dir(worker.path().join("data/worker/ops")).map_or(0, |d| d.count());
    assert_eq!(ops, 0, "no op was created");
    assert_eq!(pending_cancels(laptop.path()), 0);
    // Repaired: the same ops start fresh, with their input and files.
    std::fs::remove_file(&state).unwrap();
    let out = r.agent_job(big, "op-big", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
    assert!(out.output.is_some(), "{out:?}");
    let shell = crate::worker::testing::shell_job(&wt, files);
    r.agent_job(shell, "op-shell", &mut |_: &str, _: &Signal| {}, crate::stack::noop_sink()).await.unwrap();
}
