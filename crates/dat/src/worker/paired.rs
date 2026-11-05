//! The laptop's transport to a paired worker (relay spec §4.2, §6.3, §6.5): R1b's
//! `link::open_client` with the profile entry, this laptop root's key, the hello, a 5-minute
//! memory of a dead direct address, and the failures as the typed errors of `worker`.

use super::link;
use super::{ClockSkew, KeyMismatch, Unpaired, WorkerOffline};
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
    Keypair::load_or_create(&dir.join("client.key"))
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
    let me = laptop_key(root)?;
    let eps = endpoints(root, name, p);
    let hello = link::Hello { proto: super::proto::VERSION, release: link::release(), images: super::stale::expected(root, name) };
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
            Err(classify(name, eps.relay.is_some(), e))
        }
    }
}

/// `dat worker add --update-endpoints`: one open of `p`'s endpoints as given (no direct
/// address dropped behind an old `direct-failed` mark: they are new), classified as `open`'s;
/// records nothing. The connection is closed again at once.
pub async fn try_endpoints(root: &Path, name: &str, p: &Paired) -> Result<Via> {
    let key = p.key_bytes().with_context(|| format!("worker {name}: bad paired.key"))?;
    let me = laptop_key(root)?;
    let eps = p.endpoints();
    let hello = link::Hello { proto: super::proto::VERSION, release: link::release(), images: super::stale::expected(root, name) };
    match link::open_client(&eps, &key, &me, &hello).await {
        Ok(opened) => Ok(opened.via),
        Err(e) => Err(classify(name, eps.relay.is_some(), e)),
    }
}

/// Forgets worker `name`'s direct failure (its endpoints changed).
pub fn clear_direct_failed(root: &Path, name: &str) {
    record_direct(root, name, false);
}

/// What a dial or handshake failure means (decision 4), by type: a hello refusal is the
/// worker's (`worker::refusal`); a pin that isn't the worker's is `KeyMismatch`; a 4401 by its
/// reason; a relay that turned the dial away, a daemon that isn't there, and anything else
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
            return KeyMismatch { worker: worker() }.into();
        }
        if let Some(r) = c.downcast_ref::<dat_remote::ws::Refused>() {
            return match r.0.as_str() {
                "unknown controller" => Unpaired { worker: worker() }.into(),
                "clock skew" => ClockSkew { worker: worker() }.into(),
                "key mismatch" => KeyMismatch { worker: worker() }.into(),
                // `replayed handshake`: a stamp of this laptop's seen twice, a fluke: retry.
                other => offline(format!("refused: {other}")),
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
    offline(format!("{}unreachable: {e:#}", if relay { "relay " } else { "" }))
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
}
