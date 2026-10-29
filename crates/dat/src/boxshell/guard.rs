//! Write-limit guard: snapshot a role's read-only paths before a shell call, revert any change after it.
//! Paths are read and written one component at a time from the worktree, never through a
//! symlink: a command in the box can't point dat at a file outside the worktree.

use anyhow::{bail, ensure, Context, Result};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

/// What one path held: file bytes + unix mode, a symlink's target, or a directory git lists as
/// one entry (a nested repository: what's in it isn't compared).
#[derive(Debug, PartialEq)]
enum Entry { File(Vec<u8>, u32), Link(PathBuf), Dir }

pub struct Snapshot {
    paths: Vec<String>,
    whole: bool,
    /// Writable paths inside the read-only ones (a `mode: ro` role's `writable`): never checked.
    except: Vec<String>,
    files: BTreeMap<String, Option<Entry>>,
    /// Ignore-rule files in the worktree outside the read-only paths, as `take` saw them:
    /// `restore` lists with these rules.
    rules: Vec<(String, Option<Entry>)>,
}

fn ls(wt: &Path, flags: &[&str], specs: &[String]) -> Result<Vec<String>> {
    let mut cmd = crate::git::git_cmd(wt)?;
    cmd.args(["ls-files", "-z", "--cached", "--others"]).args(flags);
    if !specs.is_empty() { cmd.arg("--").args(specs); }
    let out = cmd.output()?;
    ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
    // A nested repository comes as `dir/`: one entry, named without the slash.
    out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| Ok(String::from_utf8(p.to_vec())?.trim_end_matches('/').to_string())).collect()
}

/// `specs` minus the `except` paths; with only exclusions git lists the whole tree.
fn excluding(mut specs: Vec<String>, except: &[String]) -> Vec<String> {
    specs.extend(except.iter().map(|p| format!(":(exclude){}", p.trim_end_matches('/'))));
    specs
}

/// Tracked and untracked-not-ignored files under `paths` (the whole tree when `whole`), outside `except`.
fn list(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<String>> {
    if !whole && paths.is_empty() { return Ok(vec![]); }
    ls(wt, &["--exclude-standard"], &excluding(if whole { vec![] } else { paths.to_vec() }, except))
}

/// Every `.gitignore` under the read-only paths (outside `except`), ignored or not.
fn ro_ignore_files(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<String>> {
    let specs: Vec<String> = if whole { vec![":(glob)**/.gitignore".into()] }
        else { paths.iter().map(|p| format!(":(glob){}/**/.gitignore", p.trim_end_matches('/'))).collect() };
    if specs.is_empty() { return Ok(vec![]); }
    ls(wt, &[], &excluding(specs, except))
}

/// Rule files in the worktree that reach the read-only paths from outside them: ancestor
/// `.gitignore`s and, in a repository's own checkout, `.git/info/exclude`. A linked worktree's
/// `info/exclude` is in the common git dir: shared with the user's checkout and every other
/// run, and out of the box's reach, so it is never touched.
fn outside_rules(wt: &Path, paths: &[String]) -> Result<Vec<String>> {
    let mut v: Vec<PathBuf> = paths.iter().flat_map(|p| Path::new(p).ancestors().skip(1).map(|a| a.join(".gitignore")).collect::<Vec<_>>()).collect();
    let out = crate::git::git_cmd(wt)?.args(["rev-parse", "--git-path", "info/exclude"]).output()?;
    ensure!(out.status.success(), "git rev-parse --git-path: {}", String::from_utf8_lossy(&out.stderr).trim());
    let ex = wt.join(String::from_utf8(out.stdout)?.trim());
    if let Ok(rel) = ex.strip_prefix(wt) { v.push(rel.to_path_buf()); }
    v.sort();
    v.dedup();
    v.into_iter().map(|p| Ok(p.to_str().context("non-UTF-8 rule file path")?.to_string())).collect()
}

const DIR: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// The directory holding `rel` under `root`, and `rel`'s last component, opened one component
/// at a time without following symlinks. `None` when a component is missing or isn't a real
/// directory; with `create`, missing ones are made and any other is an error.
fn parent(root: &Path, rel: &str, create: bool) -> Result<Option<(OwnedFd, String)>> {
    let mut parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    let name = parts.pop().with_context(|| format!("{rel:?}: no file name"))?;
    ensure!(name != ".." && !parts.contains(&".."), "{rel:?}: `..` in a path");
    // `root` is dat's own path, which may itself be a symlink.
    let mut dir = rustix::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
        .with_context(|| root.display().to_string())?;
    for (i, c) in parts.iter().enumerate() {
        let mut next = rustix::fs::openat(&dir, *c, DIR, Mode::empty());
        if create && matches!(next, Err(Errno::NOENT)) {
            next = match rustix::fs::mkdirat(&dir, *c, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(Errno::EXIST) => rustix::fs::openat(&dir, *c, DIR, Mode::empty()),
                Err(e) => Err(e),
            };
        }
        dir = match next {
            Ok(d) => d,
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) if !create => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => bail!("{} is not a directory (a symlink?): not writing through it", parts[..=i].join("/")),
            Err(e) => return Err(e).with_context(|| parts[..=i].join("/")),
        };
    }
    Ok(Some((dir, name.to_string())))
}

/// What `name` in `dir` holds, never through a symlink. Fifos, sockets and devices count as nothing.
fn read_at(dir: &OwnedFd, name: &str) -> Result<Option<Entry>> {
    let st = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Symlink => {
            use std::os::unix::ffi::OsStringExt;
            let t = rustix::fs::readlinkat(dir, name, vec![])?.into_bytes();
            Ok(Some(Entry::Link(std::ffi::OsString::from_vec(t).into())))
        }
        FileType::RegularFile => {
            // NONBLOCK: a fifo swapped in after the stat can't hang the open.
            let fd = rustix::fs::openat(dir, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())?;
            let st = rustix::fs::fstat(&fd)?;
            ensure!(FileType::from_raw_mode(st.st_mode) == FileType::RegularFile, "{name} changed while it was opened");
            // ponytail: whole files held in memory; stream to a temp dir if read-only trees get large.
            let mut bytes = vec![];
            std::fs::File::from(fd).read_to_end(&mut bytes)?;
            Ok(Some(Entry::File(bytes, st.st_mode & 0o7777)))
        }
        FileType::Directory => Ok(Some(Entry::Dir)),
        _ => Ok(None),
    }
}

/// The current state of `rel` under `root`: None when absent or behind a symlink or a non-directory.
fn read(root: &Path, rel: &str) -> Result<Option<Entry>> {
    match parent(root, rel, false)? {
        Some((d, n)) => read_at(&d, &n),
        None => Ok(None),
    }
}

/// Removes `name` from `dir` (a directory with everything in it), never through a symlink.
fn remove_at<N: rustix::path::Arg + Copy>(dir: &OwnedFd, name: N) -> Result<()> {
    let st = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Ok(rustix::fs::unlinkat(dir, name, AtFlags::empty())?);
    }
    let sub = rustix::fs::openat(dir, name, DIR, Mode::empty())?;
    for e in rustix::fs::Dir::read_from(&sub)? {
        let e = e?;
        if !matches!(e.file_name().to_bytes(), b"." | b"..") { remove_at(&sub, e.file_name())?; }
    }
    Ok(rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR)?)
}

/// Makes `rel` under `root` hold `want`, whatever it holds now.
fn set(root: &Path, rel: &str, want: Option<&Entry>) -> Result<()> {
    if let Some((d, n)) = parent(root, rel, false)? { remove_at(&d, n.as_str())?; }
    let Some(want) = want else { return Ok(()) };
    let (d, n) = parent(root, rel, true)?.context("parent directory")?;
    match want {
        Entry::Link(t) => rustix::fs::symlinkat(t.as_path(), &d, n.as_str())?,
        Entry::Dir => rustix::fs::mkdirat(&d, n.as_str(), Mode::from_raw_mode(0o755))?,
        Entry::File(bytes, mode) => {
            // EXCL + NOFOLLOW: whatever was planted here since the removal is not written through.
            let fd = rustix::fs::openat(&d, n.as_str(), OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600))?;
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(*mode))?;
            std::fs::File::from(fd).write_all(bytes)?;
        }
    }
    Ok(())
}

/// Renames whatever `rel` under `root` holds to a name next to it; `None` when it holds nothing.
fn move_aside(root: &Path, rel: &str) -> Result<Option<String>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let Some((d, n)) = parent(root, rel, false)? else { return Ok(None) };
    if matches!(rustix::fs::statat(&d, n.as_str(), AtFlags::SYMLINK_NOFOLLOW), Err(Errno::NOENT)) { return Ok(None); }
    let aside = format!(".{n}.dat-guard-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    rustix::fs::renameat(&d, n.as_str(), &d, aside.as_str()).with_context(|| format!("moving {rel} aside"))?;
    Ok(Some(aside))
}

/// Undoes `move_aside`: drops what `rel` holds now and renames `aside` back.
fn move_back(root: &Path, rel: &str, aside: Option<&str>) -> Result<()> {
    set(root, rel, None)?;
    let Some(aside) = aside else { return Ok(()) };
    let (d, n) = parent(root, rel, false)?.with_context(|| format!("{rel}: its directory is gone"))?;
    rustix::fs::renameat(&d, aside, &d, n.as_str()).with_context(|| format!("moving {rel} back"))?;
    Ok(())
}

/// `except`: paths under the read-only ones that stay writable (`tests/qa` of a `mode: ro` qa).
pub fn take(wt: &Path, readonly: &[String], whole: bool, except: &[String]) -> Result<Snapshot> {
    let mut names = list(wt, readonly, whole, except)?;
    names.extend(ro_ignore_files(wt, readonly, whole, except)?);
    let files = names.into_iter().map(|p| Ok((p.clone(), read(wt, &p)?))).collect::<Result<_>>()?;
    let rules = outside_rules(wt, if whole { &[] } else { readonly })?.into_iter()
        // A directory in a rule file's place holds no rules: the same as none.
        .map(|rel| { let e = read(wt, &rel)?.filter(|e| *e != Entry::Dir); Ok((rel, e)) }).collect::<Result<_>>()?;
    Ok(Snapshot { paths: readonly.to_vec(), whole, except: except.to_vec(), files, rules })
}

impl Snapshot {
    /// Put `rel` back as `take` saw it; true when it differed.
    fn fix(&self, wt: &Path, rel: &str) -> Result<bool> {
        let want = self.files.get(rel).and_then(Option::as_ref);
        // An unreadable file counts as changed.
        if matches!(read(wt, rel), Ok(ref c) if c.as_ref() == want) { return Ok(false); }
        set(wt, rel, want)?;
        Ok(true)
    }

    /// Put every changed path back as `take` saw it. Returns the sorted paths it changed, also
    /// when it fails part way: then with the error. Files are judged by the ignore rules of `take`
    /// time; a path that can't be restored doesn't stop the others, and all of them are named in
    /// the error. The snapshot can be restored against any number of times.
    pub fn restore(&self, wt: &Path) -> (Vec<String>, Option<anyhow::Error>) {
        let mut changed = BTreeSet::new();
        let err = self.restore_into(wt, &mut changed).err();
        (changed.into_iter().collect(), err)
    }

    fn restore_into(&self, wt: &Path, changed: &mut BTreeSet<String>) -> Result<()> {
        // By path: one the first pass can't fix and the second does is not an error.
        let mut errs = BTreeMap::new();
        let mut go = |rel: String, snap: &Snapshot| match snap.fix(wt, &rel) {
            Ok(true) => { errs.remove(&rel); changed.insert(rel); }
            Ok(false) => { errs.remove(&rel); }
            Err(e) => { errs.insert(rel, e); }
        };
        // Ignore files under the read-only paths first, so a new one can't hide files from the listing.
        let mut ig = ro_ignore_files(wt, &self.paths, self.whole, &self.except)?;
        ig.extend(self.files.keys().filter(|k| k.ends_with(".gitignore")).cloned());
        ig.sort();
        ig.dedup();
        for rel in ig { go(rel, self); }
        // List with the take-time rules outside the read-only paths. Today's are moved aside
        // meanwhile, never read: one may be a symlink to anywhere.
        let mut aside = vec![];
        let mut applied = Ok(());
        for (rel, want) in &self.rules {
            match move_aside(wt, rel) {
                Ok(a) => aside.push((rel, a)),
                Err(e) => { applied = Err(e); break; }
            }
            if let Err(e) = set(wt, rel, want.as_ref()) { applied = Err(e); break; }
        }
        let listed = applied.and_then(|_| list(wt, &self.paths, self.whole, &self.except));
        let mut back = Ok(());
        for (rel, a) in aside.iter().rev() {
            if let Err(e) = move_back(wt, rel, a.as_deref()) { back = Err(e); }
        }
        let mut all = listed?;
        back?;
        all.extend(self.files.keys().cloned());
        all.sort();
        all.dedup();
        for rel in all { go(rel, self); }
        ensure!(errs.is_empty(), "could not restore: {}", errs.iter().map(|(r, e)| format!("{r}: {e:#}")).collect::<Vec<_>>().join("; "));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for (f, c) in [("tests/a.php", "A"), ("src/b.php", "B"), (".gitignore", "tests/_output/\n")] {
            fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
            fs::write(p.join(f), c).unwrap();
        }
        for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
            assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success());
        }
        d
    }
    fn ro(p: &[&str]) -> Vec<String> { p.iter().map(|s| s.to_string()).collect() }
    fn ok((changed, err): (Vec<String>, Option<anyhow::Error>)) -> Vec<String> {
        assert!(err.is_none(), "{err:?}");
        changed
    }

    #[test]
    fn reverts_edits_to_readonly_files() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/a.php"), "X").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn removes_new_and_restores_deleted() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/n.php"), "N").unwrap();
        fs::remove_file(d.path().join("tests/a.php")).unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php", "tests/n.php"]);
        assert!(!d.path().join("tests/n.php").exists());
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn ignores_ignored_and_writable_paths() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::create_dir_all(d.path().join("tests/_output")).unwrap();
        fs::write(d.path().join("tests/_output/x"), "x").unwrap();
        fs::write(d.path().join("src/b.php"), "changed").unwrap();
        assert!(ok(s.restore(d.path())).is_empty());
        assert!(d.path().join("tests/_output/x").exists());
        assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "changed");
    }

    #[test]
    fn whole_tree_for_ro_roles() {
        let d = repo();
        let s = take(d.path(), &[], true, &[]).unwrap();
        fs::write(d.path().join("src/b.php"), "X").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["src/b.php"]);
        assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "B");
    }

    #[test]
    fn whole_tree_except_writable() {
        let d = repo();
        let p = d.path();
        fs::create_dir_all(p.join("tests/qa")).unwrap();
        fs::write(p.join("tests/qa/old.php"), "O").unwrap();
        let s = take(p, &[], true, &ro(&["tests/qa"])).unwrap();
        fs::write(p.join("tests/qa/new.php"), "N").unwrap();
        fs::write(p.join("tests/qa/old.php"), "changed").unwrap();
        fs::write(p.join("tests/qa/.gitignore"), "*\n").unwrap();
        fs::write(p.join("tests/a.php"), "X").unwrap();
        fs::write(p.join("src/new.php"), "N").unwrap();
        assert_eq!(ok(s.restore(p)), ["src/new.php", "tests/a.php"]);
        assert_eq!(fs::read_to_string(p.join("tests/qa/old.php")).unwrap(), "changed");
        assert!(p.join("tests/qa/new.php").exists() && p.join("tests/qa/.gitignore").exists());
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn binary_files_round_trip() {
        let d = repo();
        let bin = vec![0u8, 1, 0, 255, 0, 7];
        fs::write(d.path().join("tests/bin.dat"), &bin).unwrap();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/bin.dat"), [9u8, 0, 0]).unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/bin.dat"]);
        assert_eq!(fs::read(d.path().join("tests/bin.dat")).unwrap(), bin);
    }

    #[test]
    fn restores_mode_symlinks_and_pre_deleted() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let d = repo();
        let p = d.path();
        fs::remove_file(p.join("tests/a.php")).unwrap(); // tracked but already gone: stays gone
        fs::write(p.join("tests/run.sh"), "#!/bin/sh").unwrap();
        fs::set_permissions(p.join("tests/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("run.sh", p.join("tests/link")).unwrap();
        let s = take(p, &ro(&["tests"]), false, &[]).unwrap();
        fs::write(p.join("tests/a.php"), "back").unwrap();
        fs::set_permissions(p.join("tests/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(p.join("tests/link")).unwrap();
        fs::write(p.join("tests/real"), "secret").unwrap();
        symlink("real", p.join("tests/link")).unwrap();
        assert_eq!(ok(s.restore(p)), ["tests/a.php", "tests/link", "tests/real", "tests/run.sh"]);
        assert!(!p.join("tests/a.php").exists());
        assert_eq!(fs::metadata(p.join("tests/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(p.join("tests/link")).unwrap(), Path::new("run.sh"));
    }

    #[test]
    fn new_file_hidden_by_root_gitignore_is_removed() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/evil.php"), "e").unwrap();
        let mut g = fs::read_to_string(d.path().join(".gitignore")).unwrap();
        g.push_str("tests/evil.php\n");
        fs::write(d.path().join(".gitignore"), &g).unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/evil.php"]);
        assert!(!d.path().join("tests/evil.php").exists());
        assert_eq!(fs::read_to_string(d.path().join(".gitignore")).unwrap(), g);
    }

    #[test]
    fn new_file_hidden_by_info_exclude_is_removed() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/evil.php"), "e").unwrap();
        fs::create_dir_all(d.path().join(".git/info")).unwrap();
        fs::write(d.path().join(".git/info/exclude"), "evil.php\n").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/evil.php"]);
        assert!(!d.path().join("tests/evil.php").exists());
        assert_eq!(fs::read_to_string(d.path().join(".git/info/exclude")).unwrap(), "evil.php\n");
    }

    /// The common git dir's `info/exclude` is shared with the user's checkout and every other
    /// run, and out of the box's reach: restore never renames or rewrites it.
    #[test]
    fn a_linked_worktree_never_touches_the_common_info_exclude() {
        use std::os::unix::fs::MetadataExt;
        let d = repo();
        let links = tempfile::tempdir().unwrap();
        let wt = links.path().join("wt");
        assert!(Command::new("git").arg("-C").arg(d.path()).args(["worktree", "add", "-q"]).arg(&wt).status().unwrap().success());
        let info = d.path().join(".git/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join("exclude"), "local-notes\n").unwrap();
        let s = take(&wt, &ro(&["tests"]), false, &[]).unwrap();
        fs::write(wt.join("tests/a.php"), "X").unwrap();
        let (dir_before, file_before) = (fs::metadata(&info).unwrap(), fs::metadata(info.join("exclude")).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(ok(s.restore(&wt)), ["tests/a.php"]);
        let (dir_after, file_after) = (fs::metadata(&info).unwrap(), fs::metadata(info.join("exclude")).unwrap());
        assert_eq!((dir_after.mtime(), dir_after.mtime_nsec()), (dir_before.mtime(), dir_before.mtime_nsec()), "info/ was written to");
        assert_eq!((file_after.ctime(), file_after.ctime_nsec(), file_after.ino()), (file_before.ctime(), file_before.ctime_nsec(), file_before.ino()),
            "info/exclude was renamed or rewritten");
        assert_eq!(fs::read_to_string(info.join("exclude")).unwrap(), "local-notes\n");
        assert_eq!(fs::read_dir(&info).unwrap().count(), 1);
    }

    #[test]
    fn self_ignoring_gitignore_under_readonly_is_reverted() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::write(d.path().join("tests/.gitignore"), "*\n").unwrap();
        fs::write(d.path().join("tests/x.php"), "x").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/.gitignore", "tests/x.php"]);
        assert!(!d.path().join("tests/.gitignore").exists() && !d.path().join("tests/x.php").exists());
    }

    #[test]
    fn unreadable_file_does_not_stop_restore() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        fs::write(d.path().join("tests/b.php"), "B").unwrap();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::set_permissions(d.path().join("tests/a.php"), fs::Permissions::from_mode(0)).unwrap();
        fs::write(d.path().join("tests/b.php"), "X").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php", "tests/b.php"]);
        assert_eq!(fs::read_to_string(d.path().join("tests/b.php")).unwrap(), "B");
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    /// Every regular file under `dir` (no symlinks followed) holding `needle`.
    fn files_holding(dir: &Path, needle: &[u8]) -> Vec<PathBuf> {
        let mut hits = vec![];
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let t = fs::symlink_metadata(&p).unwrap().file_type();
            if t.is_dir() { hits.extend(files_holding(&p, needle)); }
            else if t.is_file() && fs::read(&p).unwrap().windows(needle.len()).any(|w| w == needle) { hits.push(p); }
        }
        hits
    }

    #[test]
    fn a_symlinked_outside_rule_file_never_copies_its_target_in() {
        use std::os::unix::fs::symlink;
        let host = tempfile::tempdir().unwrap();
        fs::write(host.path().join("id_ed25519"), "HOST-PRIVATE-KEY-BYTES").unwrap();
        let d = repo();
        let p = d.path();
        fs::create_dir_all(p.join("backend/tests")).unwrap();
        fs::write(p.join("backend/tests/t.php"), "T").unwrap();
        let s = take(p, &ro(&["backend/tests"]), false, &[]).unwrap();
        symlink(host.path().join("id_ed25519"), p.join("backend/.gitignore")).unwrap();
        // A symlinked rule file at take time is not read through either.
        let s2 = take(p, &ro(&["backend/tests"]), false, &[]).unwrap();
        fs::remove_file(p.join("backend/.gitignore")).unwrap();
        fs::write(p.join("backend/.gitignore"), "x\n").unwrap();
        s2.restore(p);
        symlink(host.path().join("id_ed25519"), p.join("backend/.gitignore2")).unwrap();
        fs::remove_file(p.join("backend/.gitignore")).unwrap();
        fs::rename(p.join("backend/.gitignore2"), p.join("backend/.gitignore")).unwrap();
        s.restore(p);
        assert!(files_holding(p, b"HOST-PRIVATE-KEY-BYTES").is_empty());
        assert!(fs::symlink_metadata(p.join("backend/.gitignore")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn never_writes_through_a_symlinked_directory() {
        use std::os::unix::fs::symlink;
        let host = tempfile::tempdir().unwrap();
        let d = repo();
        let p = d.path();
        fs::create_dir_all(p.join("backend/tests")).unwrap();
        fs::write(p.join("backend/tests/t.php"), "T").unwrap();
        let s = take(p, &ro(&["backend/tests"]), false, &[]).unwrap();
        // `backend` (writable) now points outside the worktree.
        fs::rename(p.join("backend"), p.join("old")).unwrap();
        symlink(host.path(), p.join("backend")).unwrap();
        let (_, err) = s.restore(p);
        assert!(err.is_some());
        assert!(fs::read_dir(host.path()).unwrap().next().is_none(), "wrote outside the worktree");
    }

    #[test]
    fn a_symlinked_worktree_path_works() {
        let d = repo();
        let via = tempfile::tempdir().unwrap();
        let wt = via.path().join("wt");
        std::os::unix::fs::symlink(d.path(), &wt).unwrap();
        let s = take(&wt, &ro(&["tests"]), false, &[]).unwrap();
        fs::write(wt.join("tests/a.php"), "X").unwrap();
        assert_eq!(ok(s.restore(&wt)), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(wt.join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn a_new_nested_repo_under_readonly_is_removed() {
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(p.join("tests/extra")).status().unwrap().success());
        fs::write(p.join("tests/extra/evil.php"), "e").unwrap();
        assert_eq!(ok(s.restore(p)), ["tests/extra"]);
        assert!(!p.join("tests/extra").exists());
        assert!(ok(s.restore(p)).is_empty());
    }

    #[test]
    fn a_directory_in_place_of_a_file_is_replaced() {
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]).unwrap();
        fs::remove_file(p.join("tests/a.php")).unwrap();
        fs::create_dir_all(p.join("tests/a.php/x")).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(p.join("tests/a.php")).status().unwrap().success());
        assert_eq!(ok(s.restore(p)), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn failed_restore_still_names_what_it_restored() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]).unwrap();
        fs::create_dir_all(d.path().join("tests/sub")).unwrap();
        fs::write(d.path().join("tests/sub/n.php"), "n").unwrap();
        fs::set_permissions(d.path().join("tests/sub"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::write(d.path().join("tests/a.php"), "X").unwrap();
        let (changed, err) = s.restore(d.path());
        fs::set_permissions(d.path().join("tests/sub"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(changed, ["tests/a.php"]);
        assert!(err.unwrap().to_string().contains("tests/sub/n.php"));
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }
}
