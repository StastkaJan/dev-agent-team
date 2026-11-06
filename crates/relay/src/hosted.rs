//! The hosted relay's link to the org service: fetching the admission snapshot and keeping it
//! in `admission.json` (spec §7.4; plan decisions 12, 14-17, 20).
//!
//! The relay service key travels only in the `Authorization` header of requests to the
//! configured URL (https, or http on loopback), never through a proxy or a redirect, and is
//! never logged or written anywhere.
use crate::Tokens;
use anyhow::{bail, Context, Result};
use dat_org::wire::{Snapshot, UsageReport};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Every request to the org service ends within this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A snapshot body larger than this is a failed fetch.
const MAX_SNAPSHOT: usize = 64 << 20;
const ADMISSION_SUFFIX: &str = "/v1/relay/admission";

pub struct TokensConfig {
    /// `<org>/v1/relay/admission` (decision 14).
    pub admission_url: String,
    /// The relay service key (the file's content, trimmed).
    pub key: String,
    /// `<state dir>/admission.json`.
    pub state_file: PathBuf,
    /// 60 s (tests: 100 ms).
    pub every: Duration,
}

/// Never prints the key.
impl fmt::Debug for TokensConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokensConfig")
            .field("admission_url", &self.admission_url)
            .field("state_file", &self.state_file)
            .field("every", &self.every)
            .finish_non_exhaustive()
    }
}

impl TokensConfig {
    /// Decision 14: the URL ends with `/v1/relay/admission` and is `https://`, or `http://` on
    /// `127.0.0.1`, `[::1]` or `localhost`; no credentials, query or fragment. The key is set.
    pub fn check(&self) -> Result<()> {
        use reqwest::Url;
        let u = Url::parse(&self.admission_url).context("--admission-url: not a URL")?;
        // The parsed (normalised) host, so `127.0.0.1.evil` or `localhost.evil` never pass.
        let loopback = matches!(u.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        match u.scheme() {
            "https" => {}
            "http" if loopback => {}
            "http" => bail!("--admission-url: plain http only to 127.0.0.1, [::1] or localhost"),
            s => bail!("--admission-url: scheme {s} (https only)"),
        }
        if !u.username().is_empty() || u.password().is_some() {
            bail!("--admission-url: no credentials in the URL");
        }
        if u.query().is_some() || u.fragment().is_some() {
            bail!("--admission-url: no query or fragment");
        }
        if !u.path().ends_with(ADMISSION_SUFFIX) {
            bail!("--admission-url: must end with {ADMISSION_SUFFIX}");
        }
        if self.key.is_empty() {
            bail!("the relay key is empty");
        }
        Ok(())
    }

    /// The usage URL: the admission URL with its last path segment `usage`.
    pub fn usage_url(&self) -> String {
        match self.admission_url.rsplit_once('/') {
            Some((base, _)) => format!("{base}/usage"),
            None => self.admission_url.clone(),
        }
    }
}

/// admission.json (decision 12).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StateFile {
    pub relay_id: String,
    pub fetched_at: Option<i64>,
    pub snapshot: Option<Snapshot>,
    /// Today's counters (Task 5).
    #[serde(default)]
    pub usage: Option<UsageReport>,
    /// Task 5.
    #[serde(default)]
    pub unsent: Vec<UsageReport>,
}

/// Reads the file into `tokens` (a missing file is fine; a broken one is set aside).
pub fn load_state(tokens: &Tokens, path: &Path) -> Result<()> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let f: StateFile = match serde_json::from_slice(&bytes) {
        Ok(f) => f,
        Err(e) => {
            let aside = broken_name(path, tokens.now());
            std::fs::rename(path, &aside)
                .with_context(|| format!("set aside {}", path.display()))?;
            eprintln!(
                "admission: {} doesn't parse ({e}); moved to {}, starting without a snapshot",
                path.display(),
                aside.display()
            );
            return Ok(());
        }
    };
    if !f.relay_id.is_empty() && !tokens.restore_relay_id(&f.relay_id) {
        eprintln!("admission: the saved relay id is malformed; using a new one");
    }
    // A future fetch time is installed as it is: `admit` counts it as no fetch (decision 2).
    if let (Some(s), Some(at)) = (f.snapshot, f.fetched_at) {
        let dropped = tokens.install(s, at);
        let n = tokens.loaded().map_or(0, |(s, _)| s.tokens.len());
        eprintln!("admission: restored {n} tokens fetched at {at} ({dropped} dropped)");
    }
    Ok(())
}

fn broken_name(path: &Path, now: i64) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".broken-{now}"));
    path.with_file_name(name)
}

/// Writes it atomically, 0600 (its directory created 0700 when missing).
pub fn save_state(tokens: &Tokens, path: &Path) -> Result<()> {
    let _held = tokens.save_lock();
    let (snapshot, fetched_at) = tokens
        .loaded()
        .map_or((None, None), |(s, at)| (Some(s), Some(at)));
    let f = StateFile {
        relay_id: tokens.relay_id(),
        fetched_at,
        snapshot,
        usage: None,
        unsent: Vec::new(),
    };
    let body = serde_json::to_vec(&f)?;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // A leftover (or planted) tmp file is replaced, never followed or reused with its mode.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("remove {}", tmp.display()))
        }
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    file.write_all(&body)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", tmp.display()))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// The relay's HTTP client: no proxy, no redirects (decision 16), a 10 s limit per request.
fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .connect_timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// One `GET` of the snapshot; any answer but `200` with a snapshot is an error (decision 16).
async fn fetch(http: &reqwest::Client, cfg: &TokensConfig) -> Result<Snapshot> {
    let mut r = http
        .get(&cfg.admission_url)
        .bearer_auth(&cfg.key)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.without_url()))?;
    let status = r.status();
    if status != reqwest::StatusCode::OK {
        bail!("HTTP {status}");
    }
    let mut body = Vec::new();
    while let Some(chunk) = r
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("{}", e.without_url()))?
    {
        if body.len() + chunk.len() > MAX_SNAPSHOT {
            bail!("snapshot over {MAX_SNAPSHOT} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).context("not a snapshot")
}

/// Writes the state file off the async threads; failures are logged when they change.
async fn save(tokens: &Tokens, path: &Path, last: &mut Option<String>) {
    let (t, p) = (tokens.clone(), path.to_path_buf());
    let r = tokio::task::spawn_blocking(move || save_state(&t, &p))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let now = r.err().map(|e| format!("{e:#}"));
    if now != *last {
        match &now {
            Some(e) => eprintln!("admission: save failed: {e}"),
            None if last.is_some() => eprintln!("admission: saved again"),
            None => {}
        }
        *last = now;
    }
}

/// Fetch → install → save, every `every`, whatever the reporting does (decision 17).
async fn fetch_loop(tokens: &Tokens, cfg: &TokensConfig, http: &reqwest::Client) {
    let mut tick = tokio::time::interval(cfg.every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // One line per state change (decision 15).
    let mut last: Option<String> = None;
    let mut last_save: Option<String> = None;
    loop {
        tick.tick().await;
        let state = match fetch(http, cfg).await {
            Ok(s) => {
                let dropped = tokens.install(s, tokens.now());
                save(tokens, &cfg.state_file, &mut last_save).await;
                let n = tokens.loaded().map_or(0, |(s, _)| s.tokens.len());
                if dropped > 0 {
                    format!("admission: fetched {n} tokens ({dropped} dropped)")
                } else {
                    format!("admission: fetched {n} tokens")
                }
            }
            Err(e) => format!("admission: fetch failed: {e:#}"),
        };
        if last.as_deref() != Some(state.as_str()) {
            eprintln!("{state}");
            last = Some(state);
        }
    }
}

/// Posting usage (Task 5); for now it only waits.
async fn report_loop(_tokens: &Tokens, _cfg: &TokensConfig, _http: &reqwest::Client) {
    std::future::pending::<()>().await
}

/// Runs two independent loops forever (decision 17): fetch → install → save every `every`; and
/// (Task 5) post usage → save every `every`. Both are futures joined **inside** this future
/// (`tokio::join!`), never `tokio::spawn`ed, so dropping or aborting `run_tokens` stops both.
/// It never loads the file: the caller ran `load_state` once before (decision 12). It returns
/// at once, logging why, when `cfg.check()` fails: the key never goes to such a URL.
pub async fn run_tokens(tokens: Tokens, cfg: TokensConfig) {
    if let Err(e) = cfg.check() {
        eprintln!("admission: not fetching: {e:#}");
        return;
    }
    let http = match client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("admission: no HTTP client: {e:#}");
            return;
        }
    };
    tokio::join!(
        fetch_loop(&tokens, &cfg, &http),
        report_loop(&tokens, &cfg, &http)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_key() {
        let c = TokensConfig {
            admission_url: "https://org.example/v1/relay/admission".into(),
            key: "s3cr3t-key".into(),
            state_file: "/x".into(),
            every: Duration::from_secs(60),
        };
        let d = format!("{c:?}");
        assert!(
            !d.contains("s3cr3t-key") && d.contains("org.example"),
            "{d}"
        );
    }

    #[test]
    fn save_replaces_a_planted_tmp_file_and_keeps_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("admission.json");
        let target = d.path().join("elsewhere");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, d.path().join("admission.json.tmp")).unwrap();
        let t = Tokens::new(crate::system_clock());
        save_state(&t, &p).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // An existing file with a wider mode is replaced by a 0600 one.
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_state(&t, &p).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
