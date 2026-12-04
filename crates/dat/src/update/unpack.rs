//! Unpacking a verified release tarball (decision 11).
//!
//! Defence in depth after the hash check: every entry lives under `dev-agent-team/`, and no
//! entry, symlink or hard link can reach outside it. Symlinks are checked lexically against
//! the links unpacked so far, so a chain of individually harmless links can't climb out.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Context};

/// The one top-level directory of a release tarball.
pub const TOP: &str = "dev-agent-team";

/// Why an unpack failed (decision 10): the signed tarball itself, or this machine.
#[derive(Debug)]
pub enum Failure {
    /// The tarball is bad (an unsafe entry, a corrupt or truncated stream): retrying can't help.
    Content(anyhow::Error),
    /// Reading or writing here failed (disk full, permissions, a cancel): worth retrying.
    Local(anyhow::Error),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Content(e) | Failure::Local(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for Failure {}

/// An I/O error from the archive or from tar writing it out. The kinds tar and flate2 give a
/// malformed stream (`InvalidData`, `InvalidInput`, `UnexpectedEof`, and `Other`, which the OS
/// never reports) are the tarball's fault; every other kind (`StorageFull`, `PermissionDenied`,
/// `AlreadyExists`, an uncategorised EIO, ...) comes from this machine. tar keeps the kind when
/// it wraps an error.
fn io_failure(e: std::io::Error, what: String) -> Failure {
    use std::io::ErrorKind as K;
    let content = matches!(e.kind(), K::InvalidData | K::InvalidInput | K::UnexpectedEof | K::Other);
    let e = anyhow::Error::new(e).context(what);
    if content {
        Failure::Content(e)
    } else {
        Failure::Local(e)
    }
}

/// Decision 11: `tgz` into `into`, everything under `dev-agent-team/`; stops (`Local`) when
/// `cancel` is set.
pub fn unpack(tgz: &Path, into: &Path, cancel: &AtomicBool) -> Result<(), Failure> {
    let read = || "read the release tarball".to_owned();
    let file = std::fs::File::open(tgz).map_err(|e| Failure::Local(anyhow::Error::new(e).context(format!("open {}", tgz.display()))))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    // Not preserving: tar then sets `mode & 0o777`, so setuid, setgid and sticky bits are dropped.
    archive.set_preserve_permissions(false);
    let mut check = Checker::default();
    for entry in archive.entries().map_err(|e| io_failure(e, read()))? {
        if cancel.load(Ordering::SeqCst) {
            return Err(Failure::Local(anyhow::anyhow!("unpacking cancelled")));
        }
        let mut entry = entry.map_err(|e| io_failure(e, read()))?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path().map_err(|e| io_failure(e, "an entry's path".into()))?.into_owned();
        let link = entry.link_name().map_err(|e| io_failure(e, "an entry's link name".into()))?.map(|l| l.into_owned());
        check
            .entry(&path, kind, link.as_deref())
            .map_err(|e| Failure::Content(e.context(format!("refused tarball entry {}", path.display()))))?;
        let unpacked = entry.unpack_in(into);
        #[cfg(test)]
        let unpacked = hook::write_result(into, unpacked);
        if !unpacked.map_err(|e| io_failure(e, format!("unpack {}", path.display())))? {
            return Err(Failure::Content(anyhow::anyhow!("tar skipped the entry {}", path.display())));
        }
        #[cfg(test)]
        hook::after_entry(into, cancel);
    }
    Ok(())
}

type Parts = Vec<OsString>;

/// What the entries so far left in the tree that later entries must not use.
#[derive(Default)]
struct Checker {
    /// Symlinks unpacked so far, as archive paths.
    links: HashSet<Parts>,
    /// Paths an earlier symlink's target climbed out of with `..`; a later symlink there
    /// would change where that target points.
    climbed: HashSet<Parts>,
}

impl Checker {
    fn entry(&mut self, path: &Path, kind: tar::EntryType, link: Option<&Path>) -> anyhow::Result<()> {
        use tar::EntryType as K;
        let parts = archive_path(path)?;
        if parts.len() == 1 && kind != K::Directory {
            bail!("{TOP} itself must be a directory");
        }
        if (1..=parts.len()).any(|n| self.links.contains(&parts[..n])) {
            bail!("the path passes through or replaces a symlink");
        }
        match kind {
            K::Regular | K::Continuous | K::Directory => {}
            K::Symlink => {
                let target = link.context("a symlink without a target")?;
                if self.climbed.contains(&parts) {
                    bail!("a symlink where an earlier link's target climbs with ..");
                }
                self.symlink(&parts, target).with_context(|| format!("symlink to {}", target.display()))?;
                self.links.insert(parts);
            }
            K::Link => {
                let target = link.context("a hard link without a target")?;
                let to = archive_path(target).with_context(|| format!("hard link to {}", target.display()))?;
                if (1..=to.len()).any(|n| self.links.contains(&to[..n])) {
                    bail!("hard link to {} is or passes through a symlink", target.display());
                }
            }
            other => bail!("entry type {other:?} is not allowed"),
        }
        Ok(())
    }

    /// `target` resolved lexically from the link's directory must stay inside `TOP`, and must
    /// not pass through a symlink unpacked so far.
    fn symlink(&mut self, link: &[OsString], target: &Path) -> anyhow::Result<()> {
        let mut at: Parts = link[..link.len() - 1].to_vec();
        let mut climbed = Vec::new();
        for c in target.components() {
            if self.links.contains(&at) {
                bail!("the target passes through a symlink");
            }
            match c {
                Component::CurDir => {}
                Component::Normal(p) => at.push(p.to_owned()),
                Component::ParentDir => {
                    climbed.extend((1..=at.len()).map(|n| at[..n].to_vec()));
                    at.pop();
                    if at.is_empty() {
                        bail!("the target leaves {TOP}/");
                    }
                }
                Component::RootDir | Component::Prefix(_) => bail!("the target is absolute"),
            }
        }
        self.climbed.extend(climbed);
        Ok(())
    }
}

/// An archive path: relative, no `..`, under `TOP` (a leading `./` is allowed).
fn archive_path(path: &Path) -> anyhow::Result<Parts> {
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(p) => parts.push(p.to_owned()),
            Component::ParentDir => bail!("the path contains .."),
            Component::RootDir | Component::Prefix(_) => bail!("the path is absolute"),
        }
    }
    if parts.first().map(|p| p.as_os_str()) != Some(TOP.as_ref()) {
        bail!("the path is not under {TOP}/");
    }
    Ok(parts)
}

/// Test hooks: set `cancel` after the first entry unpacked into a registered directory; fail
/// every write into one.
#[cfg(test)]
mod hook {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    static CANCEL_AFTER_FIRST: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    static FAIL_WRITES: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

    /// Every write into `into` fails as if the disk were full.
    pub fn fail_writes_into(into: &Path) {
        FAIL_WRITES.lock().unwrap().get_or_insert_with(HashSet::new).insert(into.to_path_buf());
    }

    pub fn write_result(into: &Path, r: std::io::Result<bool>) -> std::io::Result<bool> {
        if FAIL_WRITES.lock().unwrap().as_ref().is_some_and(|s| s.contains(into)) {
            return Err(std::io::Error::from(std::io::ErrorKind::StorageFull));
        }
        r
    }

    pub fn cancel_after_first_entry(into: &Path) {
        CANCEL_AFTER_FIRST.lock().unwrap().get_or_insert_with(HashSet::new).insert(into.to_path_buf());
    }

    pub fn after_entry(into: &Path, cancel: &AtomicBool) {
        if CANCEL_AFTER_FIRST.lock().unwrap().as_mut().is_some_and(|s| s.remove(into)) {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
pub use hook::{cancel_after_first_entry, fail_writes_into};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// One raw entry: the name and link name are written into the header as bytes, unchecked.
    fn raw(b: &mut tar::Builder<Vec<u8>>, kind: tar::EntryType, path: &str, link: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        h.as_old_mut().linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(kind);
        h.set_mode(if kind == tar::EntryType::Directory { 0o755 } else { 0o644 });
        h.set_size(data.len() as u64);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }

    type Entry<'a> = (tar::EntryType, &'a str, &'a str);

    fn archive(entries: &[Entry]) -> Vec<u8> {
        use std::io::Write;
        let mut b = tar::Builder::new(Vec::new());
        raw(&mut b, tar::EntryType::Directory, "dev-agent-team/", "", b"");
        for (kind, path, link) in entries {
            let data: &[u8] = if *kind == tar::EntryType::Regular { b"x" } else { b"" };
            raw(&mut b, *kind, path, link, data);
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&b.into_inner().unwrap()).unwrap();
        gz.finish().unwrap()
    }

    /// Every path under `root`, relative, sorted.
    fn tree(root: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                out.push(p.strip_prefix(root).unwrap().display().to_string());
                if p.symlink_metadata().unwrap().is_dir() {
                    walk(root, &p, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    fn unpack_alone(entries: &[Entry]) -> (Result<(), Failure>, Vec<String>) {
        let d = tempfile::tempdir().unwrap();
        let tgz = d.path().join("t.tar.gz");
        std::fs::write(&tgz, archive(entries)).unwrap();
        let into = d.path().join("box").join("into");
        std::fs::create_dir_all(&into).unwrap();
        let r = unpack(&tgz, &into, &AtomicBool::new(false));
        let mut outside = tree(d.path());
        outside.retain(|p| !p.starts_with("box/into") && p != "t.tar.gz");
        (r, outside)
    }

    #[test]
    fn unsafe_entries_are_refused() {
        use tar::EntryType::{Char, Link, Regular, Symlink};
        let cases: Vec<(&str, Vec<Entry>)> = vec![
            ("dotdot", vec![(Regular, "dev-agent-team/../../evil", "")]),
            ("leading dotdot", vec![(Regular, "../evil", "")]),
            ("absolute", vec![(Regular, "/abs", "")]),
            ("other top", vec![(Regular, "other-top/file", "")]),
            ("escaping symlink", vec![(Symlink, "dev-agent-team/l", "../../x")]),
            ("absolute symlink", vec![(Symlink, "dev-agent-team/l", "/etc")]),
            ("hard link outside", vec![(Link, "dev-agent-team/p", "/etc/passwd")]),
            ("char device", vec![(Char, "dev-agent-team/null", "")]),
            ("link chain", vec![(Symlink, "dev-agent-team/a/b/s", "../.."), (Symlink, "dev-agent-team/t", "a/b/s/../..")]),
            ("link chain, links last", vec![(Symlink, "dev-agent-team/t", "a/b/s/../.."), (Symlink, "dev-agent-team/a/b/s", "../..")]),
            ("through a link", vec![(Symlink, "dev-agent-team/s", "a"), (Regular, "dev-agent-team/s/f", "")]),
            ("hard link out of the tree", vec![(Regular, "dev-agent-team/f", ""), (Link, "dev-agent-team/h", "release.json")]),
            ("hard link with dotdot", vec![(Regular, "dev-agent-team/f", ""), (Link, "dev-agent-team/h", "dev-agent-team/../dev-agent-team/f")]),
            ("the top as a link", vec![(Symlink, "dev-agent-team", "dev-agent-team/x")]),
            ("hard link to a symlink", vec![(Symlink, "dev-agent-team/a/b/c/s", "../../../x"), (Link, "dev-agent-team/h", "dev-agent-team/a/b/c/s")]),
        ];
        for (what, entries) in cases {
            let (r, outside) = unpack_alone(&entries);
            let e = r.expect_err(what);
            assert!(matches!(e, Failure::Content(_)) && e.to_string().contains("refused tarball entry"), "{what}: {e}");
            assert_eq!(outside, vec!["box".to_string()], "{what}: wrote outside");
        }
    }

    #[test]
    fn inner_relative_links_are_kept() {
        use tar::EntryType::{Link, Regular, Symlink};
        let d = tempfile::tempdir().unwrap();
        let tgz = d.path().join("t.tar.gz");
        std::fs::write(&tgz, archive(&[(Regular, "dev-agent-team/b/c", ""), (Symlink, "dev-agent-team/a", "b/c"), (Symlink, "dev-agent-team/b/up", "../a"), (Link, "dev-agent-team/h", "dev-agent-team/b/c")])).unwrap();
        unpack(&tgz, d.path(), &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read_link(d.path().join("dev-agent-team/a")).unwrap(), Path::new("b/c"));
        assert_eq!(std::fs::read(d.path().join("dev-agent-team/b/up")).unwrap(), b"x");
        assert_eq!(std::fs::read(d.path().join("dev-agent-team/h")).unwrap(), b"x");
    }

    #[test]
    fn special_mode_bits_are_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let tgz = d.path().join("t.tar.gz");
        let files: [(&str, u32, &[u8]); 2] = [("dev-agent-team/suid", 0o4755, b"x"), ("dev-agent-team/sgid", 0o2750, b"x")];
        std::fs::write(&tgz, crate::update::testing::tarball(&files)).unwrap();
        unpack(&tgz, d.path(), &AtomicBool::new(false)).unwrap();
        let mode = |f: &str| std::fs::metadata(d.path().join(f)).unwrap().permissions().mode() & 0o7777;
        assert_eq!((mode("dev-agent-team/suid"), mode("dev-agent-team/sgid")), (0o755, 0o750));
    }

    #[test]
    fn a_bad_tarball_is_content_and_a_failed_write_is_local() {
        use tar::EntryType::Regular;
        let (r, _) = unpack_alone(&[(Regular, "dev-agent-team/../evil", "")]);
        assert!(matches!(r, Err(Failure::Content(_))), "an unsafe entry: {r:?}");

        let d = tempfile::tempdir().unwrap();
        let tgz = d.path().join("t.tar.gz");
        let mut bytes = archive(&[(Regular, "dev-agent-team/f", "")]);
        bytes.truncate(bytes.len() / 2);
        std::fs::write(&tgz, bytes).unwrap();
        let r = unpack(&tgz, &d.path().join("cut"), &AtomicBool::new(false));
        assert!(matches!(r, Err(Failure::Content(_))), "a truncated stream: {r:?}");

        // A real write failure: a file where the tree's top directory must go.
        std::fs::write(&tgz, archive(&[(Regular, "dev-agent-team/f", "")])).unwrap();
        let into = d.path().join("blocked");
        std::fs::create_dir(&into).unwrap();
        std::fs::write(into.join("dev-agent-team"), b"in the way").unwrap();
        let r = unpack(&tgz, &into, &AtomicBool::new(false));
        assert!(matches!(r, Err(Failure::Local(_))), "a failed write: {r:?}");

        // An injected disk-full error from the write.
        let into = d.path().join("full");
        fail_writes_into(&into);
        let r = unpack(&tgz, &into, &AtomicBool::new(false));
        assert!(matches!(r, Err(Failure::Local(_))), "disk full: {r:?}");
        assert!(format!("{}", r.unwrap_err()).contains("unpack"), "the message names the step");
    }

    #[test]
    fn a_set_cancel_flag_stops_before_the_next_entry() {
        let d = tempfile::tempdir().unwrap();
        let tgz = d.path().join("t.tar.gz");
        std::fs::write(&tgz, archive(&[(tar::EntryType::Regular, "dev-agent-team/f", "")])).unwrap();
        let into = d.path().join("into");
        assert!(unpack(&tgz, &into, &AtomicBool::new(true)).is_err());
        assert!(!into.join("dev-agent-team").exists());
    }
}
