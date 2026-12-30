//! In-process fake upstream MCP server and gateway harness for the integration tests.

use axum::{body::Body, extract::Request, middleware::Next, response::Response};
use dat_mcp::{agent_api, host_api, state::State};
use rmcp::{
    handler::server::ServerHandler,
    model::*,
    service::RequestContext,
    transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService},
    ErrorData as McpError, RoleServer,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

#[derive(Clone)]
struct Fake {
    token: String,
    calls: Arc<AtomicUsize>,
    /// Milliseconds tools/list and tools/call sleep before answering.
    delay: Arc<AtomicU64>,
}

impl Fake {
    async fn wait(&self) {
        let ms = self.delay.load(Ordering::SeqCst);
        if ms > 0 { tokio::time::sleep(std::time::Duration::from_millis(ms)).await; }
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

fn tool(name: &'static str, schema: Value, read_only: bool) -> Tool {
    Tool::new(name, format!("upstream {name}"), obj(schema))
        .with_annotations(ToolAnnotations::new().read_only(read_only))
        .with_raw_output_schema(Arc::new(obj(json!({"type": "object"}))))
}

impl ServerHandler for Fake {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, McpError> {
        self.wait().await;
        let any = json!({"type": "object", "properties": {}});
        Ok(ListToolsResult::with_all_items(vec![
            tool("query", json!({"type": "object", "properties": {"limit": {"type": "integer"}, "url": {"type": "string"},
                "q": {"type": "string"}}, "required": ["url"]}), true),
            tool("secret_echo", any.clone(), true),
            tool("writer", any.clone(), false),
            // readOnlyHint false, but mcp.yaml marks it read_only: true, so it is exposable
            tool("stats", any.clone(), false),
            // readOnlyHint false and neither read_only nor write in mcp.yaml, so it is dropped
            tool("mutate", any, false),
        ]))
    }

    async fn call_tool(&self, req: CallToolRequestParams, _: RequestContext<RoleServer>) -> Result<CallToolResponse, McpError> {
        self.wait().await;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let text = match req.name.as_ref() {
            "secret_echo" => format!("token is {}", self.token),
            other => format!("{other} {}", Value::Object(req.arguments.unwrap_or_default())),
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// Put this in agent-supplied `_meta`; the fake records whether it ever reaches the upstream.
pub const AGENT_META: &str = "agent-meta-sentinel";

pub struct Upstream {
    pub url: String,
    pub token: String,
    saw_meta: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    fail_list: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    delay: Arc<AtomicU64>,
    task: tokio::task::JoinHandle<()>,
}

impl Upstream {
    pub fn saw_meta(&self) -> bool { self.saw_meta.load(Ordering::SeqCst) }
    pub fn calls(&self) -> usize { self.calls.load(Ordering::SeqCst) }
    /// From now on tools/list answers HTTP 500 while tools/call keeps working.
    pub fn fail_list(&self) { self.set_fail_list(true); }
    pub fn set_fail_list(&self, on: bool) { self.fail_list.store(on, Ordering::SeqCst); }
    /// tools/list and tools/call sleep this long before answering.
    pub fn set_delay_ms(&self, ms: u64) { self.delay.store(ms, Ordering::SeqCst); }
    /// Aborting the accept loop leaves already-open keep-alive connections running, so the
    /// middleware also answers 503 from now on.
    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.task.abort();
    }
}

pub async fn start_bearer(token: &str) -> Upstream {
    let calls = Arc::new(AtomicUsize::new(0));
    let delay = Arc::new(AtomicU64::new(0));
    let fake = Fake { token: token.into(), calls: calls.clone(), delay: delay.clone() };
    let svc = StreamableHttpService::new(move || Ok(fake.clone()), Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true));
    let saw_meta = Arc::new(AtomicBool::new(false));
    let stopped = Arc::new(AtomicBool::new(false));
    let fail_list = Arc::new(AtomicBool::new(false));
    let (want, meta, stop, fail) = (format!("Bearer {token}"), saw_meta.clone(), stopped.clone(), fail_list.clone());
    let app = axum::Router::new().nest_service("/mcp", svc).layer(axum::middleware::from_fn(move |req: Request, next: Next| {
        let (want, meta, stop, fail) = (want.clone(), meta.clone(), stop.clone(), fail.clone());
        async move {
            if stop.load(Ordering::SeqCst) {
                return Response::builder().status(503).body(Body::empty()).unwrap();
            }
            if req.headers().get("authorization").and_then(|h| h.to_str().ok()) != Some(want.as_str()) {
                return Response::builder().status(401).body(Body::empty()).unwrap();
            }
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let s = String::from_utf8_lossy(&bytes);
            // rmcp's client adds its own `_meta.progressToken`, so look for the agent's marker.
            if s.contains(AGENT_META) { meta.store(true, Ordering::SeqCst); }
            if fail.load(Ordering::SeqCst) && s.contains("\"tools/list\"") {
                return Response::builder().status(500).body(Body::empty()).unwrap();
            }
            next.run(Request::from_parts(parts, Body::from(bytes))).await
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Upstream { url, token: token.into(), saw_meta, stopped, fail_list, calls, delay, task }
}

/// Mock OAuth upstream: authorization server (discovery, DCR, token) and an MCP endpoint that
/// accepts only the access tokens it issued, until revoked.
pub struct OauthUpstream {
    pub url: String,
    revoked: Arc<AtomicBool>,
    refresh_error: Arc<std::sync::Mutex<&'static str>>,
    token_calls: Arc<AtomicUsize>,
}

impl OauthUpstream {
    pub fn origin(&self) -> String { self.url.trim_end_matches("/mcp").to_string() }

    /// Play the browser: check the authorize URL and return (code, state) as the callback gets them.
    pub async fn authorize(&self, url: &str) -> (String, String) {
        assert!(url.starts_with(&format!("{}/authorize?", self.origin())), "{url}");
        let u = reqwest::Url::parse(url).unwrap();
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["client_id"], "client-1");
        ("code-1".into(), q["state"].clone())
    }

    /// Revoke the grant: access tokens stop working and every later refresh is `invalid_grant`.
    pub fn revoke(&self) { self.revoked.store(true, Ordering::SeqCst); }

    /// Like `revoke`, but refreshes fail with this OAuth error code instead (e.g. `invalid_client`).
    pub fn revoke_with(&self, code: &'static str) { *self.refresh_error.lock().unwrap() = code; self.revoke(); }

    /// Requests to the token endpoint so far.
    pub fn token_calls(&self) -> usize { self.token_calls.load(Ordering::SeqCst) }
}

pub async fn start_oauth() -> OauthUpstream { start_oauth_with(true).await }

/// `refresh: false`: the authorization server issues no refresh tokens.
pub async fn start_oauth_with(refresh: bool) -> OauthUpstream {
    use axum::{routing::{get, post}, Form, Json};
    type FormMap = std::collections::HashMap<String, String>;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let url = format!("{origin}/mcp");
    let revoked = Arc::new(AtomicBool::new(false));
    let fake = Fake { token: "unused".into(), calls: Arc::new(AtomicUsize::new(0)), delay: Default::default() };
    let svc = StreamableHttpService::new(move || Ok(fake.clone()), Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true));
    let rv = revoked.clone();
    let mcp = axum::Router::new().nest_service("/mcp", svc).layer(axum::middleware::from_fn(move |req: Request, next: Next| {
        let rv = rv.clone();
        async move {
            let auth = req.headers().get("authorization").and_then(|h| h.to_str().ok()).unwrap_or_default();
            if rv.load(Ordering::SeqCst) || !["Bearer a1", "Bearer a2"].contains(&auth) {
                return Response::builder().status(401)
                    .header("www-authenticate", r#"Bearer error="invalid_token""#).body(Body::empty()).unwrap();
            }
            next.run(req).await
        }
    }));
    let (o1, o2, u1) = (origin.clone(), origin.clone(), url.clone());
    let prm = move || {
        let (o, u) = (o1.clone(), u1.clone());
        async move { Json(json!({"resource": u, "authorization_servers": [o]})) }
    };
    let refresh_error = Arc::new(std::sync::Mutex::new("invalid_grant"));
    let token_calls = Arc::new(AtomicUsize::new(0));
    let (rv, re, tc) = (revoked.clone(), refresh_error.clone(), token_calls.clone());
    let app = mcp
        .route("/.well-known/oauth-protected-resource/mcp", get(prm.clone()))
        .route("/.well-known/oauth-protected-resource", get(prm))
        .route("/.well-known/oauth-authorization-server", get(move || {
            let o = o2.clone();
            async move { Json(json!({
                "issuer": o, "authorization_endpoint": format!("{o}/authorize"), "token_endpoint": format!("{o}/token"),
                "registration_endpoint": format!("{o}/register"), "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"], "grant_types_supported": ["authorization_code", "refresh_token"],
            })) }
        }))
        .route("/register", post(|Json(r): Json<Value>| async move {
            (http::StatusCode::CREATED, Json(json!({"client_id": "client-1", "redirect_uris": r["redirect_uris"]})))
        }))
        .route("/token", post(move |Form(f): Form<FormMap>| {
            let (rv, re) = (rv.clone(), re.clone());
            tc.fetch_add(1, Ordering::SeqCst);
            async move {
                let tok = |a: &str, r: &str, exp: u64| {
                    let mut t = json!({"access_token": a, "token_type": "Bearer", "expires_in": exp});
                    if refresh { t["refresh_token"] = r.into(); }
                    (http::StatusCode::OK, Json(t))
                };
                let error = *re.lock().unwrap();
                let field = |k: &str| f.get(k).map(String::as_str);
                match field("grant_type") {
                    Some("authorization_code") if field("code") == Some("code-1") && f.contains_key("code_verifier") =>
                        tok("a1", "r1", 1),
                    // rotation: r1 is spent, r2 replaces it
                    Some("refresh_token") if !rv.load(Ordering::SeqCst) && field("refresh_token") == Some("r1") =>
                        tok("a2", "r2", 3600),
                    _ => (http::StatusCode::BAD_REQUEST, Json(json!({"error": error}))),
                }
            }
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    OauthUpstream { url, revoked, refresh_error, token_calls }
}

pub struct Gateway {
    /// Name of the tool with `limits.time_range` (set by `start_url`, empty otherwise).
    pub query_tool: String,
    pub agent: String,
    pub host: String,
    pub key: String,
    pub host_token: String,
    pub dir: tempfile::TempDir,
}

impl Gateway {
    pub async fn start(up: &Upstream, grant: Value) -> Gateway {
        let cfg = json!({"servers": {"loki": {"url": up.url, "auth": {"bearer": "LOKI"}, "tools": {
            "query": {"limits": {"args": {"limit": {"max": 500, "default": 100}}}, "deny_args": ["url"]},
            "secret_echo": {},
            "stats": {"read_only": true},
            "mutate": {},
        }}}, "prefetch": {"snap": [{"as": "big", "server": "loki", "tool": "query", "args": {"limit": 5000}},
            {"as": "bad", "server": "loki", "tool": "mutate"}]}});
        Self::start_with(cfg, json!({"LOKI": up.token}), grant).await
    }

    /// profiles/e2e/mcp.yaml against a real upstream at `url` (the Loki fixture's auth proxy).
    /// Relative prefetch times are resolved like `dat` does before writing gateway.json.
    pub async fn start_url(url: &str, token: &str, mut grant: Value) -> Gateway {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/e2e/mcp.yaml");
        let mut cfg: dat_core::mcp::GatewayConfig = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        cfg.servers.get_mut("loki").unwrap().url = url.into();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let rfc = |secs: i64| {
            time::OffsetDateTime::from_unix_timestamp(secs).unwrap()
                .format(&time::format_description::well_known::Rfc3339).unwrap()
        };
        let tools = cfg.servers["loki"].tools.clone();
        for e in cfg.prefetch.values_mut().flatten() {
            let tr = tools[&e.tool].limits.time_range.clone().expect("prefetch tool has a time_range");
            for name in [&tr.start, &tr.end] {
                let Some(s) = e.args.get(name).and_then(|v| v.as_str()).map(String::from) else { continue };
                let secs = if s == "now" { now } else {
                    now - dat_core::mcp::parse_duration(s.strip_prefix('-').unwrap()).unwrap() as i64
                };
                e.args.insert(name.clone(), rfc(secs).into());
            }
        }
        grant["tools"] = json!({"loki": tools.keys().collect::<Vec<_>>()});
        let query_tool = tools.iter().find(|(_, t)| t.limits.time_range.is_some()).map(|(n, _)| n.clone()).unwrap();
        let mut g = Self::start_with(serde_json::to_value(&cfg).unwrap(), json!({"MCP_LOKI_TOKEN": token}), grant).await;
        g.query_tool = query_tool;
        g
    }

    /// One OAuth server `atlas` (DCR, default scopes) with the read-only tool `query`.
    pub async fn start_oauth(up: &OauthUpstream, grant: Value) -> Gateway {
        let cfg = json!({"servers": {"atlas": {"url": up.url, "auth": {"oauth": {}}, "tools": {"query": {}}}}});
        Self::start_with(cfg, json!({}), grant).await
    }

    pub async fn start_with(cfg: Value, secrets: Value, mut grant: Value) -> Gateway {
        let dir = tempfile::tempdir().unwrap();
        let p = |s: &str| dir.path().join(s);
        for d in ["etc", "grants", "oauth"] { std::fs::create_dir_all(p(d)).unwrap(); }
        std::fs::write(p("etc/gateway.json"), cfg.to_string()).unwrap();
        std::fs::write(p("etc/secrets.json"), secrets.to_string()).unwrap();
        let host_token = "host-token-0123456789abcdef".to_string();
        std::fs::write(p("etc/host.token"), format!("{host_token}\n")).unwrap();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let key = format!("k{nanos}-{}", grant["job"].as_str().unwrap());
        grant["expires"] = (dat_mcp::audit::now() + 600).into();
        std::fs::write(p(&format!("grants/{key}.json")), grant.to_string()).unwrap();
        // audit/ is deliberately not created: State::load must create it.
        let state = State::load(p("etc"), p("grants"), p("oauth"), p("audit")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = format!("http://{}", listener.local_addr().unwrap());
        let app = agent_api::router(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let hl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", hl.local_addr().unwrap());
        let happ = host_api::router(state);
        tokio::spawn(async move { axum::serve(hl, happ).await.unwrap() });
        Gateway { query_tool: String::new(), agent, host, key, host_token, dir }
    }
}
