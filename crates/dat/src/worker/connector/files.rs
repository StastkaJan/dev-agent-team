//! The worker's connector files, all in `<root>/data/worker` (0700), each 0600 (spec §5, §10.2).
use anyhow::{Context, Result};
use dat_remote::noise::Stamp;
use dat_remote::server::store::{self, Records};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub fn dir(root: &Path) -> PathBuf {
    root.join("data/worker")
}

pub fn key_path(root: &Path) -> PathBuf {
    dir(root).join("connector.key")
}

pub fn ctl_path(root: &Path) -> PathBuf {
    dir(root).join("connector-ctl.sock")
}

/// Held (flock) by the connector that owns connector-ctl.sock, for as long as it runs.
pub fn ctl_lock_path(root: &Path) -> PathBuf {
    dir(root).join("connector-ctl.lock")
}

pub const CONTROLLERS: &str = "controllers.json";

pub fn controllers(dir: &Path) -> Records<'_> {
    Records { dir, file: CONTROLLERS }
}

const RELAY: &str = "relay.json";
const PENDING: &str = "pairing.json";
const USED: &str = "pairing-used.json";

#[derive(Clone, Serialize, Deserialize)]
pub struct RelayCfg {
    pub url: String,
    pub secret: String,
    /// The machine token, sent only as `Authorization: Bearer` to the relay (spec §7.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// From a JSON token file (decision 1); unknown for a bare token line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<i64>,
    /// When `relay init --token-file` or `relay token` stored the token (unix s): for 2 min
    /// after, a 4411 is retried every 15 s (the relay may not have fetched it yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_set_at: Option<i64>,
}

impl RelayCfg {
    pub fn room(&self) -> Result<String> {
        dat_relay::room_of_secret(&self.secret)
            .context("relay.json's secret is malformed: run `dat worker connector relay init <url> --force`")
    }
}

/// Reads a JSON file in the worker dir; a missing file is `None`.
fn read<T: serde::de::DeserializeOwned>(root: &Path, name: &str) -> Result<Option<T>> {
    let p = dir(root).join(name);
    match std::fs::read(&p) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b).with_context(|| p.display().to_string())?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| p.display().to_string()),
    }
}

/// Atomic 0600 write; the caller holds the lock when it read first.
pub(super) fn write<T: Serialize>(root: &Path, name: &str, v: &T) -> Result<()> {
    store::ensure_dir(&dir(root))?;
    store::write_atomic(&dir(root).join(name), &serde_json::to_vec_pretty(v)?)
}

pub fn relay(root: &Path) -> Result<Option<RelayCfg>> {
    read(root, RELAY)
}

pub(super) fn write_relay(root: &Path, c: &RelayCfg) -> Result<()> {
    write(root, RELAY, c)
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pending {
    pub secret: String,
    pub exp: i64,
    pub replace: bool,
}

/// The open pairing; unexpired only.
pub fn pending(root: &Path, now: i64) -> Option<Pending> {
    read::<Pending>(root, PENDING).ok().flatten().filter(|p| now < p.exp)
}

pub fn write_pending(root: &Path, p: &Pending) -> Result<()> {
    store::ensure_dir(&dir(root))?;
    let _l = store::lock(&dir(root))?;
    write(root, PENDING, p)
}

/// Removes pairing.json under the store lock only while it still holds `secret` (expired or
/// not): a `dat worker pair` that ends never deletes the next one's code.
pub fn remove_pending_if(root: &Path, secret: &str) -> Result<()> {
    let _l = store::lock(&dir(root))?;
    match read::<Pending>(root, PENDING) {
        Ok(Some(p)) if p.secret == secret => remove_pending_locked(root),
        Ok(_) => Ok(()),
        // Not ours to judge: a file that doesn't parse holds no code of ours either.
        Err(_) => Ok(()),
    }
}

/// Removes pairing.json; the caller holds `store::lock(&dir(root))`.
pub fn remove_pending_locked(root: &Path) -> Result<()> {
    match std::fs::remove_file(dir(root).join(PENDING)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// A pairing that completed: kept until its code expires, so a retry after a lost reply is
/// answered again without asking the owner (spec §5.2).
#[derive(Clone, Serialize, Deserialize)]
pub struct Used {
    pub secret_sha256: String,
    pub key: String,
    pub exp: i64,
    pub reply: serde_json::Value,
}

/// Unexpired only.
pub fn used(root: &Path, now: i64) -> Vec<Used> {
    read::<Vec<Used>>(root, USED).ok().flatten().unwrap_or_default().into_iter().filter(|u| now < u.exp).collect()
}

/// The caller holds `store::lock(&dir(root))`. Drops expired entries.
pub fn record_used_locked(root: &Path, u: Used, now: i64) -> Result<()> {
    let mut list = used(root, now);
    list.push(u);
    write(root, USED, &list)
}

/// Drops the used records of `keys` (base64), all of them with `None`: a removed laptop's
/// retry gets no saved `paired` reply. The caller holds `store::lock(&dir(root))`.
pub fn forget_used_locked(root: &Path, keys: Option<&[String]>, now: i64) -> Result<()> {
    let list = used(root, now);
    let kept: Vec<_> = list.iter().filter(|u| keys.is_some_and(|k| !k.contains(&u.key))).cloned().collect();
    if kept.len() == list.len() {
        return Ok(());
    }
    write(root, USED, &kept)
}

/// `connector.listen` from <root>/config/local/worker/profile.yaml; none when unset.
pub fn listen(root: &Path) -> Result<Vec<String>> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(vec![]);
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    let Some(v) = doc.get("connector").and_then(|c| c.get("listen")) else { return Ok(vec![]) };
    let list: Vec<String> = serde_yaml::from_value(v.clone()).with_context(|| format!("{}: connector.listen", p.display()))?;
    for a in &list {
        a.parse::<std::net::SocketAddr>().map_err(|_| anyhow::anyhow!("connector.listen: {a:?} is not ip:port"))?;
    }
    Ok(list)
}

/// Hex SHA-256 of a pairing secret, how `Used` names it.
pub fn secret_digest(secret: &str) -> String {
    sha2::Sha256::digest(secret.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

const SKEW: u64 = 600;
const KEEP: Duration = Duration::from_secs(20 * 60);

/// IK stamps seen in the last 20 min, and the ±10 min clock window (spec §5.6). In memory only.
#[derive(Default)]
pub struct Replay {
    seen: HashMap<(Vec<u8>, Stamp), SystemTime>,
}

impl Replay {
    pub fn new() -> Replay {
        Replay::default()
    }

    pub fn check(&mut self, key: &[u8], stamp: &Stamp, now: SystemTime) -> Result<(), &'static str> {
        let secs = u64::from_be_bytes(stamp[..8].try_into().expect("8 bytes"));
        let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if secs.abs_diff(now_secs) > SKEW {
            return Err("clock skew");
        }
        self.seen.retain(|_, at| now.duration_since(*at).map_or(true, |age| age <= KEEP));
        if self.seen.contains_key(&(key.to_vec(), *stamp)) {
            return Err("replayed handshake");
        }
        self.seen.insert((key.to_vec(), *stamp), now);
        Ok(())
    }

    #[cfg(test)]
    fn seen_len(&self) -> usize {
        self.seen.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dat_remote::noise::Stamp;

    fn stamp_at(secs: u64, nanos: u32) -> Stamp {
        let mut s = [0u8; 12];
        s[..8].copy_from_slice(&secs.to_be_bytes());
        s[8..].copy_from_slice(&nanos.to_be_bytes());
        s
    }

    #[test]
    fn the_replay_window_refuses_repeats_and_skew_but_not_order() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let mut r = Replay::new();
        let k = [1u8; 32];
        assert_eq!(r.check(&k, &stamp_at(1_000_000, 5), now), Ok(()));
        assert_eq!(r.check(&k, &stamp_at(1_000_000, 5), now), Err("replayed handshake"));
        assert_eq!(r.check(&k, &stamp_at(999_999, 1), now), Ok(()), "parallel connections arrive out of order");
        assert_eq!(r.check(&[2u8; 32], &stamp_at(1_000_000, 5), now), Ok(()), "the same stamp from another key");
        assert_eq!(r.check(&k, &stamp_at(1_000_000 - 11 * 60, 0), now), Err("clock skew"), "11 minutes behind");
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 11 * 60, 0), now), Err("clock skew"), "11 minutes ahead");
        // A laptop whose clock was once ahead is not locked out once it is corrected.
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 5 * 60, 0), now), Ok(()));
        assert_eq!(r.check(&k, &stamp_at(1_000_001, 0), now), Ok(()));
        // Seen stamps are forgotten after 20 minutes.
        let later = now + std::time::Duration::from_secs(21 * 60);
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 21 * 60, 0), later), Ok(()));
        assert_eq!(r.seen_len(), 1, "older entries were purged");
    }

    #[test]
    fn pending_and_used_pairings_expire() {
        let d = tempfile::tempdir().unwrap();
        write_pending(d.path(), &Pending { secret: "s".into(), exp: 100, replace: false }).unwrap();
        assert!(pending(d.path(), 99).is_some());
        assert!(pending(d.path(), 100).is_none());
        let _l = dat_remote::server::store::lock(&dir(d.path())).unwrap();
        record_used_locked(d.path(), Used { secret_sha256: "a".into(), key: "k".into(), exp: 50, reply: serde_json::json!({}) }, 10).unwrap();
        record_used_locked(d.path(), Used { secret_sha256: "b".into(), key: "k".into(), exp: 200, reply: serde_json::json!({}) }, 60).unwrap();
        assert_eq!(used(d.path(), 60).iter().map(|u| u.secret_sha256.as_str()).collect::<Vec<_>>(), ["b"], "the expired one was dropped");
        use std::os::unix::fs::PermissionsExt;
        for f in ["pairing.json", "pairing-used.json"] {
            assert_eq!(std::fs::metadata(dir(d.path()).join(f)).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
        }
    }

    #[test]
    fn listen_comes_from_the_worker_profile() {
        let d = tempfile::tempdir().unwrap();
        assert!(listen(d.path()).unwrap().is_empty());
        let p = d.path().join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "boxes: {}\nconnector:\n  listen: [\"192.168.1.20:7790\"]\n").unwrap();
        assert_eq!(listen(d.path()).unwrap(), ["192.168.1.20:7790"]);
        std::fs::write(&p, "connector:\n  listen: [\"not an address\"]\n").unwrap();
        assert!(listen(d.path()).is_err());
    }
}
