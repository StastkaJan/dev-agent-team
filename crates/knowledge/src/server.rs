//! The knowledge MCP server (streamable HTTP, ADR 0008). Its only client is the MCP gateway,
//! which holds the member token; every result is filtered by the repos the server itself knows
//! that member may read, never by a list the caller sends (ADR 0014, threat model #9).

use crate::catalogue::{Catalogue, Kind};
use crate::code::{self, CodeRepo};
use rmcp::{handler::server::ServerHandler, model::*, service::RequestContext, ErrorData as McpError, RoleServer,
    transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService}};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// `_meta` key of a result naming the assets it served (`name@version`); the gateway copies it
/// into its audit line, and serve records it on the run.
pub const ASSETS_META: &str = "dat/assets";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    pub token: String,
    /// Repos this member may read on the VC host. For a member-run server: the profile's repos.
    pub repos: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub catalogue: PathBuf,
    #[serde(default)]
    pub repos: BTreeMap<String, CodeRepo>,
    pub members: Vec<Member>,
}

const DEFAULT_K: u64 = 20;
const MAX_K: u64 = 100;

#[derive(Clone)]
struct Handler { cfg: Arc<Config> }

fn obj(v: Value) -> Map<String, Value> {
    match v { Value::Object(m) => m, other => unreachable!("invariant: schema literal is an object, got {other}") }
}

fn tools() -> Vec<Tool> {
    let t = |name: &'static str, desc: &'static str, schema: Value| Tool::new(name, desc, obj(schema))
        .with_annotations(ToolAnnotations::new().read_only(true));
    vec![
        t("search_assets", "Find team skills, prompts and agent definitions in the catalogue. Returns names, versions, kinds, descriptions.",
            json!({"type": "object", "properties": {"query": {"type": "string"},
                "kind": {"type": "string", "enum": ["skill", "agent", "prompt", "workflow", "hook", "mcp"]}}, "required": ["query"]})),
        t("get_asset", "Text files of a skill, prompt or agent definition (latest, or the given version). Hooks and MCP configs are never served.",
            json!({"type": "object", "properties": {"name": {"type": "string"}, "version": {"type": "string"}}, "required": ["name"]})),
        t("search_code", "Lines containing `query` (case-insensitive) on the default branches of the repos you may read. Returns repo, path, line, text, SHA.",
            json!({"type": "object", "properties": {"query": {"type": "string"}, "repos": {"type": "array", "items": {"type": "string"}},
                "k": {"type": "integer", "minimum": 1, "maximum": MAX_K}}, "required": ["query"]})),
    ]
}

/// A tool's answer: text for the agent and the assets it served.
#[derive(Debug)]
pub struct Answer { pub text: String, pub assets: Vec<String> }

fn str_arg<'a>(args: &'a Map<String, Value>, k: &str) -> Option<&'a str> { args.get(k).and_then(Value::as_str) }

/// Runs one tool for `member`. Blocking (git); the handler calls it off the async runtime.
pub fn call(cfg: &Config, member: &Member, tool: &str, args: &Map<String, Value>) -> Result<Answer, String> {
    let cat = Catalogue::new(&cfg.catalogue);
    let text = |v: Value| serde_json::to_string_pretty(&v).map_err(|e| e.to_string());
    match tool {
        "search_assets" => {
            let query = str_arg(args, "query").ok_or("query is required")?;
            let kind: Option<Kind> = args.get("kind").map(|k| serde_json::from_value(k.clone()).map_err(|_| format!("unknown kind {k}"))).transpose()?;
            let found = cat.search(query, kind).map_err(|e| e.to_string())?;
            let list: Vec<Value> = found.iter().map(|m| json!({"name": m.name, "version": m.version, "kind": m.kind, "description": m.description})).collect();
            Ok(Answer { text: text(json!({"assets": list}))?, assets: vec![] })
        }
        "get_asset" => {
            let name = str_arg(args, "name").ok_or("name is required")?;
            let a = cat.get(name, str_arg(args, "version")).map_err(|e| e.to_string())?;
            let id = a.manifest.id();
            Ok(Answer { text: text(serde_json::to_value(&a).map_err(|e| e.to_string())?)?, assets: vec![id] })
        }
        "search_code" => {
            let query = str_arg(args, "query").ok_or("query is required")?;
            let want: Option<Vec<&str>> = args.get("repos").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect());
            let k = args.get("k").and_then(Value::as_u64).unwrap_or(DEFAULT_K).clamp(1, MAX_K) as usize;
            // Only repos this member may read; one asked for but not readable reads like an unknown one.
            let repos: Vec<(&str, &CodeRepo)> = cfg.repos.iter()
                .filter(|(n, _)| member.repos.iter().any(|m| m == *n))
                .filter(|(n, _)| want.as_ref().is_none_or(|w| w.contains(&n.as_str())))
                .map(|(n, r)| (n.as_str(), r)).collect();
            if let Some(w) = &want {
                if let Some(missing) = w.iter().find(|n| !repos.iter().any(|(r, _)| r == *n)) {
                    return Err(format!("repo {missing} is not indexed for you"));
                }
            }
            let hits = code::search(&repos, query, k).map_err(|e| e.to_string())?;
            Ok(Answer { text: text(json!({"hits": hits}))?, assets: vec![] })
        }
        other => Err(format!("unknown tool {other}")),
    }
}

impl Handler {
    fn member(&self, ctx: &RequestContext<RoleServer>) -> Option<Member> {
        let parts = ctx.extensions.get::<axum::http::request::Parts>()?;
        let tok = parts.headers.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ")?;
        self.cfg.members.iter().find(|m| !m.token.is_empty() && m.token == tok).cloned()
    }
}

impl ServerHandler for Handler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParams>, _: RequestContext<RoleServer>) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(&self, req: CallToolRequestParams, ctx: RequestContext<RoleServer>) -> Result<CallToolResponse, McpError> {
        let Some(member) = self.member(&ctx) else {
            return Ok(CallToolResult::error(vec![ContentBlock::text("knowledge: unknown member token")]).into());
        };
        let (cfg, tool, args) = (self.cfg.clone(), req.name.to_string(), req.arguments.unwrap_or_default());
        let answer = tokio::task::spawn_blocking(move || call(&cfg, &member, &tool, &args)).await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(match answer {
            Ok(a) => {
                let mut r = CallToolResult::success(vec![ContentBlock::text(a.text)]);
                if !a.assets.is_empty() {
                    r.meta = Some(MetaObject(obj(json!({ASSETS_META: a.assets}))));
                }
                r
            }
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("knowledge: {e}"))]),
        }.into())
    }
}

/// The MCP endpoint at `/mcp`. Host checks are off: the gateway may reach this server under any
/// name, and nothing is served without a member token.
pub fn router(cfg: Config) -> axum::Router {
    let cfg = Arc::new(cfg);
    let svc = StreamableHttpService::new(move || Ok(Handler { cfg: cfg.clone() }), Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false).with_json_response(true).disable_allowed_hosts());
    axum::Router::new().nest_service("/mcp", svc)
}

pub async fn serve(cfg: Config, listener: tokio::net::TcpListener) -> std::io::Result<()> {
    axum::serve(listener, router(cfg)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalogue::tests::{catalogue, sh};

    fn repo(name: &str, text: &str) -> (tempfile::TempDir, CodeRepo) {
        let t = tempfile::tempdir().unwrap();
        sh(t.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(t.path().join(format!("{name}.rs")), text).unwrap();
        sh(t.path(), &["add", "."]);
        sh(t.path(), &["commit", "-qm", "one"]);
        let r = CodeRepo { git_dir: t.path().join(".git"), rev: "main".into() };
        (t, r)
    }

    #[test]
    fn tools_answer_and_filter_by_member_access() {
        let cat = catalogue();
        let (_a, api) = repo("api", "const PACING = 1;\n");
        let (_b, secret) = repo("secret", "const PACING = 2;\n");
        let cfg = Config { catalogue: cat.path().into(), repos: [("api".into(), api), ("secret".into(), secret)].into(),
            members: vec![Member { name: "jan".into(), token: "t".into(), repos: vec!["api".into()] }] };
        let jan = &cfg.members[0];
        let args = |v: Value| obj(v);

        let a = call(&cfg, jan, "get_asset", &args(json!({"name": "repo-conventions"}))).unwrap();
        assert_eq!(a.assets, ["repo-conventions@1.1.0"]);
        assert!(a.text.contains("property tests"));
        let a = call(&cfg, jan, "search_assets", &args(json!({"query": "tests"}))).unwrap();
        assert!(a.text.contains("repo-conventions") && a.assets.is_empty());
        assert!(call(&cfg, jan, "get_asset", &args(json!({"name": "fmt-hook"}))).unwrap_err().contains("executable"));

        let a = call(&cfg, jan, "search_code", &args(json!({"query": "pacing"}))).unwrap();
        assert!(a.text.contains("api.rs") && !a.text.contains("secret"), "{}", a.text);
        let e = call(&cfg, jan, "search_code", &args(json!({"query": "pacing", "repos": ["secret"]}))).unwrap_err();
        assert_eq!(e, "repo secret is not indexed for you");
        assert!(call(&cfg, jan, "search_code", &args(json!({}))).is_err());
    }
}
