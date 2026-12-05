//! Agent listener :8080 — one stateless MCP endpoint per upstream server (spec §6).

use crate::{cap, limits, state::State, upstream::{Health, Upstream}};
use dat_core::mcp::{Grant, ToolCfg};
use rmcp::{handler::server::ServerHandler, model::*, service::RequestContext, ErrorData as McpError, RoleServer,
    transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService}};
use serde_json::{json, Map, Value};
use std::sync::Arc;

const NO_GRANT: &str = "dat-mcp: this job's MCP access has ended.";
const DENIED: &str = "dat-mcp: tool not available to this role.";

#[derive(Clone)]
pub struct Handler { pub state: Arc<State>, pub server: String }

fn bearer(ctx: &RequestContext<RoleServer>) -> Option<String> {
    let parts = ctx.extensions.get::<http::request::Parts>()?;
    parts.headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ").map(str::to_string)
}

fn err(text: impl Into<String>) -> CallToolResult { CallToolResult::error(vec![ContentBlock::text(text.into())]) }

/// A tool may be exposed only if the upstream says it is read-only, or the operator marked it
/// `read_only` or `write` in mcp.yaml (spec §6.3).
fn exposable(t: &Tool, tc: &ToolCfg) -> bool {
    t.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true) || tc.read_only || tc.write
}

/// Drop `deny_args` from the advertised input schema (properties and required).
fn strip_denied(t: &mut Tool, deny: &[String]) {
    if deny.is_empty() { return; }
    let schema = Arc::make_mut(&mut t.input_schema);
    if let Some(Value::Object(props)) = schema.get_mut("properties") {
        for d in deny { props.remove(d); }
    }
    if let Some(Value::Array(req)) = schema.get_mut("required") {
        req.retain(|r| !r.as_str().is_some_and(|r| deny.iter().any(|d| d == r)));
    }
}

impl Handler {
    fn grant(&self, ctx: &RequestContext<RoleServer>) -> Option<(String, Grant)> {
        let key = bearer(ctx)?;
        let g = self.state.grants.get(&key, crate::audit::now())?;
        Some((key, g))
    }

    fn tool_cfg(&self, tool: &str) -> Option<ToolCfg> {
        self.state.cfg.read().unwrap().servers.get(&self.server)?.tools.get(tool).cloned()
    }

    /// In mcp.yaml and in the grant.
    fn allowed(&self, g: &Grant, tool: &str) -> bool {
        self.tool_cfg(tool).is_some() && g.tools.get(&self.server).is_some_and(|t| t.iter().any(|x| x == tool))
    }

}

/// Upstream failure text (spec §7); the OAuth text when the server needs a login.
fn unavailable(state: &State, up: &Upstream, server: &str, reason: &str) -> CallToolResult {
    if up.health() == Health::NeedsLogin {
        return err(format!("dat-mcp: authorization for '{server}' expired; the operator has been notified."));
    }
    err(format!("dat-mcp: upstream '{server}' unavailable ({}). Retry at most once; otherwise report the monitoring gap in your output.",
        state.redactor().apply(reason)))
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn discover(&self, _: RequestContext<RoleServer>) -> Result<DiscoverResult, McpError> {
        Err(McpError::method_not_found::<DiscoverRequestMethod>())
    }

    async fn list_prompts(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListPromptsResult, McpError> {
        Err(McpError::method_not_found::<ListPromptsRequestMethod>())
    }

    async fn list_resources(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListResourcesResult, McpError> {
        Err(McpError::method_not_found::<ListResourcesRequestMethod>())
    }

    async fn list_resource_templates(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>)
        -> Result<ListResourceTemplatesResult, McpError> {
        Err(McpError::method_not_found::<ListResourceTemplatesRequestMethod>())
    }

    async fn complete(&self, _: CompleteRequestParams, _: RequestContext<RoleServer>) -> Result<CompleteResult, McpError> {
        Err(McpError::method_not_found::<CompleteRequestMethod>())
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, ctx: RequestContext<RoleServer>) -> Result<ListToolsResult, McpError> {
        let Some((_, g)) = self.grant(&ctx) else { return Ok(ListToolsResult::default()) };
        let Some(up) = self.state.upstream(&self.server) else { return Ok(ListToolsResult::default()) };
        let tools = up.tools().await.unwrap_or_default().into_iter()
            .filter(|t| self.allowed(&g, &t.name))
            .filter_map(|mut t| {
                let tc = self.tool_cfg(&t.name)?;
                if !exposable(&t, &tc) {
                    self.state.audit.write(Some(&g.job), json!({"job": g.job, "role": g.role, "via": "agent",
                        "server": self.server, "tool": t.name, "status": "tool_changed"}));
                    return None;
                }
                if let Some(d) = &tc.description { t.description = Some(d.clone().into()); }
                t.output_schema = None;
                strip_denied(&mut t, &tc.deny_args);
                Some(t)
            }).collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(&self, req: CallToolRequestParams, ctx: RequestContext<RoleServer>) -> Result<CallToolResponse, McpError> {
        let tool = req.name.to_string();
        let audit = |job: Option<&str>, status: &str, extra: Value| {
            let mut line = json!({"via": "agent", "server": self.server, "tool": tool, "status": status});
            if let (Some(o), Value::Object(e)) = (line.as_object_mut(), extra) { o.extend(e); }
            self.state.audit.write(job, line);
        };
        let Some((key, g)) = self.grant(&ctx) else {
            audit(None, "no_grant", json!({}));
            return Ok(err(NO_GRANT).into());
        };
        let base = json!({"job": g.job, "role": g.role});
        if !self.allowed(&g, &tool) {
            audit(Some(&g.job), "denied", base);
            return Ok(err(DENIED).into());
        }
        let Some(up) = self.state.upstream(&self.server) else {
            audit(Some(&g.job), "denied", base);
            return Ok(err(DENIED).into());
        };
        // One bound for the whole call (tool list + upstream call): the Claude CLI gives up
        // on a tool call after ~60 s, and the gateway must answer first (spec §7).
        let limit = std::time::Duration::from_secs(up.cfg.timeout_secs);
        let call = async {
            // Fail closed: without the upstream's current tool list, exposure can't be checked.
            let schema = match exposed_schema(&self.state, &self.server, &tool).await {
                Ok(s) => s,
                Err(e) => {
                    audit(Some(&g.job), e.status(), base.clone());
                    return e.result();
                }
            };
            if !self.state.counters.take(&key, g.max_calls) {
                audit(Some(&g.job), "budget", base.clone());
                return err(format!("dat-mcp: call budget for this job ({}) used up. Finish with what you have.", g.max_calls));
            }
            run_call(&self.state, &self.server, &tool, req.arguments.unwrap_or_default(), Some(schema), Some(&g)).await
        };
        match tokio::time::timeout(limit, call).await {
            Ok(r) => Ok(r.into()),
            Err(_) => {
                audit(Some(&g.job), "upstream_error", json!({"job": g.job, "role": g.role, "error": "timeout"}));
                Ok(unavailable(&self.state, &up, &self.server, "timeout").into())
            }
        }
    }
}

/// Why a tool can't be called right now.
pub enum NotExposed {
    /// Missing upstream, not in mcp.yaml, not listed upstream, or not exposable.
    Denied,
    /// The tool list could not be fetched (fail closed); carries the §7 text.
    Unavailable(CallToolResult),
}

impl NotExposed {
    pub fn status(&self) -> &'static str {
        match self { NotExposed::Denied => "denied", NotExposed::Unavailable(_) => "upstream_error" }
    }

    pub fn result(self) -> CallToolResult {
        match self { NotExposed::Denied => err(DENIED), NotExposed::Unavailable(r) => r }
    }
}

/// The tool's input schema if the upstream currently lists it and it is exposable (spec §6.3).
/// Used by agent calls and prefetch alike.
pub async fn exposed_schema(state: &State, server: &str, tool: &str) -> Result<Map<String, Value>, NotExposed> {
    let tc = state.cfg.read().unwrap().servers.get(server).and_then(|s| s.tools.get(tool).cloned());
    let (Some(tc), Some(up)) = (tc, state.upstream(server)) else { return Err(NotExposed::Denied) };
    match up.tools().await {
        Err(e) => Err(NotExposed::Unavailable(unavailable(state, &up, server, &e))),
        Ok(ts) => ts.into_iter().find(|t| t.name == tool).filter(|t| exposable(t, &tc))
            .map(|t| (*t.input_schema).clone()).ok_or(NotExposed::Denied),
    }
}

/// Shared by agent calls and prefetch: deny_args and limits (agent only), upstream call, cap
/// (which redacts), audit. Callers check exposure first ([`exposed_schema`]). Agent calls pass
/// the tool's input schema (`Some`) so the agent limits apply; prefetch passes `None`.
pub async fn run_call(state: &State, server: &str, tool: &str, args: Map<String, Value>,
                      agent_schema: Option<Map<String, Value>>, g: Option<&Grant>) -> CallToolResult {
    let agent = agent_schema.is_some();
    let job = g.map(|g| g.job.as_str());
    let cfg = state.cfg.read().unwrap().clone();
    let Some((sc, up)) = cfg.servers.get(server).zip(state.upstream(server)) else { return err(DENIED) };
    let Some(tc) = sc.tools.get(tool) else { return err(DENIED) };
    let started = std::time::Instant::now();
    let mut line = json!({"job": job, "role": g.map(|g| &g.role), "via": if agent { "agent" } else { "prefetch" },
        "server": server, "tool": tool});
    let (args, notes) = if let Some(schema) = agent_schema {
        if let Some(d) = tc.deny_args.iter().find(|d| args.contains_key(d.as_str())) {
            line["status"] = "rejected".into();
            state.audit.write(job, line);
            return err(format!("dat-mcp: argument '{d}' is not allowed."));
        }
        let now_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i128;
        match limits::apply(&tc.limits, &schema, args, now_ns) {
            Ok(a) => (a.args, a.notes),
            Err(e) => { line["status"] = "rejected".into(); state.audit.write(job, line); return err(e) }
        }
    } else { (args, vec![]) };
    line["args"] = Value::Object(args.clone());
    line["notes"] = json!(notes);
    let result = match up.call(tool, args).await {
        Ok(v) => v,
        Err(e) => {
            line["status"] = "upstream_error".into();
            line["ms"] = (started.elapsed().as_millis() as u64).into();
            state.audit.write(job, line);
            return unavailable(state, &up, server, &e);
        }
    };
    // The knowledge server names the assets a result served; the run's records need them.
    if let Some(a) = result.get("_meta").and_then(|m| m.get(dat_core::mcp::ASSETS_META)).filter(|a| a.is_array()) {
        line["assets"] = a.clone();
    }
    let (capped, info) = cap::cap(result, sc.max_result_bytes, &notes, &state.redactor());
    line["status"] = "ok".into();
    line["bytes"] = info.bytes.into();
    line["truncated"] = info.truncated.into();
    line["ms"] = (started.elapsed().as_millis() as u64).into();
    state.audit.write(job, line);
    serde_json::from_value(capped).unwrap_or_else(|_| err("dat-mcp: malformed upstream result."))
}

pub fn router(state: Arc<State>) -> axum::Router {
    let route = move |server: String| {
        let state = state.clone();
        StreamableHttpService::new(move || Ok(Handler { state: state.clone(), server: server.clone() }),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true)
                .with_allowed_hosts(["dat-mcp", "127.0.0.1", "localhost"])
                // A worker's forwarder lets requests through up to this (run host spec §6.2).
                .with_max_request_body_bytes(dat_core::mcp::FWD_BODY_MAX))
    };
    axum::Router::new().route("/{server}", axum::routing::any(
        move |axum::extract::Path(server): axum::extract::Path<String>, req: axum::extract::Request| {
            let svc = route(server);
            async move {
                if !req.headers().get("authorization").and_then(|h| h.to_str().ok())
                    .and_then(|h| h.strip_prefix("Bearer ")).is_some_and(dat_core::mcp::valid_key) {
                    return axum::response::IntoResponse::into_response(http::StatusCode::UNAUTHORIZED);
                }
                tower::ServiceExt::oneshot(svc, req).await.map(axum::response::IntoResponse::into_response)
                    .unwrap_or_else(|e| match e {})
            }
        }))
}
