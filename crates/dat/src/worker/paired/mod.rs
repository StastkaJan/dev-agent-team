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
    let hello = link::Hello { release: link::release(), images: super::stale::expected(root, name),
        arch: Some(std::env::consts::ARCH.into()), ..link::Hello::ours() };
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
    let hello = link::Hello { release: link::release(), images: super::stale::expected(root, name),
        arch: Some(std::env::consts::ARCH.into()), ..link::Hello::ours() };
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
mod tests;
