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

pub fn source(_dir: &Path, name: &str, _cfg: &OauthCfg) -> anyhow::Result<TokenSource> {
    anyhow::bail!("{name}: OAuth arrives in Task 8")
}
