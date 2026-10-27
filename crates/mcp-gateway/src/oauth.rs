//! OAuth upstreams (spec §8). Stub until Task 8.

use crate::upstream::TokenSource;
use dat_core::mcp::OauthCfg;
use rmcp::transport::AuthClient;
use std::path::Path;

pub struct OauthServer;

impl OauthServer {
    pub fn needs_login(&self) -> bool { true }

    pub fn secret_values(&self) -> Vec<String> { vec![] }

    pub async fn auth_client(&self, _http: reqwest::Client) -> Result<AuthClient<reqwest::Client>, String> {
        Err("OAuth arrives in Task 8".into())
    }
}

type St = axum::extract::State<std::sync::Arc<crate::state::State>>;
type Stub = (http::StatusCode, axum::Json<serde_json::Value>);

fn not_yet() -> Stub {
    (http::StatusCode::NOT_IMPLEMENTED, axum::Json(serde_json::json!({"error": "OAuth arrives in Task 8"})))
}

pub async fn start(_: St, _: axum::extract::Path<String>, _: axum::Json<serde_json::Value>) -> Stub { not_yet() }

pub async fn finish(_: St, _: axum::extract::Path<String>, _: axum::Json<serde_json::Value>) -> Stub { not_yet() }

pub fn source(_dir: &Path, name: &str, _cfg: &OauthCfg) -> anyhow::Result<TokenSource> {
    anyhow::bail!("{name}: OAuth arrives in Task 8")
}
