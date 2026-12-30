//! `files:` for boxes on a worker (spec §6.1). The laptop resolves them from its checkout and
//! ships the contents as chunks of a `box_files` op. The worker stages them in
//! `data/worker/files/<key>` (0700, named by index, never by a path the laptop sent), copies
//! them into `data/boxes/<key>/files` (0700) for a new box, and mounts each one read-only at its
//! worktree path. Each file keeps its source's mode masked with 0755: a box's non-root services
//! (the app container's own user) read it, and an `entrypoint.sh` stays executable; the 0700 dirs keep it
//! from other users of the worker host. Names, sizes and modes may be logged; contents never are.

use crate::executor::ShippedFile;
use anyhow::{ensure, Context, Result};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// One file at most: `.env`s and configs, not data.
pub const MAX_FILE_BYTES: u64 = 1 << 20;
/// Files per box.
pub const MAX_FILES: usize = 200;
pub const MAX_TOTAL_BYTES: u64 = 8 << 20;
/// The permission bits a shipped file may keep: no setuid, setgid or sticky bit, no group or
/// other write.
pub const MODE_MASK: u32 = 0o755;
const MANIFEST: &str = "manifest.json";
/// Bytes per path component (NAME_MAX) and per worktree path.
const MAX_COMPONENT_BYTES: usize = 255;
const MAX_REL_BYTES: usize = 1024;

/// `.git` in any case, and with trailing dots or spaces (which some filesystems drop).
fn is_git_dir(part: &str) -> bool {
    part.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")
}

/// Bidi embeddings, overrides and isolates, and the line and paragraph separators: they can
/// make a logged name read as something else.
fn is_spoofing(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
}

/// A worktree path a box mounts a file at: relative, plain parts only (no `..`, `.`, `.git`,
/// empty or absolute ones), at most 255 bytes a part and 1024 in all, and nothing
/// `docker run -v` would split on (`:`, `,`) or a log would misprint (controls, bidi).
pub fn check_rel(rel: &str) -> Result<()> {
    let plain = !rel.starts_with('/') && rel.len() <= MAX_REL_BYTES
        && rel.split('/').all(|p| !p.is_empty() && p != "." && p != ".." && !is_git_dir(p) && p.len() <= MAX_COMPONENT_BYTES);
    let odd = rel.starts_with(':') || rel.chars().any(|c| c.is_control() || is_spoofing(c) || c == ':' || c == ',');
    ensure!(plain && !odd, "files: {rel:?} is not a plain relative path inside the repository");
    Ok(())
}

/// Count, sizes and names of a manifest. No file may sit below another (`a` and `a/b`): their
/// mounts would collide.
pub fn check_manifest(files: &[ShippedFile]) -> Result<()> {
    ensure!(files.len() <= MAX_FILES, "files: {} files; at most {MAX_FILES} per box", files.len());
    let nested = |a: &str, b: &str| b.strip_prefix(a).is_some_and(|r| r.starts_with('/'));
    let mut total = 0u64;
    for (i, f) in files.iter().enumerate() {
        check_rel(&f.rel)?;
        ensure!(f.size <= MAX_FILE_BYTES, "files: {:?} is {} bytes; at most {MAX_FILE_BYTES} per file", f.rel, f.size);
        ensure!(f.mode & !MODE_MASK == 0 && f.mode & 0o400 != 0, "files: {:?} has mode {:o}; it must be owner-readable, within {MODE_MASK:o}", f.rel, f.mode);
        total += f.size;
        for g in &files[..i] {
            ensure!(g.rel != f.rel && !nested(&g.rel, &f.rel) && !nested(&f.rel, &g.rel), "files: {:?} and {:?} overlap", g.rel, f.rel);
        }
    }
    ensure!(total <= MAX_TOTAL_BYTES, "files: {total} bytes in all; at most {MAX_TOTAL_BYTES} per box");
    Ok(())
}

/// Laptop: reads every file once, so the sizes sent are those of the bytes shipped. Returns the
/// manifest and the contents, concatenated in manifest order.
pub fn read_for_shipping(files: &[ShippedFile]) -> Result<(Vec<ShippedFile>, Vec<u8>)> {
    // Count first, and a running total: an oversized shipment fails before it is all read.
    ensure!(files.len() <= MAX_FILES, "files: {} files; at most {MAX_FILES} per box", files.len());
    let mut manifest = Vec::with_capacity(files.len());
    let mut data = Vec::new();
    for f in files {
        check_rel(&f.rel)?;
        let meta = std::fs::symlink_metadata(&f.src).with_context(|| f.src.display().to_string())?;
        ensure!(meta.is_file(), "files: {:?} must be a regular file", f.rel);
        ensure!(meta.len() <= MAX_FILE_BYTES, "files: {:?} is {} bytes; at most {MAX_FILE_BYTES} per file", f.rel, meta.len());
        let total = data.len() as u64 + meta.len();
        ensure!(total <= MAX_TOTAL_BYTES, "files: {total} bytes in all by {:?}; at most {MAX_TOTAL_BYTES} per box", f.rel);
        let (bytes, mode) = read_regular(&f.src).with_context(|| f.src.display().to_string())?;
        manifest.push(ShippedFile { rel: f.rel.clone(), size: bytes.len() as u64, mode, src: f.src.clone() });
        data.extend_from_slice(&bytes);
    }
    check_manifest(&manifest)?;
    Ok((manifest, data))
}

/// `data/worker/files/<key>`: what the run's last `box_files` op left for its next box.
pub fn staged_dir(root: &Path, key: &str) -> Result<PathBuf> {
    crate::stack::check_key(key)?;
    Ok(root.join("data/worker/files").join(key))
}

/// `data/worker/files-peers/<key>/<repo>`: a peer's staged files, apart from the primary's.
pub fn staged_peer_dir(root: &Path, key: &str, repo: &str) -> Result<PathBuf> {
    crate::stack::check_key(key)?;
    ensure!(crate::peers::name_ok(repo), "peer {repo:?}: invalid repository name");
    Ok(root.join("data/worker/files-peers").join(key).join(repo))
}

/// The lock a key's staged files are written, removed and copied into a box under: the daemon's
/// `box_files`, teardown, forget and reap, and a worker box's `stack::ensure`. One per staging
/// dir in this process, so the daemon and its executor share it without knowing each other.
pub async fn staging_lock(staged: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Default::default);
    let lock = LOCKS.lock().unwrap().entry(staged.to_path_buf()).or_default().clone();
    lock.lock_owned().await
}

/// Reads a regular file, never through a symlink: the opened file must be the one
/// `symlink_metadata` saw. Reads at most one byte past the cap, so a file that grew is caught
/// by the caller's size checks without reading it all. Also returns `symlink_metadata`'s
/// permission bits, masked with `MODE_MASK`.
pub(crate) fn read_regular(p: &Path) -> Result<(Vec<u8>, u32)> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let link = std::fs::symlink_metadata(p)?;
    ensure!(link.is_file(), "{} is not a regular file", p.display());
    let f = std::fs::File::open(p)?;
    let meta = f.metadata()?;
    ensure!(meta.is_file() && (meta.dev(), meta.ino()) == (link.dev(), link.ino()), "{} changed while it was opened", p.display());
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_FILE_BYTES) as usize);
    f.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes, link.permissions().mode() & MODE_MASK))
}

/// Creates `p` afresh with `mode` (within `MODE_MASK`). `create_new` (O_EXCL) never follows or
/// reuses a planted symlink.
fn write_file(p: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mode = mode & MODE_MASK;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(p)
        .with_context(|| p.display().to_string())?;
    // Exactly `mode` whatever the umask; on the fd, so never through a path.
    f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Creates `p` afresh, mode 0600: dat's own files next to the shipped ones.
fn write_private(p: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(p)
        .with_context(|| p.display().to_string())?;
    // Exactly 0600 whatever the umask; on the fd, so never through a path.
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

/// A real directory, mode 0700. A symlink in its place is refused, never chmod-ed through.
fn private_dir(d: &Path) -> Result<()> {
    std::fs::create_dir_all(d).with_context(|| d.display().to_string())?;
    let meta = std::fs::symlink_metadata(d).with_context(|| d.display().to_string())?;
    ensure!(meta.is_dir(), "{} must be a directory, not a symlink", d.display());
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Names, sizes and modes only: what may be written next to the contents, and logged.
fn names(files: &[ShippedFile]) -> Vec<(String, u64, u32)> {
    files.iter().map(|f| (f.rel.clone(), f.size, f.mode)).collect()
}

/// Writes one shipment, all or nothing: file `i` of the manifest as `<i>`, plus the manifest.
/// A previous shipment of `key` is replaced; a box already made from it keeps its own copies.
pub fn stage(root: &Path, key: &str, files: &[ShippedFile], data: &[u8]) -> Result<()> {
    stage_into(root, key, staged_dir(root, key)?, files, data)
}

/// `stage` for one peer: replaces only `files-peers/<key>/<repo>`, never the primary's or
/// another peer's.
pub fn stage_peer(root: &Path, key: &str, repo: &str, files: &[ShippedFile], data: &[u8]) -> Result<()> {
    let dest = staged_peer_dir(root, key, repo)?;
    private_dir(&root.join("data/worker/files-peers"))?;
    stage_into(root, key, dest, files, data)
}

fn stage_into(root: &Path, key: &str, dest: PathBuf, files: &[ShippedFile], data: &[u8]) -> Result<()> {
    check_manifest(files)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    ensure!(data.len() as u64 == total, "files: {} bytes arrived, the manifest has {total}", data.len());
    let incoming = root.join("data/worker/files-incoming");
    private_dir(dest.parent().context("staging dir")?)?;
    private_dir(&incoming)?;
    let tmp = tempfile::Builder::new().prefix("ship-").tempdir_in(&incoming)?;
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700))?;
    let mut at = 0usize;
    for (i, f) in files.iter().enumerate() {
        let end = at + f.size as usize;
        write_file(&tmp.path().join(i.to_string()), &data[at..end], f.mode)?;
        at = end;
    }
    write_private(&tmp.path().join(MANIFEST), serde_json::to_string(&names(files))?.as_bytes())?;
    // Removes a symlink planted at `dest` itself, never what it points to.
    let _ = std::fs::remove_dir_all(&dest);
    // On failure `tmp` is dropped and removed: nothing half-written stays in files-incoming.
    std::fs::rename(tmp.path(), &dest).with_context(|| format!("stage the files of {key}"))?;
    let _ = tmp.keep();
    Ok(())
}

/// The staged files of a box, checked against the gate's manifest: (file, worktree path).
pub fn verify_staged(staged: &Path, want: &[ShippedFile]) -> Result<Vec<(PathBuf, String)>> {
    if want.is_empty() {
        return Ok(vec![]);
    }
    check_manifest(want)?;
    let text = std::fs::read_to_string(staged.join(MANIFEST))
        .context("no `files:` were shipped for this box; the laptop sends them before each gate")?;
    let have: Vec<(String, u64, u32)> = serde_json::from_str(&text).context("staged files manifest")?;
    ensure!(have == names(want), "the staged `files:` are not the ones this gate names; the laptop ships them again before the next gate");
    want.iter().enumerate().map(|(i, f)| {
        let p = staged.join(i.to_string());
        let meta = std::fs::symlink_metadata(&p).with_context(|| format!("staged {:?}", f.rel))?;
        ensure!(meta.is_file() && meta.len() == f.size && meta.permissions().mode() & 0o7777 == f.mode, "staged {:?} is damaged", f.rel);
        Ok((p, f.rel.clone()))
    }).collect()
}

/// `verify_staged`'s pairs without reading the disk, for a box that `verify_staged` checked.
pub fn staged_pairs(staged: &Path, files: &[ShippedFile]) -> Vec<(PathBuf, String)> {
    files.iter().enumerate().map(|(i, f)| (staged.join(i.to_string()), f.rel.clone())).collect()
}

/// Copies staged files into a new box's `files` dir (0700), each with its staged mode (within
/// `MODE_MASK`). The box mounts these copies, so a later shipment never changes a running box.
/// Each must be the gate's manifest entry (`want`) by name and size, or nothing is copied past it.
pub fn copy_into(staged: &[(PathBuf, String)], want: &[ShippedFile], dir: &Path) -> Result<Vec<(PathBuf, String)>> {
    ensure!(staged.len() == want.len(), "files: {} staged, the gate names {}", staged.len(), want.len());
    private_dir(dir)?;
    staged.iter().zip(want).enumerate().map(|(i, ((src, rel), w))| {
        ensure!(*rel == w.rel, "staged {rel:?} is not the gate's {:?}", w.rel);
        let dst = dir.join(i.to_string());
        let (bytes, mode) = read_regular(src).with_context(|| format!("staged {rel:?}"))?;
        ensure!(bytes.len() as u64 == w.size, "staged {rel:?} is {} bytes, the gate's manifest has {}", bytes.len(), w.size);
        // Removes a symlink planted at `dst` itself; `write_file` then creates a fresh file.
        let _ = std::fs::remove_file(&dst);
        write_file(&dst, &bytes, mode)?;
        Ok((dst, rel.clone()))
    }).collect()
}

/// Drops every half-staged shipment (`data/worker/files-incoming`). The daemon calls it at
/// start, before its socket binds, so no `stage` runs: a daemon killed partway through one
/// left it there.
pub fn sweep_incoming(root: &Path) {
    let _ = std::fs::remove_dir_all(root.join("data/worker/files-incoming"));
}

/// Drops a run's staged files, its peers' too (box teardown, forget, reap).
pub fn remove_staged(root: &Path, key: &str) {
    if let Ok(d) = staged_dir(root, key) {
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(root.join("data/worker/files-peers").join(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn f(rel: &str, size: u64) -> ShippedFile {
        ShippedFile { rel: rel.into(), size, mode: 0o600, src: PathBuf::new() }
    }

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn peer_files_stage_in_their_own_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = ([f(".env", 1)], [f("x.env", 2)]);
        stage(tmp.path(), "K-1", &a, b"P").unwrap();
        stage_peer(tmp.path(), "K-1", "c", &a, b"C").unwrap();
        stage_peer(tmp.path(), "K-1", "b", &b, b"B1").unwrap();
        // Staging peer `b` again replaces only `b`.
        stage_peer(tmp.path(), "K-1", "b", &b, b"B2").unwrap();
        let read = |d: PathBuf| std::fs::read(d.join("0")).unwrap();
        assert_eq!(read(staged_dir(tmp.path(), "K-1").unwrap()), b"P");
        assert_eq!(read(staged_peer_dir(tmp.path(), "K-1", "c").unwrap()), b"C");
        assert_eq!(read(staged_peer_dir(tmp.path(), "K-1", "b").unwrap()), b"B2");
        assert!(verify_staged(&staged_peer_dir(tmp.path(), "K-1", "b").unwrap(), &b).is_ok());
        assert!(staged_peer_dir(tmp.path(), "K-1", "../x").is_err() && staged_peer_dir(tmp.path(), "../K", "b").is_err());
        remove_staged(tmp.path(), "K-1");
        assert!(!staged_dir(tmp.path(), "K-1").unwrap().exists() && !tmp.path().join("data/worker/files-peers/K-1").exists());
    }

    #[test]
    fn names_are_plain_relative_paths() {
        for ok in [".env.local", "backend/src/a/config/config.local.yaml", "docker/app/entrypoint.sh", "-odd.txt"] {
            assert!(check_rel(ok).is_ok(), "{ok}");
        }
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a/./b", "a//b", "a/", ":(exclude)x", "a:b", "a,ro", "a\nb"] {
            assert!(check_rel(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_never_reach_git_or_spoof_a_log() {
        for bad in [".git", ".GIT", ".Git/config", "a/.git/x", ".git.", ".git ", ".git. .", "\u{202E}txt.env", "a\u{2066}b", "a\u{2028}b", "a\u{2029}b"] {
            assert!(check_rel(bad).is_err(), "{bad:?}");
        }
        for ok in [".gitignore", ".github/x", "a.git", "x/.git2"] {
            assert!(check_rel(ok).is_ok(), "{ok}");
        }
        let part = "a".repeat(255);
        assert!(check_rel(&part).is_ok());
        assert!(check_rel(&"a".repeat(256)).is_err(), "255 bytes a part");
        let long = [part.as_str(); 4].join("/"); // 1023 bytes
        let at = |extra: &str| format!("{extra}/{}", &long[2..]); // 1021 bytes after the `/`
        assert_eq!(at("bb").len(), 1024);
        assert!(check_rel(&at("bb")).is_ok(), "exactly 1024 bytes");
        assert!(check_rel(&at("bbb")).is_err(), "at most 1024 bytes in all");
        let e = check_manifest(&[f("a\u{1b}[2J", 1)]).unwrap_err().to_string();
        assert!(!e.contains('\u{1b}'), "names are printed escaped: {e}");
    }

    #[test]
    fn caps_hold_at_their_exact_edges() {
        let files = |n: usize, size: u64| (0..n).map(|i| f(&format!("f{i}"), size)).collect::<Vec<_>>();
        assert!(check_manifest(&files(MAX_FILES, 1)).is_ok());
        assert!(check_manifest(&files(MAX_FILES + 1, 1)).unwrap_err().to_string().contains("per box"));
        assert!(check_manifest(&files(8, MAX_FILE_BYTES)).is_ok(), "exactly 8 MiB");
        let mut over = files(8, MAX_FILE_BYTES);
        over.push(f("last", 1));
        assert!(check_manifest(&over).unwrap_err().to_string().contains("in all"));
    }

    #[test]
    fn the_laptop_stops_reading_at_a_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let mb = vec![b'x'; MAX_FILE_BYTES as usize];
        let src = |n: String| ShippedFile { rel: n.clone(), size: 0, mode: 0, src: tmp.path().join(n) };
        let mut all = vec![];
        for i in 0..8 {
            std::fs::write(tmp.path().join(format!("f{i}")), &mb).unwrap();
            all.push(src(format!("f{i}")));
        }
        let (_, data) = read_for_shipping(&all).unwrap();
        assert_eq!(data.len() as u64, MAX_TOTAL_BYTES, "exactly 8 MiB ships");
        std::fs::write(tmp.path().join("last"), "x").unwrap();
        all.push(src("last".into()));
        assert!(read_for_shipping(&all).unwrap_err().to_string().contains("in all"));
        // Too many files fail before any is read: these don't even exist.
        let many: Vec<ShippedFile> = (0..=MAX_FILES).map(|i| src(format!("missing{i}"))).collect();
        assert!(read_for_shipping(&many).unwrap_err().to_string().contains("per box"));
    }

    #[test]
    fn manifests_are_capped_and_never_overlap() {
        assert!(check_manifest(&[f(".env", 3), f("conf/a.yaml", MAX_FILE_BYTES)]).is_ok());
        assert!(check_manifest(&[f("a", MAX_FILE_BYTES + 1)]).unwrap_err().to_string().contains("per file"));
        let many: Vec<ShippedFile> = (0..=MAX_FILES).map(|i| f(&format!("f{i}"), 1)).collect();
        assert!(check_manifest(&many).unwrap_err().to_string().contains("per box"));
        let heavy: Vec<ShippedFile> = (0..9).map(|i| f(&format!("f{i}"), MAX_FILE_BYTES)).collect();
        assert!(check_manifest(&heavy).unwrap_err().to_string().contains("in all"));
        assert!(check_manifest(&[f("a", 1), f("a", 1)]).unwrap_err().to_string().contains("overlap"));
        assert!(check_manifest(&[f("conf", 1), f("conf/a", 1)]).unwrap_err().to_string().contains("overlap"));
        assert!(check_manifest(&[f("conf", 1), f("conf.d/a", 1)]).is_ok(), "a shared prefix is no overlap");
    }

    #[test]
    fn a_shipment_is_staged_privately_and_replaced_whole() {
        let tmp = tempfile::tempdir().unwrap();
        let files = [f(".env.local", 6), f("conf/a.yaml", 3)];
        stage(tmp.path(), "K-1", &files, b"A=1\nB=xyz").unwrap();
        let dir = staged_dir(tmp.path(), "K-1").unwrap();
        assert_eq!(dir, tmp.path().join("data/worker/files/K-1"));
        assert_eq!(std::fs::read(dir.join("0")).unwrap(), b"A=1\nB=");
        assert_eq!(std::fs::read(dir.join("1")).unwrap(), b"xyz");
        assert_eq!((mode(&dir), mode(&dir.join("0")), mode(&dir.join("1"))), (0o700, 0o600, 0o600));
        let manifest = std::fs::read_to_string(dir.join("manifest.json")).unwrap();
        assert!(manifest.contains("conf/a.yaml") && !manifest.contains("xyz"), "names and sizes only: {manifest}");
        assert_eq!(verify_staged(&dir, &files).unwrap(),
            [(dir.join("0"), ".env.local".to_string()), (dir.join("1"), "conf/a.yaml".to_string())]);
        assert_eq!(staged_pairs(&dir, &files), verify_staged(&dir, &files).unwrap());
        let e = verify_staged(&dir, &[f(".env.local", 7), f("conf/a.yaml", 3)]).unwrap_err().to_string();
        assert!(e.contains("not the ones this gate names"), "{e}");
        assert!(stage(tmp.path(), "K-1", &files, b"short").is_err(), "the bytes must match the manifest");
        stage(tmp.path(), "K-1", &[f(".env.local", 2)], b"Z=").unwrap();
        assert!(!dir.join("1").exists(), "a new shipment replaces the old one whole");
        assert!(stage(tmp.path(), "../K", &[f("a", 1)], b"x").is_err());
        assert!(verify_staged(&tmp.path().join("nothing"), &[]).unwrap().is_empty(), "no files, no staging needed");
        let e = verify_staged(&tmp.path().join("nothing"), &[f("a", 1)]).unwrap_err().to_string();
        assert!(e.contains("no `files:` were shipped"), "{e}");
        remove_staged(tmp.path(), "K-1");
        assert!(!dir.exists());
        assert_eq!(std::fs::read_dir(tmp.path().join("data/worker/files-incoming")).unwrap().count(), 0, "nothing half-written stays");
    }

    #[test]
    fn boxes_get_private_copies() {
        let tmp = tempfile::tempdir().unwrap();
        stage(tmp.path(), "K-1", &[f(".env", 3)], b"A=1").unwrap();
        let staged = verify_staged(&staged_dir(tmp.path(), "K-1").unwrap(), &[f(".env", 3)]).unwrap();
        let dir = tmp.path().join("data/boxes/K-1/files");
        let copies = copy_into(&staged, &[f(".env", 3)], &dir).unwrap();
        assert_eq!(copies, [(dir.join("0"), ".env".to_string())]);
        assert_eq!(std::fs::read(dir.join("0")).unwrap(), b"A=1");
        assert_eq!((mode(&dir), mode(&dir.join("0"))), (0o700, 0o600));
        stage(tmp.path(), "K-1", &[f(".env", 3)], b"B=2").unwrap();
        assert_eq!(std::fs::read(dir.join("0")).unwrap(), b"A=1", "a later shipment leaves a made box alone");
        // Copies are checked against the manifest themselves, not only by an earlier verify.
        let pairs = staged_pairs(&staged_dir(tmp.path(), "K-1").unwrap(), &[f(".env", 3)]);
        let e = copy_into(&pairs, &[f(".env", 4)], &tmp.path().join("b2")).unwrap_err().to_string();
        assert!(e.contains("3 bytes, the gate's manifest has 4"), "{e}");
        assert!(copy_into(&pairs, &[f(".other", 3)], &tmp.path().join("b3")).is_err(), "names must match");
        assert!(copy_into(&pairs, &[], &tmp.path().join("b4")).is_err(), "counts must match");
    }

    #[test]
    fn planted_symlinks_are_never_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        // A staged file swapped for a symlink is refused, both when verified and when copied.
        stage(tmp.path(), "K-1", &[f(".env", 3)], b"A=1").unwrap();
        let dir = staged_dir(tmp.path(), "K-1").unwrap();
        std::fs::remove_file(dir.join("0")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("0")).unwrap();
        assert!(verify_staged(&dir, &[f(".env", 4)]).is_err());
        let boxdir = tmp.path().join("box");
        assert!(copy_into(&staged_pairs(&dir, &[f(".env", 3)]), &[f(".env", 3)], &boxdir).is_err());
        // A symlink planted where a box copy goes is replaced, never written through.
        stage(tmp.path(), "K-1", &[f(".env", 3)], b"A=1").unwrap();
        std::os::unix::fs::symlink(&victim, boxdir.join("0")).unwrap();
        copy_into(&staged_pairs(&dir, &[f(".env", 3)]), &[f(".env", 3)], &boxdir).unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(std::fs::symlink_metadata(boxdir.join("0")).unwrap().is_file());
        // A symlinked staging root is refused, never chmod-ed through.
        let other = tempfile::tempdir().unwrap();
        let outside = other.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(other.path().join("data/worker")).unwrap();
        std::os::unix::fs::symlink(&outside, other.path().join("data/worker/files")).unwrap();
        assert!(stage(other.path(), "K-1", &[f(".env", 3)], b"A=1").is_err());
        assert_eq!(mode(&outside), 0o755);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn shipped_files_keep_their_source_mode_masked_0755() {
        let tmp = tempfile::tempdir().unwrap();
        let src = |n: &str, m: u32| {
            let p = tmp.path().join(n);
            std::fs::write(&p, n).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(m)).unwrap();
            ShippedFile { rel: n.into(), size: 0, mode: 0, src: p }
        };
        let all = [src("plain.env", 0o644), src("entrypoint.sh", 0o755), src("setuid.sh", 0o4755), src("shared.env", 0o666)];
        let (manifest, data) = read_for_shipping(&all).unwrap();
        assert_eq!(manifest.iter().map(|f| f.mode).collect::<Vec<_>>(), [0o644, 0o755, 0o755, 0o644]);
        stage(tmp.path(), "K-1", &manifest, &data).unwrap();
        let staged = staged_dir(tmp.path(), "K-1").unwrap();
        let boxdir = tmp.path().join("data/boxes/K-1/files");
        copy_into(&verify_staged(&staged, &manifest).unwrap(), &manifest, &boxdir).unwrap();
        for d in [&staged, &boxdir] {
            assert_eq!(mode(d), 0o700, "{} stays private to the worker user", d.display());
            let modes: Vec<u32> = (0..4).map(|i| mode(&d.join(i.to_string()))).collect();
            assert_eq!(modes, [0o644, 0o755, 0o755, 0o644], "{}", d.display());
            let raw = std::fs::metadata(d.join("2")).unwrap().permissions().mode();
            assert_eq!(raw & 0o7000, 0, "no setuid, setgid or sticky bit");
        }
        // A staged file whose mode changed no longer matches the gate.
        std::fs::set_permissions(staged.join("0"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(verify_staged(&staged, &manifest).unwrap_err().to_string().contains("damaged"));
        // The worker refuses modes a laptop could only send by hand.
        for bad in [0o4755, 0o666, 0o1755, 0o200, 0] {
            let e = check_manifest(&[ShippedFile { mode: bad, ..f("a", 1) }]).unwrap_err().to_string();
            assert!(e.contains("mode"), "{bad:o}: {e}");
        }
        assert!(check_manifest(&[ShippedFile { mode: 0o400, ..f("a", 1) }]).is_ok());
    }

    #[test]
    fn the_laptop_ships_what_it_read() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".env"), "A=1").unwrap();
        std::fs::set_permissions(tmp.path().join(".env"), std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tmp.path().join("link")).unwrap();
        let src = |n: &str| ShippedFile { rel: n.into(), size: 0, mode: 0, src: tmp.path().join(n) };
        let (manifest, data) = read_for_shipping(&[src(".env")]).unwrap();
        assert_eq!((manifest[0].size, data), (3, b"A=1".to_vec()));
        assert!(read_for_shipping(&[src("link")]).unwrap_err().to_string().contains("regular file"));
        assert_eq!(serde_json::to_string(&manifest).unwrap(), r#"[{"rel":".env","size":3,"mode":416}]"#, "the laptop's paths stay here");
    }
}
