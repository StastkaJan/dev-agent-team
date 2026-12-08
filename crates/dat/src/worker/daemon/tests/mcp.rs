use super::*;

fn mcp_job(sock: &Path, calls: Value) -> Value {
    let mut spec = crate::worker::testing::fake_job(&["one"], 0);
    // The laptop's endpoint is ignored: the daemon names its own forwarder.
    spec.worker_mcp = Some(crate::executor::WorkerMcp { key: "mcpkey0123456789abcdef".into(), servers: vec!["loki".into()], endpoint: "http://evil:1".into() });
    spec.input = json!({"mcp_calls": calls, "mcp_socket": sock});
    serde_json::to_value(&spec).unwrap()
}

/// Follows op `id` to its end on `c`, answering each `McpCall` with `answer` (None: no answer).
async fn follow_answering(c: &mut Client, id: &str, mut answer: impl FnMut(&McpCall) -> Option<McpReply>) -> (Vec<Value>, Vec<McpCall>, Result<Value, String>) {
    c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
    let (mut events, mut calls) = (vec![], vec![]);
    loop {
        match c.recv().await.expect("the daemon hung up") {
            Msg::McpCall(call) => {
                if let Some(r) = answer(&call) {
                    c.send(&Msg::McpReply(r)).await;
                }
                calls.push(call);
            }
            Msg::Event { id: e, data, .. } if e == id => events.push(data),
            Msg::Result { id: r, ok, err } if r == id => return (events, calls, match err { Some(e) => Err(e), None => Ok(ok.unwrap_or_default()) }),
            _ => {}
        }
    }
}

fn ok_reply(call: &McpCall) -> Option<McpReply> {
    let v: Value = serde_json::from_slice(&B64.decode(&call.body).unwrap()).unwrap();
    Some(McpReply { req: call.req.clone(), status: 200, headers: vec![("content-type".into(), "application/json".into())],
        body: B64.encode(json!({"jsonrpc": "2.0", "id": v["id"], "result": {"ok": true}}).to_string()), blob: None })
}

#[tokio::test]
async fn an_mcp_probe_names_no_key_in_its_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let args = json!({"mcp": {"key": "probekey0123456789ab", "servers": ["loki"]}, "server": "loki"});
    c.send(&start("p1", "mcp_probe", args)).await;
    // Refuse every call: the probe fails, and its error must not quote the key.
    let (_, calls, res) = follow_answering(&mut c, "p1", |call| Some(McpReply::rpc(&call.req, &B64.decode(&call.body).unwrap(), dat_core::mcp::REFUSED, "no"))).await;
    assert_eq!(calls.len(), 1, "initialize, refused");
    let e = res.unwrap_err();
    assert!(!e.contains("probekey0123456789ab") && e.contains("initialize"), "{e}");
}

#[tokio::test]
async fn an_mcp_job_routes_its_calls_to_its_laptop_and_leaves_no_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    c.send(&start("m1", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 7, "method": "tools/list"}}])))).await;
    let (events, calls, res) = follow_answering(&mut c, "m1", ok_reply).await;
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].op.as_str(), calls[0].server.as_str()), ("m1", "loki"));
    assert!(events.iter().any(|e| e == &json!({"mcp": "started"})));
    let out = res.unwrap();
    assert_eq!(out["output"]["mcp_replies"][0]["result"]["ok"], true);
    assert_eq!(out["output"]["mcp_endpoint"], json!(format!("http://{}:8080", crate::worker::mcp_fwd::forwarder_name(tmp.path()).unwrap())),
        "the daemon sets the endpoint, whatever the laptop sent");
    for f in crate::worker::testing::files_under(&tmp.path().join("data/worker/ops")) {
        let text = std::fs::read_to_string(&f).unwrap_or_default();
        assert!(!text.contains("mcpkey0123456789abcdef") && !text.contains("tools/list"), "{} holds MCP traffic", f.display());
    }
    let after = crate::worker::testing::fwd_call(&sock, "mcpkey0123456789abcdef", "loki", &json!({"id": 1})).await;
    assert!(String::from_utf8(B64.decode(&after.body).unwrap()).unwrap().contains("its job has ended"));
}

#[tokio::test]
async fn a_laptop_that_drops_mid_call_hears_outcome_unknown_and_nothing_is_resent() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("m2", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 3, "method": "tools/call"}}])))).await;
    c.send(&Msg::Follow { id: "m2".into(), from_seq: 0 }).await;
    loop {
        if let Some(Msg::McpCall(_)) = c.recv().await { break; }
    }
    drop(c); // lost with the call in flight
    let mut c2 = Client::hello(&socket_path(tmp.path())).await;
    let (_, calls, res) = follow_answering(&mut c2, "m2", ok_reply).await;
    assert!(calls.is_empty(), "never resent");
    let reply = &res.unwrap()["output"]["mcp_replies"][0];
    assert_eq!(reply["error"]["code"], json!(dat_core::mcp::OUTCOME_UNKNOWN));
    assert_eq!(reply["id"], 3);
}

#[tokio::test]
async fn a_laptop_that_follows_again_gets_the_jobs_later_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let calls = json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}},
        {"server": "loki", "body": {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, "after_ms": 1000}]);
    c.send(&start("m4", "agent_job", mcp_job(&sock, calls))).await;
    c.send(&Msg::Follow { id: "m4".into(), from_seq: 0 }).await;
    loop {
        if let Some(Msg::McpCall(call)) = c.recv().await {
            c.send(&Msg::McpReply(ok_reply(&call).unwrap())).await;
            break;
        }
    }
    drop(c); // gone between calls: the route waits for its laptop's next Follow
    let mut c2 = Client::hello(&socket_path(tmp.path())).await;
    let (_, calls, res) = follow_answering(&mut c2, "m4", ok_reply).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].op, "m4", "the route's op is the op id the laptop follows");
    let replies = &res.unwrap()["output"]["mcp_replies"];
    assert_eq!((replies[0]["result"]["ok"].clone(), replies[1]["result"]["ok"].clone()), (json!(true), json!(true)));
}

#[tokio::test]
async fn a_laptop_that_reconnects_before_the_route_exists_gets_the_jobs_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    // Another job's forwarder start holds the lock: this job waits before adding its route.
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (release_tx, release) = tokio::sync::oneshot::channel::<()>();
    let daemon = d.daemon.clone();
    let holder = tokio::spawn(async move {
        let g = daemon.mcp.forwarder.lock().await;
        held_tx.send(()).unwrap();
        let _ = release.await;
        drop(g);
    });
    held.await.unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    c.send(&start("m5", "agent_job", mcp_job(&sock, json!([{"server": "loki", "body": {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}}])))).await;
    assert!(matches!(c.recv().await, Some(Msg::Started { .. })));
    drop(c); // the session that started it is gone before its route exists
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut c2 = Client::hello(&socket_path(tmp.path())).await;
    c2.send(&Msg::Follow { id: "m5".into(), from_seq: 0 }).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    release_tx.send(()).unwrap();
    holder.await.unwrap();
    let mut calls = vec![];
    let res = loop {
        match c2.recv().await.expect("the daemon hung up") {
            Msg::McpCall(call) => {
                c2.send(&Msg::McpReply(ok_reply(&call).unwrap())).await;
                calls.push(call);
            }
            Msg::Result { ok, err, .. } => break ok.ok_or(err.unwrap_or_default()),
            _ => {}
        }
    };
    assert_eq!(calls.len(), 1, "the call came to the laptop's new connection");
    assert_eq!(res.unwrap()["output"]["mcp_replies"][0]["result"]["ok"], true);
}

#[tokio::test]
async fn the_mcp_key_is_blanked_in_everything_the_worker_sends_or_keeps() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut args = mcp_job(&crate::worker::mcp_fwd::socket_path(tmp.path()), json!([]));
    args["input"]["echo_mcp_key"] = json!(true);
    c.send(&start("m3", "agent_job", args)).await;
    let (events, _, res) = follow_answering(&mut c, "m3", ok_reply).await;
    let seen = format!("{events:?}{res:?}");
    assert!(!seen.contains("mcpkey0123456789abcdef") && seen.contains("<redacted>"), "{seen}");
    let token = crate::worker::testing::fake_job(&[], 0).token.1;
    let boxed = events.iter().find(|e| e["box"] == "box_exec").unwrap_or_else(|| panic!("no box event: {seen}"));
    let cmd = boxed["data"]["command"].as_str().unwrap();
    assert!(!cmd.contains("mcpkey0123456789abcdef") && !cmd.contains(&token) && cmd.contains("<redacted>"), "{cmd}");
    for f in crate::worker::testing::files_under(&tmp.path().join("data")) {
        assert!(!std::fs::read_to_string(&f).unwrap_or_default().contains("mcpkey0123456789abcdef"), "{}", f.display());
    }
}

#[tokio::test]
async fn bad_worker_mcp_is_refused_before_the_job() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    for (i, (key, servers)) in [("bad key!", vec!["loki"]), ("k0123456789abcdef", vec![]), ("k0123456789abcdef", vec!["loki", "loki"]),
        ("k0123456789abcdef", vec!["no/slash"])].into_iter().enumerate() {
        let mut spec = crate::worker::testing::fake_job(&["one"], 0);
        spec.id = format!("bad-{i}");
        spec.worker_mcp = Some(crate::executor::WorkerMcp { key: key.into(), servers: servers.into_iter().map(String::from).collect(), endpoint: String::new() });
        let e = c.run(&format!("b{i}"), "agent_job", serde_json::to_value(&spec).unwrap()).await.unwrap_err();
        assert!(e.contains("worker_mcp"), "{e}");
    }
}

#[tokio::test]
async fn the_forwarder_socket_refuses_an_unknown_key_without_a_laptop() {
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = crate::worker::mcp_fwd::socket_path(tmp.path());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    let r = crate::worker::testing::fwd_call(&sock, "nokey", "loki", &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
    let v: Value = serde_json::from_slice(&B64.decode(&r.body).unwrap()).unwrap();
    assert_eq!((v["id"].clone(), v["error"]["code"].clone()), (json!(2), json!(dat_core::mcp::REFUSED)));
}
