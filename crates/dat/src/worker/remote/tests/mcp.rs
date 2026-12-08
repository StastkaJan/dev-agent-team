use super::*;

/// A worker grant on the laptop for server `loki` (deadline `deadline` s), as flow makes it.
fn grant(laptop: &Path, deadline: u64) -> crate::runner::McpJob {
    let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}}}").unwrap();
    let mut a = crate::worker::testing::agent();
    a.timeout_secs = 600;
    let tools = [("loki".to_string(), vec!["q".to_string()])].into();
    let m = crate::mcp::worker_grant(laptop, &cfg, "K-1-lead-x", &a, &tools).unwrap();
    // Short deadlines for tests: rewrite the record's.
    let id = m.grant.clone().unwrap();
    let p = laptop.join(format!("data/mcp/worker/{id}.json"));
    let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    v["deadlines"]["loki"] = json!(deadline);
    std::fs::write(&p, v.to_string()).unwrap();
    m
}

/// Grant record `id` once it is live (or after 5 s).
async fn live_record(laptop: &Path, id: &str) -> crate::mcp::WorkerGrant {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match crate::mcp::load_worker_grant(laptop, id) {
            Ok(g) if g.expires.is_some() || Instant::now() > deadline => return g,
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

async fn mcp_pair(mode: crate::worker::testing::HttpMode) -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor, crate::worker::testing::FakeHttp) {
    let gw = crate::worker::testing::FakeHttp::start(mode).await;
    let (laptop, worker, d, r) = pair().await;
    let r = r.with_mcp_endpoint(&gw.url);
    (laptop, worker, d, r, gw)
}

fn mcp_spec(worker: &Path, m: &crate::runner::McpJob, calls: Value) -> JobSpec {
    let mut spec = job(&lines(1), 0);
    spec.mcp = Some(m.clone());
    spec.input = json!({"mcp_calls": calls, "mcp_socket": crate::worker::mcp_fwd::socket_path(worker)});
    spec
}

#[tokio::test]
async fn an_mcp_probe_goes_through_the_worker_to_the_laptops_gateway() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Tools(3)).await;
    let cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str("servers:\n  loki: {url: http://x, tools: {q: {}, l: {}}}").unwrap();
    let m = crate::mcp::probe_grant(laptop.path(), &cfg, "loki").unwrap();
    assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a probe's grant is live at once");
    assert_eq!(r.mcp_probe("loki", &m).await.unwrap(), 3);
    let methods: Vec<String> = gw.seen().iter().map(|s| serde_json::from_slice::<Value>(&s.body).unwrap()["method"].as_str().unwrap().into()).collect();
    assert_eq!(methods, ["initialize", "tools/list"]);
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "revoked after the probe");
    let _ = worker;
}

#[tokio::test]
async fn an_mcp_call_reaches_the_laptops_gateway_under_its_grant_and_comes_back() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "q"}}}]));
    // A few lines before the call: time to see the record while the job runs.
    (spec.input["lines"], spec.input["gap_ms"]) = (json!(lines(4)), json!(100));
    let exec: &dyn Executor = &r;
    let before = crate::db::now() as u64;
    let mut on_line = |_: &str, _: &Signal| {};
    let (out, g) = tokio::join!(exec.agent_job(spec, "op-m1", &mut on_line, Arc::new(|_, _| {})),
        live_record(laptop.path(), m.grant.as_deref().unwrap()));
    assert_eq!(out.unwrap().output.unwrap()["mcp_replies"][0]["result"]["echo"].as_u64().map(|n| n > 0), Some(true));
    let seen = gw.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/loki");
    let h = |n: &str| seen[0].headers.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
    assert_eq!(h("host").as_deref(), Some("127.0.0.1"), "the gateway allows only its own host names");
    assert_eq!(h("authorization"), Some(format!("Bearer {}", m.key)));
    assert_eq!(g.op.as_deref(), Some("op-m1"));
    assert!(g.expires.is_some_and(|e| e >= before + 900), "live from the job's start");
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "a confirmed finish revokes it");
    exec.ack("op-m1").unwrap();
    let seq = std::fs::read_dir(laptop.path().join("data/workers/ops")).into_iter().flatten().flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default()).collect::<String>();
    assert!(!seq.contains(&m.key) && !seq.contains("tools/call"), "nothing of the call is kept here either");
}

#[tokio::test]
async fn a_verdict_revokes_the_ops_grant_before_any_ack() {
    let (laptop, worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/call"}}]));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-v", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists(), "the verdict ends the grant, not the ack");
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
    // The result stays until the ack. A crash after it was stored but before the revoke:
    // the restored grant goes again when the stored result is read.
    let again = grant(laptop.path(), 5);
    exec.mcp_restore("op-v", again.grant.as_deref().unwrap()).unwrap();
    r.relay.started("op-v");
    assert!(crate::mcp::grant_path(laptop.path(), &again.key).exists());
    let resumed = exec.resume_job("op-v", "job-1", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(format!("{resumed:?}"), format!("{out:?}"), "the stored result");
    assert!(!crate::mcp::grant_path(laptop.path(), &again.key).exists());
    assert!(crate::mcp::load_worker_grant(laptop.path(), again.grant.as_deref().unwrap()).is_err());
}

#[tokio::test]
async fn an_error_the_run_takes_as_settled_revokes_the_ops_grant() {
    let (laptop, _worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let exec: &dyn Executor = &r;
    exec.mcp_restore("op-s", m.grant.as_deref().unwrap()).unwrap();
    r.relay.started("op-s");
    // An op this side can't follow (its seq file is unreadable): the run forgets it, so
    // nothing after this would revoke its grant if a crash came first.
    std::fs::create_dir_all(laptop.path().join("data/workers/ops")).unwrap();
    std::fs::write(laptop.path().join("data/workers/ops/op-s.seq"), "not json").unwrap();
    let e = exec.resume_job("op-s", "job-1", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap_err();
    assert!(crate::worker::settled_err(&e), "{e:#}");
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
}

/// A worker that starts every op and then never ends one: its blob transfers never finish.
/// The ids of the ops it is told to cancel go to the receiver.
async fn stalling_worker(dir: &Path) -> (PathBuf, mpsc::UnboundedReceiver<String>) {
    let sock = dir.join("stall.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let (cancel_tx, cancels) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let (s, _) = listener.accept().await.unwrap();
        let (r, mut w) = s.into_split();
        let mut r = BufReader::new(r).lines();
        r.next_line().await.unwrap();
        proto::write_msg(&mut w, &Msg::Ok(json!({"version": proto::VERSION, "worker": "t"}))).await.unwrap();
        while let Ok(Some(l)) = r.next_line().await {
            match proto::decode(&l) {
                Ok(Msg::Start { id, .. }) => proto::write_msg(&mut w, &Msg::Started { id, status: "running".into(), seq: 0 }).await.unwrap(),
                Ok(Msg::Cancel { id }) => { let _ = cancel_tx.send(id); }
                _ => {}
            }
        }
    });
    (sock, cancels)
}

#[tokio::test]
async fn an_mcp_exchange_whose_blobs_stall_ends_by_its_deadline_and_frees_its_slot() {
    let laptop = tempfile::tempdir().unwrap();
    let (sock, mut cancels) = stalling_worker(laptop.path()).await;
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Big(2 << 20)).await;
    let r = RemoteExecutor::new("t", laptop.path(), Transport::Unix(sock), 1).unwrap().with_timing(fast()).with_mcp_endpoint(&gw.url);
    let m = grant(laptop.path(), 1);
    r.relay.register("op-b", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let auth = vec![("authorization".to_string(), format!("Bearer {}", m.key))];
    let body = br#"{"jsonrpc":"2.0","id":9}"#;
    // A request blob the worker never finishes sending: not made, by the deadline.
    let call = McpCall { req: "q1".into(), op: "op-b".into(), server: "loki".into(), headers: auth.clone(), body: String::new(),
        blob: Some(proto::BlobRef::of("b1", body)) };
    let t = Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(5), r.relay.answer(&conn, call)).await.expect("bounded by the deadline");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::NOT_MADE), "{v}");
    assert!(gw.seen().is_empty(), "never sent after the deadline");
    assert!(tokio::time::timeout(Duration::from_secs(2), cancels.recv()).await.unwrap().is_some(), "its transfer is cancelled");
    assert!(conn.tunnels.lock().unwrap().is_empty() && conn.subs.lock().unwrap().is_empty(), "nothing of it is left");
    // A reply blob the worker never takes: outcome unknown (the request went), by the deadline.
    let call = McpCall { req: "q2".into(), op: "op-b".into(), server: "loki".into(), headers: auth, body: B64.encode(body), blob: None };
    let t = Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(5), r.relay.answer(&conn, call)).await.expect("bounded by the deadline");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN), "{v}");
    assert_eq!(gw.seen().len(), 1);
    assert!(tokio::time::timeout(Duration::from_secs(2), cancels.recv()).await.unwrap().is_some(), "its upload is cancelled");
    assert!(conn.subs.lock().unwrap().is_empty(), "nothing of it is left");
}

#[tokio::test]
async fn a_call_that_doesnt_match_the_ops_grant_is_refused_on_the_laptop() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let call = |op: &str, server: &str, key: &str| McpCall { req: "q1".into(), op: op.into(), server: server.into(),
        headers: vec![("authorization".into(), format!("Bearer {key}"))], body: B64.encode(br#"{"id":1}"#), blob: None };
    for (op, server, key) in [("op-y", "loki", m.key.as_str()), ("op-x", "other", m.key.as_str()), ("op-x", "loki", "stolen-key-0123456789")] {
        let reply = r.relay.answer(&conn, call(op, server, key)).await;
        let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED), "{op} {server}");
    }
    assert!(gw.seen().is_empty(), "nothing reached the gateway");
}

#[tokio::test]
async fn the_relay_sends_exactly_the_grants_key_and_refuses_a_second_authorization() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    r.relay.register("op-x", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let call = |headers: Vec<(String, String)>| McpCall { req: "q1".into(), op: "op-x".into(), server: "loki".into(), headers, body: B64.encode(br#"{"id":1}"#), blob: None };
    let auth = |k: &str| ("Authorization".to_string(), format!("Bearer {k}"));
    // Two Authorization headers, the grant's first: refused, nothing sent.
    let reply = r.relay.answer(&conn, call(vec![auth(&m.key), auth("someone-elses-key-0123456789")])).await;
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
    assert!(gw.seen().is_empty());
    // One: the gateway sees the grant's key, once.
    r.relay.answer(&conn, call(vec![auth(&m.key)])).await;
    let seen = gw.seen();
    let auths: Vec<_> = seen[0].headers.iter().filter(|(k, _)| k == "authorization").collect();
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].1, format!("Bearer {}", m.key));
}

#[tokio::test]
async fn mcp_bodies_over_one_mib_travel_as_blobs_both_ways() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Big(3 << 20)).await;
    let m = grant(laptop.path(), 5);
    let pad = "z".repeat(2 << 20);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "params": {"pad": pad}}}]));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-big-mcp", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["mcp_replies"][0]["result"]["pad"].as_str().map(str::len), Some(3 << 20));
    assert!(gw.seen()[0].body.len() > 2 << 20, "the gateway got the whole request");
    assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).map_or(0, |d| d.count()), 0, "both blobs taken");
}

#[tokio::test]
async fn a_gateway_that_never_answers_gives_outcome_unknown_once() {
    let (laptop, worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Hang).await;
    let m = grant(laptop.path(), 1);
    let spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 4, "method": "tools/call"}}]));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-hang", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["mcp_replies"][0]["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(gw.seen().len(), 1, "sent once, never again");
}

#[tokio::test]
async fn a_queued_mcp_job_holds_no_live_grant() {
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_mcp_endpoint(&gw.url));
    // One job slot: a slow job holds it.
    let (r1, slow) = (r.clone(), job(&lines(20), 100));
    let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let m = grant(laptop.path(), 5);
    let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
    spec.id = "job-2".into(); // its own job dir and transcript, apart from the slow job's "job-1"
    (spec.input["lines"], spec.input["gap_ms"]) = (json!(lines(4)), json!(100));
    let (r2, key) = (r.clone(), m.key.clone());
    let queued_at = crate::db::now() as u64;
    let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!crate::mcp::grant_path(laptop.path(), &key).exists(), "queued: no live grant, so no expiry runs");
    let queued = crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap();
    assert_eq!(queued.op.as_deref(), Some("op-queued"), "bound to its op while it waits");
    assert_eq!(queued.expires, None, "bound, not live");
    first.await.unwrap().unwrap();
    let g = live_record(laptop.path(), m.grant.as_deref().unwrap()).await;
    second.await.unwrap().unwrap();
    // The slow job ran ~2 s after `queued_at`: an expiry from the start is at least 1 s later.
    assert!(g.expires.unwrap() > queued_at + 600 + 300, "expiry from the start, after the wait");
}

#[tokio::test]
async fn a_queued_mcp_job_that_is_stopped_forgets_its_grant_record() {
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let gw = crate::worker::testing::FakeHttp::start(crate::worker::testing::HttpMode::Echo).await;
    let r = Arc::new(RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 1).unwrap()
        .with_timing(fast()).with_mcp_endpoint(&gw.url));
    let (r1, slow) = (r.clone(), job(&lines(20), 100));
    let first = tokio::spawn(async move { (&*r1 as &dyn Executor).agent_job(slow, "op-slow", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let m = grant(laptop.path(), 5);
    let mut spec = mcp_spec(worker.path(), &m, json!([{"server": "loki", "body": {"id": 1}}]));
    spec.id = "job-2".into();
    let r2 = r.clone();
    let second = tokio::spawn(async move { (&*r2 as &dyn Executor).agent_job(spec, "op-queued", &mut |_, _| {}, Arc::new(|_, _| {})).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).unwrap().op.as_deref(), Some("op-queued"));
    second.abort(); // a stop while it waits for the job slot: no worker op yet, so no cancel either
    let _ = second.await;
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err(), "the bound record goes with the job");
    first.await.unwrap().unwrap();
}

#[test]
fn the_default_relay_answers_through_the_agent_listener_not_the_hosts_gateway_port() {
    let laptop = tempfile::tempdir().unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Command(vec!["true".into()]), 1).unwrap();
    assert_eq!(r.relay.endpoint(), "http://127.0.0.1:8782");
    assert_eq!(r.relay.endpoint(), crate::mcp::agent_endpoint());
    assert!(!r.relay.endpoint().contains("8781"), "8781 answers the host's own agents");
}

#[tokio::test]
async fn a_call_on_an_expired_grant_is_refused_on_the_laptop() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let id = m.grant.as_deref().unwrap();
    // A restored grant whose expiry has passed: `activate_worker_grant` writes no grant file.
    let p = laptop.path().join(format!("data/mcp/worker/{id}.json"));
    let mut v: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    v["expires"] = json!(crate::db::now() as u64 - 1);
    std::fs::write(&p, v.to_string()).unwrap();
    r.relay.register("op-old", id).unwrap();
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
    let conn = r.conn().await.unwrap();
    let call = McpCall { req: "q1".into(), op: "op-old".into(), server: "loki".into(),
        headers: vec![("authorization".into(), format!("Bearer {}", m.key))], body: B64.encode(br#"{"id":1}"#), blob: None };
    let reply = r.relay.answer(&conn, call).await;
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
    assert!(gw.seen().is_empty(), "nothing reached the gateway");
}

#[tokio::test]
async fn the_laptop_refuses_a_fifth_call_in_flight_for_one_op() {
    let (laptop, _worker, _d, r, gw) = mcp_pair(crate::worker::testing::HttpMode::Hang).await;
    let m = grant(laptop.path(), 5);
    r.relay.register("op-5", m.grant.as_deref().unwrap()).unwrap();
    let conn = r.conn().await.unwrap();
    let call = |i: usize| McpCall { req: format!("q{i}"), op: "op-5".into(), server: "loki".into(),
        headers: vec![("authorization".into(), format!("Bearer {}", m.key))], body: B64.encode(format!(r#"{{"id":{i}}}"#)), blob: None };
    // Four the gateway holds: past the worker's own limit, the laptop's stands on its own.
    let held: Vec<_> = (0..4).map(|i| {
        let (relay, conn, c) = (r.relay.clone(), conn.clone(), call(i));
        tokio::spawn(async move { relay.answer(&conn, c).await })
    }).collect();
    for _ in 0..200 {
        if gw.seen().len() == 4 { break; }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(gw.seen().len(), 4);
    let reply = r.relay.answer(&conn, call(4)).await;
    let v: Value = serde_json::from_slice(&B64.decode(&reply.body).unwrap()).unwrap();
    assert_eq!(v["error"]["code"], json!(dat_core::mcp::REFUSED));
    assert!(v["error"]["message"].as_str().unwrap().contains("at most 4"), "{v}");
    assert_eq!(gw.seen().len(), 4, "the fifth never reached the gateway");
    held.iter().for_each(|h| h.abort());
}

#[tokio::test]
async fn a_cancel_revokes_the_ops_grant_at_once() {
    let (laptop, _worker, _d, r, _gw) = mcp_pair(crate::worker::testing::HttpMode::Echo).await;
    let m = grant(laptop.path(), 5);
    let id = m.grant.as_deref().unwrap();
    r.relay.register("op-c", id).unwrap();
    r.relay.started("op-c");
    assert!(crate::mcp::grant_path(laptop.path(), &m.key).exists(), "live");
    // A stop (or a stale op): the grant ends before the worker even hears.
    Executor::cancel(&r, "op-c").await.unwrap();
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
    assert!(crate::mcp::load_worker_grant(laptop.path(), id).is_err(), "its record goes too");
}

#[tokio::test]
async fn a_revoke_that_wins_the_race_leaves_no_live_grant() {
    let laptop = tempfile::tempdir().unwrap();
    let m = grant(laptop.path(), 5);
    let relay = Arc::new(super::super::mcp_relay::Relay::new(laptop.path(), "w", "http://127.0.0.1:1".into()));
    relay.register("op-r", m.grant.as_deref().unwrap()).unwrap();
    relay.revoke("op-r");
    relay.started("op-r"); // a late `started` for a revoked op
    assert!(!crate::mcp::grant_path(laptop.path(), &m.key).exists());
    assert!(crate::mcp::load_worker_grant(laptop.path(), m.grant.as_deref().unwrap()).is_err());
}
