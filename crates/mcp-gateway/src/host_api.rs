//! Host listener :8781, published on 127.0.0.1 only; every route needs the host token (spec §4.2).

use crate::{agent_api::{exposed_schema, run_call}, state::State};
use axum::{extract::{Path, State as S}, http::{HeaderMap, StatusCode}, response::IntoResponse, routing::{get, post}, Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;

/// Equality that does not stop at the first differing byte (length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authed(state: &State, h: &HeaderMap) -> bool {
    let want = state.host_token.read().unwrap().clone();
    let got = h.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer "));
    !want.is_empty() && got.is_some_and(|g| ct_eq(g.as_bytes(), want.as_bytes()))
}

pub fn router(state: Arc<State>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/reload", post(reload))
        .route("/tools/{server}", get(tools))
        .route("/prefetch/{set}", post(prefetch))
        .route("/oauth/{server}/start", post(crate::oauth::start))
        .route("/oauth/{server}/finish", post(crate::oauth::finish))
        .layer(axum::middleware::from_fn_with_state(state.clone(),
            |S(st): S<Arc<State>>, req: axum::extract::Request, next: axum::middleware::Next| async move {
                if authed(&st, req.headers()) { next.run(req).await } else { StatusCode::UNAUTHORIZED.into_response() }
            }))
        .with_state(state)
}

async fn healthz(S(st): S<Arc<State>>) -> Json<Value> {
    let ups = st.upstreams.read().unwrap().clone();
    // Down reasons are raw upstream error text and end up in inbox items and status output.
    let r = st.redactor();
    Json(Value::Object(ups.iter().map(|(n, u)| (n.clone(), Value::String(r.apply(&u.health().label())))).collect()))
}

/// What the upstream offers, for choosing which tools to list in mcp.yaml. Not filtered by mcp.yaml.
async fn tools(S(st): S<Arc<State>>, Path(server): Path<String>) -> impl IntoResponse {
    let Some(up) = st.upstream(&server) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("unknown server {server}")})));
    };
    match up.tools().await {
        Ok(ts) => {
            let r = st.redactor();
            let list: Vec<Value> = ts.iter().map(|t| json!({"name": t.name,
                "description": r.apply(t.description.as_deref().unwrap_or_default()),
                "read_only_hint": t.annotations.as_ref().and_then(|a| a.read_only_hint)})).collect();
            (StatusCode::OK, Json(Value::Array(list)))
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error": st.redactor().apply(&e)}))),
    }
}

async fn reload(S(st): S<Arc<State>>) -> impl IntoResponse {
    match st.reload() {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("{e:#}")}))),
    }
}

#[derive(serde::Deserialize)]
struct PrefetchReq { job: String, role: String }

async fn prefetch(S(st): S<Arc<State>>, Path(set): Path<String>, Json(r): Json<PrefetchReq>) -> impl IntoResponse {
    let cfg = st.cfg.read().unwrap().clone();
    let Some(entries) = cfg.prefetch.get(&set) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error": format!("unknown prefetch set {set}")})));
    };
    let g = dat_core::mcp::Grant { job: r.job, role: format!("prefetch:{set}:{}", r.role), tools: Default::default(), max_calls: 0, expires: 0 };
    let mut out = serde_json::Map::new();
    for e in entries {
        // Same exposure rule as agent calls (spec §6.3); prefetch skips only the agent limits.
        let res = match exposed_schema(&st, &e.server, &e.tool).await {
            Err(e) => e.result(),
            Ok(_) => run_call(&st, &e.server, &e.tool, e.args.clone(), None, Some(&g)).await,
        };
        let v = serde_json::to_value(&res).unwrap_or_default();
        let text = v["content"][0]["text"].as_str().unwrap_or_default().to_string();
        out.insert(e.name.clone(), if v["isError"] == true { json!({"ok": false, "error": text}) } else { json!({"ok": true, "data": text}) });
    }
    (StatusCode::OK, Json(Value::Object(out)))
}
