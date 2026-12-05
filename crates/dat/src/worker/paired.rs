//! The laptop's transport to a paired worker (relay spec §4.2, §6.3, §6.5): R1b's
//! `link::open_client` with the profile entry, this laptop root's key, the hello, a 5-minute
//! memory of a dead direct address, and the failures as the typed errors of `worker`.

use super::link;
use super::{ClockSkew, KeyMismatch, LaptopKey, Unpaired, WorkerOffline};
use crate::profile::Paired;
use anyhow::{Context, Result};
use dat_remote::endpoint::{Endpoints, Via};
use dat_remote::noise::Keypair;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A failed direct dial is not tried again for this long (spec §4.2 step 1).
const DIRECT_SKIP: Duration = Duration::from_secs(300);

/// `data/worker/client.key` of this laptop root, created 0600 on first use.
pub fn laptop_key(root: &Path) -> Result<Keypair> {
    let dir = root.join("data/worker");
    dat_remote::server::store::ensure_dir(&dir).with_context(|| dir.display().to_string())?;
    Keypair::load_or_create(&laptop_key_path(root))
}

/// `laptop_key` for a connection: a failure is `LaptopKey`, which escalates (no wait fixes it).
fn laptop_key_for_link(root: &Path) -> Result<Keypair> {
    laptop_key(root).map_err(|e| LaptopKey { path: laptop_key_path(root).display().to_string(), detail: format!("{e:#}") }.into())
}

/// The typed error of a failed open of `eps`: `classify`'s, and a pin mismatch on an entry
/// without a relay names the direct address that answered.
fn open_failed(name: &str, eps: &Endpoints, e: anyhow::Error) -> anyhow::Error {
    let mut e = classify(name, eps.relay.is_some(), e);
    if let (None, Some(k)) = (&eps.relay, e.downcast_mut::<KeyMismatch>()) {
        k.direct = eps.direct.clone();
    }
    e
}

/// Where `laptop_key` keeps this laptop root's key.
pub fn laptop_key_path(root: &Path) -> PathBuf {
    root.join("data/worker/client.key")
}

/// The file whose mtime is when worker `name`'s direct address last failed (decision 2).
fn direct_failed_mark(root: &Path, name: &str) -> PathBuf {
    root.join("data/workers").join(name).join("direct-failed")
}

/// The entry's endpoints, without `direct` while `data/workers/<name>/direct-failed` is under
/// 5 min old. An entry with no relay keeps its direct address: it has no other path.
pub fn endpoints(root: &Path, name: &str, p: &Paired) -> Endpoints {
    let mut eps = p.endpoints();
    if eps.relay.is_some() && eps.direct.is_some() {
        let recent = std::fs::metadata(direct_failed_mark(root, name)).and_then(|m| m.modified())
            // A mark from the future (the clock was set back since) is stale.
            .is_ok_and(|at| SystemTime::now().duration_since(at).is_ok_and(|age| age < DIRECT_SKIP));
        if recent {
            eps.direct = None;
        }
    }
    eps
}

/// Remembers that the direct leg failed (now), or forgets it after a direct success. Best effort:
/// a mark that can't be written only costs a 3 s direct try next time.
fn record_direct(root: &Path, name: &str, failed: bool) {
    let mark = direct_failed_mark(root, name);
    if !failed {
        let _ = std::fs::remove_file(&mark);
        return;
    }
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(mark.parent().expect("the mark has a parent"))?;
        std::fs::File::create(&mark)?.set_modified(SystemTime::now())
    };
    if let Err(e) = write() {
        eprintln!("worker {name}: couldn't write {}: {e}", mark.display());
    }
}

/// Dial, IK, hello and pump (R1b's `link::open_client`), failures as typed errors; records
/// a direct failure (also when the whole open fails) or a direct success. Never `link.json`.
/// An open cancelled by its caller (a probe's limit) records nothing.
pub async fn open(root: &Path, name: &str, p: &Paired) -> Result<link::Opened> {
    let key = p.key_bytes().with_context(|| format!("worker {name}: bad paired.key"))?;
    let me = laptop_key_for_link(root)?;
    let eps = endpoints(root, name, p);
    let hello = link::Hello { proto: super::proto::VERSION, release: link::release(), images: super::stale::expected(root, name),
        arch: Some(std::env::consts::ARCH.into()) };
    match link::open_client(&eps, &key, &me, &hello).await {
        Ok(opened) => {
            if opened.direct_failed {
                record_direct(root, name, true);
            } else if opened.via == Via::Direct {
                record_direct(root, name, false);
            }
            Ok(opened)
        }
        Err(e) => {
            if e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0) {
                record_direct(root, name, true);
            }
            Err(open_failed(name, &eps, e))
        }
    }
}

/// `dat worker add --update-endpoints`: one open of `p`'s endpoints as given (no direct
/// address dropped behind an old `direct-failed` mark: they are new), classified as `open`'s;
/// records nothing. The connection is closed again at once.
pub async fn try_endpoints(root: &Path, name: &str, p: &Paired) -> Result<Via> {
    let key = p.key_bytes().with_context(|| format!("worker {name}: bad paired.key"))?;
    let me = laptop_key_for_link(root)?;
    let eps = p.endpoints();
    let hello = link::Hello { proto: super::proto::VERSION, release: link::release(), images: super::stale::expected(root, name),
        arch: Some(std::env::consts::ARCH.into()) };
    match link::open_client(&eps, &key, &me, &hello).await {
        Ok(opened) => Ok(opened.via),
        Err(e) => Err(open_failed(name, &eps, e)),
    }
}

/// Forgets worker `name`'s direct failure (its endpoints changed).
pub fn clear_direct_failed(root: &Path, name: &str) {
    record_direct(root, name, false);
}

/// What a dial or handshake failure means (decision 4), by type: a hello refusal is the
/// worker's (`worker::refusal`); a pin that isn't the worker's is `KeyMismatch`; a 4401 by its
/// reason (sent before Noise, so a relay can forge it: the escalations' texts say so, and any
/// other reason is cleaned and capped. A stated limit: a relay, trusted for availability only
/// (spec §7.1), can turn an outage into a false escalation this way, never gain authority); a relay that turned the dial away, a daemon that isn't there, and anything else
/// (a dial or timeout error) is `WorkerOffline`. `relay`: the entry has a relay (the error
/// is that leg's then).
pub fn classify(name: &str, relay: bool, e: anyhow::Error) -> anyhow::Error {
    let worker = || name.to_string();
    let offline = |why: String| WorkerOffline { worker: worker(), why }.into();
    for c in e.chain() {
        if let Some(r) = c.downcast_ref::<link::Refusal>() {
            return super::refusal(name, &r.0);
        }
        if c.is::<dat_remote::noise::KeyMismatch>() {
            return KeyMismatch { worker: worker(), direct: None }.into();
        }
        if let Some(r) = c.downcast_ref::<dat_remote::ws::Refused>() {
            return match r.0.as_str() {
                "unknown controller" => Unpaired { worker: worker() }.into(),
                "clock skew" => ClockSkew { worker: worker() }.into(),
                "key mismatch" => KeyMismatch { worker: worker(), direct: None }.into(),
                // `replayed handshake`: a stamp of this laptop's seen twice, a fluke: retry.
                other => offline(format!("refused: {}", peer_text(other))),
            };
        }
        if let Some(r) = c.downcast_ref::<dat_remote::ws::RelayClosed>() {
            return offline(format!("relay: {}", r.0));
        }
    }
    // After the whole chain: `NoWelcome` is the context over a relay close during the hello,
    // whose text is the better one. `downcast_ref` sees a context layer, which `chain()` doesn't.
    if e.downcast_ref::<link::NoWelcome>().is_some() {
        return offline(link::NoWelcome.to_string());
    }
    offline(format!("{}unreachable: {}", if relay { "relay " } else { "" }, super::cli::field(&format!("{e:#}"))))
}

/// Longest peer-supplied text kept in an error, in characters.
const PEER_TEXT_MAX: usize = 80;

/// Text a relay may have written (a 4401's close reason comes before Noise: spec §7.1 trusts
/// the relay with nothing), as one line without control characters, capped.
pub(crate) fn peer_text(s: &str) -> String {
    let s = super::cli::field(s);
    match s.char_indices().nth(PEER_TEXT_MAX) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::Executor;
    use crate::profile::Paired;
    use crate::worker::remote::{PairedTarget, RemoteExecutor, Transport};
    use crate::worker::testing::PairedWorker;
    use base64::{engine::general_purpose::STANDARD as B64, Engine};
    use dat_remote::endpoint::Via;

    fn entry(w: &PairedWorker, direct: bool, relay: bool) -> Paired {
        let eps = w.endpoints(direct, relay);
        Paired { key: B64.encode(&w.key.public), relay: eps.relay.as_ref().map(|r| r.0.clone()), room: eps.relay.map(|r| r.1), direct: eps.direct }
    }

    fn link_json(laptop: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(laptop.join("data/workers/desk/link.json")).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_remote_executor_runs_ops_on_a_paired_worker_through_the_relay() {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let r = RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: entry(&w, false, true) }), 1).unwrap();
        let reaped = r.reap(vec!["K-1".into()]).await.unwrap();
        assert_eq!(reaped.removed, ["K-1"]);
        let link = link_json(laptop.path());
        assert_eq!(link["via"], "relay");
        assert!(link["at"].is_u64(), "{link}");
        // Another connection (direct this time) doesn't rewrite what the runs' connection is:
        // only `RemoteExecutor::open` writes link.json, never a `ToolConn` (status, check).
        let o = open(laptop.path(), "desk", &entry(&w, true, true)).await.unwrap();
        assert_eq!(o.via, Via::Direct);
        assert_eq!(link_json(laptop.path()), link);
        let tool = crate::profile::Worker { ssh: None, root: "/w".into(), jobs: 1, drain: false, command: None, paired: Some(entry(&w, true, true)) };
        let c = crate::worker::client::ToolConn::connect(laptop.path(), "desk", &tool, "x").await.unwrap();
        assert_eq!(c.via, Some(Via::Direct));
        assert_eq!(link_json(laptop.path()), link);
    }

    #[tokio::test]
    async fn a_tool_connection_keeps_the_welcomes_release_and_no_update_without_an_updater() {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let tool = crate::profile::Worker { ssh: None, root: "/w".into(), jobs: 1, drain: false, command: None, paired: Some(entry(&w, true, true)) };
        let c = crate::worker::client::ToolConn::connect(laptop.path(), "desk", &tool, "x").await.unwrap();
        assert_eq!(c.release, crate::worker::link::release());
        assert_eq!(c.update, None);
    }

    /// Decision 7: a relay token expiring within 14 days travels in the welcome; none without one.
    #[tokio::test]
    async fn a_welcome_reports_a_relay_token_about_to_expire() {
        let (laptop, mut w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let tool = crate::profile::Worker { ssh: None, root: "/w".into(), jobs: 1, drain: false, command: None, paired: Some(entry(&w, true, true)) };
        let c = crate::worker::client::ToolConn::connect(laptop.path(), "desk", &tool, "x").await.unwrap();
        assert_eq!(c.relay_token, None, "a fresh worker has no token");
        drop(c);
        w.stop_connector().await;
        let at = crate::db::now() + 86_400;
        let tf = dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                            org_id: None, handle: Some("machine-desk".into()), expires_at: Some(at) };
        crate::worker::connector::cli::relay_token(w.root.path(), &tf).unwrap();
        w.start_connector().await;
        let c = crate::worker::client::ToolConn::connect(laptop.path(), "desk", &tool, "x").await.unwrap();
        let note = c.relay_token.clone().expect("the welcome names the token");
        assert_eq!((note["expires_at"].as_i64(), note["id"].as_str()), (Some(at), Some("tabcdefghijkl")));
    }

    #[tokio::test]
    async fn an_unpaired_laptop_gets_unpaired_and_a_bad_pin_key_mismatch() {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        let e = open(laptop.path(), "desk", &entry(&w, false, true)).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::Unpaired>().is_some(), "{e:#}");
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let other = PairedWorker::start(true).await;
        let e = open(laptop.path(), "desk", &Paired { key: B64.encode(&other.key.public), ..entry(&w, false, true) }).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::KeyMismatch>().is_some(), "{e:#}");
    }

    #[tokio::test]
    async fn a_dead_direct_address_is_skipped_for_five_minutes() {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let p = Paired { direct: Some(dead), ..entry(&w, false, true) };
        assert_eq!(open(laptop.path(), "desk", &p).await.unwrap().via, Via::Relay);
        assert_eq!(endpoints(laptop.path(), "desk", &p).direct, None, "skipped after the failure");
        let mark = laptop.path().join("data/workers/desk/direct-failed");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(301);
        std::fs::File::options().write(true).open(&mark).unwrap().set_modified(old).unwrap();
        assert!(endpoints(laptop.path(), "desk", &p).direct.is_some(), "tried again after 5 minutes");
        // A mark from the future (a clock set back since) is stale, not recent forever.
        let ahead = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&mark).unwrap().set_modified(ahead).unwrap();
        assert!(endpoints(laptop.path(), "desk", &p).direct.is_some(), "a future mark is stale");
    }

    #[tokio::test]
    async fn a_direct_success_clears_the_mark_and_a_direct_only_entry_keeps_its_address() {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(false).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let mark = laptop.path().join("data/workers/desk/direct-failed");
        std::fs::create_dir_all(mark.parent().unwrap()).unwrap();
        std::fs::write(&mark, "").unwrap();
        // No relay to fall back on: the direct address stays, mark or not.
        let p = entry(&w, true, false);
        assert!(endpoints(laptop.path(), "desk", &p).direct.is_some());
        assert_eq!(open(laptop.path(), "desk", &p).await.unwrap().via, Via::Direct);
        assert!(!mark.exists(), "a direct success forgets the failure");
        // A dead direct-only address fails as offline, and is remembered.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let e = open(laptop.path(), "desk", &Paired { direct: Some(dead), ..p }).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.starts_with("unreachable")), "{e:#}");
        assert!(mark.exists());
    }

    /// Claude F6: this laptop's own key can't be used. No wait fixes that: it escalates at once,
    /// naming the file, instead of reading as a worker outage.
    #[tokio::test]
    async fn a_laptop_key_that_cant_be_read_escalates_naming_the_file() {
        let (laptop, w) = laptop_and_worker().await;
        let key = laptop.path().join("data/worker/client.key");
        std::fs::remove_file(&key).unwrap();
        std::fs::create_dir(&key).unwrap();
        let e = open(laptop.path(), "desk", &entry(&w, false, true)).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::LaptopKey>().is_some(), "{e:#}");
        assert!(crate::worker::escalates(&e) && !crate::worker::settled_err(&e), "{e:#}");
        assert!(e.to_string().contains(&key.display().to_string()), "{e}");
        let r = executor(laptop.path(), entry(&w, false, true)); // gives up after 30 s
        let t = Instant::now();
        let e = r.conn().await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::LaptopKey>().is_some() && t.elapsed() < Duration::from_secs(5), "{e:#} after {:?}", t.elapsed());
    }

    /// Claude F8: with no relay, a pin mismatch at the direct address is more likely another
    /// machine on the worker's old address than a re-keyed worker: the text names both fixes.
    #[tokio::test]
    async fn another_machine_at_a_direct_only_address_names_update_endpoints() {
        let (laptop, w) = laptop_and_worker().await;
        let other = PairedWorker::start(false).await;
        let p = Paired { key: B64.encode(&w.key.public), relay: None, room: None, direct: Some(other.direct.clone()) };
        let e = open(laptop.path(), "desk", &p).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::KeyMismatch>().is_some(), "{e:#}");
        let text = e.to_string();
        assert!(text.contains(&format!("another machine answers at {}", other.direct)) && text.contains("--update-endpoints")
            && text.contains("--replace-key"), "{text}");
        // With a relay the leg that decides is the relay's: the usual text.
        let e = open(laptop.path(), "desk", &Paired { key: B64.encode(&other.key.public), ..entry(&w, false, true) }).await.err().unwrap();
        assert!(e.to_string().starts_with("desk's key changed or the relay connected another machine"), "{e}");
    }

    #[test]
    fn laptop_key_is_one_0600_file_per_root() {
        use std::os::unix::fs::PermissionsExt;
        let laptop = tempfile::tempdir().unwrap();
        let k = laptop_key(laptop.path()).unwrap();
        let file = laptop.path().join("data/worker/client.key");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(laptop_key(laptop.path()).unwrap().public, k.public, "loaded again, not replaced");
    }

    #[test]
    fn failures_are_classified_by_type() {
        let c = |e: anyhow::Error| classify("desk", true, e);
        assert!(c(dat_remote::ws::Refused("unknown controller".into()).into()).is::<crate::worker::Unpaired>());
        assert!(c(dat_remote::ws::Refused("clock skew".into()).into()).is::<crate::worker::ClockSkew>());
        assert!(c(dat_remote::ws::Refused("key mismatch".into()).into()).is::<crate::worker::KeyMismatch>());
        assert!(c(dat_remote::ws::Refused("replayed handshake".into()).into()).is::<crate::worker::WorkerOffline>());
        assert!(c(dat_remote::noise::KeyMismatch("x").into()).is::<crate::worker::KeyMismatch>());
        // classify sees only the relay leg's error when there is a relay (R1b `connect_legs`), so a
        // direct-leg "key mismatch" never reaches it; R1b's
        // `a_wrong_direct_machine_never_decides_the_outcome` pins that.
        let busy = c(dat_remote::ws::RelayClosed("relay busy").into());
        assert!(busy.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.contains("relay busy")));
        let refuse = crate::worker::link::Refuse { kind: "no_updater".into(), detail: String::new(), extra: Default::default() };
        assert!(c(crate::worker::link::Refusal(refuse).into()).is::<crate::worker::WorkerRefused>());
        let updating = crate::worker::link::Refuse { kind: "updating".into(), detail: String::new(), extra: Default::default() };
        assert!(c(crate::worker::link::Refusal(updating).into()).is::<crate::worker::WorkerUpdating>());
        assert!(c(crate::worker::link::NoWelcome.into()).is::<crate::worker::WorkerOffline>());
        // A relay close during the hello (`NoWelcome` as context over it) keeps the relay's text.
        let closed = c(anyhow::Error::from(dat_remote::ws::RelayClosed("relay busy")).context(crate::worker::link::NoWelcome));
        assert!(closed.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why == "relay: relay busy"), "{closed:#}");
        let eof = c(anyhow::anyhow!("eof").context(crate::worker::link::NoWelcome));
        assert!(eof.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why == crate::worker::link::NoWelcome.to_string()), "{eof:#}");
        let down = c(anyhow::anyhow!("Connection refused (os error 111)"));
        assert!(down.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.contains("relay unreachable")));
        let down = classify("desk", false, anyhow::anyhow!("Connection refused (os error 111)"));
        assert!(down.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.starts_with("unreachable")));
        // Through context layers (`DirectFailed(true)` wraps a hello refusal after a dead direct leg).
        let wrapped = anyhow::Error::from(dat_remote::ws::Refused("unknown controller".into())).context(crate::worker::link::DirectFailed(true));
        assert!(c(wrapped).is::<crate::worker::Unpaired>());
    }

    /// Claude F4: a 4401 comes before Noise, so a relay can send any reason. Its text reaches
    /// the terminal and the app without control characters, and capped.
    #[test]
    fn a_relays_close_reason_is_cleaned_and_capped() {
        let reason = format!("evil\u{1b}[2J\r\nforged line\u{7}{}", "x".repeat(200));
        let e = classify("desk", true, dat_remote::ws::Refused(reason).into());
        let why = &e.downcast_ref::<crate::worker::WorkerOffline>().expect("an unknown reason waits").why;
        assert!(!why.chars().any(char::is_control), "{why:?}");
        assert!(why.starts_with("refused: evil[2J forged line") && why.chars().count() <= 100, "{why:?}");
        // The escalations a relay could forge say so.
        assert!(crate::worker::Unpaired { worker: "desk".into() }.to_string().contains("or the relay refused the dial"));
        assert!(crate::worker::ClockSkew { worker: "desk".into() }.to_string().contains("or the relay"));
    }

    // ---- Faults through a real relay (spec §8, §12; R1c Task 7) ----

    use crate::executor::{ShippedFile, SyncSpec};
    use crate::worker::remote::Timing;
    use dat_core::stream::Signal;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn fast() -> Timing {
        Timing { base: Duration::from_millis(50), max: Duration::from_millis(200), give_up: Duration::from_secs(30) }
    }

    /// A laptop root admitted as `laptop` by a worker with a relay.
    async fn laptop_and_worker() -> (tempfile::TempDir, PairedWorker) {
        let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        (laptop, w)
    }

    fn executor(laptop: &std::path::Path, p: Paired) -> RemoteExecutor {
        RemoteExecutor::new("desk", laptop, Transport::Paired(PairedTarget { entry: p }), 2).unwrap().with_timing(fast())
    }

    fn lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("l{i}")).collect()
    }

    fn job(lines: &[String], gap_ms: u64) -> crate::executor::JobSpec {
        crate::worker::testing::fake_job(&lines.iter().map(String::as_str).collect::<Vec<_>>(), gap_ms)
    }

    /// Polls `f` every 20 ms; panics naming `what` after `secs`.
    async fn until(what: &str, secs: u64, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(secs), "no {what} within {secs} s");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn transcript(laptop: &std::path::Path, job: &str) -> String {
        std::fs::read_to_string(laptop.join("data/jobs").join(job).join("stream.jsonl")).unwrap()
    }

    fn joined(lines: &[String]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    fn status(w: &PairedWorker, op: &str) -> Option<crate::worker::ops::Status> {
        w.daemon.daemon.ops.status(op).unwrap()
    }

    /// Runs a `job(want, gap_ms)` as op `op` on `r`, its lines into `seen`, alongside `fault`.
    async fn job_with<T>(r: &RemoteExecutor, op: &str, want: &[String], gap_ms: u64, seen: &Mutex<Vec<String>>,
        fault: impl std::future::Future<Output = T>) -> (anyhow::Result<crate::runner::Outcome>, T) {
        let mut on_line = |l: &str, _: &Signal| seen.lock().unwrap().push(l.to_string());
        let exec: &dyn Executor = r;
        tokio::join!(exec.agent_job(job(want, gap_ms), op, &mut on_line, crate::stack::noop_sink()), fault)
    }

    fn count(seen: &Mutex<Vec<String>>) -> usize {
        seen.lock().unwrap().len()
    }

    #[tokio::test]
    async fn a_job_survives_a_relay_restart_without_duplicate_lines() {
        let (laptop, mut w) = laptop_and_worker().await;
        let r = executor(laptop.path(), entry(&w, false, true));
        let want = lines(40);
        let seen = Mutex::new(Vec::new());
        let (out, before) = job_with(&r, "op-relay", &want, 100, &seen, async {
            until("5 lines", 20, || count(&seen) >= 5).await;
            let before = r.live_conn().expect("the job's connection");
            w.restart_relay().await;
            before
        }).await;
        assert_eq!(out.unwrap().output, Some(json!({"status": "done"})));
        assert_eq!(seen.into_inner().unwrap(), want, "every line once, in order");
        assert_eq!(transcript(laptop.path(), "job-1"), joined(&want));
        let after = r.live_conn().expect("connected again");
        assert!(!Arc::ptr_eq(&before, &after), "the relay restart dropped the connection");
        assert_eq!(status(&w, "op-relay"), Some(crate::worker::ops::Status::Done));
    }

    #[tokio::test]
    async fn a_job_survives_a_connector_restart() {
        let (laptop, mut w) = laptop_and_worker().await;
        let r = executor(laptop.path(), entry(&w, false, true));
        let want = lines(40);
        let seen = Mutex::new(Vec::new());
        let (out, before) = job_with(&r, "op-conn", &want, 100, &seen, async {
            until("5 lines", 20, || count(&seen) >= 5).await;
            let before = r.live_conn().expect("the job's connection");
            w.stop_connector().await;
            assert_eq!(status(&w, "op-conn"), Some(crate::worker::ops::Status::Running), "the daemon's op runs on");
            w.start_connector().await;
            before
        }).await;
        assert_eq!(out.unwrap().output, Some(json!({"status": "done"})));
        assert_eq!(seen.into_inner().unwrap(), want);
        assert_eq!(transcript(laptop.path(), "job-1"), joined(&want));
        assert!(!Arc::ptr_eq(&before, &r.live_conn().unwrap()));
        assert_eq!(status(&w, "op-conn"), Some(crate::worker::ops::Status::Done), "the op never failed");
    }

    #[tokio::test]
    async fn revocation_mid_op_escalates_and_keeps_the_op() {
        let (laptop, w) = laptop_and_worker().await;
        let r = executor(laptop.path(), entry(&w, false, true));
        let seen = Mutex::new(Vec::new());
        let (out, _) = job_with(&r, "op-rev", &lines(100), 100, &seen, async {
            until("3 lines", 20, || count(&seen) >= 3).await;
            let said = crate::worker::connector::cli::controllers_rm(w.root.path(), "laptop", true).await.unwrap();
            assert!(said.contains("its ops run on"), "{said}");
        }).await;
        let e = out.expect_err("the job's connection is gone for good");
        assert!(e.downcast_ref::<crate::worker::Unpaired>().is_some(), "{e:#}");
        assert!(!crate::worker::settled_err(&e), "not a verdict about the op: {e:#}");
        assert!(laptop.path().join("data/workers/ops/op-rev.seq").exists(), "the op's seq stays (Flow keeps ctx.remote_op)");
        let e = r.probe(Duration::from_secs(10)).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::Unpaired>().is_some(), "the next connect: {e:#}");
        assert_eq!(status(&w, "op-rev"), Some(crate::worker::ops::Status::Running), "the daemon still runs the op");
    }

    #[tokio::test]
    async fn a_cancel_during_an_outage_is_delivered_on_the_next_connection() {
        let (laptop, mut w) = laptop_and_worker().await;
        let r = executor(laptop.path(), entry(&w, false, true));
        let pending = laptop.path().join("data/workers/desk/pending-cancels/op-out");
        let seen = Mutex::new(Vec::new());
        let (out, _) = job_with(&r, "op-out", &lines(200), 100, &seen, async {
            until("3 lines", 20, || count(&seen) >= 3).await;
            w.stop_connector().await;
            let exec: &dyn Executor = &r;
            tokio::time::timeout(Duration::from_secs(1), exec.cancel("op-out")).await.expect("cancel returns at once").unwrap();
            assert!(pending.exists(), "the cancel waits on disk");
            assert_eq!(status(&w, "op-out"), Some(crate::worker::ops::Status::Running), "nothing reached the worker");
            w.start_connector().await;
            r.probe(Duration::from_secs(10)).await.unwrap();
            until("the op cancelled", 10, || status(&w, "op-out") == Some(crate::worker::ops::Status::Cancelled)).await;
            until("the pending cancel settled", 10, || !pending.exists()).await;
        }).await;
        let e = out.expect_err("a cancelled job fails");
        assert!(format!("{e:#}").contains("cancelled"), "{e:#}");
    }

    /// Codex I1: a pending cancel of an op another controller owns (this laptop's state restored
    /// under a new key, say) is refused twice, `cancel <id>: forbidden:` and a follow whose
    /// result is `forbidden:`. Neither says the op ended: it runs on, and the pending cancel
    /// and the op's seq stay, the pending file holding why.
    #[tokio::test]
    async fn a_refused_cancel_keeps_the_pending_cancel_and_the_seq() {
        let (owner, w) = laptop_and_worker().await;
        let other = tempfile::tempdir().unwrap();
        w.admit(&laptop_key(other.path()).unwrap(), "other").await;
        let a = executor(owner.path(), entry(&w, false, true));
        let c = a.conn().await.unwrap();
        let args = serde_json::to_value(job(&lines(200), 100)).unwrap();
        assert!(matches!(c.start_op("op-own", "agent_job", &args).await, Some(crate::worker::proto::Msg::Started { .. })));
        until("the op running", 10, || status(&w, "op-own") == Some(crate::worker::ops::Status::Running)).await;
        let pending = other.path().join("data/workers/desk/pending-cancels/op-own");
        let seq = other.path().join("data/workers/ops/op-own.seq");
        std::fs::create_dir_all(pending.parent().unwrap()).unwrap();
        std::fs::write(&pending, "").unwrap();
        std::fs::create_dir_all(seq.parent().unwrap()).unwrap();
        std::fs::write(&seq, r#"{"next":3}"#).unwrap();
        let b = executor(other.path(), entry(&w, false, true));
        b.probe(Duration::from_secs(10)).await.unwrap(); // resends the pending cancel
        until("the refusal recorded", 10, || std::fs::read_to_string(&pending).is_ok_and(|t| t.contains("forbidden"))).await;
        tokio::time::sleep(Duration::from_millis(300)).await; // the follow's refusal too
        let why = std::fs::read_to_string(&pending).expect("the pending cancel stays");
        assert!(why.contains("belongs to another laptop") && why.contains("stays pending"), "{why}");
        assert_eq!(std::fs::read_to_string(&seq).unwrap(), r#"{"next":3}"#, "the op's seq stays");
        assert_eq!(status(&w, "op-own"), Some(crate::worker::ops::Status::Running), "the op runs on");
        assert!(!b.live_conn().unwrap().is_dead(), "a refusal leaves the connection be");
    }

    #[tokio::test]
    async fn a_phone_room_and_a_worker_room_share_one_relay() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use dat_remote::noise::Link;
        let (laptop, w) = laptop_and_worker().await;
        let url = w.relay.as_ref().unwrap().0.clone();
        let secret = URL_SAFE_NO_PAD.encode([7u8; 32]);
        let room = dat_relay::room_of_secret(&secret).unwrap();
        let owner = Arc::new(dat_remote::room::Owner {
            url: url.clone(), headers: vec![(dat_remote::RELAY_SECRET_HEADER.into(), secret)], paths: dat_remote::room::HOST_PATHS,
            ping_every: Duration::from_secs(30), idle_after: Duration::from_secs(90), write_timeout: Duration::from_secs(10),
            backoff_first: Duration::from_millis(50), backoff_max: Duration::from_millis(200), slow_codes: vec![],
            code_pauses: vec![],
            early_pauses: vec![],
        });
        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        let host = {
            let owner = owner.clone();
            tokio::spawn(async move {
                let mut up = Some(up_tx);
                let o = owner.clone();
                owner.run(move |id| {
                    let o = o.clone();
                    // The phone host's side: echo the first binary message.
                    tokio::spawn(async move {
                        let mut l = dat_remote::ws::WsLink::new(o.dial_data(&id).await.unwrap());
                        let m = l.recv().await.unwrap().unwrap();
                        l.send(m).await.unwrap();
                        let _ = l.recv().await;
                    });
                }, move |e| if e == dat_remote::room::Event::Connected {
                    if let Some(t) = up.take() {
                        let _ = t.send(());
                    }
                }).await;
            })
        };
        tokio::time::timeout(Duration::from_secs(5), up_rx).await.expect("the phone room registers").unwrap();
        let r = executor(laptop.path(), entry(&w, false, true));
        let want = lines(30);
        let seen = Mutex::new(Vec::new());
        let (out, echoed) = job_with(&r, "op-share", &want, 100, &seen, async {
            until("5 lines", 20, || count(&seen) >= 5).await;
            let mut phone = dat_remote::ws::dial_link(&format!("{url}/v1/phone/{room}")).await.unwrap();
            phone.send(b"from the phone".to_vec()).await.unwrap();
            let echoed = tokio::time::timeout(Duration::from_secs(5), phone.recv()).await.expect("the echo within 5 s").unwrap();
            (echoed, seen.lock().unwrap().len())
        }).await;
        host.abort();
        assert_eq!(echoed.0.as_deref(), Some(&b"from the phone"[..]), "the phone room works");
        assert!(echoed.1 < want.len(), "the phone talked while the job ran");
        out.unwrap();
        assert_eq!(seen.into_inner().unwrap(), want, "the worker room was not disturbed");
    }

    /// Bytes that don't compress: git sends them as they are.
    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        (0..n).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        }).collect()
    }

    #[tokio::test]
    async fn a_fetch_interrupted_by_a_relay_restart_is_retried() {
        use crate::worker::testing::{git, repo_with_commits, test_dat_exe};
        let dat = test_dat_exe();
        let local = |root: &std::path::Path| -> Arc<dyn Executor> {
            Arc::new(crate::executor::LocalExecutor { root: root.to_path_buf(), boxes: Default::default(), owned_only: true })
        };
        let mut w = PairedWorker::start_with(true, local, dat.clone()).await;
        let laptop = tempfile::tempdir().unwrap();
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let r = executor(laptop.path(), entry(&w, false, true)).with_pipe_exe(dat);
        let src = laptop.path().join("src");
        repo_with_commits(&src, 3);
        std::fs::write(src.join("big.bin"), noise(20 << 20)).unwrap();
        git(&src, &["add", "big.bin"]);
        git(&src, &["commit", "-qm", "big"]);
        let head = git(&src, &["rev-parse", "HEAD"]);
        let spec = SyncSpec { repo: "calc".into(), wants: vec![head.clone()], depth: 20, author_name: None, author_email: None,
            export: String::new(), source: src.clone(), branches: None, extra: vec![] };
        r.probe(Duration::from_secs(10)).await.unwrap();
        let before = r.live_conn().unwrap();
        let exec: &dyn Executor = &r;
        let (synced, ()) = tokio::join!(exec.sync_code(&spec), async {
            until("the fetch's tunnel on the worker", 30, || !w.daemon.daemon.tunnels.lock().unwrap().is_empty()).await;
            w.restart_relay().await;
        });
        synced.unwrap();
        assert!(!Arc::ptr_eq(&before, &r.live_conn().unwrap()), "the restart dropped the fetch's connection");
        assert!(crate::worker::tunnel::has_commit(&w.root.path().join("data/repos/remote/calc.git"), &head), "the worker has the commit");
    }

    /// A loopback "relay front" for the laptop's leg (spec §12 "throttled link", in-process):
    /// each direction passes a token bucket of `rate` bytes/s at the read, and each chunk is
    /// released `delay` after it arrived without holding back the next (a delay line). Dropped,
    /// it closes every connection through it.
    struct Front {
        addr: std::net::SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Front {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn shape(mut from: tokio::net::tcp::OwnedReadHalf, mut to: tokio::net::tcp::OwnedWriteHalf, rate: u64, delay: Duration) {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(1024);
        let read = async move {
            let mut buf = vec![0u8; 16 << 10];
            let mut clock = tokio::time::Instant::now();
            loop {
                let n = match from.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                clock = clock.max(tokio::time::Instant::now()) + Duration::from_secs_f64(n as f64 / rate as f64);
                tokio::time::sleep_until(clock).await;
                if tx.send((tokio::time::Instant::now(), buf[..n].to_vec())).await.is_err() {
                    break;
                }
            }
        };
        let write = async move {
            while let Some((at, b)) = rx.recv().await {
                tokio::time::sleep_until(at + delay).await;
                if to.write_all(&b).await.is_err() {
                    return;
                }
            }
            let _ = to.shutdown().await;
        };
        tokio::join!(read, write);
    }

    async fn front(relay: std::net::SocketAddr, rate: u64, delay: Duration) -> Front {
        // Small socket buffers: the shaper, not the kernel, decides when a write is through.
        let s = tokio::net::TcpSocket::new_v4().unwrap();
        s.set_recv_buffer_size(64 << 10).unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let l = s.listen(16).unwrap();
        let addr = l.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut conns = tokio::task::JoinSet::new();
            while let Ok((laptop, _)) = l.accept().await {
                conns.spawn(async move {
                    let up = tokio::net::TcpSocket::new_v4().unwrap();
                    up.set_send_buffer_size(64 << 10).unwrap();
                    let Ok(relay) = up.connect(relay).await else { return };
                    let ((lr, lw), (rr, rw)) = (laptop.into_split(), relay.into_split());
                    tokio::join!(shape(lr, rw, rate, delay), shape(rr, lw, rate, delay));
                });
            }
        });
        Front { addr, task }
    }

    /// The paired entry through `front` instead of the worker's relay.
    fn through(w: &PairedWorker, f: &Front) -> Paired {
        Paired { relay: Some(format!("ws://{}", f.addr)), ..entry(w, false, true) }
    }

    /// A `files:` shipment of `size` bytes in files of at most 1 MiB (`files::MAX_FILE_BYTES`).
    fn shipment(dir: &std::path::Path, size: usize) -> (Vec<ShippedFile>, Vec<u8>) {
        let mut files = vec![];
        for (i, piece) in noise(size).chunks(crate::worker::files::MAX_FILE_BYTES as usize).enumerate() {
            let rel = format!("f{i}");
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(&rel), piece).unwrap();
            files.push(ShippedFile { rel: rel.clone(), size: 0, mode: 0, src: dir.join(&rel) });
        }
        crate::worker::files::read_for_shipping(&files).unwrap()
    }

    /// One `agent_job` whose input carries `size` bytes, as `output.echo`: its input goes up as a
    /// blob, and its result (the echo) comes down as one.
    async fn echo_job(r: &RemoteExecutor, op: &str, size: usize) -> anyhow::Result<usize> {
        let mut spec = job(&lines(1), 0);
        spec.id = format!("job-{op}");
        spec.input["output"] = json!({"status": "done", "echo": "e".repeat(size)});
        let exec: &dyn Executor = r;
        let out = exec.agent_job(spec, op, &mut |_, _| {}, crate::stack::noop_sink()).await?;
        Ok(out.output.as_ref().and_then(|o| o["echo"].as_str()).map_or(0, str::len))
    }

    #[tokio::test]
    async fn a_slow_link_keeps_deadlines_and_liveness() {
        let (laptop, w) = laptop_and_worker().await;
        let f = front(w.relay_addr().unwrap(), 1 << 20, Duration::from_millis(300)).await;
        let r = executor(laptop.path(), through(&w, &f));
        r.probe(Duration::from_secs(30)).await.unwrap();
        let conn = r.live_conn().unwrap();

        // 3 MiB of `files:` (4 MiB as base64): about 4 s, past the 2 s test FILES_DEADLINE.
        let (manifest, data) = shipment(&laptop.path().join("files"), 3 << 20);
        let t = Instant::now();
        r.ship_files("K-1", &manifest, Arc::new(data.clone())).await.unwrap();
        assert!(t.elapsed() > Duration::from_secs(2), "the link is slow: {:?}", t.elapsed());
        let staged = w.root.path().join("data/worker/files/K-1");
        assert_eq!(std::fs::read(staged.join("0")).unwrap(), data[..1 << 20]);

        // One RPC line of about 3.5 MiB, over the 1 MiB duplex: its write waits for the link.
        let mut big = job(&lines(1), 0);
        big.id = "job-line".into();
        big.input["pad"] = json!("p".repeat(3_500_000));
        let t = Instant::now();
        let out = r.call("op-line", "agent_job", &serde_json::to_value(big).unwrap(), |_, _| Ok(())).await.unwrap();
        assert_eq!(out["output"]["pad_len"], json!(3_500_000));
        assert!(t.elapsed() > Duration::from_secs(2), "{:?}", t.elapsed());

        // A 6 MiB blob up (8 MiB as base64: about 8 s, past the 5 s test BLOB_DEADLINE) and back down.
        let t = Instant::now();
        assert_eq!(echo_job(&r, "op-blob", 6 << 20).await.unwrap(), 6 << 20);
        assert!(t.elapsed() > Duration::from_secs(10), "{:?}", t.elapsed());

        assert!(Arc::ptr_eq(&conn, &r.live_conn().expect("still connected")), "the connection was never killed meanwhile");
    }

    /// T5: one outgoing line that takes longer than the paired silence limit (5 s in tests) to
    /// cross a throttled link, through the real pump. The RPC's pings wait behind it in the
    /// connection's writer, so the daemon's pongs and its reply wait too: the line clock stalls
    /// past the limit. So do the pump's own pings, behind the laptop kernel's send buffer (MiBs
    /// on loopback). The connector's own pings come down the other direction and keep `heard`
    /// moving, so the watchdog keeps the same connection.
    #[tokio::test]
    async fn a_line_longer_than_the_silence_limit_keeps_its_connection() {
        let (laptop, w) = laptop_and_worker().await;
        let f = front(w.relay_addr().unwrap(), 384 << 10, Duration::from_millis(100)).await;
        let pad = 3 << 20; // about 8 s

        let r = executor(laptop.path(), through(&w, &f));
        r.probe(Duration::from_secs(30)).await.unwrap();
        let conn = r.live_conn().unwrap();
        let mut big = job(&lines(1), 0);
        big.id = "job-long-line".into();
        big.input["pad"] = json!("p".repeat(pad));
        let done = AtomicBool::new(false);
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let call = async {
            let out = tokio::time::timeout(Duration::from_secs(60),
                r.call("op-long-line", "agent_job", &serde_json::to_value(&big).unwrap(), |_, _| Ok(()))).await.expect("within 60 s");
            done.store(true, Ordering::SeqCst);
            out
        };
        // The longest silence of the line clock, and the oldest the decrypted-message clock got.
        let watch = async {
            let (mut line_silent, mut alive_age) = (0u64, 0u64);
            while !done.load(Ordering::SeqCst) {
                let (line, alive) = conn.clocks();
                let t = now();
                line_silent = line_silent.max(t.saturating_sub(line));
                alive_age = alive_age.max(t.saturating_sub(alive.expect("a paired connection has the clock")));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            (line_silent, alive_age)
        };
        let t = Instant::now();
        let (out, (line_silent, alive_age)) = tokio::join!(call, watch);
        assert_eq!(out.unwrap()["output"]["pad_len"], json!(pad));
        let limit = crate::worker::remote::PAIRED_SILENCE_LIMIT.as_millis() as u64;
        eprintln!("long line: {:?}; line clock silent up to {line_silent} ms, decrypted clock at most {alive_age} ms old", t.elapsed());
        assert!(line_silent > limit, "the line clock alone would have tripped the watchdog: {line_silent} ms");
        assert!(alive_age < limit, "the connector's pings kept the clock moving: {alive_age} ms");
        assert!(Arc::ptr_eq(&conn, &r.live_conn().expect("still connected")) && !conn.is_dead(), "the same connection throughout");
    }

    /// Spec §12's full sizes at the 1 Mbit/s floor with the release scaling; about an hour and a
    /// half. Alone: `cargo test -p dat --bin dat worker::paired::tests::throttled -- --ignored --test-threads=1`.
    #[tokio::test]
    #[ignore]
    async fn throttled_transfers_at_the_spec_floor() {
        crate::worker::TEST_SCALE_RATE.store(crate::worker::RELEASE_SCALE_RATE, Ordering::SeqCst);
        let (laptop, w) = laptop_and_worker().await;
        let f = front(w.relay_addr().unwrap(), 128 << 10, Duration::from_millis(300)).await;
        let r = executor(laptop.path(), through(&w, &f));
        r.probe(Duration::from_secs(30)).await.unwrap();
        let conn = r.live_conn().unwrap();

        let (manifest, data) = shipment(&laptop.path().join("files"), crate::worker::files::MAX_TOTAL_BYTES as usize);
        r.ship_files("K-1", &manifest, Arc::new(data)).await.unwrap();
        eprintln!("throttled: 8 MiB of files: shipped");

        // Four 64 MiB uploads take every blob slot; a fifth, small one waits for one, then finishes.
        let started = Instant::now();
        let big = Arc::new(noise(64 << 20));
        let ends = Arc::new(Mutex::new(Vec::new()));
        let four = futures_join_all((0..4).map(|_| {
            let (r, big, ends) = (&r, big.clone(), ends.clone());
            async move {
                let res = r.put_blob(big).await;
                ends.lock().unwrap().push(started.elapsed());
                res
            }
        }));
        let fifth = async {
            until("all four uploads holding a blob slot", 600, || w.daemon.daemon.blob_slots_free() == 0).await;
            let r5 = r.put_blob(Arc::new(b"small".to_vec())).await;
            (r5, started.elapsed())
        };
        let (four, (fifth, fifth_end)) = tokio::join!(four, fifth);
        for (i, res) in four.iter().enumerate() {
            eprintln!("throttled: 64 MiB upload {i}: {:?}", res.as_ref().map(|b| b.id.clone()).map_err(|e| format!("{e:#}")));
        }
        fifth.unwrap();
        let first_end = ends.lock().unwrap().iter().min().copied().unwrap();
        assert!(fifth_end >= first_end, "the fifth upload finished ({fifth_end:?}) only after a slot freed ({first_end:?})");

        // 200 MiB up (the job's input blob) and down (its result).
        assert_eq!(echo_job(&r, "op-200", 200 << 20).await.unwrap(), 200 << 20);
        assert!(Arc::ptr_eq(&conn, &r.live_conn().expect("still connected")), "the connection was never killed meanwhile");
        crate::worker::TEST_SCALE_RATE.store(256 << 10, Ordering::SeqCst);
    }

    /// `join_all` without the futures crate: each future polled to its end, in order.
    async fn futures_join_all<F: std::future::Future>(fs: impl Iterator<Item = F>) -> Vec<F::Output> {
        let mut set: Vec<_> = fs.map(Box::pin).collect();
        let mut out: Vec<Option<F::Output>> = set.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            let mut pending = false;
            for (f, o) in set.iter_mut().zip(out.iter_mut()) {
                if o.is_none() {
                    match f.as_mut().poll(cx) {
                        std::task::Poll::Ready(v) => *o = Some(v),
                        std::task::Poll::Pending => pending = true,
                    }
                }
            }
            if pending { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
        })
        .await;
        out.into_iter().map(Option::unwrap).collect()
    }

    #[tokio::test]
    async fn direct_then_relay_and_back() {
        let (laptop, mut w) = laptop_and_worker().await;
        let r = executor(laptop.path(), entry(&w, true, true));
        let mark = laptop.path().join("data/workers/desk/direct-failed");
        r.probe(Duration::from_secs(10)).await.unwrap();
        assert_eq!(link_json(laptop.path())["via"], "direct");
        // The direct listener goes away; the next connection takes the relay and remembers why.
        w.stop_connector().await;
        w.start_connector_elsewhere().await;
        r.drop_connection();
        r.probe(Duration::from_secs(10)).await.unwrap();
        assert_eq!(link_json(laptop.path())["via"], "relay");
        assert!(mark.exists(), "direct-failed");
        // Back on its address, and 5 minutes later: direct again, and the mark goes.
        w.stop_connector().await;
        w.start_connector().await;
        let old = std::time::SystemTime::now() - Duration::from_secs(301);
        std::fs::File::options().write(true).open(&mark).unwrap().set_modified(old).unwrap();
        r.drop_connection();
        r.probe(Duration::from_secs(10)).await.unwrap();
        assert_eq!(link_json(laptop.path())["via"], "direct");
        assert!(!mark.exists(), "a direct success forgets the failure");
    }

    /// The daemon's connector.sock moved aside and a forwarder in its place. `stall` stops every
    /// session open now from passing on what the connector sends (the daemon's reader as if
    /// stuck); sessions opened later forward as usual.
    struct StallingSock {
        open: Arc<Mutex<Vec<Arc<AtomicBool>>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for StallingSock {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl StallingSock {
        fn start(root: &std::path::Path) -> StallingSock {
            let sock = crate::worker::daemon::connector_socket_path(root);
            let real = sock.with_extension("real");
            std::fs::rename(&sock, &real).unwrap();
            let l = tokio::net::UnixListener::bind(&sock).unwrap();
            let open: Arc<Mutex<Vec<Arc<AtomicBool>>>> = Arc::default();
            let task = tokio::spawn({
                let open = open.clone();
                async move {
                    let mut sessions = tokio::task::JoinSet::new();
                    while let Ok((c, _)) = l.accept().await {
                        let stalled = Arc::new(AtomicBool::new(false));
                        open.lock().unwrap().push(stalled.clone());
                        let real = real.clone();
                        sessions.spawn(async move {
                            let Ok(d) = tokio::net::UnixStream::connect(&real).await else { return };
                            let ((mut cr, mut cw), (mut dr, mut dw)) = (c.into_split(), d.into_split());
                            let up = async {
                                let mut buf = vec![0u8; 64 << 10];
                                while let Ok(n) = cr.read(&mut buf).await {
                                    if n == 0 {
                                        break;
                                    }
                                    if stalled.load(Ordering::SeqCst) {
                                        std::future::pending::<()>().await;
                                    }
                                    if dw.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                }
                                let _ = dw.shutdown().await;
                                std::future::pending::<()>().await
                            };
                            // The session ends (both sides closed) with this direction.
                            tokio::select! {
                                _ = up => {}
                                _ = tokio::io::copy(&mut dr, &mut cw) => {}
                            }
                        });
                    }
                }
            });
            StallingSock { open, task }
        }

        fn stall(&self) {
            for s in self.open.lock().unwrap().drain(..) {
                s.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Spec §6.2: a daemon that stops reading fills the connector's 8 MiB queue, the pump stops
    /// reading the relay leg, and the relay's 10 s write timeout closes the pair; the laptop's
    /// reconnect follows the job on from its last seq (spec §12 "a stalled daemon reader").
    // Multi-threaded: encoding the 20 MiB line blocks its thread for seconds in a debug build on
    // a busy CI runner; on one thread that froze the laptop's link pings too, and the worker's
    // 2 s test silence limit closed the pair before the relay's 10 s write timeout could.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_full_daemon_queue_is_closed_by_the_relays_write_timeout_and_the_job_resumes() {
        let (laptop, w) = laptop_and_worker().await;
        let sock = StallingSock::start(w.root.path());
        let r = executor(laptop.path(), entry(&w, false, true));
        let want = lines(400); // 20 s: lines keep the laptop's link alive through the stall
        let seen = Mutex::new(Vec::new());
        let (out, (took, old)) = job_with(&r, "op-full", &want, 50, &seen, async {
            until("20 lines", 40, || count(&seen) >= 20).await;
            let old = r.live_conn().expect("the job's connection");
            sock.stall();
            // One line of 20 MiB: more than the queue and the socket buffers on the way, yet
            // small enough that a debug build decrypts it well within 10 s (with a 96 MiB queue
            // the connection never closes). Its scaled write deadline (80 s) and the job's lines
            // keep the laptop's own limits out of it; only the relay can end the connection.
            let t = Instant::now();
            let flood = crate::worker::proto::Msg::Chunk { id: "flood".into(), seq: 0, b64: "A".repeat(20 << 20), eof: false };
            assert!(old.send(flood).await);
            until("the stalled connection closed", 40, || old.is_dead()).await;
            let took = t.elapsed();
            let at = seen.lock().unwrap().len();
            until("the job's lines on a new connection", 40, || seen.lock().unwrap().len() > at).await;
            (took, old)
        }).await;
        assert!(took >= Duration::from_secs(9) && took < Duration::from_secs(25), "closed after {took:?}: the relay's 10 s write timeout");
        assert_eq!(out.unwrap().output, Some(json!({"status": "done"})));
        assert_eq!(seen.into_inner().unwrap(), want, "every line once, in order");
        assert_eq!(transcript(laptop.path(), "job-1"), joined(&want));
        assert!(!Arc::ptr_eq(&old, &r.live_conn().unwrap()));
    }

    /// Spec §12 acceptance 7, in-process: a revoked machine token takes the worker offline at the next snapshot;
    /// a new token through `relay token` brings it back on the same room, the pairing untouched.
    #[tokio::test]
    async fn a_revoked_machine_token_takes_the_worker_offline_until_a_new_token_on_the_same_room() {
        let org = dat_org::testing::TestOrg::start().await;
        let (mut w, first) = PairedWorker::start_hosted(&org).await;
        let laptop = tempfile::tempdir().unwrap();
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let paired = entry(&w, false, true);
        let room = w.relay.clone().unwrap().1;
        // 1. A full op through the hosted relay.
        let r = executor(laptop.path(), paired.clone());
        let want = lines(5);
        let seen = Mutex::new(vec![]);
        let (out, ()) = job_with(&r, "op-1", &want, 0, &seen, async {}).await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(seen.into_inner().unwrap(), want);
        drop(r);
        // The pairing: who, which key, since when (a handshake updates only last_seen and last_hs).
        let file = crate::worker::connector::files::dir(w.root.path()).join("controllers.json");
        let pairing = || -> Vec<serde_json::Value> {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            v.as_array().unwrap().iter().map(|c| json!([c["name"], c["pubkey"], c["paired_at"]])).collect()
        };
        let controllers = pairing();
        assert_eq!(controllers.len(), 1);
        // 2. Revoked: within one snapshot the relay closes the room with 4411; the laptop sees "worker offline".
        org.revoke(&first.id, false);
        until("a 4411 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4411)).await;
        let e = open(laptop.path(), "desk", &paired).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some(), "{e:#}");
        // 3. A new token for the same machine handle; `relay token` keeps the room; the connector restarts.
        let second = org.mint_machine("w", None);
        crate::worker::connector::cli::relay_token(w.root.path(), &dat_org::wire::TokenFile::from(&second)).unwrap();
        w.stop_connector().await;
        w.start_connector().await; // waits for "connected"
        assert_eq!(crate::worker::connector::files::relay(w.root.path()).unwrap().unwrap().room().unwrap(), room, "the same room");
        let o = open(laptop.path(), "desk", &paired).await.unwrap();
        assert_eq!(o.via, Via::Relay);
        assert_eq!(pairing(), controllers, "the pairing is untouched");
    }

    #[tokio::test]
    async fn an_unreachable_org_service_keeps_open_rooms_and_refuses_a_reconnect_with_4412() {
        let mut org = dat_org::testing::TestOrg::start().await;
        let (mut w, _t) = PairedWorker::start_hosted(&org).await;
        let laptop = tempfile::tempdir().unwrap();
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        let paired = entry(&w, false, true);
        org.stop().await;
        org.clock.advance(601);
        assert!(open(laptop.path(), "desk", &paired).await.is_ok(), "the open room stays");
        w.stop_connector().await;
        w.spawn_without_waiting().await;
        until("a 4412 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4412)).await;
        let e = open(laptop.path(), "desk", &paired).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some(), "{e:#}");
        org.restart().await;
        // The connector retries every FAST.admission_retry (300 ms); the next fetch is fresh again.
        until("connected again", 5, || w.relay_state().is_some_and(|s| s["event"] == "connected")).await;
    }

    #[tokio::test]
    async fn a_quota_close_reaches_the_connector_not_the_laptop() {
        let org = dat_org::testing::TestOrg::start().await;
        // The org may own one room, and another worker of the org holds it on the same relay: this registration is
        // over the quota. (Never 0: dat-org refuses a zero quota.)
        dat_org::admin::quotas(&org.db, &org.org_id, &[("rooms_per_org".into(), 1)], org.clock.now()).unwrap();
        let (holder, _h) = PairedWorker::start_hosted(&org).await;
        let (w, _t) = PairedWorker::start_hosted_beside(&org, &holder).await;
        let laptop = tempfile::tempdir().unwrap();
        w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
        until("a 4402 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4402)).await;
        assert!(w.relay_state().unwrap()["event"].as_str().unwrap().contains("quota: rooms per org"), "{:?}", w.relay_state());
        let e = open(laptop.path(), "desk", &entry(&w, false, true)).await.err().unwrap();
        assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some(), "{e:#}");
    }
}
