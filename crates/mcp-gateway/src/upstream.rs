//! One rmcp client per upstream server (spec §4.1, §6).

use dat_core::mcp::ServerCfg;
use rmcp::{model::{CallToolRequestParams, Tool}, service::RunningService, transport::{
    streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport}, RoleClient, ServiceExt};
use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

pub enum TokenSource { None, Static(String), Oauth(Arc<crate::oauth::OauthServer>) }

#[derive(Clone, Debug, PartialEq)]
pub enum Health { Ok, Down(String), NeedsLogin }

impl Health {
    pub fn label(&self) -> String {
        match self { Health::Ok => "ok".into(), Health::Down(r) => format!("down: {r}"), Health::NeedsLogin => "needs_login".into() }
    }
}

impl serde::Serialize for Health {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.serialize_str(&self.label()) }
}

type Client = RunningService<RoleClient, ()>;

pub struct Upstream {
    pub name: String,
    pub cfg: ServerCfg,
    source: TokenSource,
    http: reqwest::Client,
    client: AsyncMutex<Option<Arc<Client>>>,
    tools: Mutex<Option<Vec<Tool>>>,
    sem: Semaphore,
    health: Mutex<Health>,
}

impl Upstream {
    pub fn new(name: &str, cfg: ServerCfg, source: TokenSource, etc: &std::path::Path) -> Self {
        let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = cfg.ca_file.as_ref().and_then(|f| std::fs::read(etc.join(f)).ok()) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&ca) { b = b.add_root_certificate(cert); }
        }
        let health = match &source {
            TokenSource::Oauth(o) if o.needs_login() => Health::NeedsLogin,
            _ => Health::Down("not connected yet".into()),
        };
        Upstream { name: name.into(), cfg, source, http: b.build().expect("http client"), client: AsyncMutex::new(None),
            tools: Mutex::new(None), sem: Semaphore::new(4), health: Mutex::new(health) }
    }

    /// The upstream's HTTP client (no redirects, configured CA); OAuth login uses it too.
    pub fn http(&self) -> reqwest::Client { self.http.clone() }

    pub fn same(&self, cfg: &ServerCfg, source: &TokenSource) -> bool {
        self.cfg == *cfg && match (&self.source, source) {
            (TokenSource::None, TokenSource::None) => true,
            (TokenSource::Static(a), TokenSource::Static(b)) => a == b,
            (TokenSource::Oauth(a), TokenSource::Oauth(b)) => a.same(b),
            _ => false,
        }
    }

    pub fn secret_values(&self) -> Vec<String> {
        match &self.source {
            TokenSource::Static(t) => vec![t.clone()],
            TokenSource::Oauth(o) => o.secret_values(),
            TokenSource::None => vec![],
        }
    }

    pub fn health(&self) -> Health { self.health.lock().unwrap().clone() }

    fn set_health(&self, h: Health) { *self.health.lock().unwrap() = h; }

    fn timeout(&self) -> Duration { Duration::from_secs(self.cfg.timeout_secs) }

    async fn connect(&self) -> Result<Arc<Client>, String> {
        let mut slot = self.client.lock().await;
        // Until a new login replaces this upstream, contact neither the server nor its token endpoint.
        if matches!(&self.source, TokenSource::Oauth(o) if o.needs_login()) {
            *slot = None;
            return Err("authorization needed: run dat mcp login".into());
        }
        if let Some(c) = slot.as_ref().filter(|c| !c.is_closed()) { return Ok(c.clone()); }
        let mut conf = StreamableHttpClientTransportConfig::with_uri(self.cfg.url.as_str());
        conf.custom_headers = self.cfg.headers.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.parse().ok()?))).collect();
        let connecting = async {
            match &self.source {
                TokenSource::Oauth(o) => {
                    let t = StreamableHttpClientTransport::with_client(o.auth_client(self.http.clone()).await?, conf);
                    ().serve(t).await.map_err(|e| e.to_string())
                }
                other => {
                    // rmcp adds the "Bearer " prefix itself.
                    if let TokenSource::Static(tok) = other { conf = conf.auth_header(tok.clone()); }
                    ().serve(StreamableHttpClientTransport::with_client(self.http.clone(), conf)).await.map_err(|e| e.to_string())
                }
            }
        };
        let client = tokio::time::timeout(self.timeout(), connecting).await.map_err(|_| "timeout".to_string())??;
        let client = Arc::new(client);
        *self.tools.lock().unwrap() = None; // new session: list again
        *slot = Some(client.clone());
        Ok(client)
    }

    fn fail(&self, e: String) -> String {
        if let TokenSource::Oauth(o) = &self.source { o.observe(&e); }
        let needs_login = matches!(&self.source, TokenSource::Oauth(o) if o.needs_login());
        self.set_health(if needs_login { Health::NeedsLogin } else { Health::Down(e.clone()) });
        e
    }

    pub async fn tools(&self) -> Result<Vec<Tool>, String> {
        if let Some(t) = self.tools.lock().unwrap().clone() { return Ok(t); }
        let c = self.connect().await.map_err(|e| self.fail(e))?;
        let t = tokio::time::timeout(self.timeout(), c.list_all_tools()).await
            .map_err(|_| self.fail("timeout".into()))?.map_err(|e| self.fail(e.to_string()))?;
        self.set_health(Health::Ok);
        *self.tools.lock().unwrap() = Some(t.clone());
        Ok(t)
    }

    pub async fn call(&self, name: &str, args: Map<String, Value>) -> Result<Value, String> {
        let _permit = self.sem.acquire().await.map_err(|e| e.to_string())?;
        let c = self.connect().await.map_err(|e| self.fail(e))?;
        let params = CallToolRequestParams::new(name.to_string()).with_arguments(args);
        let r = tokio::time::timeout(self.timeout(), c.call_tool(params)).await
            .map_err(|_| self.fail("timeout".into()))?.map_err(|e| self.fail(e.to_string()))?;
        self.set_health(Health::Ok);
        serde_json::to_value(r).map_err(|e| e.to_string())
    }

    /// Background probe (spec §7): a fresh tools/list.
    pub async fn probe(&self) {
        *self.tools.lock().unwrap() = None;
        let _ = self.tools().await;
    }
}
