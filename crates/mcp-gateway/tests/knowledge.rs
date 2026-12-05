//! The knowledge server behind the gateway (ADR 0008): the agent reaches it with its job key
//! only, the gateway holds the member token, and audit lines name the assets served.

use dat_knowledge::{code::CodeRepo, server::{Config, Member}};
use serde_json::{json, Value};
use std::path::Path;

#[allow(dead_code, reason = "shared harness; this test uses only Gateway::start_with")]
mod fake;

const MEMBER_TOKEN: &str = "member-token-0123456789";

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git").arg("-C").arg(dir)
        .args(["-c", "user.email=t@t", "-c", "user.name=t", "-c", "commit.gpgSign=false"]).args(args)
        .status().unwrap().success();
    assert!(ok, "git {args:?}");
}

fn repo(dir: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    for (p, text) in files {
        std::fs::create_dir_all(dir.join(p).parent().unwrap()).unwrap();
        std::fs::write(dir.join(p), text).unwrap();
    }
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", "one"]);
}

async fn rpc(url: &str, key: &str, method: &str, params: Value) -> Value {
    reqwest::Client::new().post(url).bearer_auth(key).header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .send().await.unwrap().json().await.unwrap()
}

#[tokio::test]
async fn agent_reads_assets_and_only_its_code_through_the_gateway() {
    let t = tempfile::tempdir().unwrap();
    let (cat, api, secret) = (t.path().join("cat"), t.path().join("api"), t.path().join("secret"));
    repo(&cat, &[("repo-conventions/asset.yaml", "manifest: 1\nname: repo-conventions\nkind: skill\nversion: 1.2.0\nfiles: [SKILL.md]\n"),
        ("repo-conventions/SKILL.md", "Red first.\n")]);
    repo(&api, &[("src/pacing.rs", "fn pacing_test() {}\n")]);
    repo(&secret, &[("pacing.rs", "fn pacing_secret() {}\n")]);
    let code = |d: &Path| CodeRepo { git_dir: d.join(".git"), rev: "main".into() };
    let cfg = Config { catalogue: cat, repos: [("api".into(), code(&api)), ("secret".into(), code(&secret))].into(),
        members: vec![Member { name: "jan".into(), token: MEMBER_TOKEN.into(), repos: vec!["api".into()] }] };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(dat_knowledge::server::serve(cfg, listener));

    let gw = json!({"servers": {"knowledge": {"url": url, "auth": {"bearer": "KNOWLEDGE_TOKEN"},
        "tools": {"search_assets": {}, "get_asset": {}, "search_code": {}}}}});
    let g = fake::Gateway::start_with(gw, json!({"KNOWLEDGE_TOKEN": MEMBER_TOKEN}), json!({"job": "j1", "role": "implementer",
        "tools": {"knowledge": ["get_asset", "search_code"]}, "max_calls": 10})).await;
    let agent = format!("{}/knowledge", g.agent);
    rpc(&agent, &g.key, "initialize", json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}})).await;

    // read-only upstream tools are exposed, and only the granted ones
    let list = rpc(&agent, &g.key, "tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["get_asset", "search_code"]);

    let call = |name: &'static str, args: Value| rpc(&agent, &g.key, "tools/call", json!({"name": name, "arguments": args}));
    let v = call("get_asset", json!({"name": "repo-conventions"})).await;
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Red first.") && text.contains("1.2.0"), "{v}");
    let v = call("search_code", json!({"query": "pacing"})).await;
    let text = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("src/pacing.rs") && !text.contains("pacing_secret"), "{v}");
    let v = call("search_code", json!({"query": "pacing", "repos": ["secret"]})).await;
    assert_eq!(v["result"]["isError"], true, "{v}");

    let audit = std::fs::read_to_string(g.dir.path().join("audit/j1.jsonl")).unwrap();
    let lines: Vec<Value> = audit.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines[0]["tool"], "get_asset");
    assert_eq!(lines[0]["assets"], json!(["repo-conventions@1.2.0"]));
    assert!(lines[1].get("assets").is_none());
    assert!(!audit.contains(MEMBER_TOKEN));
}
