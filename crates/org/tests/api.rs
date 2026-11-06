//! The HTTP API against an in-process `TestOrg` on loopback.
use dat_org::testing::TestOrg;
use dat_org::wire::{Kind, RelayQuotas, Whoami};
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
