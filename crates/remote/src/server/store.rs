//! The host's paired devices and pending pairing, under data/remote/.
use crate::noise::random32;
use crate::pair::PairCode;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How long a pairing code stays valid.
pub const PAIRING_TTL: i64 = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
    pub name: String,
    /// base64, 32 bytes
    pub pubkey: String,
    pub paired_at: i64,
    pub last_seen: Option<i64>,
    /// Hex stamp of the newest accepted handshake; older ones are replays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_hs: Option<String>,
}

/// A stamp as stored in `last_hs`.
pub fn stamp_hex(s: &crate::noise::Stamp) -> String {
    s.iter().map(|b| format!("{b:02x}")).collect()
}

/// `last_hs` back to a stamp; None if malformed.
pub fn stamp_from_hex(h: &str) -> Option<crate::noise::Stamp> {
    if h.len() != 24 || !h.is_ascii() {
        return None;
    }
    let mut s = [0u8; 12];
    for (i, b) in s.iter_mut().enumerate() {
        *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(s)
}

#[derive(Serialize, Deserialize)]
struct Pending {
    secret: String,
    exp: i64,
}

/// Create `dir` (and missing parents) 0700; an existing `dir` is set to 0700.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Exclusive cross-process lock on dir/store.lock; released when the file drops.
/// Every store mutation holds it, so read-modify-write can't lose another process's change.
pub fn lock(dir: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    ensure_dir(dir)?;
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("store.lock"))?;
    f.lock()?;
    Ok(f)
}

/// Atomic write: unique temp file (0600) then rename.
pub fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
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
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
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

/// The phones' paired-key file.
pub const DEVICES: &str = "devices.json";

/// A list of paired keys in `dir/<file>` (devices.json for phones, controllers.json for a
/// worker's controllers), under the directory's store.lock.
#[derive(Clone, Copy, Debug)]
pub struct Records<'a> {
    pub dir: &'a Path,
    pub file: &'static str,
}

impl Records<'_> {
    fn path(&self) -> PathBuf {
        self.dir.join(self.file)
    }

    fn save(&self, list: &[Device]) -> Result<()> {
        write_atomic(&self.path(), &serde_json::to_vec_pretty(list)?)
    }

    /// All keys in the file; a missing file is an empty list.
    pub fn list(&self) -> Result<Vec<Device>> {
        match std::fs::read(self.path()) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
}

/// All paired devices; a missing file is an empty list.
pub fn devices(dir: &Path) -> Result<Vec<Device>> {
    Records { dir, file: DEVICES }.list()
}

/// Longest stored device name, in chars.
const NAME_MAX: usize = 64;

/// ASCII base of a common Czech or Western European letter (lowercase in, lowercase out).
fn ascii_base(c: char) -> Option<&'static str> {
    Some(match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ą' => "a",
        'č' | 'ç' | 'ć' => "c",
        'ď' => "d",
        'é' | 'è' | 'ê' | 'ë' | 'ě' | 'ę' => "e",
        'í' | 'ì' | 'î' | 'ï' => "i",
        'ľ' | 'ĺ' | 'ł' => "l",
        'ň' | 'ñ' | 'ń' => "n",
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ő' => "o",
        'ř' | 'ŕ' => "r",
        'š' | 'ś' => "s",
        'ť' => "t",
        'ú' | 'ù' | 'û' | 'ü' | 'ů' | 'ű' => "u",
        'ý' | 'ÿ' => "y",
        'ž' | 'ź' | 'ż' => "z",
        'æ' => "ae",
        'œ' => "oe",
        'ß' => "ss",
        _ => return None,
    })
}

/// A device name the store keeps: letters with diacritics → ASCII, anything outside
/// `[A-Za-z0-9 ._-]` → `-`, runs of `-` collapsed, trimmed, at most 64 chars; empty → `phone`.
pub fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let mapped = if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-') {
            c.to_string()
        } else {
            let lower = c.to_lowercase().next().unwrap_or(c);
            match ascii_base(lower) {
                Some(b) if c != lower => b.to_ascii_uppercase(),
                Some(b) => b.to_string(),
                None => "-".into(),
            }
        };
        for m in mapped.chars() {
            if !(m == '-' && out.ends_with('-')) {
                out.push(m);
            }
        }
    }
    let trim = |s: &str| {
        s.trim_matches(|c: char| c == '-' || c.is_whitespace())
            .to_string()
    };
    let name = trim(&trim(&out).chars().take(NAME_MAX).collect::<String>());
    if name.is_empty() {
        "phone".into()
    } else {
        name
    }
}

/// `name`, or `name 2`, `name 3`… when another key already has it.
fn unique_name(list: &[Device], name: &str, pubkey: &str) -> String {
    let taken = |n: &str| list.iter().any(|d| d.name == n && d.pubkey != pubkey);
    if !taken(name) {
        return name.into();
    }
    (2..)
        .map(|i| {
            let suffix = format!(" {i}");
            let base: String = name.chars().take(NAME_MAX - suffix.len()).collect();
            format!("{}{suffix}", base.trim_end())
        })
        .find(|n| !taken(n))
        .expect("some suffix is free")
}

impl Records<'_> {
    /// Pair a key under its sanitized name, taking the lock. The same key replaces its own
    /// entry; a name another key has gets a ` 2`, ` 3`… suffix. Returns the stored entry.
    pub fn add(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
        let _lock = lock(self.dir)?;
        self.add_locked(name, pubkey, now)
    }

    /// `add`'s body; the caller holds lock(dir).
    pub fn add_locked(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
        let key = B64.encode(pubkey);
        let mut list = self.list()?;
        let name = unique_name(&list, &sanitize_name(name), &key);
        // A re-pair keeps the replay floor: an old captured handshake stays old.
        let last_hs = list
            .iter()
            .find(|x| x.pubkey == key)
            .and_then(|x| x.last_hs.clone());
        let d = Device {
            name,
            pubkey: key,
            paired_at: now,
            last_seen: None,
            last_hs,
        };
        list.retain(|x| x.pubkey != d.pubkey);
        list.push(d.clone());
        self.save(&list)?;
        Ok(d)
    }

    /// Unpair by name, taking the lock; false if unknown.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let _lock = lock(self.dir)?;
        let mut list = self.list()?;
        let n = list.len();
        list.retain(|x| x.name != name);
        if list.len() == n {
            return Ok(false);
        }
        self.save(&list)?;
        Ok(true)
    }

    /// Unpair by public key, taking the lock; false if unknown.
    pub fn remove_key(&self, pubkey: &[u8]) -> Result<bool> {
        let _lock = lock(self.dir)?;
        self.remove_key_locked(pubkey)
    }

    /// `remove_key`'s body; the caller holds lock(dir).
    pub fn remove_key_locked(&self, pubkey: &[u8]) -> Result<bool> {
        let key = B64.encode(pubkey);
        let mut list = self.list()?;
        let n = list.len();
        list.retain(|x| x.pubkey != key);
        if list.len() == n {
            return Ok(false);
        }
        self.save(&list)?;
        Ok(true)
    }

    /// Record a connection from the key and its handshake stamp (kept if newer), taking
    /// the lock.
    pub fn touch(&self, pubkey: &[u8], now: i64, stamp: crate::noise::Stamp) -> Result<()> {
        let key = B64.encode(pubkey);
        let _lock = lock(self.dir)?;
        let mut list = self.list()?;
        if let Some(d) = list.iter_mut().find(|d| d.pubkey == key) {
            d.last_seen = Some(now);
            if d.last_hs
                .as_deref()
                .and_then(stamp_from_hex)
                .is_none_or(|old| stamp > old)
            {
                d.last_hs = Some(stamp_hex(&stamp));
            }
            self.save(&list)?;
        }
        Ok(())
    }
}

/// Pair a device under its sanitized name (see `Records::add`).
pub fn add_device(dir: &Path, name: &str, pubkey: &[u8], now: i64) -> Result<Device> {
    Records { dir, file: DEVICES }.add(name, pubkey, now)
}

/// Unpair by name; false if unknown.
pub fn remove_device(dir: &Path, name: &str) -> Result<bool> {
    Records { dir, file: DEVICES }.remove(name)
}

/// Record a connection from the device with this key and its handshake stamp.
pub fn touch_device(dir: &Path, pubkey: &[u8], now: i64, stamp: crate::noise::Stamp) -> Result<()> {
    Records { dir, file: DEVICES }.touch(pubkey, now, stamp)
}

/// New pending pairing (replaces any): writes pairing.json {secret, exp}, returns the code.
pub fn open_pairing(
    dir: &Path,
    addr: &str,
    host_pubkey: &[u8],
    now: i64,
    ttl_secs: i64,
) -> Result<PairCode> {
    let code = PairCode {
        addr: addr.into(),
        host_pubkey: B64.encode(host_pubkey),
        secret: B64.encode(random32()),
        exp: now + ttl_secs,
        relay: None,
        room: None,
    };
    let p = Pending {
        secret: code.secret.clone(),
        exp: code.exp,
    };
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
pub fn consume_pairing(
    dir: &Path,
    secret: [u8; 32],
    name: &str,
    pubkey: &[u8],
    now: i64,
) -> Result<Device> {
    let _lock = lock(dir)?;
    if pending_secret(dir, now) != Some(secret) {
        bail!("pairing code already used or expired");
    }
    let d = Records { dir, file: DEVICES }.add_locked(name, pubkey, now)?;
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
        let name = |n: &str, k: u8| add_device(d.path(), n, &[k; 32], 10).unwrap().name;
        assert_eq!(name("pixel", 1), "pixel");
        assert_eq!(name("tab", 2), "tab");
        assert_eq!(
            name("pixel", 3),
            "pixel 2",
            "another key's name is not taken over"
        );
        assert_eq!(name("pixel", 4), "pixel 3");
        assert_eq!(name("pixel", 1), "pixel", "the same key re-pairs in place");
        assert_eq!(name("phone", 2), "phone", "same key, new name");
        let names: Vec<_> = devices(d.path())
            .unwrap()
            .into_iter()
            .map(|x| x.name)
            .collect();
        assert_eq!(names, ["pixel 2", "pixel 3", "pixel", "phone"]);
        touch_device(d.path(), &[3; 32], 20, [5; 12]).unwrap();
        touch_device(d.path(), &[3; 32], 21, [4; 12]).unwrap();
        let first = &devices(d.path()).unwrap()[0];
        assert_eq!(
            (first.last_seen, first.last_hs.as_deref()),
            (Some(21), Some("050505050505050505050505")),
            "the stamp only moves forward"
        );
        assert_eq!(
            stamp_from_hex(first.last_hs.as_ref().unwrap()),
            Some([5; 12])
        );
        add_device(d.path(), "pixel", &[3; 32], 22).unwrap();
        assert_eq!(
            devices(d.path())
                .unwrap()
                .last()
                .unwrap()
                .last_hs
                .as_deref(),
            Some("050505050505050505050505"),
            "a re-pair keeps it"
        );
        assert!(remove_device(d.path(), "pixel 2").unwrap());
        assert!(!remove_device(d.path(), "pixel 2").unwrap());
        assert_eq!(name("a/b", 5), "a-b");
        assert_eq!(name("", 6), "phone 2");
    }

    #[test]
    fn device_names_are_sanitized_not_refused() {
        for (raw, want) in [
            ("Mášův Pixel", "Masuv Pixel"),
            ("Pixel's phone", "Pixel-s phone"),
            ("ŽLUŤOUČKÝ kůň", "ZLUTOUCKY kun"),
            ("Straße Œuvre", "Strasse OEuvre"),
            ("a//b", "a-b"),
            ("  --📱--  ", "phone"),
            ("", "phone"),
            ("ok_name-1.2", "ok_name-1.2"),
        ] {
            assert_eq!(sanitize_name(raw), want, "{raw}");
        }
        assert_eq!(sanitize_name(&"x".repeat(100)), "x".repeat(64));
        let d = tempfile::tempdir().unwrap();
        add_device(d.path(), &"x".repeat(64), &[1; 32], 1).unwrap();
        assert_eq!(
            add_device(d.path(), &"x".repeat(64), &[2; 32], 1)
                .unwrap()
                .name,
            format!("{} 2", "x".repeat(62))
        );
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
        assert_eq!(
            (b.addr.as_str(), b.exp, b.host_key()),
            ("h:1", 400, [7; 32])
        );
    }

    #[test]
    fn a_touch_waiting_on_the_lock_does_not_bring_a_removed_device_back() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        add_device(&dir, "pixel", &[1; 32], 1).unwrap();
        let held = lock(&dir).unwrap();
        let touch = std::thread::spawn({
            let dir = dir.clone();
            move || touch_device(&dir, &[1; 32], 2, [0; 12])
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!touch.is_finished(), "touch waits for the lock");
        let mut list = devices(&dir).unwrap();
        list.retain(|x| x.name != "pixel");
        Records { dir: &dir, file: DEVICES }.save(&list).unwrap();
        drop(held);
        touch.join().unwrap().unwrap();
        assert!(devices(&dir).unwrap().is_empty(), "removed stays removed");
    }

    #[test]
    fn concurrent_remove_add_and_touch_keep_the_file_consistent() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        add_device(&dir, "pixel", &[1; 32], 1).unwrap();
        let churn = std::thread::spawn({
            let dir = dir.clone();
            move || {
                for i in 0..100 {
                    assert!(remove_device(&dir, "pixel").unwrap());
                    assert!(devices(&dir).unwrap().is_empty());
                    add_device(&dir, "pixel", &[1; 32], i).unwrap();
                }
            }
        });
        let toucher = std::thread::spawn({
            let dir = dir.clone();
            move || {
                for i in 0..300 {
                    touch_device(&dir, &[1; 32], i, [0; 12]).unwrap()
                }
            }
        });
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
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_dir(&dir).unwrap();
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "an existing dir is tightened"
        );
    }

    #[test]
    fn a_pairing_is_consumed_once_with_its_own_secret() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().to_path_buf();
        let c = open_pairing(&dir, "h:1", &[7; 32], 100, PAIRING_TTL).unwrap();
        assert!(
            consume_pairing(&dir, [9; 32], "x", &[1; 32], 100).is_err(),
            "wrong secret"
        );
        assert!(
            consume_pairing(&dir, c.secret_bytes(), "x", &[1; 32], 400).is_err(),
            "expired"
        );
        let s = c.secret_bytes();
        let racers: Vec<_> = (0..2u8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    consume_pairing(&dir, s, &format!("p{i}"), &[i + 1; 32], 101).is_ok()
                })
            })
            .collect();
        let wins = racers
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(wins, 1, "exactly one pairs");
        assert_eq!(devices(&dir).unwrap().len(), 1);
        assert_eq!(pending_secret(&dir, 101), None);
    }

    #[test]
    fn records_are_kept_per_file_in_one_directory() {
        let d = tempfile::tempdir().unwrap();
        let phones = Records {
            dir: d.path(),
            file: DEVICES,
        };
        let ctl = Records {
            dir: d.path(),
            file: "controllers.json",
        };
        ctl.add("laptop", &[7; 32], 5).unwrap();
        assert!(
            phones.list().unwrap().is_empty(),
            "controllers never show up as phones"
        );
        assert!(devices(d.path()).unwrap().is_empty());
        assert_eq!(ctl.list().unwrap()[0].name, "laptop");
        ctl.touch(&[7; 32], 9, [1; 12]).unwrap();
        assert_eq!(ctl.list().unwrap()[0].last_seen, Some(9));
        assert!(ctl.remove("laptop").unwrap());
        assert!(d.path().join("controllers.json").exists());
        assert!(!d.path().join(DEVICES).exists());
    }

    #[test]
    fn files_are_private_and_leave_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        add_device(d.path(), "pixel", &[1; 32], 1).unwrap();
        open_pairing(d.path(), "h:1", &[7; 32], 1, PAIRING_TTL).unwrap();
        for f in ["devices.json", "pairing.json"] {
            let m = std::fs::metadata(d.path().join(f))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600, "{f}");
        }
        let names: Vec<_> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names.iter().all(|n| !n.to_string_lossy().ends_with(".tmp")),
            "{names:?}"
        );
        assert_eq!(names.len(), 3, "devices, pairing, store.lock: {names:?}");
    }

    #[test]
    fn records_are_removed_by_key_too() {
        let d = tempfile::tempdir().unwrap();
        let ctl = Records {
            dir: d.path(),
            file: "controllers.json",
        };
        ctl.add("a", &[1; 32], 1).unwrap();
        ctl.add("b", &[2; 32], 1).unwrap();
        assert!(ctl.remove_key(&[1; 32]).unwrap());
        assert!(!ctl.remove_key(&[1; 32]).unwrap());
        let names: Vec<_> = ctl.list().unwrap().into_iter().map(|x| x.name).collect();
        assert_eq!(names, ["b"]);
    }
}
