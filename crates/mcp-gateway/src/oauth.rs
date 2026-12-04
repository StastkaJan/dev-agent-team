//! OAuth upstreams (spec §8): the gateway is the only OAuth client and the only writer of
//! oauth/<server>.json. Login is `start` (discovery, registration, authorize URL) then `finish`
//! (origin check, code exchange, atomic write, reload); rmcp refreshes through [`FileStore`].

use crate::{state::State, upstream::TokenSource};
use axum::{extract::{Path, State as S}, http::StatusCode, Json};
use oauth2::TokenResponse;
use rmcp::transport::auth::{AuthClient, AuthError, AuthorizationManager, AuthorizationMetadata, CredentialRefreshGuard,
    CredentialStore, OAuthClientConfig, StoredCredentials};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, OnceLock};

/// The OAuth client as registered (rmcp's `OAuthClientConfig` is not serializable).
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct ClientFile {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub redirect_uri: String,
}

impl From<&OAuthClientConfig> for ClientFile {
    fn from(c: &OAuthClientConfig) -> Self {
        ClientFile { client_id: c.client_id.clone(), client_secret: c.client_secret.clone(), scopes: c.scopes.clone(),
            redirect_uri: c.redirect_uri.clone() }
    }
}

impl ClientFile {
    fn config(&self) -> OAuthClientConfig {
        let c = OAuthClientConfig::new(self.client_id.clone(), self.redirect_uri.clone()).with_scopes(self.scopes.clone());
        match &self.client_secret { Some(s) => c.with_client_secret(s.clone()), None => c }
    }
}

/// `oauth/<server>.json`. `resource` is the RFC 8707 resource indicator sent at login, so
/// refreshes send the same one.
#[derive(Serialize, Deserialize, Clone)]
pub struct OauthFile {
    pub metadata: AuthorizationMetadata,
    pub client: ClientFile,
    pub credentials: Option<StoredCredentials>,
    pub origins: Vec<String>,
    pub resource: String,
}

fn parse(bytes: &[u8]) -> Option<OauthFile> { serde_json::from_slice(bytes).ok() }

/// Temp file in the same directory, then rename; owner-only.
fn write_atomic(path: &FsPath, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("oauth");
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    // A stale temp file would keep its old mode: `mode()` applies only on creation.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// One lock per token file: refreshes (old and new upstream across a reload) and logins are
/// serialized on it.
fn file_lock(path: &FsPath) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(Default::default).lock().unwrap().entry(path.to_path_buf()).or_default().clone()
}

/// rmcp credential store with write-through to oauth/<server>.json. `last` is this store's view
/// of the file (what it loaded or last wrote). A save is discarded when the file on disk is no
/// longer `last`: a login replaced it, and the login wins (spec §8). `login` stores skip that check.
#[derive(Clone)]
struct FileStore {
    path: PathBuf,
    base: OauthFile,
    last: Arc<Mutex<Vec<u8>>>,
    rejected: Arc<AtomicBool>,
    login: bool,
}

impl FileStore {
    fn current(&self) -> Option<OauthFile> { parse(&self.last.lock().unwrap()) }
}

#[async_trait::async_trait]
impl CredentialStore for FileStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.current().and_then(|f| f.credentials))
    }

    async fn save(&self, c: StoredCredentials) -> Result<(), AuthError> {
        let err = |e: String| AuthError::CredentialStoreError(e);
        let mut f = self.base.clone();
        f.credentials = Some(c);
        let bytes = serde_json::to_vec_pretty(&f).map_err(|e| err(e.to_string()))?;
        let mut last = self.last.lock().unwrap();
        if !self.login && std::fs::read(&self.path).ok().as_deref() != Some(last.as_slice()) {
            return Err(err("oauth file replaced by a new login; refresh result discarded".into()));
        }
        write_atomic(&self.path, &bytes).map_err(|e| err(format!("{}: {e}", self.path.display())))?;
        *last = bytes;
        self.rejected.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.rejected.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn on_refresh_token_rejected(&self, _: &StoredCredentials) -> Result<(), AuthError> {
        self.rejected.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        Ok(Some(CredentialRefreshGuard::new(file_lock(&self.path).lock_owned().await)))
    }
}

pub struct OauthServer {
    /// File bytes as read at reload; `None` when there is no (valid) file.
    loaded: Option<Vec<u8>>,
    store: Option<FileStore>,
}

impl OauthServer {
    /// No login, a rejected login, or an expired access token with no refresh token.
    pub fn needs_login(&self) -> bool {
        let Some(s) = &self.store else { return true };
        if s.rejected.load(Ordering::SeqCst) { return true }
        let Some(c) = s.current().and_then(|f| f.credentials) else { return true };
        let Some(t) = &c.token_response else { return true };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let expired = matches!((t.expires_in(), c.token_received_at), (Some(e), Some(at)) if at + e.as_secs() <= now);
        t.refresh_token().is_none() && expired
    }

    /// Classify an upstream failure (spec §8 "invalid_grant or similar"). rmcp calls the store's
    /// rejection hook only for `invalid_grant`; a rejected client, or a 401 while there is no
    /// refresh token to recover with, also needs a new login.
    pub fn observe(&self, err: &str) {
        let Some(s) = &self.store else { return };
        let no_refresh = s.current().and_then(|f| f.credentials).and_then(|c| c.token_response)
            .is_none_or(|t| t.refresh_token().is_none());
        let client_rejected = ["invalid_client", "unauthorized_client"].iter().any(|k| err.contains(k));
        let auth_required = ["Auth required", "authorization required", "AuthRequired"].iter().any(|k| err.contains(k));
        if client_rejected || (no_refresh && auth_required) { s.rejected.store(true, Ordering::SeqCst); }
    }

    /// Same login as `other` (read at a later reload): the file is unchanged since this server
    /// loaded or last refreshed it.
    pub fn same(&self, other: &OauthServer) -> bool {
        match (&self.store, &other.loaded) {
            (Some(s), Some(b)) => *s.last.lock().unwrap() == *b,
            (None, None) => true,
            _ => false,
        }
    }

    /// Current tokens and the DCR client secret, for the redactor.
    pub fn secret_values(&self) -> Vec<String> {
        let Some(f) = self.store.as_ref().and_then(FileStore::current) else { return vec![] };
        let mut v: Vec<String> = f.client.client_secret.into_iter().collect();
        if let Some(t) = f.credentials.and_then(|c| c.token_response) {
            v.push(t.access_token().secret().clone());
            if let Some(r) = t.refresh_token() { v.push(r.secret().clone()); }
        }
        v
    }

    /// An rmcp client over `http` (no redirects) using the pinned metadata: no discovery, so
    /// only the pinned origins are dialed besides the MCP URL.
    pub async fn auth_client(&self, http: reqwest::Client) -> Result<AuthClient<reqwest::Client>, String> {
        let store = self.store.clone().ok_or("not logged in")?;
        let f = store.current().ok_or("not logged in")?;
        let mut m = AuthorizationManager::new(f.resource.as_str()).await.map_err(|e| e.to_string())?;
        m.with_client(http.clone()).map_err(|e| e.to_string())?;
        m.set_metadata(f.metadata);
        m.configure_client(f.client.config()).map_err(|e| e.to_string())?;
        m.set_credential_store(store);
        Ok(AuthClient::new(http, m))
    }
}

/// Always `TokenSource::Oauth`; without a readable oauth/<server>.json the server needs login.
pub fn source(dir: &FsPath, server: &str, _cfg: &dat_core::mcp::OauthCfg) -> anyhow::Result<TokenSource> {
    let path = dir.join(format!("{server}.json"));
    let loaded = std::fs::read(&path).ok();
    let store = loaded.as_ref().and_then(|b| parse(b)).map(|mut base| {
        base.credentials = None;
        FileStore { path: path.clone(), base, last: Arc::new(Mutex::new(loaded.clone().unwrap())), rejected: Default::default(), login: false }
    });
    Ok(TokenSource::Oauth(Arc::new(OauthServer { loaded: store.as_ref().and(loaded), store })))
}

struct Pending {
    manager: AuthorizationManager,
    metadata: AuthorizationMetadata,
    client: ClientFile,
    origins: Vec<String>,
    resource: String,
    state: String,
}

/// Logins in progress, keyed by token file path (one gateway state per oauth dir).
fn pending() -> &'static tokio::sync::Mutex<HashMap<PathBuf, Pending>> {
    static PENDING: OnceLock<tokio::sync::Mutex<HashMap<PathBuf, Pending>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

fn origin(u: &str) -> String {
    reqwest::Url::parse(u).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

type Reply = (StatusCode, Json<Value>);

fn fail(code: StatusCode, e: impl Into<String>) -> Reply { (code, Json(json!({"error": e.into()}))) }

#[derive(Deserialize)]
pub struct StartReq { redirect_uri: String }

pub async fn start(S(st): S<Arc<State>>, Path(server): Path<String>, Json(r): Json<StartReq>) -> Reply {
    let cfg = st.cfg.read().unwrap().clone();
    let (Some(sc), Some(up)) = (cfg.servers.get(&server), st.upstream(&server)) else {
        return fail(StatusCode::NOT_FOUND, "unknown server");
    };
    let dat_core::mcp::Auth::Oauth(o) = &sc.auth else { return fail(StatusCode::BAD_REQUEST, "not an oauth server") };
    let res: Result<(Pending, String), AuthError> = async {
        let mut m = AuthorizationManager::new(sc.url.as_str()).await?;
        m.with_client(up.http())?;
        let metadata = m.resolve_metadata().await?.metadata;
        m.set_metadata(metadata.clone());
        let scopes = if o.scopes.is_empty() { m.select_initial_scopes(&[]).await } else { o.scopes.clone() };
        let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
        let client = match &o.client_id {
            Some(id) => {
                let c = OAuthClientConfig::new(id.clone(), r.redirect_uri.clone()).with_scopes(o.scopes.clone());
                m.configure_client(c.clone())?;
                c
            }
            None => m.register_client("dat-mcp", &r.redirect_uri, &scopes).await?,
        };
        let url = m.get_authorization_url(&scopes).await?;
        let query: HashMap<String, String> = reqwest::Url::parse(&url)?.query_pairs().into_owned().collect();
        let mut origins: Vec<String> = [Some(&metadata.authorization_endpoint), Some(&metadata.token_endpoint),
            metadata.registration_endpoint.as_ref()].into_iter().flatten().map(|u| origin(u)).collect();
        origins.sort();
        origins.dedup();
        Ok((Pending { manager: m, metadata, client: ClientFile::from(&client), origins,
            resource: query.get("resource").cloned().unwrap_or_else(|| sc.url.clone()),
            state: query.get("state").cloned().unwrap_or_default() }, url))
    }.await;
    match res {
        Ok((p, url)) => {
            let reply = json!({"origins": p.origins, "authorize_url": url});
            pending().lock().await.insert(st.oauth_dir.join(format!("{server}.json")), p);
            (StatusCode::OK, Json(reply))
        }
        Err(e) => fail(StatusCode::BAD_GATEWAY, st.redactor().apply(&e.to_string())),
    }
}

#[derive(Deserialize)]
pub struct FinishReq { code: String, state: String, #[serde(default)] iss: Option<String>, accepted_origins: Vec<String> }

pub async fn finish(S(st): S<Arc<State>>, Path(server): Path<String>, Json(r): Json<FinishReq>) -> Reply {
    let path = st.oauth_dir.join(format!("{server}.json"));
    let mut all = pending().lock().await;
    let Some(p) = all.get(&path) else { return fail(StatusCode::BAD_REQUEST, "no login in progress") };
    let mut accepted = r.accepted_origins.clone();
    accepted.sort();
    accepted.dedup();
    if accepted != p.origins { return fail(StatusCode::BAD_REQUEST, "origins not confirmed") }
    if r.state != p.state { return fail(StatusCode::BAD_REQUEST, "state does not match the login in progress") }
    let mut p = all.remove(&path).expect("checked above");
    drop(all);
    let base = OauthFile { metadata: p.metadata, client: p.client, credentials: None, origins: p.origins, resource: p.resource };
    p.manager.set_credential_store(FileStore { path: path.clone(), base, last: Default::default(), rejected: Default::default(), login: true });
    // Held across the exchange: a refresh in flight finishes first, then this login overwrites it.
    let lock = file_lock(&path);
    let _guard = lock.lock().await;
    if let Err(e) = p.manager.exchange_code_for_token_with_issuer(&r.code, &r.state, r.iss.as_deref()).await {
        return fail(StatusCode::BAD_GATEWAY, st.redactor().apply(&e.to_string()));
    }
    drop(_guard);
    match st.reload() {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => fail(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")),
    }
}
