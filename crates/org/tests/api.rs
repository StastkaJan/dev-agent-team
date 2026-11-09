//! The HTTP API against an in-process `TestOrg` on loopback.
use dat_org::testing::TestOrg;
use dat_org::wire::{Kind, RelayQuotas, Snapshot, Whoami, ADMISSION_PATH, USAGE_PATH};
use serde_json::json;

async fn call(
    o: &TestOrg,
    tok: &str,
    m: reqwest::Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (u16, serde_json::Value) {
    let mut r = reqwest::Client::new()
        .request(m, format!("{}{path}", o.url))
        .bearer_auth(tok);
    if let Some(b) = body {
        r = r.json(&b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(serde_json::Value::Null))
}

#[tokio::test]
async fn whoami_names_the_org_handle_scopes_and_quotas() {
    let o = TestOrg::start().await;
    let (s, w) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/whoami", None).await;
    assert_eq!(s, 200);
    let w: Whoami = serde_json::from_value(w).unwrap();
    assert_eq!(
        (w.org_name.as_str(), w.handle.as_str(), w.kind),
        ("acme", "admin", Kind::Member)
    );
    assert_eq!(w.quotas, RelayQuotas::default());
}

#[tokio::test]
async fn a_bad_revoked_or_expired_token_gets_the_same_401() {
    let o = TestOrg::start().await;
    let m = o.mint_member("alice", false);
    let short = {
        let (_, v) = call(
            &o,
            &o.admin.token,
            reqwest::Method::POST,
            "/v1/tokens",
            Some(json!({"handle": "bob", "kind": "member", "expires_at": o.clock.now() + 60})),
        )
        .await;
        v["token"].as_str().unwrap().to_string()
    };
    o.revoke(&m.id, false);
    o.clock.advance(61);
    for t in ["nope", m.token.as_str(), short.as_str()] {
        let (s, v) = call(&o, t, reqwest::Method::GET, "/v1/whoami", None).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (401, Some("unauthorized")),
            "{t}"
        );
        assert!(
            !v.to_string().contains(t) || t == "nope",
            "the token never comes back"
        );
    }
}

#[tokio::test]
async fn a_missing_or_non_bearer_header_gets_the_same_401() {
    let o = TestOrg::start().await;
    let c = reqwest::Client::new();
    let url = format!("{}/v1/whoami", o.url);
    let (_, want) = call(&o, "nope", reqwest::Method::GET, "/v1/whoami", None).await;
    for r in [
        c.get(&url),
        c.get(&url).basic_auth("admin", Some(&o.admin.token)),
        c.get(&url)
            .header("authorization", format!("bearer{}", o.admin.token)),
        // The token in the query string is never read.
        c.get(format!("{url}?token={}", o.admin.token)),
    ] {
        let resp = r.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 401);
        let v: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(v, want);
    }
}

#[tokio::test]
async fn mint_list_revoke_round_trip_and_the_live_list_on_refusal() {
    let o = TestOrg::start().await;
    let (s, m) = call(
        &o,
        &o.admin.token,
        reqwest::Method::POST,
        "/v1/tokens",
        Some(json!({"handle": "alice", "kind": "member"})),
    )
    .await;
    assert_eq!(s, 201);
    let (s, e) = call(
        &o,
        &o.admin.token,
        reqwest::Method::POST,
        "/v1/tokens",
        Some(json!({"handle": "alice", "kind": "member"})),
    )
    .await;
    assert_eq!((s, e["error"]["code"].as_str()), (409, Some("handle_live")));
    assert_eq!(e["error"]["live"][0]["id"], m["id"]);
    let (_, l) = call(
        &o,
        m["token"].as_str().unwrap(),
        reqwest::Method::GET,
        "/v1/tokens",
        None,
    )
    .await;
    assert_eq!(l["tokens"].as_array().unwrap().len(), 1);
    let (s, r) = call(
        &o,
        &o.admin.token,
        reqwest::Method::DELETE,
        &format!("/v1/tokens/{}?compromised=true", m["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert_eq!((s, r["revoked"].as_array().unwrap().len()), (200, 1));
    let (s, _) = call(
        &o,
        &o.admin.token,
        reqwest::Method::POST,
        "/v1/handles/alice/recover",
        Some(json!({})),
    )
    .await;
    assert_eq!(s, 201);
}

#[tokio::test]
async fn mint_self_returns_a_token_for_the_callers_handle() {
    let o = TestOrg::start().await;
    let m = o.mint_member("alice", false);
    let (s, v) = call(
        &o,
        &m.token,
        reqwest::Method::POST,
        "/v1/tokens/self",
        Some(json!({})),
    )
    .await;
    assert_eq!((s, v["handle"].as_str()), (201, Some("alice")));
    let (s, _) = call(
        &o,
        v["token"].as_str().unwrap(),
        reqwest::Method::GET,
        "/v1/whoami",
        None,
    )
    .await;
    assert_eq!(s, 200);
    // No body at all is the same as `{}`.
    let r = reqwest::Client::new()
        .post(format!("{}/v1/tokens/self", o.url))
        .bearer_auth(&m.token)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 201);
}

#[tokio::test]
async fn audit_is_admin_only_and_lists_events_since() {
    let o = TestOrg::start().await;
    let m = o.mint_member("alice", false);
    let (s, _) = call(&o, &m.token, reqwest::Method::GET, "/v1/audit", None).await;
    assert_eq!(s, 403);
    let (s, a) = call(
        &o,
        &o.admin.token,
        reqwest::Method::GET,
        &format!("/v1/audit?since={}", o.clock.now() - 1),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert!(a["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "token.minted"));
    let (s, a) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/audit", None).await;
    assert_eq!(s, 200, "since defaults to 30 days back");
    assert!(a["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "org.created"));
    o.clock.advance(31 * 86_400);
    let (_, a) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/audit", None).await;
    assert!(a["events"].as_array().unwrap().is_empty(), "{a}");
    let (s, e) = call(
        &o,
        &o.admin.token,
        reqwest::Method::GET,
        "/v1/audit?since=yesterday",
        None,
    )
    .await;
    assert_eq!((s, e["error"]["code"].as_str()), (400, Some("invalid")));
}

#[tokio::test]
async fn bad_and_oversized_bodies_are_400_invalid_without_internals() {
    let o = TestOrg::start().await;
    let c = reqwest::Client::new();
    let url = format!("{}/v1/tokens", o.url);
    let o = &o;
    let send = |b: reqwest::RequestBuilder| async move {
        let r = b.bearer_auth(&o.admin.token).send().await.unwrap();
        let s = r.status().as_u16();
        (
            s,
            r.json::<serde_json::Value>()
                .await
                .unwrap_or(serde_json::Value::Null),
        )
    };
    // Not JSON, wrong shape, wrong content type, too large: one shape.
    let big = json!({"handle": "carol", "kind": "member", "pad": "x".repeat(17 * 1024)});
    for (name, b) in [
        (
            "garbage",
            c.post(&url)
                .header("content-type", "application/json")
                .body("{nope"),
        ),
        ("shape", c.post(&url).json(&json!({"handle": 7}))),
        (
            "type",
            c.post(&url).body(r#"{"handle":"carol","kind":"member"}"#),
        ),
        ("big", c.post(&url).json(&big)),
    ] {
        let (s, v) = send(b).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (400, Some("invalid")),
            "{name}: {v}"
        );
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(
            !msg.contains("serde") && !msg.contains("line") && !msg.contains("column"),
            "{name}: {msg}"
        );
    }
    // Unknown fields are accepted (forward compatible).
    let (s, _) = send(
        c.post(&url)
            .json(&json!({"handle": "dave", "kind": "member", "later": 1})),
    )
    .await;
    assert_eq!(s, 201);
}

#[tokio::test]
async fn unknown_routes_are_404_in_the_error_shape() {
    let o = TestOrg::start().await;
    let (s, v) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/nope", None).await;
    assert_eq!((s, v["error"]["code"].as_str()), (404, Some("not_found")));
}

#[tokio::test]
async fn stop_cuts_warm_connections_and_restart_serves_again() {
    let mut o = TestOrg::start().await;
    let (c, url, tok) = (
        reqwest::Client::new(),
        format!("{}/v1/whoami", o.url),
        o.admin.token.clone(),
    );
    assert_eq!(
        c.get(&url).bearer_auth(&tok).send().await.unwrap().status(),
        200
    ); // now pooled
    o.stop().await;
    assert!(
        c.get(&url).bearer_auth(&tok).send().await.is_err(),
        "a warm keep-alive connection must fail after stop"
    );
    o.restart().await;
    assert_eq!(
        c.get(&url).bearer_auth(&tok).send().await.unwrap().status(),
        200
    );
}

#[tokio::test]
async fn test_org_serves_with_the_real_limits_across_a_restart() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut o = TestOrg::start_with(dat_org::Limits {
        body_read_timeout: std::time::Duration::from_millis(300),
        max_per_ip: 1,
        ..dat_org::Limits::default()
    })
    .await;
    for round in 0..2 {
        let addr = o.url.trim_start_matches("http://").to_string();
        // A slow body is cut off by serve's body timeout.
        let mut slow = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let head = format!(
            "POST {USAGE_PATH} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{",
            o.relay_key
        );
        slow.write_all(head.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            slow.read_to_end(&mut out),
        )
        .await
        .expect("answered within the body timeout")
        .ok();
        let out = String::from_utf8_lossy(&out);
        assert!(out.starts_with("HTTP/1.1 408"), "round {round}: {out}");
        // And the per-IP cap applies: one request at once from loopback.
        let mut held = tokio::net::TcpStream::connect(&addr).await.unwrap();
        held.write_all(
            b"POST /v1/tokens HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{",
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let (s, v) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/whoami", None).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (503, Some("busy")),
            "round {round}"
        );
        drop(held);
        o.restart().await;
    }
}

#[tokio::test]
async fn other_orgs_are_invisible() {
    let o = TestOrg::start().await;
    let other =
        o.db.tx_now(|tx| dat_org::rules::create_org(tx, "globex", "boss", o.clock.now()))
            .unwrap();
    let (s, _) = call(
        &o,
        &o.admin.token,
        reqwest::Method::DELETE,
        &format!("/v1/tokens/{}", other.id),
        None,
    )
    .await;
    assert_eq!(s, 404);
    let (_, l) = call(&o, &other.token, reqwest::Method::GET, "/v1/tokens", None).await;
    assert!(l["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["handle"] == "boss"));
}

#[tokio::test]
async fn the_relay_endpoints_need_the_relay_key() {
    let o = TestOrg::start().await;
    o.mint_machine("desk", None);
    let (s, _) = call(
        &o,
        &o.admin.token,
        reqwest::Method::GET,
        ADMISSION_PATH,
        None,
    )
    .await;
    assert_eq!(s, 401, "an org token is not the relay key");
    let (s, snap) = call(&o, &o.relay_key, reqwest::Method::GET, ADMISSION_PATH, None).await;
    assert_eq!(s, 200);
    let snap: Snapshot = serde_json::from_value(snap).unwrap();
    assert_eq!(snap.tokens.len(), 1);
    assert!(
        !serde_json::to_string(&snap).unwrap().contains("dat_org_"),
        "hashes only"
    );
    let wrong = format!("{}x", o.relay_key);
    for (tok, m, p) in [
        (wrong.as_str(), reqwest::Method::GET, ADMISSION_PATH),
        ("", reqwest::Method::GET, ADMISSION_PATH),
        (wrong.as_str(), reqwest::Method::POST, USAGE_PATH),
    ] {
        let (s, v) = call(&o, tok, m, p, None).await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (401, Some("unauthorized"))
        );
        assert!(
            !v.to_string().contains(&o.relay_key),
            "the key never comes back"
        );
    }
}

#[tokio::test]
async fn the_relay_endpoints_are_404_without_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let db = dat_org::Db::open(&dir.path().join("org.db")).unwrap();
    let clock = dat_org::clock::TestClock::new(dat_org::testing::T0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(dat_org::serve(
        listener,
        dat_org::Config {
            db,
            relay_key: None,
            clock: clock.clock(),
        },
    ));
    let c = reqwest::Client::new();
    for r in [
        c.get(format!("{url}{ADMISSION_PATH}")).bearer_auth(""),
        c.get(format!("{url}{ADMISSION_PATH}"))
            .bearer_auth("anything"),
        c.post(format!("{url}{USAGE_PATH}")).bearer_auth("anything"),
    ] {
        let resp = r.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 404);
    }
    server.abort();
}

#[tokio::test]
async fn a_post_of_1000_counters_is_accepted() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let day = dat_org::day::utc_day(o.clock.now());
    let counters: Vec<_> = (0..1000)
        .map(|i| json!({"token_id": m.id, "room_prefix": format!("A{i:05}"), "bytes_in": 1, "bytes_out": 1, "splices": 1}))
        .collect();
    let (s, _) = call(
        &o,
        &o.relay_key,
        reqwest::Method::POST,
        USAGE_PATH,
        Some(json!({"relay_id": "r1", "day": day, "counters": counters})),
    )
    .await;
    assert_eq!(s, 200);
    let (_, u) = call(
        &o,
        &o.admin.token,
        reqwest::Method::GET,
        &format!("/v1/usage?from={day}&to={day}"),
        None,
    )
    .await;
    assert_eq!(u["days"][0]["splices"].as_u64(), Some(1000));
}

#[tokio::test]
async fn the_usage_route_caps_its_body_and_counters() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let day = dat_org::day::utc_day(o.clock.now());
    let counter = json!({"token_id": m.id, "room_prefix": "AAAAAA", "bytes_in": 1, "bytes_out": 1, "splices": 1});
    let too_many = vec![counter.clone(); 10_001];
    let (s, v) = call(
        &o,
        &o.relay_key,
        reqwest::Method::POST,
        USAGE_PATH,
        Some(json!({"relay_id": "r1", "day": day, "counters": too_many})),
    )
    .await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid")));
    let huge =
        json!({"relay_id": "r1", "day": day, "counters": [counter], "pad": "x".repeat(2 << 20)});
    let (s, v) = call(
        &o,
        &o.relay_key,
        reqwest::Method::POST,
        USAGE_PATH,
        Some(huge),
    )
    .await;
    // 413 tells the relay to post smaller batches (R3b decision 13).
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (413, Some("too_large")),
        "over 2 MiB"
    );
    // Other routes keep their 400 for a body over their limit.
    let (s, v) = call(
        &o,
        &o.admin.token,
        reqwest::Method::POST,
        "/v1/tokens",
        Some(json!({"name": "x".repeat(32 << 10)})),
    )
    .await;
    assert_eq!((s, v["error"]["code"].as_str()), (400, Some("invalid")));
    // A bad relay key never gets to the body: 401, not 400.
    let (s, _) = call(
        &o,
        "nope",
        reqwest::Method::POST,
        USAGE_PATH,
        Some(json!({"garbage": true})),
    )
    .await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn usage_is_admin_only_and_posts_show_up() {
    let o = TestOrg::start().await;
    let m = o.mint_machine("desk", None);
    let day = dat_org::day::utc_day(o.clock.now());
    let body = json!({"relay_id": "r1", "day": day, "counters": [{"token_id": m.id, "room_prefix": "AAAAAA", "bytes_in": 5, "bytes_out": 7, "splices": 1}]});
    assert_eq!(
        call(
            &o,
            &o.relay_key,
            reqwest::Method::POST,
            USAGE_PATH,
            Some(body)
        )
        .await
        .0,
        200
    );
    let (s, u) = call(
        &o,
        &o.admin.token,
        reqwest::Method::GET,
        &format!("/v1/usage?from={day}&to={day}"),
        None,
    )
    .await;
    assert_eq!((s, u["days"][0]["bytes_out"].as_u64()), (200, Some(7)));
    // The default range reaches today.
    let (s, u) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/usage", None).await;
    assert_eq!(
        (s, u["days"][0]["handle"].as_str()),
        (200, Some("machine-desk"))
    );
    let alice = o.mint_member("alice", false);
    assert_eq!(
        call(&o, &alice.token, reqwest::Method::GET, "/v1/usage", None)
            .await
            .0,
        403
    );
    for q in ["from=2026-1-1", "to=nope", "from=2026-02-02&to=2026-02-01"] {
        let (s, v) = call(
            &o,
            &o.admin.token,
            reqwest::Method::GET,
            &format!("/v1/usage?{q}"),
            None,
        )
        .await;
        assert_eq!(
            (s, v["error"]["code"].as_str()),
            (400, Some("invalid")),
            "{q}"
        );
    }
}

#[tokio::test]
async fn the_usage_delay_holds_the_answer() {
    let o = TestOrg::start().await;
    let day = dat_org::day::utc_day(o.clock.now());
    o.set_usage_delay(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    let body = json!({"relay_id": "r1", "day": day, "counters": []});
    assert_eq!(
        call(
            &o,
            &o.relay_key,
            reqwest::Method::POST,
            USAGE_PATH,
            Some(body)
        )
        .await
        .0,
        200
    );
    assert!(started.elapsed() >= std::time::Duration::from_millis(300));
    // Other routes don't wait.
    let started = std::time::Instant::now();
    assert_eq!(
        call(&o, &o.relay_key, reqwest::Method::GET, ADMISSION_PATH, None)
            .await
            .0,
        200
    );
    assert!(started.elapsed() < std::time::Duration::from_millis(300));
}

#[tokio::test]
async fn members_and_machines_are_refused_what_they_may_not_do() {
    let o = TestOrg::start().await;
    let alice = o.mint_member("alice", false);
    let bob = o.mint_member("bob", false);
    let desk = o.mint_machine("desk", None);
    let (s, _) = call(
        &o,
        &alice.token,
        reqwest::Method::POST,
        "/v1/tokens",
        Some(json!({"handle": "carol", "kind": "member"})),
    )
    .await;
    assert_eq!(s, 403, "a member mints no handle");
    let (s, _) = call(
        &o,
        &desk.token,
        reqwest::Method::POST,
        "/v1/tokens/self",
        None,
    )
    .await;
    assert_eq!(s, 403, "a machine mints no successor");
    let (s, _) = call(
        &o,
        &alice.token,
        reqwest::Method::DELETE,
        &format!("/v1/tokens/{}?compromised=true", alice.id),
        None,
    )
    .await;
    assert_eq!(s, 403, "a compromised revoke takes an admin");
    for (id, why) in [
        (&bob.id, "another handle's token"),
        (&desk.id, "a machine token"),
    ] {
        let (s, _) = call(
            &o,
            &alice.token,
            reqwest::Method::DELETE,
            &format!("/v1/tokens/{id}"),
            None,
        )
        .await;
        assert_eq!(s, 403, "{why}");
    }
    // Everything above left alice, bob and desk live.
    let (_, snap) = call(&o, &o.relay_key, reqwest::Method::GET, ADMISSION_PATH, None).await;
    assert_eq!(snap["tokens"].as_array().unwrap().len(), 1);
    for t in [&alice.token, &bob.token] {
        assert_eq!(
            call(&o, t, reqwest::Method::GET, "/v1/whoami", None)
                .await
                .0,
            200
        );
    }
}

#[tokio::test]
async fn a_bad_token_with_a_garbage_body_is_401_not_400() {
    let o = TestOrg::start().await;
    let r = reqwest::Client::new()
        .post(format!("{}/v1/tokens", o.url))
        .bearer_auth("nope")
        .header("content-type", "application/json")
        .body("{garbage")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 401);
}

#[tokio::test]
async fn a_404_never_echoes_the_id_or_handle() {
    let o = TestOrg::start().await;
    // An operator pastes a token where an id or a handle belongs.
    let pasted = o.mint_member("alice", false).token;
    let secret = pasted.rsplit('_').next().unwrap().to_string();
    for (m, p) in [
        (reqwest::Method::DELETE, format!("/v1/tokens/{pasted}")),
        (
            reqwest::Method::POST,
            format!("/v1/handles/{pasted}/recover"),
        ),
    ] {
        let (s, v) = call(&o, &o.admin.token, m, &p, None).await;
        assert_eq!(s, 404, "{p}");
        assert!(!v.to_string().contains(&secret), "{v}");
    }
}

#[tokio::test]
async fn a_refused_handle_is_never_echoed() {
    let o = TestOrg::start().await;
    let pasted = o.mint_member("alice", false).token;
    let secret = pasted.rsplit('_').next().unwrap().to_string();
    // The charset check, and the prefix checks on values that pass it.
    for (handle, kind) in [
        (pasted.clone(), "member"),
        (pasted.clone(), "machine"),
        (format!("admin-reset-{secret}"), "member"),
        (format!("machine-{secret}"), "member"),
        (format!("x{secret}"), "machine"),
    ] {
        let (s, v) = call(
            &o,
            &o.admin.token,
            reqwest::Method::POST,
            "/v1/tokens",
            Some(json!({"handle": handle, "kind": kind})),
        )
        .await;
        assert_eq!(s, 400, "{v}");
        assert!(!v.to_string().contains(&secret), "{v}");
    }
}

#[tokio::test]
async fn a_chunked_body_over_the_limit_is_refused() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let o = TestOrg::start().await;
    let addr = o.url.trim_start_matches("http://").to_string();
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let head = format!(
        "POST /v1/tokens HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
        o.admin.token
    );
    s.write_all(head.as_bytes()).await.unwrap();
    // 20 KiB of whitespace (valid JSON padding) in 4 KiB chunks, then a valid body: over 16 KiB in all.
    let mut chunks = Vec::new();
    for _ in 0..5 {
        chunks.extend_from_slice(b"1000\r\n");
        chunks.extend_from_slice(&[b' '; 4096]);
        chunks.extend_from_slice(b"\r\n");
    }
    let tail = br#"{"handle":"carol","kind":"member"}"#;
    chunks.extend_from_slice(format!("{:x}\r\n", tail.len()).as_bytes());
    chunks.extend_from_slice(tail);
    chunks.extend_from_slice(b"\r\n0\r\n\r\n");
    // The server may answer and close before reading everything.
    let _ = s.write_all(&chunks).await;
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out).await;
    let out = String::from_utf8_lossy(&out);
    assert!(out.starts_with("HTTP/1.1 400"), "{out}");
    assert!(out.contains("\"invalid\""), "{out}");
    let (_, l) = call(&o, &o.admin.token, reqwest::Method::GET, "/v1/tokens", None).await;
    assert!(
        l["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["handle"] != "carol"),
        "nothing was minted"
    );
}

#[tokio::test]
async fn the_usage_route_checks_the_relay_key_before_reading_the_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let o = TestOrg::start().await;
    let addr = o.url.trim_start_matches("http://").to_string();
    let mut s = tokio::net::TcpStream::connect(&addr).await.unwrap();
    // A wrong key and a promised body that never comes: the 401 must not wait for it.
    let head = format!(
        "POST {USAGE_PATH} HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer wrong\r\ncontent-type: application/json\r\ncontent-length: 1000000\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut buf = [0u8; 12];
    tokio::time::timeout(std::time::Duration::from_secs(5), s.read_exact(&mut buf))
        .await
        .expect("answered without the body")
        .unwrap();
    assert_eq!(&buf, b"HTTP/1.1 401");
}

/// Holds the database's one connection on another thread until the returned sender is dropped or sent to.
fn hold_db(o: &TestOrg) -> std::sync::mpsc::Sender<()> {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (held, is_held) = std::sync::mpsc::channel::<()>();
    let db = o.db.clone();
    std::thread::spawn(move || {
        db.tx_now(|_| {
            held.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        })
        .unwrap();
    });
    is_held.recv().unwrap();
    release
}

#[tokio::test]
async fn the_time_is_read_once_the_database_is_ours() {
    let o = TestOrg::start().await;
    let now = o.clock.now();
    // The only other admin expires at now + 1.
    let (s, _) = call(
        &o,
        &o.admin.token,
        reqwest::Method::POST,
        "/v1/tokens",
        Some(json!({"handle": "bob", "kind": "member", "admin": true, "expires_at": now + 1})),
    )
    .await;
    assert_eq!(s, 201);
    let release = hold_db(&o);
    let url = o.url.clone();
    let tok = o.admin.token.clone();
    let id = o.admin.id.clone();
    let waiting = tokio::spawn(async move {
        let r = reqwest::Client::new()
            .delete(format!("{url}/v1/tokens/{id}"))
            .bearer_auth(tok)
            .send()
            .await
            .unwrap();
        let s = r.status().as_u16();
        (s, r.json::<serde_json::Value>().await.unwrap())
    });
    // The request is queued behind the held transaction while bob expires.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    o.clock.advance(2);
    drop(release);
    let (s, v) = waiting.await.unwrap();
    assert_eq!(
        (s, v["error"]["code"].as_str()),
        (409, Some("last_admin")),
        "bob had expired by the time the revoke ran: {v}"
    );
}
