//! Blobs a laptop uploads to this worker (spec §4): `data/worker/blobs/<id>` and `<id>.meta`
//! (`{owner, size, sha256}`), `<id>.part` while it arrives. A result too large for one RPC line
//! is stored in its op's dir instead (`OpStore::blob_path`) and goes with the op.

use crate::worker::proto::BlobRef;
use anyhow::{anyhow, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A finished blob nobody took, or a part nobody finished, goes after this long.
const STALE_SECS: i64 = 3600;

pub fn dir(root: &Path) -> PathBuf {
    root.join("data/worker/blobs")
}

/// A blob arriving: streamed to `<id>.part` (0600), counted and hashed. Dropped unfinished, the
/// part goes: a dropped connection or a stalled laptop leaves nothing.
pub struct Incoming {
    want: BlobRef,
    owner: String,
    part: PathBuf,
    file: std::fs::File,
    hasher: Sha256,
    got: u64,
    done: bool,
}

impl Incoming {
    pub fn create(root: &Path, want: &BlobRef, owner: &str) -> Result<Incoming> {
        want.check()?;
        let d = dir(root);
        std::fs::create_dir_all(&d)?;
        let part = d.join(format!("{}.part", want.id));
        ensure!(!d.join(&want.id).exists() && !d.join(format!("{}.meta", want.id)).exists(), "blob {}: already present", want.id);
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
            .with_context(|| format!("blob {}: already arriving or present", want.id))?;
        Ok(Incoming { want: want.clone(), owner: owner.into(), part, file, hasher: Sha256::new(), got: 0, done: false })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.got += bytes.len() as u64;
        ensure!(self.got <= self.want.size, "blob {}: more than the declared {} bytes", self.want.id, self.want.size);
        self.hasher.update(bytes);
        self.file.write_all(bytes)?;
        Ok(())
    }

    /// Complete and digest-checked: renamed into place, then its meta, which `take` needs: a
    /// crash in between leaves a blob nobody can take, for the hourly sweep. Disk work: call it
    /// off the async runtime.
    pub fn finish(mut self) -> Result<()> {
        ensure!(self.got == self.want.size, "blob {}: {} of {} bytes", self.want.id, self.got, self.want.size);
        let digest: String = std::mem::take(&mut self.hasher).finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(digest == self.want.sha256, "blob {}: digest mismatch", self.want.id);
        self.file.sync_all()?;
        let d = self.part.parent().expect("in the blob dir").to_path_buf();
        let blob = d.join(&self.want.id);
        std::fs::rename(&self.part, &blob)?;
        self.done = true;
        let meta = serde_json::json!({"owner": self.owner, "size": self.want.size, "sha256": self.want.sha256});
        if let Err(e) = crate::worker::ops::write_atomic(&d.join(format!("{}.meta", self.want.id)), &meta.to_string()) {
            let _ = std::fs::remove_file(&blob);
            return Err(e);
        }
        Ok(())
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// A blob this worker makes for `owner` to fetch with `blob_get {"blob": …}` (an MCP request
/// body over 1 MiB). Taken once; unclaimed ones go with the hourly sweep.
pub fn store(root: &Path, r: &BlobRef, owner: &str, bytes: &[u8]) -> Result<()> {
    let mut inc = Incoming::create(root, r, owner)?;
    inc.write(bytes)?;
    inc.finish()
}

/// Blob `r`'s bytes for `owner`, checked again, then deleted: a job input is read once. Disk
/// work: call it off the async runtime.
pub fn take(root: &Path, r: &BlobRef, owner: &str) -> Result<Vec<u8>> {
    r.check()?;
    let d = dir(root);
    let meta = std::fs::read_to_string(d.join(format!("{}.meta", r.id)))
        .map_err(|_| anyhow!("blob {}: not on this worker (expired or never finished)", r.id))?;
    let meta: serde_json::Value = serde_json::from_str(&meta)?;
    ensure!(meta["owner"] == owner, "blob {}: not yours", r.id);
    let bytes = std::fs::read(d.join(&r.id))?;
    ensure!(
        bytes.len() as u64 == r.size && crate::worker::proto::sha256_hex(&bytes) == r.sha256,
        "blob {}: digest mismatch",
        r.id
    );
    let _ = std::fs::remove_file(d.join(&r.id));
    let _ = std::fs::remove_file(d.join(format!("{}.meta", r.id)));
    Ok(bytes)
}

/// Hourly: parts and unclaimed blobs older than an hour.
pub fn sweep(root: &Path, now: i64) {
    let Ok(rd) = std::fs::read_dir(dir(root)) else { return };
    for e in rd.flatten() {
        let old = e
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|t| now.saturating_sub(t.as_secs() as i64) > STALE_SECS);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// At daemon start: a crashed daemon's unfinished parts. Finished blobs stay for the hourly
/// sweep, so a restart between an upload and its job's start keeps the input (spec §4).
pub fn drop_parts(root: &Path) {
    let Ok(rd) = std::fs::read_dir(dir(root)) else { return };
    for e in rd.flatten() {
        if e.path().extension().is_some_and(|x| x == "part") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::proto::BlobRef;

    #[test]
    fn a_blob_is_taken_once_by_its_owner_with_its_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b1", b"payload");
        let mut inc = Incoming::create(tmp.path(), &r, "laptop-a").unwrap();
        inc.write(b"pay").unwrap();
        inc.write(b"load").unwrap();
        inc.finish().unwrap();
        assert!(take(tmp.path(), &r, "laptop-b").unwrap_err().to_string().contains("not yours"));
        assert_eq!(take(tmp.path(), &r, "laptop-a").unwrap(), b"payload");
        assert!(take(tmp.path(), &r, "laptop-a").is_err(), "taken once");
    }

    #[test]
    fn a_wrong_digest_or_size_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef { sha256: "0".repeat(64), ..BlobRef::of("b2", b"abc") };
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"abc").unwrap();
        assert!(inc.finish().unwrap_err().to_string().contains("digest"));
        let r = BlobRef::of("b3", b"abc");
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        assert!(inc.write(b"abcd").is_err(), "more than declared");
        drop(inc);
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"ab").unwrap();
        drop(inc); // a dropped connection: the op is aborted mid-upload
        assert_eq!(std::fs::read_dir(dir(tmp.path())).unwrap().count(), 0, "no part, no blob");
    }

    #[test]
    fn sweep_drops_hour_old_blobs_and_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b4", b"x");
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"x").unwrap();
        inc.finish().unwrap();
        sweep(tmp.path(), crate::db::now() + 30);
        assert!(dir(tmp.path()).join("b4").exists(), "fresh");
        sweep(tmp.path(), crate::db::now() + 3601);
        assert_eq!(std::fs::read_dir(dir(tmp.path())).unwrap().count(), 0);
    }

    #[test]
    fn a_finished_blob_is_never_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b7", b"mine");
        let mut inc = Incoming::create(tmp.path(), &r, "laptop-a").unwrap();
        inc.write(b"mine").unwrap();
        inc.finish().unwrap();
        let other = BlobRef::of("b7", b"evil");
        assert!(Incoming::create(tmp.path(), &other, "laptop-b").is_err(), "the id is taken");
        assert_eq!(take(tmp.path(), &r, "laptop-a").unwrap(), b"mine");
    }

    #[test]
    fn a_restart_drops_parts_but_keeps_finished_blobs() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b5", b"done");
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"done").unwrap();
        inc.finish().unwrap();
        let mut crashed = Incoming::create(tmp.path(), &BlobRef::of("b6", b"half"), "l").unwrap();
        crashed.write(b"ha").unwrap();
        std::mem::forget(crashed); // the daemon died mid-upload: its Drop never ran
        assert!(dir(tmp.path()).join("b6.part").exists());
        drop_parts(tmp.path());
        assert!(!dir(tmp.path()).join("b6.part").exists());
        assert_eq!(take(tmp.path(), &r, "l").unwrap(), b"done", "an upload awaiting its job survives a restart");
    }
}
