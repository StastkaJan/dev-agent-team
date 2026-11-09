//! The hosted relay's link to the org service: fetching the admission snapshot, posting usage,
//! and keeping both in `admission.json` (spec §7.4; plan decisions 11-17, 20).
//!
//! The relay service key travels only in the `Authorization` header of requests to the
//! configured URL (https, or http on loopback), never through a proxy or a redirect, and is
//! never logged or written anywhere.
use crate::usage::batches;
use crate::Tokens;
use anyhow::{bail, Context, Result};
use dat_org::wire::{Snapshot, UsageReport};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Every request to the org service ends within this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A snapshot body larger than this is a failed fetch.
const MAX_SNAPSHOT: usize = 64 << 20;
/// An `admission.json` larger than this is set aside unread: a snapshot plus the usage the
/// caps allow (33 days of at most `MAX_DAY_TOTAL` counters) is well below it.
const MAX_STATE_FILE: u64 = 256 << 20;
/// A usage post's answer is read up to this.
const MAX_ANSWER: usize = 4 << 10;
/// Counters per usage post (decision 13; the service takes up to 10 000 and 2 MiB).
const BATCH: usize = 1000;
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

/// admission.json (decision 12). `Debug` prints counts, never a token hash.
#[derive(Default, Serialize, Deserialize)]
pub struct StateFile {
    pub relay_id: String,
    pub fetched_at: Option<i64>,
    pub snapshot: Option<Snapshot>,
    /// Today's counters.
    #[serde(default)]
    pub usage: Option<UsageReport>,
    /// Finished days the service hasn't stored all of yet.
    #[serde(default)]
    pub unsent: Vec<UsageReport>,
    /// The latest days the service stored in full: a clock stepping back into one continues
    /// its counters from these (never below what the service holds).
    #[serde(default)]
    pub acked: Vec<UsageReport>,
}

impl fmt::Debug for StateFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateFile")
            .field("relay_id", &self.relay_id)
            .field("fetched_at", &self.fetched_at)
            .field("tokens", &self.snapshot.as_ref().map(|s| s.tokens.len()))
            .field(
                "usage",
                &self.usage.as_ref().map(|u| (&u.day, u.counters.len())),
            )
            .field("unsent", &self.unsent.len())
            .field("acked", &self.acked.len())
            .finish()
    }
}

/// Reads the file into `tokens` (a missing file is fine; a broken one is set aside).
pub fn load_state(tokens: &Tokens, path: &Path) -> Result<()> {
    load_state_max(tokens, path, MAX_STATE_FILE)
}

/// At most `max + 1` bytes of `path`, when it is a regular file (else, or past `max`, why not).
/// It is checked before it is opened, so a FIFO is never opened (that would block), and again
/// once open; the read itself is bounded, whatever the file does meanwhile.
fn read_bounded(path: &Path, max: u64) -> std::io::Result<std::result::Result<Vec<u8>, String>> {
    use std::io::Read;
    if !std::fs::metadata(path)?.is_file() {
        return Ok(Err("not a regular file".into()));
    }
    let file = std::fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(Err("not a regular file".into()));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Ok(Err(format!("over {max} bytes")));
    }
    Ok(Ok(bytes))
}

fn load_state_max(tokens: &Tokens, path: &Path, max: u64) -> Result<()> {
    let read = match read_bounded(path, max) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let parsed =
        read.and_then(|b| serde_json::from_slice::<StateFile>(&b).map_err(|e| e.to_string()));
    let f: StateFile = match parsed {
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
    // The day's counters and the unsent days go on under the saved relay id (decision 12).
    if !f.relay_id.is_empty() {
        if tokens.restore_usage(&f.relay_id, f.usage, f.unsent) {
            tokens.usage().restore_acked(f.acked);
        } else {
            eprintln!(
                "admission: the saved relay id is malformed; using a new one, without its usage"
            );
        }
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
    // Every save carries the usage too, whichever loop saves.
    let (relay_id, usage, unsent) = tokens.usage().to_state();
    let acked = tokens.usage().acked_state();
    let f = StateFile {
        relay_id,
        fetched_at,
        snapshot,
        usage,
        unsent,
        acked,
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

/// A request error with its source chain (`{:#}`), never its URL.
fn http_error(e: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(e.without_url())
}

/// A body of at most `max` bytes.
async fn body(mut r: reqwest::Response, max: usize, what: &str) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(http_error)? {
        if body.len() + chunk.len() > max {
            bail!("{what} over {max} bytes");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// One `GET` of the snapshot; any answer but `200` with a snapshot is an error (decision 16).
async fn fetch(http: &reqwest::Client, cfg: &TokensConfig) -> Result<Snapshot> {
    let r = http
        .get(&cfg.admission_url)
        .bearer_auth(&cfg.key)
        .send()
        .await
        .map_err(http_error)?;
    let status = r.status();
    if status != reqwest::StatusCode::OK {
        bail!("HTTP {status}");
    }
    serde_json::from_slice(&body(r, MAX_SNAPSHOT, "snapshot").await?).context("not a snapshot")
}

/// How the service answered one usage batch.
enum Posted {
    /// `200 {"stored": n}`.
    Stored,
    /// `400`: it can never be stored (decision 13), with the service's reason.
    Refused(String),
    /// `413`: the batch is too large for the service.
    TooLarge,
    /// Anything else (no answer, `401`, `5xx`, a redirect, a `200` that isn't one): retried
    /// next round.
    Failed(anyhow::Error),
}

#[derive(Deserialize)]
struct Stored {
    #[allow(dead_code)] // the count of known tokens' counters; any is fine
    stored: u64,
}

/// One `POST` of a usage batch.
async fn post(http: &reqwest::Client, url: &str, key: &str, r: &UsageReport) -> Posted {
    let answer = match http.post(url).bearer_auth(key).json(r).send().await {
        Ok(a) => a,
        Err(e) => return Posted::Failed(http_error(e)),
    };
    let status = answer.status();
    let text = body(answer, MAX_ANSWER, "answer").await;
    match status {
        reqwest::StatusCode::OK => {
            match text.and_then(|b| Ok(serde_json::from_slice::<Stored>(&b)?)) {
                Ok(_) => Posted::Stored,
                Err(e) => Posted::Failed(e.context("HTTP 200 without a count")),
            }
        }
        reqwest::StatusCode::BAD_REQUEST => {
            let why = text.map(|b| String::from_utf8_lossy(&b).trim().to_string());
            Posted::Refused(why.unwrap_or_default().chars().take(200).collect())
        }
        reqwest::StatusCode::PAYLOAD_TOO_LARGE => Posted::TooLarge,
        s => Posted::Failed(anyhow::anyhow!("HTTP {s}")),
    }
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

/// Fetch → install → save, every `every` and whenever an unknown token asks a refresh
/// (`Tokens::admit_fresh`), whatever the reporting does (decision 17).
async fn fetch_loop(tokens: &Tokens, cfg: &TokensConfig, http: &reqwest::Client) {
    let mut tick = tokio::time::interval(cfg.every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // One line per state change (decision 15).
    let mut last: Option<String> = None;
    let mut last_save: Option<String> = None;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = tokens.refresh_wanted() => {}
        }
        let covers = tokens.fetching();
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
        tokens.fetched(covers);
        if last.as_deref() != Some(state.as_str()) {
            eprintln!("{state}");
            last = Some(state);
        }
    }
}

/// The most rounds a day whose post failed waits before its next post.
const MAX_BACKOFF_ROUNDS: u64 = 16;

/// What the reporting rounds carry from one to the next.
struct Rounds {
    /// Counters per post (halved by a 413).
    batch: usize,
    /// This round's number, from 1.
    round: u64,
    /// Day -> (posts that failed in a row, the first round it is posted again).
    failing: HashMap<String, (u32, u64)>,
}

impl Rounds {
    fn new(batch: usize) -> Rounds {
        Rounds {
            batch,
            round: 0,
            failing: HashMap::new(),
        }
    }

    /// A post of `day` failed: it waits 1, 2, 4 … rounds, at most `MAX_BACKOFF_ROUNDS`.
    fn failed(&mut self, day: &str) {
        let round = self.round;
        let e = self.failing.entry(day.to_string()).or_insert((0, 0));
        let wait = 1u64 << e.0.min(6);
        e.0 += 1;
        e.1 = round + wait.min(MAX_BACKOFF_ROUNDS);
    }
}

/// One reporting round: every report of `usage.to_post(day)` (today first, and not when the
/// service stored it as it is) in batches of `rounds.batch` counters; a report is `sent` once
/// each of its batches was stored or refused (decision 13). A report whose post fails waits
/// (`Rounds::failed`) while the others go on; a 413 halves the batch and ends the round.
/// Returns the round's state line and the refusals (each "<day> batch <i>: <why>").
async fn report_round(
    tokens: &Tokens,
    url: &str,
    key: &str,
    http: &reqwest::Client,
    rounds: &mut Rounds,
) -> (String, Vec<String>) {
    rounds.round += 1;
    let usage = tokens.usage();
    let day = dat_org::day::utc_day(tokens.now());
    let mut refused = Vec::new();
    let mut failed: Option<String> = None;
    let reports = usage.to_post(&day);
    rounds
        .failing
        .retain(|d, _| reports.iter().any(|r| r.day == *d));
    'reports: for r in reports {
        if rounds
            .failing
            .get(&r.day)
            .is_some_and(|(_, next)| rounds.round < *next)
        {
            continue;
        }
        for (i, b) in batches(&r, rounds.batch).iter().enumerate() {
            match post(http, url, key, b).await {
                Posted::Stored => {}
                Posted::Refused(why) => refused.push(format!("{} batch {i}: {why}", r.day)),
                Posted::TooLarge => {
                    rounds.batch = (rounds.batch / 2).max(1);
                    let line = format!(
                        "admission: usage post too large (413), {} counters per post from now (a bug)",
                        rounds.batch
                    );
                    return (line, refused);
                }
                Posted::Failed(e) => {
                    rounds.failed(&r.day);
                    failed.get_or_insert(format!("admission: usage post failed: {e:#}"));
                    continue 'reports;
                }
            }
        }
        rounds.failing.remove(&r.day);
        usage.sent(&r);
    }
    let line = failed.unwrap_or_else(|| "admission: usage posted".into());
    (line, refused)
}

/// Post usage → save, every `every`, whatever the fetching does (decision 17).
async fn report_loop(tokens: &Tokens, cfg: &TokensConfig, http: &reqwest::Client) {
    let url = cfg.usage_url();
    let mut tick = tokio::time::interval(cfg.every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut rounds = Rounds::new(BATCH);
    // Each answer is logged when it changes (decisions 13, 15).
    let mut last: Option<String> = Some("admission: usage posted".into());
    let mut last_refused: Vec<String> = Vec::new();
    let mut last_save: Option<String> = None;
    let mut saved_rev: Option<u64> = None;
    loop {
        tick.tick().await;
        let (state, refused) = report_round(tokens, &url, &cfg.key, http, &mut rounds).await;
        for r in refused.iter().filter(|r| !last_refused.contains(r)) {
            eprintln!("admission: usage refused (400), dropped: {r}");
        }
        last_refused = refused;
        if last.as_deref() != Some(state.as_str()) {
            eprintln!("{state}");
            last = Some(state);
        }
        // Unchanged usage (nothing added, nothing acknowledged) isn't written again; a failed
        // save is retried.
        let rev = tokens.usage().rev();
        if saved_rev != Some(rev) || last_save.is_some() {
            save(tokens, &cfg.state_file, &mut last_save).await;
            if last_save.is_none() {
                saved_rev = Some(rev);
            }
        }
    }
}

/// Runs two independent loops forever (decision 17): fetch → install → save every `every`; and
/// post usage → save every `every`. Both are futures joined **inside** this future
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
    tokens.has_fetcher();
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

    /// A loopback HTTP server answering request `i` with `replies[i]` (then `200 {"stored":1}`),
    /// one request per connection. Returns its usage URL and how many requests it took.
    async fn canned(
        replies: Vec<&'static str>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        canned_with(move |i, _| replies.get(i).copied()).await
    }

    /// `canned`, answering request `i` with request text `req` with `f(i, req)` (None: `200
    /// {"stored":1}`).
    async fn canned_with(
        f: impl Fn(usize, &str) -> Option<&'static str> + Send + 'static,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/relay/usage", l.local_addr().unwrap());
        let n = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = n.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let i = seen.fetch_add(1, Ordering::SeqCst);
                // Read the head and the body, then answer and close.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let k = s.read(&mut chunk).await.unwrap_or(0);
                    if k == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..k]);
                    let text = String::from_utf8_lossy(&buf).to_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text
                            .lines()
                            .find_map(|h| h.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let (status, body) = match f(i, &String::from_utf8_lossy(&buf)) {
                    Some(s) => (s, "{}"),
                    None => ("200 OK", r#"{"stored":1}"#),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
            }
        });
        (url, n)
    }

    #[tokio::test]
    async fn a_413_halves_the_batch_and_the_day_waits_for_all_its_batches() {
        use dat_org::clock::TestClock;
        use std::sync::atomic::Ordering;
        let t = Tokens::new(TestClock::new(1_900_000_000).clock());
        let day = dat_org::day::utc_day(t.now());
        let yesterday = dat_org::day::utc_day(t.now() - 86_400);
        for p in ["AAAAAA", "BBBBBB"] {
            t.usage().add(&yesterday, "t1", p, 1, 0, 0);
        }
        let http = client().unwrap();
        // 413, then a failure: nothing of yesterday is acknowledged in either round.
        let (url, n) = canned(vec!["413 Payload Too Large", "503 Service Unavailable"]).await;
        let mut rounds = Rounds::new(2);
        let (line, _) = report_round(&t, &url, "k", &http, &mut rounds).await;
        assert!(line.contains("413"), "{line}");
        assert_eq!((rounds.batch, n.load(Ordering::SeqCst)), (1, 1));
        let (line, _) = report_round(&t, &url, "k", &http, &mut rounds).await;
        assert!(line.contains("503"), "{line}");
        assert_eq!(t.usage().reports(&day).len(), 1, "still unsent");
        // Then both batches of one counter are stored: the day is acknowledged.
        let (line, refused) = report_round(&t, &url, "k", &http, &mut rounds).await;
        assert_eq!(
            (line.as_str(), refused.len()),
            ("admission: usage posted", 0)
        );
        assert_eq!(n.load(Ordering::SeqCst), 4);
        assert!(t.usage().reports(&day).is_empty());
    }

    #[tokio::test]
    async fn the_org_service_413_halves_the_batch_until_the_day_is_stored() {
        // A batch over dat-org's 2 MiB body limit: 12 000 counters of about 190 bytes each (the
        // day's counters past 10 000 are one per token).
        let o = dat_org::testing::TestOrg::start().await;
        let m = o.mint_machine("desk", None);
        let t = Tokens::new(o.clock.clock());
        let day = dat_org::day::utc_day(t.now());
        let yesterday = dat_org::day::utc_day(t.now() - 86_400);
        let big = 1u64 << 52;
        for i in 0..12_000 {
            t.usage()
                .add(&yesterday, &format!("{i:0>64}"), "AAAAAA", big, big, big);
        }
        t.usage().add(&yesterday, &m.id, "AAAAAA", 5, 0, 1);
        let (url, key) = (format!("{}/v1/relay/usage", o.url), o.relay_key.clone());
        let http = client().unwrap();
        let mut rounds = Rounds::new(12_001);
        let (line, _) = report_round(&t, &url, &key, &http, &mut rounds).await;
        assert!(line.contains("413"), "{line}");
        assert_eq!(rounds.batch, 6_000);
        let (line, refused) = report_round(&t, &url, &key, &http, &mut rounds).await;
        assert_eq!(
            (line.as_str(), refused),
            ("admission: usage posted", vec![])
        );
        assert!(t.usage().reports(&day).is_empty(), "the day is stored");
    }

    #[tokio::test]
    async fn a_day_that_keeps_failing_backs_off_and_blocks_no_other_day() {
        use dat_org::clock::TestClock;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let t = Tokens::new(TestClock::new(1_900_000_000).clock());
        let day = |back: i64| dat_org::day::utc_day(t.now() - back * 86_400);
        for back in [2, 1, 0] {
            t.usage().add(&day(back), "t1", "AAAAAA", 1, 0, 0);
        }
        // Two days back always gets a 500; every other post is stored.
        let bad = format!("\"day\":\"{}\"", day(2));
        let posts_of_bad = Arc::new(AtomicUsize::new(0));
        let seen = posts_of_bad.clone();
        let (url, _) = canned_with(move |_, req| {
            req.contains(&bad).then(|| {
                seen.fetch_add(1, Ordering::SeqCst);
                "500 Internal Server Error"
            })
        })
        .await;
        let http = client().unwrap();
        let mut rounds = Rounds::new(BATCH);
        let (line, _) = report_round(&t, &url, "k", &http, &mut rounds).await;
        assert!(line.contains("500"), "{line}");
        // Today and yesterday were stored all the same.
        let left: Vec<String> = t
            .usage()
            .to_post(&day(0))
            .into_iter()
            .map(|r| r.day)
            .collect();
        assert_eq!(left, vec![day(2)]);
        // The failing day waits 1, then 2, then 4 rounds between its posts (at most 16).
        let mut posted_in = Vec::new();
        for round in 2..=12 {
            let before = posts_of_bad.load(Ordering::SeqCst);
            report_round(&t, &url, "k", &http, &mut rounds).await;
            if posts_of_bad.load(Ordering::SeqCst) > before {
                posted_in.push(round);
            }
        }
        assert_eq!(posted_in, vec![2, 4, 8]);
        // Today's new counters are posted meanwhile.
        t.usage().add(&day(0), "t1", "AAAAAA", 1, 0, 0);
        report_round(&t, &url, "k", &http, &mut rounds).await;
        assert_eq!(t.usage().to_post(&day(0)).len(), 1);
    }

    #[tokio::test]
    async fn a_fetch_error_carries_its_cause_but_never_the_url() {
        // A loopback port with nobody listening.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let cfg = TokensConfig {
            admission_url: format!("http://127.0.0.1:{port}/v1/relay/admission"),
            key: "k".into(),
            state_file: "/x".into(),
            every: Duration::from_secs(60),
        };
        let e = fetch(&client().unwrap(), &cfg).await.unwrap_err();
        let line = format!("{e:#}");
        assert!(line.to_lowercase().contains("refused"), "{line}");
        assert!(!line.contains(&port.to_string()), "{line}");
    }

    #[test]
    fn a_state_file_that_is_no_regular_file_or_too_large_is_set_aside_unread() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("admission.json");
        let aside = |d: &Path| {
            std::fs::read_dir(d)
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("admission.json.broken-")
                })
                .count()
        };
        // A device would be read for ever: it is never read.
        std::os::unix::fs::symlink("/dev/zero", &p).unwrap();
        let t = Tokens::new(crate::system_clock());
        load_state_max(&t, &p, 1 << 20).unwrap();
        assert!(t.loaded().is_none() && !p.exists() && aside(d.path()) == 1);
        // A regular file one byte over the limit.
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("admission.json");
        let f = StateFile {
            relay_id: "R".repeat(22),
            ..Default::default()
        };
        let body = serde_json::to_vec(&f).unwrap();
        std::fs::write(&p, &body).unwrap();
        load_state_max(&t, &p, body.len() as u64 - 1).unwrap();
        assert!(!p.exists() && aside(d.path()) == 1);
        assert_ne!(t.relay_id(), f.relay_id, "nothing restored");
        // At the limit it is read.
        std::fs::write(&p, &body).unwrap();
        load_state_max(&t, &p, body.len() as u64).unwrap();
        assert_eq!(t.relay_id(), f.relay_id);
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
