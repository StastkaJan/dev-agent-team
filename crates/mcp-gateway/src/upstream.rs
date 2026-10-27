//! One rmcp client per upstream server (spec §4.1, §6).

use dat_core::mcp::ServerCfg;
use rmcp::{model::{CallToolRequestParams, Tool}, service::RunningService, transport::{
    streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport}, RoleClient, ServiceExt};
use serde_json::{Map, Value};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, Weak};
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

/// Delay before the probe a failed call schedules (spec §7: "probe after any failed call").
/// One pending re-probe per upstream at a time, so a burst of failures probes once.
pub const REPROBE_DELAY: Duration = Duration::from_secs(2);

pub struct Upstream {
    pub name: String,
    pub cfg: ServerCfg,
    source: TokenSource,
    http: reqwest::Client,
    client: AsyncMutex<Option<Arc<Client>>>,
    tools: Mutex<Option<Vec<Tool>>>,
    sem: Semaphore,
    health: Mutex<Health>,
    /// PEM bytes of the extra CA (`ca_file`), compared on reload.
    ca: Option<Vec<u8>>,
    me: Weak<Upstream>,
    reprobe_pending: AtomicBool,
    probing: AtomicBool,
}

impl Upstream {
    /// `ca`: the PEM bundle named by `ca_file`, already read by the caller. An unparsable
    /// bundle is an error, never silently ignored.
    pub fn new(name: &str, cfg: ServerCfg, source: TokenSource, ca: Option<Vec<u8>>) -> Result<Arc<Self>, String> {
        let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(pem) = &ca {
            let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|e| format!("{name}: ca_file: {e}"))?;
            if certs.is_empty() { return Err(format!("{name}: ca_file: no PEM certificate found")); }
            for c in certs { b = b.add_root_certificate(c); }
        }
        let http = b.build().map_err(|e| format!("{name}: ca_file: {e}"))?;
        let health = match &source {
            TokenSource::Oauth(o) if o.needs_login() => Health::NeedsLogin,
            _ => Health::Down("not connected yet".into()),
        };
        Ok(Arc::new_cyclic(|me| Upstream { name: name.into(), cfg, source, http, client: AsyncMutex::new(None),
            tools: Mutex::new(None), sem: Semaphore::new(4), health: Mutex::new(health), ca, me: me.clone(),
            reprobe_pending: AtomicBool::new(false), probing: AtomicBool::new(false) }))
    }

    /// The upstream's HTTP client (no redirects, configured CA); OAuth login uses it too.
    pub fn http(&self) -> reqwest::Client { self.http.clone() }

    pub fn same(&self, cfg: &ServerCfg, source: &TokenSource, ca: &Option<Vec<u8>>) -> bool {
        self.cfg == *cfg && self.ca == *ca && match (&self.source, source) {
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
        if !needs_login { self.schedule_reprobe(); }
        e
    }

    /// After a failed call, probe again shortly so health recovers without waiting for the
    /// minute loop. Probes do not schedule themselves, and only one re-probe is pending.
    fn schedule_reprobe(&self) {
        if self.probing.load(Ordering::SeqCst) || self.reprobe_pending.swap(true, Ordering::SeqCst) { return; }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            self.reprobe_pending.store(false, Ordering::SeqCst);
            return;
        };
        let me = self.me.clone();
        rt.spawn(async move {
            tokio::time::sleep(REPROBE_DELAY).await;
            // A reload may have replaced (and dropped) this upstream meanwhile.
            let Some(u) = me.upgrade() else { return };
            u.reprobe_pending.store(false, Ordering::SeqCst);
            u.probe().await;
        });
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
        self.probing.store(true, Ordering::SeqCst);
        *self.tools.lock().unwrap() = None;
        let _ = self.tools().await;
        self.probing.store(false, Ordering::SeqCst);
    }

    /// Run [`Self::probe`] in the background (no-op outside a tokio runtime).
    pub fn spawn_probe(self: &Arc<Self>) {
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let u = self.clone();
            rt.spawn(async move { u.probe().await });
        }
    }
}
