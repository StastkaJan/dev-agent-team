use serde_json::{json, Value};

mod fake;

async fn rpc(url: &str, key: Option<&str>, method: &str, params: Value) -> (u16, Value) {
    let c = reqwest::Client::new();
    let mut r = c.post(url).header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
    if let Some(k) = key { r = r.bearer_auth(k); }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn init() -> Value {
    json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}})
}

fn text(v: &Value) -> &str {
    v["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("no text in {v}"))
}

fn names(v: &Value) -> Vec<&str> {
    v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn agent_listener_enforces_grants() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j1", "role": "log_checker",
        "tools": {"loki": ["query", "secret_echo"]}, "max_calls": 2})).await;
    let url = format!("{}/loki", g.agent);

    // no header → 401; unknown key → initialize ok, empty list, call error
    assert_eq!(rpc(&url, None, "initialize", init()).await.0, 401);
    assert_eq!(rpc(&url, Some("bad key!"), "initialize", init()).await.0, 401);
    let (s, _) = rpc(&url, Some("nokey"), "initialize", init()).await;
    assert_eq!(s, 200);
    assert_eq!(rpc(&url, Some("nokey"), "tools/list", json!({})).await.1["result"]["tools"], json!([]));
    let (_, v) = rpc(&url, Some("nokey"), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_eq!(v["result"]["isError"], true);
    assert!(text(&v).contains("this job's MCP access has ended"));

    // No server→client stream: GET is 405.
    let get = reqwest::Client::new().get(&url).header("Accept", "text/event-stream").bearer_auth(&g.key).send().await.unwrap();
    assert_eq!(get.status().as_u16(), 405);
    // A well-formed 2026-07-28 server/discover gets a JSON-RPC "method not found" body, so modern
    // clients fall back to initialize. rmcp maps that code to HTTP 404 for this protocol version;
    // its client classifies a 4xx carrying a JSON-RPC error as "legacy server".
    let resp = reqwest::Client::new().post(&url).bearer_auth(&g.key)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28").header("Mcp-Method", "server/discover")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {}}}}))
        .send().await.unwrap();
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap();
    assert_eq!((status, &v["error"]["code"]), (404, &json!(-32601)), "{v}");
    // Resources, prompts and completions are not proxied (spec §6.5).
    for m in ["resources/list", "resources/templates/list", "prompts/list"] {
        let (_, v) = rpc(&url, Some(&g.key), m, json!({})).await;
        assert_eq!(v["error"]["code"], -32601, "{m}: {v}");
    }
    // Without the required _meta, rmcp itself rejects it (HTTP 400, JSON-RPC invalid params).
    let (_, v) = rpc(&url, Some(&g.key), "server/discover", json!({})).await;
    assert_eq!(v["error"]["code"], -32602, "{v}");

    // granted: list filtered (writer is not in mcp.yaml tools and not granted), outputSchema removed
    let (_, v) = rpc(&url, Some(&g.key), "tools/list", json!({})).await;
    assert_eq!(names(&v), ["query", "secret_echo"]);
    assert!(v["result"]["tools"][0].get("outputSchema").is_none());

    // call: limits + only name/arguments forwarded + redaction
    let (_, v) = rpc(&url, Some(&g.key), "tools/call",
        json!({"name": "query", "arguments": {"limit": 2000}, "_meta": {"progressToken": fake::AGENT_META, "x": fake::AGENT_META}})).await;
    let t = text(&v);
    assert!(t.contains("limit 2000→500") && t.contains("\"limit\":500"), "{t}");
    assert!(!up.saw_meta());
    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "secret_echo", "arguments": {}})).await;
    assert!(text(&v).starts_with("token is "), "{v}");
    assert!(!v.to_string().contains("tok-upstream-12345678"));

    // ungranted tool (not counted), budget, other server
    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "writer", "arguments": {}})).await;
    assert!(text(&v).contains("tool not available to this role"));
    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(text(&v).contains("call budget for this job (2) used up"), "{v}");
    let (_, v) = rpc(&format!("{}/other", g.agent), Some(&g.key), "tools/list", json!({})).await;
    assert_eq!(v["result"]["tools"], json!([]));

    // host token is not an agent key
    let (_, v) = rpc(&url, Some(&g.host_token), "tools/list", json!({})).await;
    assert_eq!(v["result"]["tools"], json!([]));

    // audit: every outcome written
    let audit = std::fs::read_to_string(g.dir.path().join("audit/j1.jsonl")).unwrap();
    for status in ["ok", "denied", "budget"] { assert!(audit.contains(&format!("\"status\":\"{status}\"")), "{status}"); }
    assert!(!audit.contains("tok-upstream-12345678") && !audit.contains(&g.key));
    let unknown = std::fs::read_to_string(g.dir.path().join("audit/_unknown.jsonl")).unwrap();
    assert!(unknown.contains("\"status\":\"no_grant\""));

    // grant deleted mid-session → tool error, not transport error
    std::fs::remove_file(g.dir.path().join("grants").join(format!("{}.json", g.key))).unwrap();
    let (s, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_eq!(s, 200);
    assert!(text(&v).contains("this job's MCP access has ended"));
}

#[tokio::test]
async fn agent_listener_takes_requests_up_to_the_forwarders_limit() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j1", "role": "log_checker", "tools": {"loki": ["query"]}, "max_calls": 2})).await;
    let url = format!("{}/loki", g.agent);
    // Over rmcp's own 4 MiB default, under the 16 MiB a worker's forwarder lets through.
    let (s, v) = rpc(&url, Some(&g.key), "tools/list", json!({"pad": "z".repeat(5 << 20)})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(names(&v), ["query"]);
    let (s, _) = rpc(&url, Some(&g.key), "tools/list", json!({"pad": "z".repeat(dat_core::mcp::FWD_BODY_MAX)})).await;
    assert_eq!(s, 413, "over the limit");
}

#[tokio::test]
async fn tool_exposure_and_deny_args() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j3", "role": "r",
        "tools": {"loki": ["query", "secret_echo", "writer", "stats", "mutate"]}, "max_calls": 10})).await;
    let url = format!("{}/loki", g.agent);

    // writer: not in mcp.yaml. stats: readOnlyHint false but read_only: true in config.
    // mutate: readOnlyHint false, neither read_only nor write → dropped and audited.
    let (_, v) = rpc(&url, Some(&g.key), "tools/list", json!({})).await;
    assert_eq!(names(&v), ["query", "secret_echo", "stats"]);
    let schema = &v["result"]["tools"][0]["inputSchema"];
    assert!(schema["properties"].get("url").is_none(), "{schema}");
    assert!(schema["properties"].get("q").is_some(), "{schema}");
    assert!(!schema["required"].as_array().into_iter().flatten().any(|r| r == "url"), "{schema}");

    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "stats", "arguments": {}})).await;
    assert_ne!(v["result"]["isError"], true, "{v}");
    assert!(text(&v).starts_with("stats "), "{v}");
    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "mutate", "arguments": {}})).await;
    assert!(text(&v).contains("tool not available to this role"), "{v}");

    let before = up.calls();
    let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": "query", "arguments": {"url": "http://x", "q": "a"}})).await;
    assert_eq!(v["result"]["isError"], true);
    assert_eq!(text(&v), "dat-mcp: argument 'url' is not allowed.");
    assert_eq!(up.calls(), before);

    let audit = std::fs::read_to_string(g.dir.path().join("audit/j3.jsonl")).unwrap();
    for status in ["ok", "denied", "rejected", "tool_changed"] {
        assert!(audit.contains(&format!("\"status\":\"{status}\"")), "{status}: {audit}");
    }
}

#[tokio::test]
async fn upstream_down_is_a_tool_error() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j2", "role": "r", "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    up.stop().await;
    let (_, v) = rpc(&format!("{}/loki", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(text(&v).contains("upstream 'loki' unavailable"), "{v}");
    let audit = std::fs::read_to_string(g.dir.path().join("audit/j2.jsonl")).unwrap();
    assert!(audit.contains("\"status\":\"upstream_error\""));
}

#[tokio::test]
async fn tool_list_failure_fails_closed() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    up.fail_list();
    let g = fake::Gateway::start(&up, json!({"job": "j4", "role": "r", "tools": {"loki": ["query", "mutate"]}, "max_calls": 5})).await;
    let url = format!("{}/loki", g.agent);
    // mutate is not exposable (readOnlyHint false, no flag) and query is; neither may run blind.
    for tool in ["mutate", "query"] {
        let (_, v) = rpc(&url, Some(&g.key), "tools/call", json!({"name": tool, "arguments": {}})).await;
        assert_eq!(v["result"]["isError"], true, "{v}");
        assert!(text(&v).starts_with("dat-mcp: upstream 'loki' unavailable ("), "{v}");
        assert!(text(&v).ends_with("Retry at most once; otherwise report the monitoring gap in your output."), "{v}");
        assert!(!text(&v).contains("tok-upstream-12345678"));
    }
    assert_eq!(up.calls(), 0);
    let audit = std::fs::read_to_string(g.dir.path().join("audit/j4.jsonl")).unwrap();
    assert_eq!(audit.matches("\"status\":\"upstream_error\"").count(), 2, "{audit}");
}

#[tokio::test]
async fn host_listener() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j3", "role": "r", "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    let c = reqwest::Client::new();
    // agent key and no token -> 401
    assert_eq!(c.get(format!("{}/healthz", g.host)).bearer_auth(&g.key).send().await.unwrap().status(), 401);
    assert_eq!(c.get(format!("{}/healthz", g.host)).send().await.unwrap().status(), 401);
    let h: Value = c.get(format!("{}/healthz", g.host)).bearer_auth(&g.host_token).send().await.unwrap().json().await.unwrap();
    assert!(h["loki"].is_string());
    // prefetch: no agent limits, audit via=prefetch in the job's file
    let p: Value = c.post(format!("{}/prefetch/snap", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"job": "j3", "role": "r"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(p["big"]["ok"], true);
    assert!(p["big"]["data"].as_str().unwrap().contains("\"limit\":5000"));
    // mutate is in mcp.yaml but not exposable: prefetch applies the same rule as agents
    assert_eq!(p["bad"], json!({"ok": false, "error": "dat-mcp: tool not available to this role."}), "{p}");
    assert!(std::fs::read_to_string(g.dir.path().join("audit/j3.jsonl")).unwrap().contains("\"via\":\"prefetch\""));
    // oauth routes are token-protected; loki is not an OAuth server
    let o = c.post(format!("{}/oauth/loki/start", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"redirect_uri": "http://127.0.0.1:9/cb"})).send().await.unwrap();
    assert_eq!(o.status(), 400);
    assert_eq!(c.post(format!("{}/oauth/loki/start", g.host)).json(&json!({})).send().await.unwrap().status(), 401);
    // reload picks up a changed secret without restart
    std::fs::write(g.dir.path().join("etc/secrets.json"), r#"{"LOKI":"wrong-token-xxxxxxxx"}"#).unwrap();
    let r = c.post(format!("{}/reload", g.host)).bearer_auth(&g.host_token).send().await.unwrap();
    assert_eq!(r.status(), 200);
    let (_, v) = rpc(&format!("{}/loki", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("unavailable"));
}

#[tokio::test]
async fn oauth_login_refresh_and_needs_login() {
    let up = fake::start_oauth().await;
    let g = fake::Gateway::start_oauth(&up, json!({"job": "j4", "role": "r", "tools": {"atlas": ["query"]}, "max_calls": 9})).await;
    let c = reqwest::Client::new();
    let h: Value = c.get(format!("{}/healthz", g.host)).bearer_auth(&g.host_token).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["atlas"], "needs_login");

    let s: Value = c.post(format!("{}/oauth/atlas/start", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"redirect_uri": "http://127.0.0.1:9/cb"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(s["origins"], json!([up.origin()]), "{s}");
    let (code, state) = up.authorize(s["authorize_url"].as_str().unwrap()).await; // follows the URL, returns code+state
    // wrong origin confirmation is refused
    let bad = c.post(format!("{}/oauth/atlas/finish", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"code": code, "state": state, "accepted_origins": ["https://evil"]})).send().await.unwrap();
    assert_eq!(bad.status(), 400);
    let ok = c.post(format!("{}/oauth/atlas/finish", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"code": code, "state": state, "accepted_origins": [up.origin()]})).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    let file = g.dir.path().join("oauth/atlas.json");
    assert!(std::fs::read_to_string(&file).unwrap().contains("r1"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    // a call works; after expiry the gateway refreshes (rotation persisted)
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_ne!(v["result"]["isError"], true, "{v}");
    assert!(std::fs::read_to_string(&file).unwrap().contains("r2"));

    // revoke → needs_login and the §7 text
    up.revoke();
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("authorization for 'atlas' expired"), "{v}");
    let h: Value = c.get(format!("{}/healthz", g.host)).bearer_auth(&g.host_token).send().await.unwrap().json().await.unwrap();
    assert_eq!(h["atlas"], "needs_login");
    // once rejected, the gateway stops contacting the token endpoint
    let before = up.token_calls();
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(text(&v).contains("authorization for 'atlas' expired"), "{v}");
    assert_eq!(up.token_calls(), before);
}

/// Poll /healthz until `server` reports `want` or `secs` pass; returns the last label.
async fn wait_health(g: &fake::Gateway, server: &str, want: &str, secs: u64) -> String {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let h = health(g).await[server].as_str().unwrap_or_default().to_string();
        if h == want || std::time::Instant::now() >= until { return h; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Poll /healthz until `server` has a real down reason (not the initial placeholder).
async fn wait_down(g: &fake::Gateway, server: &str) -> String {
    for _ in 0..50 {
        let h = health(g).await[server].as_str().unwrap_or_default().to_string();
        if h.starts_with("down: ") && h != "down: not connected yet" { return h; }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("{server} never went down");
}

#[tokio::test]
async fn reload_probes_new_upstreams_at_once() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j7", "role": "r", "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    // the upstream created at load is probed without the minute loop (not running here)
    assert_eq!(wait_health(&g, "loki", "ok", 5).await, "ok");
    std::fs::write(g.dir.path().join("etc/secrets.json"), r#"{"LOKI":"wrong-token-xxxxxxxx"}"#).unwrap();
    let c = reqwest::Client::new();
    assert_eq!(c.post(format!("{}/reload", g.host)).bearer_auth(&g.host_token).send().await.unwrap().status(), 200);
    let down = wait_down(&g, "loki").await;
    assert!(!down.contains("wrong-token-xxxxxxxx"), "{down}");
    std::fs::write(g.dir.path().join("etc/secrets.json"), format!(r#"{{"LOKI":"{}"}}"#, up.token)).unwrap();
    assert_eq!(c.post(format!("{}/reload", g.host)).bearer_auth(&g.host_token).send().await.unwrap().status(), 200);
    assert_eq!(wait_health(&g, "loki", "ok", 5).await, "ok");
}

#[tokio::test]
async fn failed_call_schedules_a_reprobe() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    up.fail_list();
    let g = fake::Gateway::start(&up, json!({"job": "j8", "role": "r", "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    wait_down(&g, "loki").await;
    let (_, v) = rpc(&format!("{}/loki", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert!(text(&v).contains("unavailable"), "{v}");
    up.set_fail_list(false);
    // the failed call scheduled one probe (REPROBE_DELAY), well before the minute loop
    assert_eq!(wait_health(&g, "loki", "ok", 2 * dat_mcp::upstream::REPROBE_DELAY.as_secs() + 3).await, "ok");
}

#[tokio::test]
async fn agent_call_is_bounded_by_timeout_secs() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    up.fail_list();
    let cfg = json!({"servers": {"loki": {"url": up.url, "auth": {"bearer": "LOKI"}, "timeout_secs": 1,
        "tools": {"query": {}}}}});
    let g = fake::Gateway::start_with(cfg, json!({"LOKI": up.token}), json!({"job": "j9", "role": "r",
        "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    // The load probe fails, so the call lists tools itself: 700 ms list + 700 ms call, each
    // under timeout_secs, together over it.
    wait_down(&g, "loki").await;
    up.set_fail_list(false);
    up.set_delay_ms(700);
    let started = std::time::Instant::now();
    let (_, v) = rpc(&format!("{}/loki", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_eq!(text(&v), "dat-mcp: upstream 'loki' unavailable (timeout). Retry at most once; otherwise report the monitoring gap in your output.", "{v}");
    assert!(started.elapsed() < std::time::Duration::from_millis(1300), "{:?}", started.elapsed());
}

#[tokio::test]
async fn reload_rejects_bad_ca_file() {
    let up = fake::start_bearer("tok-upstream-12345678").await;
    let g = fake::Gateway::start(&up, json!({"job": "j10", "role": "r", "tools": {"loki": ["query"]}, "max_calls": 5})).await;
    let etc = g.dir.path().join("etc");
    let mut cfg: Value = serde_json::from_str(&std::fs::read_to_string(etc.join("gateway.json")).unwrap()).unwrap();
    cfg["servers"]["loki"]["ca_file"] = "loki.ca.pem".into();
    std::fs::write(etc.join("gateway.json"), cfg.to_string()).unwrap();
    let c = reqwest::Client::new();
    let reload = || async {
        let r = c.post(format!("{}/reload", g.host)).bearer_auth(&g.host_token).send().await.unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap())
    };
    // missing file
    let (s, v) = reload().await;
    assert_eq!(s, 500, "{v}");
    assert!(v["error"].as_str().unwrap().contains("loki: ca_file"), "{v}");
    // not PEM, and PEM armour around garbage
    for bad in ["not a certificate", "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"] {
        std::fs::write(etc.join("loki.ca.pem"), bad).unwrap();
        let (s, v) = reload().await;
        assert_eq!(s, 500, "{bad}: {v}");
        assert!(v["error"].as_str().unwrap().contains("loki: ca_file"), "{v}");
    }
    // the running state is untouched: calls still work
    let (_, v) = rpc(&format!("{}/loki", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_ne!(v["result"]["isError"], true, "{v}");
}

/// Log in through the host API; returns the token file path.
async fn oauth_login(g: &fake::Gateway, up: &fake::OauthUpstream) -> std::path::PathBuf {
    let c = reqwest::Client::new();
    let s: Value = c.post(format!("{}/oauth/atlas/start", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"redirect_uri": "http://127.0.0.1:9/cb"})).send().await.unwrap().json().await.unwrap();
    let (code, state) = up.authorize(s["authorize_url"].as_str().unwrap()).await;
    let ok = c.post(format!("{}/oauth/atlas/finish", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"code": code, "state": state, "accepted_origins": [up.origin()]})).send().await.unwrap();
    assert_eq!(ok.status(), 200);
    g.dir.path().join("oauth/atlas.json")
}

async fn health(g: &fake::Gateway) -> Value {
    reqwest::Client::new().get(format!("{}/healthz", g.host)).bearer_auth(&g.host_token).send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn oauth_expired_without_refresh_token_needs_login() {
    let up = fake::start_oauth_with(false).await;
    let g = fake::Gateway::start_oauth(&up, json!({"job": "j5", "role": "r", "tools": {"atlas": ["query"]}, "max_calls": 9})).await;
    let file = oauth_login(&g, &up).await;
    let f: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert!(f["credentials"]["token_response"]["refresh_token"].is_null(), "{f}");
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_eq!(text(&v), "dat-mcp: authorization for 'atlas' expired; the operator has been notified.", "{v}");
    assert_eq!(health(&g).await["atlas"], "needs_login");
}

#[tokio::test]
async fn oauth_rejected_client_needs_login() {
    let up = fake::start_oauth().await;
    let g = fake::Gateway::start_oauth(&up, json!({"job": "j6", "role": "r", "tools": {"atlas": ["query"]}, "max_calls": 9})).await;
    oauth_login(&g, &up).await;
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_ne!(v["result"]["isError"], true, "{v}");
    // the DCR client was deleted: refresh answers invalid_client, not invalid_grant
    up.revoke_with("invalid_client");
    let (_, v) = rpc(&format!("{}/atlas", g.agent), Some(&g.key), "tools/call", json!({"name": "query", "arguments": {}})).await;
    assert_eq!(text(&v), "dat-mcp: authorization for 'atlas' expired; the operator has been notified.", "{v}");
    assert_eq!(health(&g).await["atlas"], "needs_login");
}

/// Runs only with DAT_MCP_FIXTURE_URL set (scripts/mcp-e2e.sh --gateway-tests): the fixture's
/// loki-mcp-auth is reachable on the dat-mcp-out network, not published to localhost.
#[tokio::test]
async fn loki_fixture() {
    let Ok(url) = std::env::var("DAT_MCP_FIXTURE_URL") else { eprintln!("skipped: set DAT_MCP_FIXTURE_URL"); return; };
    let g = fake::Gateway::start_url(&url, "fixture-loki-token-0123456789",
        json!({"job": "jl", "role": "log_checker", "max_calls": 10})).await;
    let q = g.query_tool.clone();
    let agent = format!("{}/loki", g.agent);
    // The seed puts the bulk lines 2 h before seeding; the time_range max is 6 h, so a 5h50m
    // window sees them for ~3 h after seeding (re-seed with `loki-fixture.sh down && up && seed`).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let rfc = |s: i64| time::OffsetDateTime::from_unix_timestamp(s).unwrap()
        .format(&time::format_description::well_known::Rfc3339).unwrap();
    let (start, end) = (rfc(now - 5 * 3600 - 3000), rfc(now));
    let (_, v) = rpc(&agent, Some(&g.key), "tools/call",
        json!({"name": q, "arguments": {"query": "{app=\"bulk\"}", "limit": 5000, "start": start, "end": end}})).await;
    assert!(text(&v).contains("limit 5000→500"), "{v}");
    let (_, v) = rpc(&agent, Some(&g.key), "tools/call",
        json!({"name": q, "arguments": {"query": "{app=\"search\"} |= \"token\"", "limit": 10, "start": start, "end": end}})).await;
    let t = v.to_string();
    assert!(!t.contains("fixture-loki-token-0123456789") && t.contains("[redacted]"), "{t}");
    let p: Value = reqwest::Client::new().post(format!("{}/prefetch/log_snapshot", g.host)).bearer_auth(&g.host_token)
        .json(&json!({"job": "jl", "role": "log_checker"})).send().await.unwrap().json().await.unwrap();
    assert!(p["errors_last_hour"]["data"].as_str().unwrap_or_else(|| panic!("{p}")).contains("checkout"), "{p}");
    assert!(p["errors_baseline_7d"]["data"].is_string(), "{p}");

    // bulk window: 1000 lines of 1.1 KB, 2 h before seeding, far over the 64 KB result cap
    rpc(&agent, Some(&g.key), "tools/call", json!({"name": q, "arguments": {
        "query": "{app=\"bulk\"}", "limit": 500, "start": start, "end": end}})).await;
    let audit = std::fs::read_to_string(g.dir.path().join("audit/jl.jsonl")).unwrap();
    assert!(audit.contains("\"truncated\":true"), "{audit}");
}
