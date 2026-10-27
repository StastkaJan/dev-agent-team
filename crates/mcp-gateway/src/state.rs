//! Reloadable gateway state: config and secrets from /etc/dat-mcp (spec §4.2).

use crate::{audit::Audit, cap::Redactor, grants::{Counters, FileGrants, GrantStore}, upstream::{TokenSource, Upstream}};
use anyhow::{Context, Result};
use dat_core::mcp::{Auth, GatewayConfig};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub struct State {
    pub etc: PathBuf,
    pub oauth_dir: PathBuf,
    pub cfg: RwLock<Arc<GatewayConfig>>,
    pub secrets: RwLock<Arc<BTreeMap<String, String>>>,
    pub host_token: RwLock<String>,
    pub upstreams: RwLock<HashMap<String, Arc<Upstream>>>,
    pub grants: Arc<dyn GrantStore>,
    pub counters: Counters,
    pub audit: Audit,
}

impl State {
    pub fn load(etc: PathBuf, grants: PathBuf, oauth_dir: PathBuf, audit: PathBuf) -> Result<Arc<State>> {
        std::fs::create_dir_all(&audit).with_context(|| format!("create {}", audit.display()))?;
        let s = Arc::new(State {
            etc, oauth_dir, cfg: Default::default(), secrets: Default::default(), host_token: Default::default(),
            upstreams: Default::default(), grants: Arc::new(FileGrants::new(grants)), counters: Default::default(),
            audit: Audit::new(audit),
        });
        s.reload()?;
        Ok(s)
    }

    /// Re-read etc/; upstreams whose config or secret changed are replaced (in-flight calls keep
    /// the old one). A failed reload leaves the running state untouched.
    pub fn reload(&self) -> Result<()> {
        let read = |f: &str| std::fs::read(self.etc.join(f)).with_context(|| format!("etc/{f}"));
        let cfg: GatewayConfig = serde_json::from_slice(&read("gateway.json")?).context("etc/gateway.json")?;
        let secrets: BTreeMap<String, String> = serde_json::from_slice(&read("secrets.json")?).context("etc/secrets.json")?;
        let token = String::from_utf8(read("host.token")?).context("etc/host.token")?.trim().to_string();
        let old = self.upstreams.read().unwrap().clone();
        let mut ups = HashMap::new();
        for (name, sc) in &cfg.servers {
            let source = match &sc.auth {
                Auth::None => TokenSource::None,
                Auth::Bearer(k) => TokenSource::Static(secrets.get(k).cloned().with_context(|| format!("{name}: secret {k} missing"))?),
                Auth::Oauth(o) => crate::oauth::source(&self.oauth_dir, name, o)?,
            };
            let keep = old.get(name).filter(|u| u.same(sc, &source)).cloned();
            ups.insert(name.clone(), keep.unwrap_or_else(|| Arc::new(Upstream::new(name, sc.clone(), source, &self.etc))));
        }
        *self.upstreams.write().unwrap() = ups;
        *self.cfg.write().unwrap() = Arc::new(cfg);
        *self.secrets.write().unwrap() = Arc::new(secrets);
        *self.host_token.write().unwrap() = token;
        Ok(())
    }

    pub fn upstream(&self, name: &str) -> Option<Arc<Upstream>> {
        self.upstreams.read().unwrap().get(name).cloned()
    }

    pub fn redactor(&self) -> Redactor {
        let mut all: Vec<String> = self.secrets.read().unwrap().values().cloned().collect();
        all.push(self.host_token.read().unwrap().clone());
        for u in self.upstreams.read().unwrap().values() { all.extend(u.secret_values()); }
        Redactor::new(&all)
    }
}
