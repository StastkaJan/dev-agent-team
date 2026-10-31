//! The host's paired devices and pending pairing, under data/remote/.
use crate::noise::random32;
use crate::pair::PairCode;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// How long a pairing code stays valid.
pub const PAIRING_TTL: i64 = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    /// base64, 32 bytes
    pub pubkey: String,
    pub paired_at: i64,
    pub last_seen: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    secret: String,
    exp: i64,
}

/// Create `dir` (and missing parents) 0700; an existing `dir` is set to 0700.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Exclusive cross-process lock on dir/store.lock; released when the file drops.
/// Every store mutation holds it, so read-modify-write can't lose another process's change.
pub(crate) fn lock(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    ensure_dir(dir)?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(dir.join("store.lock"))?;
    f.lock()?;
    Ok(f)
}

/// Atomic write: unique temp file (0600) then rename.
pub(crate) fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        if !dir.is_dir() {
            ensure_dir(dir)?;
        }
    }
    let suffix: String = random32()[..8].iter().map(|b| format!("{b:02x}")).collect();
    let tmp = path.with_extension(format!("{}.{suffix}.tmp", std::process::id()));
    let res = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn save_devices(dir: &Path, list: &[Device]) -> Result<()> {
    write_atomic(&dir.join("devices.json"), &serde_json::to_vec_pretty(list)?)
}

/// All paired devices; a missing file is an empty list.
pub fn devices(dir: &Path) -> Result<Vec<Device>> {
    match std::fs::read(dir.join("devices.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

fn valid_name(n: &str) -> bool {
    (1..=64).contains(&n.chars().count())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-'))
}

/// Pair a device; the same name or the same key replaces the old entry.
pub fn add_device(dir: &Path, name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
    if !valid_name(name) {
        bail!("invalid device name");
    }
    let _lock = lock(dir)?;
    add_unlocked(dir, name, pubkey, now)
}

/// add_device's body; the caller holds the lock.
fn add_unlocked(dir: &Path, name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
    let d = Device { name: name.into(), pubkey: B64.encode(pubkey), paired_at: now, last_seen: None };
    let mut list = devices(dir)?;
    list.retain(|x| x.name != d.name && x.pubkey != d.pubkey);
    list.push(d.clone());
    save_devices(dir, &list)?;
    Ok(d)
}

/// Unpair by name; false if unknown.
pub fn remove_device(dir: &Path, name: &str) -> Result<bool> {
    let _lock = lock(dir)?;
    let mut list = devices(dir)?;
    let n = list.len();
    list.retain(|x| x.name != name);
    if list.len() == n {
        return Ok(false);
    }
    save_devices(dir, &list)?;
    Ok(true)
}

/// Record a connection from the device with this key.
pub fn touch_device(dir: &Path, pubkey: &[u8], now: i64) -> Result<()> {
    let key = B64.encode(pubkey);
    let _lock = lock(dir)?;
    let mut list = devices(dir)?;
    if let Some(d) = list.iter_mut().find(|d| d.pubkey == key) {
        d.last_seen = Some(now);
        save_devices(dir, &list)?;
    }
    Ok(())
}

/// New pending pairing (replaces any): writes pairing.json {secret, exp}, returns the code.
pub fn open_pairing(dir: &Path, addr: &str, host_pubkey: &[u8], now: i64, ttl_secs: i64) -> Result<PairCode> {
    let code = PairCode {
        addr: addr.into(),
        host_pubkey: B64.encode(host_pubkey),
        secret: B64.encode(random32()),
        exp: now + ttl_secs,
    };
    let p = Pending { secret: code.secret.clone(), exp: code.exp };
    let _lock = lock(dir)?;
    write_atomic(&dir.join("pairing.json"), &serde_json::to_vec(&p)?)?;
    Ok(code)
}

/// The pending secret if there is one and it hasn't expired at `now`.
pub fn pending_secret(dir: &Path, now: i64) -> Option<[u8; 32]> {
    let p: Pending = serde_json::from_slice(&std::fs::read(dir.join("pairing.json")).ok()?).ok()?;
    if now >= p.exp {
        return None;
    }
    crate::pair::key32(&p.secret)
}

/// Drop the pending pairing (cancelled).
pub fn close_pairing(dir: &Path) -> Result<()> {
    let _lock = lock(dir)?;
    remove_pairing(dir)
}

fn remove_pairing(dir: &Path) -> Result<()> {
    match std::fs::remove_file(dir.join("pairing.json")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Use the pending pairing: if its secret is still `secret` and unexpired at `now`,
/// add the device and drop the pairing, all under one store lock.
pub fn consume_pairing(dir: &Path, secret: [u8; 32], name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
    if !valid_name(name) {
        bail!("invalid device name");
    }
    let _lock = lock(dir)?;
    if pending_secret(dir, now) != Some(secret) {
        bail!("pairing code already used or expired");
    }
    let d = add_unlocked(dir, name, pubkey, now)?;
    remove_pairing(dir)?;
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_are_added_replaced_and_removed() {
        let d = tempfile::tempdir().unwrap();
        assert!(devices(d.path()).unwrap().is_empty());
        add_device(d.path(), "pixel", &[1; 32], 10).unwrap();
        add_device(d.path(), "tab", &[2; 32], 11).unwrap();
        add_device(d.path(), "pixel", &[3; 32], 12).unwrap(); // re-pair: new key
        add_device(d.path(), "pixel 2", &[2; 32], 13).unwrap(); // same key, new name
        let names: Vec<_> = devices(d.path()).unwrap().into_iter().map(|x| x.name).collect();
        assert_eq!(names, ["pixel", "pixel 2"]);
        touch_device(d.path(), &[3; 32], 20).unwrap();
        assert_eq!(devices(d.path()).unwrap()[0].last_seen, Some(20));
        assert!(remove_device(d.path(), "pixel").unwrap());
        assert!(!remove_device(d.path(), "pixel").unwrap());
        assert!(add_device(d.path(), "a/b", &[4; 32], 1).is_err());
        assert!(add_device(d.path(), "", &[4; 32], 1).is_err());
    }

    #[test]
    fn a_pairing_is_single_and_expires() {
        let d = tempfile::tempdir().unwrap();
        assert!(pending_secret(d.path(), 0).is_none());
        let a = open_pairing(d.path(), "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        let b = open_pairing(d.path(), "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        assert_ne!(a.secret, b.secret);
        assert_eq!(pending_secret(d.path(), 399), Some(b.secret_bytes()));
        assert_eq!(pending_secret(d.path(), 401), None);
        close_pairing(d.path()).unwrap();
        assert_eq!(pending_secret(d.path(), 100), None);
        assert_eq!((b.addr.as_str(), b.exp, b.host_key()), ("h:1", 400, [7; 32]));
    }

    #[test]
    fn a_touch_waiting_on_the_lock_does_not_bring_a_removed_device_back() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        add_device(&dir, "pixel", &[1; 32], 1).unwrap();
        let held = lock(&dir).unwrap();
        let touch = std::thread::spawn({ let dir = dir.clone(); move || touch_device(&dir, &[1; 32], 2) });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!touch.is_finished(), "touch waits for the lock");
        let mut list = devices(&dir).unwrap();
        list.retain(|x| x.name != "pixel");
        save_devices(&dir, &list).unwrap();
        drop(held);
        touch.join().unwrap().unwrap();
        assert!(devices(&dir).unwrap().is_empty(), "removed stays removed");
    }

    #[test]
    fn concurrent_remove_add_and_touch_keep_the_file_consistent() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        add_device(&dir, "pixel", &[1; 32], 1).unwrap();
        let churn = std::thread::spawn({ let dir = dir.clone(); move || for i in 0..100 {
            assert!(remove_device(&dir, "pixel").unwrap());
            assert!(devices(&dir).unwrap().is_empty());
            add_device(&dir, "pixel", &[1; 32], i).unwrap();
        } });
        let toucher = std::thread::spawn({ let dir = dir.clone(); move || for i in 0..300 { touch_device(&dir, &[1; 32], i).unwrap() } });
        churn.join().unwrap();
        toucher.join().unwrap();
        let list = devices(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "pixel");
    }

    #[test]
    fn the_remote_dir_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("data/remote");
        add_device(&dir, "pixel", &[1; 32], 1).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_dir(&dir).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700, "an existing dir is tightened");
    }

    #[test]
    fn a_pairing_is_consumed_once_with_its_own_secret() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let c = open_pairing(&dir, "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        assert!(consume_pairing(&dir, [9; 32], "x", &[1; 32], 100).is_err(), "wrong secret");
        assert!(consume_pairing(&dir, c.secret_bytes(), "x", &[1; 32], 400).is_err(), "expired");
        let s = c.secret_bytes();
        let racers: Vec<_> = (0..2u8)
            .map(|i| { let dir = dir.clone(); std::thread::spawn(move || consume_pairing(&dir, s, &format!("p{i}"), &[i + 1; 32], 101).is_ok()) })
            .collect();
        let wins = racers.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(wins, 1, "exactly one pairs");
        assert_eq!(devices(&dir).unwrap().len(), 1);
        assert_eq!(pending_secret(&dir, 101), None);
    }

    #[test]
    fn files_are_private_and_leave_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        add_device(d.path(), "pixel", &[1; 32], 1).unwrap();
        open_pairing(d.path(), "h:1", &[7; 32], 1, PAIRING_TTL).unwrap();
        for f in ["devices.json", "pairing.json"] {
            let m = std::fs::metadata(d.path().join(f)).unwrap().permissions().mode();
            assert_eq!(m & 0o777, 0o600, "{f}");
        }
        let names: Vec<_> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")), "{names:?}");
        assert_eq!(names.len(), 3, "devices, pairing, store.lock: {names:?}");
    }
}
