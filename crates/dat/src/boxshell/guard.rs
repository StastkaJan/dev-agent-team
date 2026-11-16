//! Write-limit guard: snapshot a role's read-only paths before a shell call, revert any change after it.
//! Paths are read and written one component at a time from the worktree, never through a
//! symlink: a command in the box can't point dat at a file outside the worktree. File bytes go
//! to a private store outside the worktree; a restore compares by `lstat` and reads only the
//! files whose inode, size, mode or times changed.

use anyhow::{anyhow, bail, ensure, Context, Result};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use crate::config::WsPath;

/// What `lstat` says about a file. Equal means unchanged, unless the file changed within a
/// timestamp tick of when it was looked at (see `racy_from`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Meta { ino: u64, size: u64, mode: u32, mtime: i128, ctime: i128 }

impl Meta {
    fn of(st: &rustix::fs::Stat) -> Meta {
        Meta {
            ino: st.st_ino as u64, size: st.st_size as u64, mode: st.st_mode as u32,
            mtime: st.st_mtime as i128 * 1_000_000_000 + st.st_mtime_nsec as i128,
            ctime: st.st_ctime as i128 * 1_000_000_000 + st.st_ctime_nsec as i128,
        }
    }
}

/// Now less a second, in ns since the epoch: a file whose ctime is later may be written again
/// within the same timestamp tick without its `Meta` changing, so its bytes must be compared.
fn racy_from() -> i128 {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    d.as_nanos() as i128 - 1_000_000_000
}

/// What one path held: a regular file (its `Meta` at `take`, its bytes in the store under
/// `copy`), a symlink's target, or a directory git lists as one entry (a nested repository:
/// what's in it isn't compared).
#[derive(Debug)]
enum Entry { File { meta: Meta, copy: PathBuf }, Link(PathBuf), Dir }

/// Passes over the `.gitignore`s under the read-only paths before giving up: each pass can
/// uncover the ones a removed one hid.
const MAX_RULE_PASSES: usize = 32;

pub struct Snapshot {
    /// The read-only paths as pathspecs (a directory as written, a glob as `:(glob)…`).
    specs: Vec<String>,
    /// The read-only directories: where rule files under them are looked for.
    dirs: Vec<String>,
    whole: bool,
    /// Rule files are guarded in the whole tree: `whole`, or a glob read-only path (any
    /// `.gitignore` anywhere can hide a matching file).
    tree: bool,
    /// Pathspecs excluding the writable paths inside the read-only ones (a `mode: ro` role's
    /// `writable`): never checked.
    except: Vec<String>,
    /// A glob scope (glob layouts): no mount backs it, so files git can't see are guarded too
    /// (`hidden`).
    glob: bool,
    /// The file copies: private, outside the worktree; removed with the snapshot.
    store: PathBuf,
    files: BTreeMap<PathBuf, Option<Entry>>,
    /// Ignore-rule files in the worktree outside the read-only paths, as `take` saw them:
    /// `restore` lists with these rules.
    rules: Vec<(PathBuf, Option<Entry>)>,
    /// Directories under the read-only paths that were ignored at take: git never enters them,
    /// and neither does `remove_special_rule_files`.
    ignored: BTreeSet<PathBuf>,
    /// Directories in those ignored trees that git couldn't open at take: left alone, never
    /// unlocked (a root-owned cache can't be; Grill round 3, item 1). One locked since is unlocked.
    locked: BTreeSet<PathBuf>,
    /// Per file, an `lstat` known to go with the snapshot's bytes: such a file isn't read.
    seen: Mutex<HashMap<PathBuf, Meta>>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.store);
    }
}

/// How long one `git ls-files` may take: a rule file git blocks on (a fifo planted after
/// `remove_special_rule_files` looked) must not hang a restore.
pub(crate) const GIT_LIMIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 5 } else { 300 });

/// `cmd`'s output; killed, and an error, after `limit`.
pub(crate) fn output_within(mut cmd: std::process::Command, limit: std::time::Duration) -> Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let drain = |r: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
        let mut buf = vec![];
        if let Some(mut r) = r { let _ = r.read_to_end(&mut buf); }
        buf
    });
    let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let until = std::time::Instant::now() + limit;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break Some(st),
            None if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(5)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let (stdout, stderr) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let status = status.with_context(|| format!("did not finish in {} s", limit.as_secs()))?;
    Ok(std::process::Output { status, stdout, stderr })
}

fn ls(wt: &Path, flags: &[&str], specs: &[String]) -> Result<Vec<PathBuf>> {
    Ok(ls_entries(wt, &["--cached"], flags, specs, &mut |_| false)?.iter().map(|p| entry_path(p)).collect())
}

/// An `ls-files` entry as a path: a nested repository's `dir/` without the slash.
fn entry_path(p: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(p.strip_suffix(b"/").unwrap_or(p)))
}

/// `git ls-files -z <which> --others <flags> -- <specs>`, entries as git prints them (a nested
/// repository as `dir/`). A directory git can't open is unlocked and the listing taken again:
/// nothing in one stays hidden. Except one `leave` says to leave alone (it is told each such
/// directory): a locked directory in an ignored tree that was there at take (Grill round 3,
/// item 1). Specs are bytes: a name needn't be UTF-8.
fn ls_entries<S: AsRef<OsStr>>(wt: &Path, which: &[&str], flags: &[&str], specs: &[S], leave: &mut dyn FnMut(&Path) -> bool)
    -> Result<Vec<Vec<u8>>> {
    for _ in 0..MAX_RULE_PASSES {
        let mut cmd = crate::git::git_cmd(wt)?;
        cmd.env("LC_ALL", "C").args(["ls-files", "-z"]).args(which).arg("--others").args(flags);
        if !specs.is_empty() { cmd.arg("--").args(specs); }
        let out = output_within(cmd, GIT_LIMIT).context("git ls-files")?;
        ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
        // A directory git can't open hides what's in it (a command may have made it so): the
        // owner gets rwx on it back, and git lists again.
        let mut locked = unopened_dirs(&out.stderr);
        locked.retain(|d| d.is_none_or(|d| !leave(Path::new(OsStr::from_bytes(d.strip_suffix(b"/").unwrap_or(d))))));
        if locked.is_empty() {
            // Names are bytes (any file name); a nested repository comes as `dir/`: one entry.
            return Ok(out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(<[u8]>::to_vec).collect());
        }
        // Fail closed: a name we can't find again (or a warning we can't parse) may hide files.
        ensure!(!locked.iter().any(Option::is_none), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
        let mut unlocked = vec![];
        for d in locked.into_iter().flatten() {
            let rel = Path::new(OsStr::from_bytes(d.strip_suffix(b"/").unwrap_or(d)));
            let (dir, name) = parent(wt, rel, false)?.with_context(|| format!("{:?}: git can't open it, and it isn't a directory here", rel))?;
            unlock_dir(&dir, &name).with_context(|| format!("{:?}: git can't open it", rel))?;
            unlocked.push(rel.to_string_lossy().into_owned());
        }
        // The walk before the listing couldn't look inside: a fifo rule file there would block git now.
        remove_special_rule_files(wt, &unlocked, false, &BTreeSet::new())?;
    }
    bail!("git ls-files: directories it can't open keep turning up")
}

/// Every directory git's stderr says it could not open, from the whole buffer: a name is raw
/// and may hold newlines. `None` for a warning without the `': ` that ends the name.
fn unopened_dirs(stderr: &[u8]) -> Vec<Option<&[u8]>> {
    const MARK: &[u8] = b"could not open directory '";
    let mut found = vec![];
    let mut rest = stderr;
    while let Some(i) = rest.windows(MARK.len()).position(|w| w == MARK) {
        rest = &rest[i + MARK.len()..];
        match rest.windows(3).position(|w| w == b"': ") {
            Some(end) => { found.push(Some(&rest[..end])); rest = &rest[end + 3..]; }
            None => { found.push(None); break; }
        }
    }
    found
}

/// `specs` and the `except` exclusions; with only exclusions git lists the whole tree.
fn excluding(mut specs: Vec<String>, except: &[String]) -> Vec<String> {
    specs.extend(except.iter().cloned());
    specs
}

/// Tracked and untracked-not-ignored files under `paths` (the whole tree when `whole`), outside `except`.
fn list(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<PathBuf>> {
    if !whole && paths.is_empty() { return Ok(vec![]); }
    ls(wt, &["--exclude-standard"], &excluding(if whole { vec![] } else { paths.to_vec() }, except))
}

/// What a glob scope guards that `list` doesn't show (Grill round 1, C and D): no mount
/// backs a glob, so a role could otherwise change protected files git ignores, or hide them in
/// a nested repository. Listed through `ls_entries`, so a directory git can't open hides
/// nothing (Grill round 2, item 2), unless `leave` says to leave it alone.
///
/// With read-only `specs` (the implementer's test files): every ignored file they match, in
/// ignored directories too, and every untracked nested repository (it may hold any file). The
/// whole tree but `except` (the test author): the ignored entries as git collapses them
/// (`--directory`), and in each ignored directory not in `opaque` every ignored file, one by
/// one, so its own test files in a new ignored directory stay (Grill round 2, item 1).
///
/// Accepted limit (glob layouts spec §5.3): the ignored directories that were there at `take`
/// (`opaque`: vendor/, node_modules/) are entries: the test author's walk never enters them,
/// and what is in them isn't compared, nor what is in a nested repository there at `take`.
/// Copying them each job costs too much; they never reach a commit.
fn hidden(wt: &Path, specs: &[String], whole: bool, except: &[String], opaque: &BTreeSet<PathBuf>,
    leave: &mut dyn FnMut(&Path) -> bool) -> Result<Vec<PathBuf>> {
    let path = |p: &Vec<u8>| entry_path(p);
    Ok(match whole {
        true => {
            let mut v = vec![];
            for e in ls_entries(wt, &[], &["--ignored", "--exclude-standard", "--directory"], &excluding(vec![], except), leave)? {
                let rel = entry_path(&e);
                if !e.ends_with(b"/") || opaque.contains(&rel) { v.push(rel); continue; }
                // A new ignored directory: by name's bytes, never a lossy rendering (round 3, item 2).
                let mut inside = OsString::from(":(literal)");
                inside.push(OsStr::from_bytes(&e));
                let specs: Vec<OsString> = std::iter::once(inside).chain(except.iter().map(OsString::from)).collect();
                v.extend(ls_entries(wt, &[], &["--ignored", "--exclude-standard"], &specs, leave)?.iter().map(path));
            }
            v
        }
        false if specs.is_empty() => vec![],
        false => {
            let mut v: Vec<PathBuf> = ls_entries(wt, &[], &["--ignored", "--exclude-standard"], specs, leave)?.iter().map(path).collect();
            // Untracked files come one by one; only a nested repository comes as `dir/`.
            v.extend(ls_entries(wt, &[], &["--exclude-standard"], &[] as &[String], leave)?.iter().filter(|p| p.ends_with(b"/")).map(path));
            v
        }
    })
}

/// Directories under `paths` (the whole tree when `whole`) that git ignores.
fn ignored_dirs(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<BTreeSet<PathBuf>> {
    if !whole && paths.is_empty() { return Ok(BTreeSet::new()); }
    let mut cmd = crate::git::git_cmd(wt)?;
    cmd.env("LC_ALL", "C").args(["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory", "--"])
        .args(excluding(if whole { vec![] } else { paths.to_vec() }, except));
    let out = output_within(cmd, GIT_LIMIT).context("git ls-files --ignored")?;
    ensure!(out.status.success(), "git ls-files --ignored: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout.split(|b| *b == 0).filter_map(|p| p.strip_suffix(b"/")).map(|p| PathBuf::from(OsStr::from_bytes(p))).collect())
}

/// The `.gitignore`s under the read-only paths (outside `except`) that git lists, also one
/// that ignores itself (a command-line `!.gitignore` outranks every rule file). Ignored
/// directories (vendor/, node_modules/) aren't walked: a rule file in one hides nothing that
/// isn't hidden already.
fn ro_ignore_files(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<PathBuf>> {
    let specs: Vec<String> = if whole { vec![":(glob)**/.gitignore".into()] }
        else { paths.iter().map(|p| format!(":(glob){}/**/.gitignore", p.trim_end_matches('/'))).collect() };
    if specs.is_empty() { return Ok(vec![]); }
    ls(wt, &["--exclude-standard", "-x", "!.gitignore"], &excluding(specs, except))
}

/// Rule files in the worktree that reach the read-only paths from outside them: ancestor
/// `.gitignore`s and, in a repository's own checkout, `.git/info/exclude`. A linked worktree's
/// `info/exclude` is in the common git dir: shared with the user's checkout and every other
/// run, and out of the box's reach, so it is never touched.
fn outside_rules(wt: &Path, paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = paths.iter().flat_map(|p| Path::new(p).ancestors().skip(1).map(|a| a.join(".gitignore")).collect::<Vec<_>>()).collect();
    let out = crate::git::git_cmd(wt)?.args(["rev-parse", "--git-path", "info/exclude"]).output()?;
    ensure!(out.status.success(), "git rev-parse --git-path: {}", String::from_utf8_lossy(&out.stderr).trim());
    let ex = wt.join(String::from_utf8(out.stdout)?.trim());
    if let Ok(rel) = ex.strip_prefix(wt) { v.push(rel.to_path_buf()); }
    v.sort();
    v.dedup();
    Ok(v)
}

/// Whether `ft` is a file git could block on (or read forever from) as a rule file: a fifo,
/// a socket or a device. Git doesn't follow a symlinked one, and a directory holds no rules.
fn special(ft: FileType) -> bool {
    !matches!(ft, FileType::RegularFile | FileType::Symlink | FileType::Directory)
}

/// Removes every `.gitignore` git would read when listing `paths` (the whole tree when
/// `whole`) that isn't a regular file, a symlink or a directory: under the paths (never into a
/// nested repository, which git doesn't enter) and in the rule files that reach them from
/// outside (`outside_rules`). Git opens those with a blocking read: a fifo hangs it. Returns
/// the paths removed. Never follows a symlink. Directories in `skip` (ignored at take time: git
/// doesn't enter them, so their rule files are never read) are left alone, and so is a
/// directory that can't be opened: nothing here changes its permissions.
pub fn remove_special_rule_files(wt: &Path, paths: &[String], whole: bool, skip: &BTreeSet<PathBuf>) -> Result<Vec<String>> {
    let mut removed = vec![];
    let mut zap = |dir: &OwnedFd, name: &OsStr, rel: &Path| -> Result<()> {
        let st = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(()),
            Err(e) => return Err(e).with_context(|| rel.display().to_string()),
        };
        if special(FileType::from_raw_mode(st.st_mode)) {
            retry(dir, || rustix::fs::unlinkat(dir, name, AtFlags::empty())).with_context(|| format!("removing {}", rel.display()))?;
            removed.push(rel.to_string_lossy().into_owned());
        }
        Ok(())
    };
    for rel in outside_rules(wt, if whole { &[] } else { paths })? {
        if let Some((d, n)) = parent(wt, &rel, false)? { zap(&d, &n, &rel)?; }
    }
    // By path, each opened from the worktree when its turn comes: a wide tree doesn't hold a
    // descriptor per directory waiting.
    let mut todo: Vec<PathBuf> = if whole { vec![PathBuf::new()] } else { paths.iter().map(|p| PathBuf::from(p.trim_end_matches('/'))).collect() };
    while let Some(rel) = todo.pop() {
        if skip.contains(&rel) { continue; }
        let opened = match rel.as_os_str().is_empty() {
            true => rustix::fs::open(wt, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty()).map(Some),
            false => match parent(wt, &rel, false)? {
                Some((p, n)) => rustix::fs::openat(&p, &n, DIR, Mode::empty()).map(Some),
                None => Ok(None),
            },
        };
        let dir = match opened {
            Ok(Some(d)) => d,
            Ok(None) | Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP | Errno::ACCESS | Errno::PERM) => continue,
            Err(e) => return Err(e).with_context(|| rel.display().to_string()),
        };
        let (mut subdirs, mut nested) = (vec![], false);
        for e in rustix::fs::Dir::read_from(&dir)? {
            let e = e?;
            let n = OsStr::from_bytes(e.file_name().to_bytes());
            let is_dir = match e.file_type() {
                FileType::Unknown => rustix::fs::statat(&dir, n, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Directory),
                ft => ft == FileType::Directory,
            };
            match n.as_bytes() {
                b"." | b".." => {}
                b".git" => nested = !rel.as_os_str().is_empty(),
                _ if is_dir => subdirs.push(rel.join(n)),
                _ => {}
            }
        }
        if nested { continue; }
        // `.gitattributes` too: git opens it in `add` and `checkout` (Grill round 2, item 9).
        for f in [".gitignore", ".gitattributes"] { zap(&dir, OsStr::new(f), &rel.join(f))?; }
        todo.extend(subdirs);
    }
    removed.sort();
    removed.dedup();
    Ok(removed)
}

const DIR: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// `f` on `dir`; on EACCES/EPERM once more after giving the owner rwx on `dir` (a command in
/// the box may have made a directory read-only to keep its files from being removed).
fn retry<T>(dir: &OwnedFd, f: impl Fn() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
    match f() {
        Err(Errno::ACCESS | Errno::PERM) => {
            let st = rustix::fs::fstat(dir)?;
            rustix::fs::fchmod(dir, Mode::from_raw_mode((st.st_mode | 0o700) & 0o7777))?;
            f()
        }
        r => r,
    }
}

/// Gives the owner rwx on directory `name` in `dir`, never through a symlink: through an
/// `O_PATH` descriptor, as a directory without read permission can't be opened otherwise.
fn unlock_dir(dir: &OwnedFd, name: &OsStr) -> rustix::io::Result<()> {
    let p = rustix::fs::openat(dir, name, OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty())?;
    let st = rustix::fs::fstat(&p)?;
    rustix::fs::chmod(format!("/proc/self/fd/{}", p.as_raw_fd()).as_str(), Mode::from_raw_mode((st.st_mode | 0o700) & 0o7777))
}

/// Directory `name` in `dir`, not through a symlink; one without permissions is unlocked first.
fn open_dir(dir: &OwnedFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    match rustix::fs::openat(dir, name, DIR, Mode::empty()) {
        Err(Errno::ACCESS) => { unlock_dir(dir, name)?; rustix::fs::openat(dir, name, DIR, Mode::empty()) }
        r => r,
    }
}

/// The directory holding `rel` under `root`, and `rel`'s last component, opened one component
/// at a time without following symlinks. `None` when a component is missing or isn't a real
/// directory; with `create`, missing ones are made and any other is an error.
fn parent(root: &Path, rel: &Path, create: bool) -> Result<Option<(OwnedFd, OsString)>> {
    let mut parts: Vec<&OsStr> = vec![];
    for c in rel.components() {
        match c {
            Component::Normal(n) => parts.push(n),
            Component::CurDir => {}
            _ => bail!("{}: not a path inside the worktree", rel.display()),
        }
    }
    let name = parts.pop().with_context(|| format!("{}: no file name", rel.display()))?;
    // `root` is dat's own path, which may itself be a symlink.
    let mut dir = rustix::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())
        .with_context(|| root.display().to_string())?;
    for (i, c) in parts.iter().enumerate() {
        let shown = || parts[..=i].iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/");
        let mut next = open_dir(&dir, c);
        if create && matches!(next, Err(Errno::NOENT)) {
            next = match retry(&dir, || rustix::fs::mkdirat(&dir, *c, Mode::from_raw_mode(0o755))) {
                Ok(()) | Err(Errno::EXIST) => open_dir(&dir, c),
                Err(e) => Err(e),
            };
        }
        dir = match next {
            Ok(d) => d,
            Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) if !create => return Ok(None),
            Err(Errno::LOOP | Errno::NOTDIR) => bail!("{} is not a directory (a symlink?): not writing through it", shown()),
            Err(e) => return Err(e).with_context(shown),
        };
    }
    Ok(Some((dir, name.to_os_string())))
}

/// What `rel` under `wt` holds, never through a symlink; a regular file's bytes are copied to
/// `store/<n>`. Fifos, sockets and devices count as nothing.
fn read(wt: &Path, rel: &Path, store: &Path, n: &mut usize) -> Result<Option<Entry>> {
    let Some((dir, name)) = parent(wt, rel, false)? else { return Ok(None) };
    let st = match rustix::fs::statat(&dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match FileType::from_raw_mode(st.st_mode) {
        FileType::Symlink => {
            let t = rustix::fs::readlinkat(&dir, &name, vec![])?;
            Ok(Some(Entry::Link(PathBuf::from(OsStr::from_bytes(t.as_bytes())))))
        }
        FileType::RegularFile => {
            // NONBLOCK: a fifo swapped in after the stat can't hang the open.
            let fd = rustix::fs::openat(&dir, &name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())?;
            let st = rustix::fs::fstat(&fd)?;
            ensure!(FileType::from_raw_mode(st.st_mode) == FileType::RegularFile, "{} changed while it was opened", rel.display());
            *n += 1;
            let copy = PathBuf::from(n.to_string());
            let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(store.join(&copy))?;
            // copy_file_range: a reflink where the filesystem has them.
            std::io::copy(&mut std::fs::File::from(fd), &mut out)?;
            Ok(Some(Entry::File { meta: Meta::of(&st), copy }))
        }
        FileType::Directory => Ok(Some(Entry::Dir)),
        _ => Ok(None),
    }
}

/// Regular file `rel` under `wt` as text if it is at most `max` bytes; `None` when it is
/// missing, bigger, or not a regular file. Never through a symlink, never blocking on a fifo.
pub fn read_regular(wt: &Path, rel: &Path, max: u64) -> Result<Option<String>> {
    let Some((dir, name)) = parent(wt, rel, false)? else { return Ok(None) };
    let fd = match rustix::fs::openat(&dir, &name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let st = rustix::fs::fstat(&fd)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || st.st_size as u64 > max { return Ok(None); }
    let mut s = String::new();
    std::fs::File::from(fd).take(max).read_to_string(&mut s)?;
    Ok(Some(s))
}

/// Fills `buf` as far as `f` goes; the number of bytes read.
fn fill(f: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

fn same_bytes(mut a: std::fs::File, mut b: std::fs::File) -> Result<bool> {
    let (mut x, mut y) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let (n, m) = (fill(&mut a, &mut x)?, fill(&mut b, &mut y)?);
        if x[..n] != y[..m] { return Ok(false); }
        if n == 0 { return Ok(true); }
    }
}

/// Removes `name` from `dir` (a directory with everything in it), never through a symlink.
fn remove_at(dir: &OwnedFd, name: &OsStr) -> Result<()> {
    let st = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => st,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Ok(retry(dir, || rustix::fs::unlinkat(dir, name, AtFlags::empty()))?);
    }
    let sub = open_dir(dir, name)?;
    let mut names = vec![];
    for e in rustix::fs::Dir::read_from(&sub)? {
        let e = e?;
        let n = e.file_name().to_bytes();
        if !matches!(n, b"." | b"..") { names.push(OsStr::from_bytes(n).to_os_string()); }
    }
    for n in names { remove_at(&sub, &n)?; }
    Ok(retry(dir, || rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR))?)
}

/// Makes `rel` under `root` hold `want` (a file's bytes from `store`), whatever it holds now.
fn set(root: &Path, rel: &Path, want: Option<&Entry>, store: &Path) -> Result<()> {
    if let Some((d, n)) = parent(root, rel, false)? { remove_at(&d, &n)?; }
    let Some(want) = want else { return Ok(()) };
    let (d, n) = parent(root, rel, true)?.context("parent directory")?;
    match want {
        Entry::Link(t) => retry(&d, || rustix::fs::symlinkat(t.as_path(), &d, n.as_os_str()))?,
        Entry::Dir => retry(&d, || rustix::fs::mkdirat(&d, n.as_os_str(), Mode::from_raw_mode(0o755)))?,
        Entry::File { meta, copy } => {
            let mut src = std::fs::File::open(store.join(copy)).context("the guard's copy")?;
            // EXCL + NOFOLLOW: whatever was planted here since the removal is not written through.
            let fd = retry(&d, || rustix::fs::openat(&d, n.as_os_str(), OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600)))?;
            rustix::fs::fchmod(&fd, Mode::from_raw_mode(meta.mode & 0o7777))?;
            std::io::copy(&mut src, &mut std::fs::File::from(fd))?;
        }
    }
    Ok(())
}

/// Renames whatever `rel` under `root` holds to a name next to it; `None` when it holds nothing.
fn move_aside(root: &Path, rel: &Path) -> Result<Option<OsString>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let Some((d, n)) = parent(root, rel, false)? else { return Ok(None) };
    if matches!(rustix::fs::statat(&d, &n, AtFlags::SYMLINK_NOFOLLOW), Err(Errno::NOENT)) { return Ok(None); }
    let mut aside = OsString::from(".");
    aside.push(&n);
    aside.push(format!(".dat-guard-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    retry(&d, || rustix::fs::renameat(&d, &n, &d, &aside)).with_context(|| format!("moving {} aside", rel.display()))?;
    Ok(Some(aside))
}

/// Undoes `move_aside`: drops what `rel` holds now and renames `aside` back.
fn move_back(root: &Path, rel: &Path, aside: Option<&OsStr>, store: &Path) -> Result<()> {
    set(root, rel, None, store)?;
    let Some(aside) = aside else { return Ok(()) };
    let (d, n) = parent(root, rel, false)?.with_context(|| format!("{}: its directory is gone", rel.display()))?;
    retry(&d, || rustix::fs::renameat(&d, aside, &d, &n)).with_context(|| format!("moving {} back", rel.display()))?;
    Ok(())
}

/// What one `.gitignore` line can do: nothing (blank or a comment), un-ignore (`!…`), or ignore
/// (anything else: also `\!…` and `\#…`, which are patterns, a line with a leading space or
/// only a tab, and one git may read differently, such as a byte-order mark: safe side).
#[derive(PartialEq)]
enum RuleLine { Nothing, Unignore, Ignore }

fn rule_line(l: &[u8]) -> RuleLine {
    // Git drops trailing spaces (an escaped one, `\ `, stays, so the line isn't empty).
    let end = l.iter().rposition(|b| *b != b' ').map_or(0, |i| i + 1);
    match &l[..end] {
        [] | [b'#', ..] => RuleLine::Nothing,
        [b'!', ..] => RuleLine::Unignore,
        _ => RuleLine::Ignore,
    }
}

/// The biggest rule file an edit to stays: far below git's 100 MiB, past which it reads none.
const MAX_KEPT_RULE_FILE: usize = 1 << 20;

/// Lines compared before giving up (a rule file is small): past this an edit doesn't stay.
const MAX_RULE_DIFF: usize = 1 << 22;

/// Whether rule file `new` can never ignore a path `old` doesn't (Round 6, I1): `new` is `old`
/// with lines that ignore removed and lines that un-ignore (or do nothing) inserted, the rest in
/// the same order (a longest common subsequence of the lines). Last match wins in a file, and a
/// deeper file only decides when it matches, so removing an ignoring line or adding a negation
/// never makes git ignore a path: the decision can only move to not ignored. Reordering (a rule
/// moved below a negation re-ignores) never passes.
fn only_unignores(old: &[u8], new: &[u8]) -> bool {
    // Git drops a rule file over 100 MiB whole, negations too (Round 7, I-1).
    if old.len() > MAX_KEPT_RULE_FILE || new.len() > MAX_KEPT_RULE_FILE { return false; }
    // Git reads a UTF-8 byte-order mark only at a file's start: a line that has one may be a
    // negation or a pattern depending on where it ends up (Round 7, M-1).
    const BOM: &[u8] = b"\xef\xbb\xbf";
    if [old, new].iter().any(|f| f.windows(BOM.len()).any(|w| w == BOM)) { return false; }
    let lines = |b: &[u8]| -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = b.split(|c| *c == b'\n').map(<[u8]>::to_vec).collect();
        if v.last().is_some_and(Vec::is_empty) { v.pop(); }
        v
    };
    let (a, b) = (lines(old), lines(new));
    if a.len().saturating_mul(b.len()) > MAX_RULE_DIFF { return false; }
    // lcs[i][j]: the longest common subsequence of a[i..] and b[j..].
    let mut lcs = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] { lcs[i + 1][j + 1] + 1 } else { lcs[i + 1][j].max(lcs[i][j + 1]) };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] { i += 1; j += 1; }
        else if i < a.len() && (j == b.len() || lcs[i + 1][j] >= lcs[i][j + 1]) {
            if rule_line(&a[i]) == RuleLine::Unignore { return false; }
            i += 1;
        } else {
            if rule_line(&b[j]) == RuleLine::Ignore { return false; }
            j += 1;
        }
    }
    true
}

/// What `take` guards, from a role's typed paths: pathspecs to list, directories to walk for
/// rule files, and whether rule files are guarded in the whole tree. A glob read-only path is
/// listed by its pathspec, but its rule files are the whole tree's (glob layouts spec §5.3);
/// `AllBut(g)` is `whole` except `Glob(g)`.
struct Scope { specs: Vec<String>, dirs: Vec<String>, whole: bool, tree: bool, except: Vec<String>, glob: bool }

impl Scope {
    fn new(readonly: &[WsPath], whole: bool, except: &[WsPath]) -> Result<Scope> {
        let glob = readonly.iter().chain(except).any(|p| !matches!(p, WsPath::Dir(_)));
        let mut s = Scope { specs: vec![], dirs: vec![], whole, tree: whole, except: vec![], glob };
        for p in readonly {
            match p {
                WsPath::Dir(d) => { s.specs.push(d.clone()); s.dirs.push(d.clone()); }
                WsPath::Glob(g) => { s.specs.push(format!(":(glob){g}")); s.tree = true; }
                WsPath::AllBut(g) => {
                    ensure!(readonly.len() == 1, "every file but {g:?} must be the only read-only path");
                    s.whole = true;
                    s.tree = true;
                    s.except.push(format!(":(exclude,glob){g}"));
                }
            }
        }
        for p in except {
            s.except.push(p.exclude_spec().with_context(|| format!("every file but {:?} can't be writable", p.text()))?);
            s.tree |= matches!(p, WsPath::Glob(_));
        }
        Ok(s)
    }
}

/// `except`: paths under the read-only ones that stay writable (`tests/qa` of a `mode: ro` qa,
/// the test files of a test author on a glob layout). `store`: a new private directory for the
/// file copies, outside the worktree (made here, replacing a leftover; removed when the
/// snapshot is dropped).
pub fn take(wt: &Path, readonly: &[WsPath], whole: bool, except: &[WsPath], store: &Path) -> Result<Snapshot> {
    use std::os::unix::fs::DirBuilderExt;
    let racy = racy_from();
    ensure!(!store.starts_with(wt), "the guard's store {} is inside the worktree", store.display());
    if std::fs::symlink_metadata(store).is_ok() { std::fs::remove_dir_all(store).with_context(|| format!("removing {}", store.display()))?; }
    std::fs::DirBuilder::new().mode(0o700).create(store).with_context(|| store.display().to_string())?;
    // From here an error drops `snap`, and the store with it.
    let Scope { specs, dirs, whole, tree, except, glob } = Scope::new(readonly, whole, except)?;
    let mut snap = Snapshot { specs, dirs, whole, tree, except, glob, store: store.into(),
        files: BTreeMap::new(), rules: vec![], ignored: BTreeSet::new(), locked: BTreeSet::new(), seen: Default::default() };
    let mut n = 0;
    remove_special_rule_files(wt, &snap.dirs, tree, &BTreeSet::new())?;
    snap.ignored = ignored_dirs(wt, &snap.dirs, tree, &snap.except)?;
    // Directories git can't open in the ignored trees there now are recorded, not unlocked.
    let mut locked = BTreeSet::new();
    let mut names = {
        let opaque = snap.ignored.clone();
        snap.listing_with(wt, &mut |d: &Path| {
            let inside = opaque.iter().any(|o| d.starts_with(o));
            if inside { locked.insert(d.to_path_buf()); }
            inside
        })?
    };
    snap.locked = locked;
    names.extend(ro_ignore_files(wt, &snap.dirs, tree, &snap.except)?);
    // The path in the error (Grill round 4, R4-M1): a file the guard can't read is otherwise
    // hard to find. The executor scrubs mounted values from it.
    for p in names {
        let e = read(wt, &p, store, &mut n).with_context(|| format!("reading {}", p.display()))?;
        snap.files.insert(p, e);
    }
    for rel in outside_rules(wt, if tree { &[] } else { &snap.dirs })? {
        // A directory in a rule file's place holds no rules: the same as none.
        let e = read(wt, &rel, store, &mut n).with_context(|| format!("reading {}", rel.display()))?.filter(|e| !matches!(e, Entry::Dir));
        snap.rules.push((rel, e));
    }
    let seen = snap.files.iter().filter_map(|(p, e)| match e {
        Some(Entry::File { meta, .. }) if meta.ctime < racy => Some((p.clone(), *meta)),
        _ => None,
    }).collect();
    snap.seen = Mutex::new(seen);
    Ok(snap)
}

impl Snapshot {
    /// The read-only files git lists, and for a glob scope those it doesn't (`hidden`).
    fn listing(&self, wt: &Path) -> Result<Vec<PathBuf>> {
        self.listing_with(wt, &mut |d: &Path| self.locked.iter().any(|l| d.starts_with(l)))
    }

    /// `listing`, leaving alone the directories `leave` names (`ls_entries`).
    fn listing_with(&self, wt: &Path, leave: &mut dyn FnMut(&Path) -> bool) -> Result<Vec<PathBuf>> {
        let mut v = list(wt, &self.specs, self.whole, &self.except)?;
        if self.glob { v.extend(hidden(wt, &self.specs, self.whole, &self.except, &self.ignored, leave)?); }
        Ok(v)
    }

    /// Whether `rel` holds what `take` saw. A file is read only when its `lstat` isn't one
    /// known to go with the snapshot's bytes.
    fn unchanged(&self, wt: &Path, rel: &Path, racy: i128) -> Result<bool> {
        let want = self.files.get(rel).and_then(Option::as_ref);
        let Some((d, n)) = parent(wt, rel, false)? else { return Ok(want.is_none()) };
        let st = match rustix::fs::statat(&d, &n, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(want.is_none()),
            Err(e) => return Err(e.into()),
        };
        let ft = FileType::from_raw_mode(st.st_mode);
        Ok(match want {
            None => !matches!(ft, FileType::RegularFile | FileType::Symlink | FileType::Directory),
            Some(Entry::Dir) => ft == FileType::Directory,
            Some(Entry::Link(t)) => ft == FileType::Symlink && rustix::fs::readlinkat(&d, &n, vec![])?.as_bytes() == t.as_os_str().as_bytes(),
            Some(Entry::File { meta, copy }) => {
                let now = Meta::of(&st);
                if ft != FileType::RegularFile || now.size != meta.size || now.mode != meta.mode { return Ok(false); }
                if self.seen.lock().unwrap().get(rel) == Some(&now) { return Ok(true); }
                let fd = rustix::fs::openat(&d, &n, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK, Mode::empty())?;
                let opened = Meta::of(&rustix::fs::fstat(&fd)?);
                let same = opened == now && same_bytes(std::fs::File::from(fd), std::fs::File::open(self.store.join(copy))?)?;
                if same && now.ctime < racy { self.seen.lock().unwrap().insert(rel.to_path_buf(), now); }
                same
            }
        })
    }

    /// Whether the role's own `.gitignore` edits may stay (glob layouts spec §5.3, S2S-102): a
    /// scope of read-only globs only (the implementer). Its rule files aren't its protected
    /// files, they only decide what git sees of them; a role whose read-only paths include a
    /// directory, or whose scope is the whole tree (the test author), keeps none.
    fn keeps_rules(&self) -> bool {
        self.glob && !self.whole && self.dirs.is_empty() && self.except.is_empty()
    }

    /// The protected files git ignores now: tracked ones a rule matches, and untracked ones,
    /// one by one, in ignored directories too. Directories `take` found locked in ignored
    /// trees stay left alone (as in `listing`).
    fn ignored_protected(&self, wt: &Path) -> Result<BTreeSet<PathBuf>> {
        let leave = &mut |d: &Path| self.locked.iter().any(|l| d.starts_with(l));
        Ok(ls_entries(wt, &["--cached"], &["--ignored", "--exclude-standard"], &self.specs, leave)?.iter().map(|p| entry_path(p)).collect())
    }

    /// The role's `.gitignore`s that differ from `take`'s, as they are now (copied into
    /// `own`), when they may stay pending the ignore check (`keeps_rules`): `None` when none
    /// differs, or one can't stay whatever else it does: an edit that may make git ignore a
    /// path (`only_unignores`: a test file the test author writes later included), not a regular
    /// file (git doesn't read a symlinked one; nor one `take` saw), a `.gitignore` that is itself
    /// a protected file, or one that can't be read.
    fn own_rules(&self, wt: &Path, own: &Path, racy: i128) -> Option<Vec<(PathBuf, Option<Entry>)>> {
        let mut rules = ro_ignore_files(wt, &self.dirs, self.tree, &self.except).ok()?;
        rules.extend(self.files.keys().filter(|k| k.file_name() == Some(OsStr::new(".gitignore"))).cloned());
        rules.sort();
        rules.dedup();
        let mut differ = vec![];
        for rel in rules {
            if !self.unchanged(wt, &rel, racy).ok()? { differ.push(rel); }
        }
        if differ.is_empty() { return None; }
        if self.listing(wt).ok()?.iter().any(|p| p.file_name() == Some(OsStr::new(".gitignore"))) { return None; }
        if std::fs::symlink_metadata(own).is_ok() { std::fs::remove_dir_all(own).ok()?; }
        std::fs::create_dir(own).ok()?;
        let mut n = 0;
        let mut v = vec![];
        for rel in differ {
            let e = read(wt, &rel, own, &mut n).ok()?;
            let bytes = |store: &Path, e: Option<&Entry>| -> Option<Vec<u8>> {
                match e {
                    None => Some(vec![]),
                    Some(Entry::File { copy, .. }) => std::fs::read(store.join(copy)).ok(),
                    Some(Entry::Link(_) | Entry::Dir) => None,
                }
            };
            let (old, new) = (bytes(&self.store, self.files.get(&rel).and_then(Option::as_ref))?, bytes(own, e.as_ref())?);
            if !only_unignores(&old, &new) { return None; }
            v.push((rel, e));
        }
        Some(v)
    }

    /// Puts the role's own `.gitignore`s (`own_rules`) back in place of `take`'s, which the
    /// restore just put back, when that changes no protected file's ignore status here (the
    /// files as `take` saw them); else `take`'s go back again. True when they stay.
    fn keep_own_rules(&self, wt: &Path, own: &Path, mine: &[(PathBuf, Option<Entry>)], racy: i128) -> Result<bool> {
        let before = match self.ignored_protected(wt) {
            Ok(b) => b,
            Err(_) => return Ok(false),
        };
        let applied = mine.iter().try_for_each(|(rel, e)| set(wt, rel, e.as_ref(), own));
        if applied.is_ok() && self.ignored_protected(wt).is_ok_and(|after| after == before) { return Ok(true); }
        let mut errs = vec![];
        for (rel, _) in mine {
            if let Err(e) = self.fix(wt, rel, racy) { errs.push(format!("{}: {e:#}", rel.to_string_lossy())); }
        }
        ensure!(errs.is_empty(), "putting back the ignore files: {}", errs.join("; "));
        Ok(false)
    }

    /// Put `rel` back as `take` saw it; true when it differed.
    fn fix(&self, wt: &Path, rel: &Path, racy: i128) -> Result<bool> {
        // An unreadable file counts as changed.
        if matches!(self.unchanged(wt, rel, racy), Ok(true)) { return Ok(false); }
        set(wt, rel, self.files.get(rel).and_then(Option::as_ref), &self.store)?;
        Ok(true)
    }

    /// Put every changed path back as `take` saw it. Returns the sorted paths it changed, also
    /// when it fails part way: then with the error. Files are judged by the ignore rules of `take`
    /// time; a path that can't be restored doesn't stop the others, and all of them are named in
    /// the error. Even when git can't list the read-only paths, every path `take` saw is put
    /// back. The snapshot can be restored against any number of times.
    pub fn restore(&self, wt: &Path) -> (Vec<String>, Option<anyhow::Error>) {
        let mut changed = BTreeSet::new();
        let err = self.restore_into(wt, &mut changed).err();
        (changed.into_iter().collect(), err)
    }

    fn restore_into(&self, wt: &Path, changed: &mut BTreeSet<String>) -> Result<()> {
        let racy = racy_from();
        // By path: one an early pass can't fix and a later one does is not an error.
        let mut errs: BTreeMap<PathBuf, anyhow::Error> = BTreeMap::new();
        let mut other: Vec<String> = vec![];
        // Before git reads any rule file: none may be one it blocks on.
        let special = match remove_special_rule_files(wt, &self.dirs, self.tree, &self.ignored) {
            Ok(gone) => { let none = gone.is_empty(); changed.extend(gone); none }
            Err(e) => { other.push(format!("removing special rule files: {e:#}")); false }
        };
        // The role's own `.gitignore` edits (`keeps_rules`), before anything goes back. Not
        // when it planted a rule file git would block on: those go back as before.
        let own = self.store.join("own");
        let mut mine = match self.keeps_rules() && special {
            true => self.own_rules(wt, &own, racy),
            false => None,
        };
        let mut go = |rel: &Path| match self.fix(wt, rel, racy) {
            Ok(c) => {
                errs.remove(rel);
                if c { changed.insert(rel.to_string_lossy().into_owned()); }
                c
            }
            Err(e) => { errs.insert(rel.to_path_buf(), e); false }
        };
        // List with the take-time rules outside the read-only paths. Today's are moved aside
        // meanwhile, never read: one may be a symlink to anywhere.
        let mut aside = vec![];
        let mut listed = Ok(());
        for (rel, want) in &self.rules {
            match move_aside(wt, rel) {
                Ok(a) => aside.push((rel, a)),
                Err(e) => { listed = Err(e); break; }
            }
            if let Err(e) = set(wt, rel, want.as_ref(), &self.store) { listed = Err(e); break; }
        }
        let listed = listed.and_then(|()| {
            // With the role's files as they are: which protected ones its own rules ignore.
            let theirs = mine.as_ref().and_then(|_| self.ignored_protected(wt).ok());
            if theirs.is_none() { mine = None; }
            // The ignore files under the read-only paths first, until none changes: a new one
            // can't hide files (or another ignore file) from the listing.
            for _ in 0..MAX_RULE_PASSES {
                let mut ig = ro_ignore_files(wt, &self.dirs, self.tree, &self.except)?;
                ig.extend(self.files.keys().filter(|k| k.file_name() == Some(OsStr::new(".gitignore"))).cloned());
                ig.sort();
                ig.dedup();
                let mut again = false;
                for rel in ig { again |= go(&rel); }
                if !again {
                    // The same files under `take`'s rules: the role's may stay only if they
                    // ignore exactly these (a new or edited test file they hide is caught here).
                    if theirs.is_some() && self.ignored_protected(wt).ok() != theirs { mine = None; }
                    return self.listing(wt);
                }
            }
            Err(anyhow!("the ignore files under the read-only paths kept changing"))
        });
        for (rel, a) in aside.iter().rev() {
            if let Err(e) = move_back(wt, rel, a.as_deref(), &self.store) { other.push(format!("{e:#}")); }
        }
        if listed.is_err() { mine = None; }
        let mut all = listed.unwrap_or_else(|e| { other.push(format!("listing the read-only paths: {e:#}")); vec![] });
        // Today's rules too: a file the take-time rules hide (planted since, or there all along)
        // that today's don't is one git would commit. Not in the snapshot, so it goes.
        match self.listing(wt) {
            Ok(now) => all.extend(now),
            Err(e) => other.push(format!("listing the read-only paths with today's ignore rules: {e:#}")),
        }
        all.extend(self.files.keys().cloned());
        all.sort();
        all.dedup();
        for rel in all { go(&rel); }
        // Every protected file is as `take` saw it, and so are the rule files: the role's own
        // go back in their place when they ignore exactly what `take`'s do.
        if let (Some(m), true, true) = (mine.take(), errs.is_empty(), other.is_empty()) {
            match self.keep_own_rules(wt, &own, &m, racy) {
                Ok(true) => for (rel, _) in &m { changed.remove(&*rel.to_string_lossy()); },
                Ok(false) => {}
                Err(e) => other.push(format!("{e:#}")),
            }
        }
        other.extend(errs.iter().map(|(r, e)| format!("{}: {e:#}", r.to_string_lossy())));
        ensure!(other.is_empty(), "could not restore: {}", other.join("; "));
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
    fn ro(p: &[&str]) -> Vec<WsPath> { p.iter().map(|s| WsPath::Dir(s.to_string())).collect() }

    /// A new store path outside every worktree; the snapshot removes it when dropped.
    fn store() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!("dat-guard-test-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    }

    fn take(wt: &Path, readonly: &[WsPath], whole: bool, except: &[WsPath]) -> Snapshot {
        super::take(wt, readonly, whole, except, &store()).unwrap()
    }
    fn ok((changed, err): (Vec<String>, Option<anyhow::Error>)) -> Vec<String> {
        assert!(err.is_none(), "{err:?}");
        changed
    }

    #[test]
    fn reverts_edits_to_readonly_files() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
        fs::write(d.path().join("tests/a.php"), "X").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn removes_new_and_restores_deleted() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
        fs::write(d.path().join("tests/n.php"), "N").unwrap();
        fs::remove_file(d.path().join("tests/a.php")).unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php", "tests/n.php"]);
        assert!(!d.path().join("tests/n.php").exists());
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn ignores_ignored_and_writable_paths() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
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
        let s = take(d.path(), &[], true, &[]);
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
        let s = take(p, &[], true, &ro(&["tests/qa"]));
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
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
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
        let s = take(p, &ro(&["tests"]), false, &[]);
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
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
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
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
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
        let s = take(&wt, &ro(&["tests"]), false, &[]);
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
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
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
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
        fs::set_permissions(d.path().join("tests/a.php"), fs::Permissions::from_mode(0o0)).unwrap();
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
        let s = take(p, &ro(&["backend/tests"]), false, &[]);
        symlink(host.path().join("id_ed25519"), p.join("backend/.gitignore")).unwrap();
        // A symlinked rule file at take time is not read through either.
        let s2 = take(p, &ro(&["backend/tests"]), false, &[]);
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
        let s = take(p, &ro(&["backend/tests"]), false, &[]);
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
        let s = take(&wt, &ro(&["tests"]), false, &[]);
        fs::write(wt.join("tests/a.php"), "X").unwrap();
        assert_eq!(ok(s.restore(&wt)), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(wt.join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn a_new_nested_repo_under_readonly_is_removed() {
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]);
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
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::remove_file(p.join("tests/a.php")).unwrap();
        fs::create_dir_all(p.join("tests/a.php/x")).unwrap();
        assert!(Command::new("git").args(["init", "-q"]).arg(p.join("tests/a.php")).status().unwrap().success());
        assert_eq!(ok(s.restore(p)), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn failed_restore_still_names_what_it_restored() {
        use std::os::unix::fs::symlink;
        let host = tempfile::tempdir().unwrap();
        let d = repo();
        let p = d.path();
        fs::create_dir_all(p.join("backend/tests")).unwrap();
        fs::write(p.join("backend/tests/t.php"), "T").unwrap();
        let s = take(p, &ro(&["tests", "backend/tests"]), false, &[]);
        fs::write(p.join("tests/a.php"), "X").unwrap();
        // `backend` (writable) now points outside the worktree: never written through.
        fs::rename(p.join("backend"), p.join("old")).unwrap();
        symlink(host.path(), p.join("backend")).unwrap();
        let (changed, err) = s.restore(p);
        assert_eq!(changed, ["tests/a.php"]);
        assert!(err.unwrap().to_string().contains("backend/tests/t.php"));
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    /// Re-review N1: git prints the name of a directory it can't open raw, newlines and all;
    /// the files in one still go.
    #[test]
    fn an_unreadable_directory_with_a_newline_in_its_name_does_not_hide_files() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]);
        let odd = p.join("tests/a\nb");
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join("EvilTest.php"), "e").unwrap();
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
        let (changed, err) = s.restore(p);
        if odd.exists() { fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap(); }
        assert!(err.is_none(), "{err:?}");
        assert_eq!(changed, ["tests/a\nb/EvilTest.php"]);
        assert!(!odd.join("EvilTest.php").exists());
    }

    #[test]
    fn unopened_dirs_reads_raw_names_and_flags_what_it_cannot_parse() {
        let err = b"warning: could not open directory 'tests/a\nb/': Permission denied\nwarning: could not open directory 'x/': Permission denied\n";
        assert_eq!(unopened_dirs(err), [Some(b"tests/a\nb/".as_slice()), Some(b"x/".as_slice())]);
        assert_eq!(unopened_dirs(b"warning: could not open directory 'cut"), [None]);
        assert!(unopened_dirs(b"").is_empty());
    }

    /// Re-review N1: a directory git names that can't be found again fails the listing.
    #[test]
    fn a_named_directory_that_cannot_be_found_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let p = d.path();
        // Unreadable, and its name has `': ` in it: git's warning can't be cut at the right place.
        let odd = p.join("tests/x': y");
        fs::create_dir_all(&odd).unwrap();
        fs::write(odd.join("EvilTest.php"), "e").unwrap();
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o000)).unwrap();
        let r = ls(p, &["--exclude-standard"], &["tests".into()]);
        fs::set_permissions(&odd, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err(), "{r:?}");
    }

    /// Final review I2: a directory the command made read-only (or unreadable) doesn't keep
    /// the files planted in it.
    #[test]
    fn a_readonly_directory_does_not_keep_planted_files() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::create_dir_all(p.join("tests/sub")).unwrap();
        fs::write(p.join("tests/sub/EvilTest.php"), "e").unwrap();
        fs::set_permissions(p.join("tests/sub"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::create_dir_all(p.join("tests/hid")).unwrap();
        fs::write(p.join("tests/hid/Evil2Test.php"), "e").unwrap();
        fs::set_permissions(p.join("tests/hid"), fs::Permissions::from_mode(0o000)).unwrap();
        fs::remove_file(p.join("tests/a.php")).unwrap();
        fs::set_permissions(p.join("tests"), fs::Permissions::from_mode(0o555)).unwrap();
        let (changed, err) = s.restore(p);
        for dir in ["tests", "tests/sub", "tests/hid"] {
            if p.join(dir).exists() { fs::set_permissions(p.join(dir), fs::Permissions::from_mode(0o755)).unwrap(); }
        }
        assert!(err.is_none(), "{err:?}");
        assert_eq!(changed, ["tests/a.php", "tests/hid/Evil2Test.php", "tests/sub/EvilTest.php"]);
        assert!(!p.join("tests/sub/EvilTest.php").exists() && !p.join("tests/hid/Evil2Test.php").exists());
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    /// Final review I2: a file name that isn't UTF-8 doesn't stop the restore.
    #[test]
    fn a_non_utf8_name_is_restored_too() {
        use std::os::unix::ffi::OsStrExt;
        let d = repo();
        let p = d.path();
        let odd = p.join("tests").join(std::ffi::OsStr::from_bytes(b"Evil\xffTest.php"));
        fs::write(&odd, "kept").unwrap();
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::write(&odd, "changed").unwrap();
        fs::write(p.join("tests").join(std::ffi::OsStr::from_bytes(b"New\xfeTest.php")), "e").unwrap();
        fs::write(p.join("tests/a.php"), "X").unwrap();
        let changed = ok(s.restore(p));
        assert_eq!(changed.len(), 3, "{changed:?}");
        assert!(changed.contains(&"tests/a.php".to_string()));
        assert_eq!(fs::read_to_string(&odd).unwrap(), "kept");
        assert!(!p.join("tests").join(std::ffi::OsStr::from_bytes(b"New\xfeTest.php")).exists());
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    /// Final review I2: when git can't list, what `take` saw is still put back.
    #[test]
    fn a_listing_error_still_restores_what_take_saw() {
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::write(p.join("tests/a.php"), "X").unwrap();
        let index = fs::read(p.join(".git/index")).unwrap();
        fs::write(p.join(".git/index"), "garbage").unwrap();
        let (changed, err) = s.restore(p);
        fs::write(p.join(".git/index"), index).unwrap();
        assert_eq!(changed, ["tests/a.php"]);
        assert!(format!("{:#}", err.unwrap()).contains("listing"));
        assert_eq!(fs::read_to_string(p.join("tests/a.php")).unwrap(), "A");
    }

    /// Final review I3: a write right after `take` that keeps the size (and maybe every
    /// timestamp, within one tick) is still caught: such a file is compared by its bytes.
    #[test]
    fn a_same_size_write_right_after_take_is_caught() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false, &[]);
        fs::write(d.path().join("tests/a.php"), "Z").unwrap();
        assert_eq!(ok(s.restore(d.path())), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
        // Rewritten with the same bytes: a new inode, nothing to report.
        fs::remove_file(d.path().join("tests/a.php")).unwrap();
        fs::write(d.path().join("tests/a.php"), "A").unwrap();
        assert!(ok(s.restore(d.path())).is_empty());
    }

    /// Final review I3: the bytes live in a private store outside the worktree, not in memory;
    /// a file whose `lstat` is unchanged (and not racy) is never read; the store goes with the snapshot.
    #[test]
    fn unchanged_files_are_not_read_and_the_store_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let at = store();
        let s = super::take(d.path(), &ro(&["tests"]), false, &[], &at).unwrap();
        assert_eq!(fs::metadata(&at).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(!at.starts_with(d.path()));
        // Spoil every copy: an unchanged file is judged by its lstat alone.
        for e in fs::read_dir(&at).unwrap() { fs::write(e.unwrap().path(), "spoiled").unwrap(); }
        assert!(ok(s.restore(d.path())).is_empty());
        drop(s);
        assert!(!at.exists());
        assert!(super::take(d.path(), &[], false, &[], &d.path().join("store")).is_err(), "a store in the worktree");
    }

    /// Final review I3: ignored trees (vendor/) aren't walked for ignore files.
    #[test]
    fn ignored_trees_are_not_walked() {
        let d = repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "tests/_output/\nvendor/\n").unwrap();
        fs::create_dir_all(p.join("vendor/pkg")).unwrap();
        fs::write(p.join("vendor/pkg/.gitignore"), "*\n").unwrap();
        let s = take(p, &[], true, &[]);
        assert!(!s.files.keys().any(|k| k.starts_with("vendor")), "{:?}", s.files.keys().collect::<Vec<_>>());
        assert!(ro_ignore_files(p, &[], true, &[]).unwrap().iter().all(|k| !k.starts_with("vendor")));
    }

    /// Grill C-I1: a file the take-time rules hide (planted since, or there all along) that a
    /// change to a writable rule file un-ignores is removed: git would commit it. Ignored files
    /// nobody un-ignored stay.
    #[test]
    fn a_file_unignored_after_take_is_removed() {
        let d = repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "tests/_output/\ntests/Gen*\n").unwrap();
        fs::create_dir_all(p.join("tests/_output")).unwrap();
        fs::write(p.join("tests/_output/old.log"), "o").unwrap();
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::write(p.join("tests/GenEvilTest.php"), "e").unwrap();
        fs::write(p.join(".gitignore"), "").unwrap();
        assert_eq!(ok(s.restore(p)), ["tests/GenEvilTest.php", "tests/_output/old.log"]);
        assert!(!p.join("tests/GenEvilTest.php").exists() && !p.join("tests/_output/old.log").exists());
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "", "a writable rule file is the agent's");
        fs::write(p.join(".gitignore"), "tests/_output/\n").unwrap();
        fs::write(p.join("tests/_output/new.log"), "n").unwrap();
        assert!(ok(s.restore(p)).is_empty());
        assert!(p.join("tests/_output/new.log").exists());
    }

    /// A Go-style repository: tests beside the code.
    fn go_repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        for (f, c) in [("a.go", "A"), ("a_test.go", "AT"), ("pkg/b.go", "B"), ("pkg/b_test.go", "BT"), (".gitignore", "vendor/\n")] {
            fs::create_dir_all(p.join(f).parent().unwrap()).unwrap();
            fs::write(p.join(f), c).unwrap();
        }
        for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
            assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success());
        }
        d
    }
    fn glob() -> WsPath { WsPath::Glob("**/*_test.go".into()) }

    /// Glob layouts spec §5.3, the implementer (`readonly: [Glob]`): every change to a test
    /// file goes back, at any depth; its source work stays. Rule files are the whole tree's: a
    /// new `.gitignore` anywhere can't hide a new test file.
    #[test]
    fn a_glob_readonly_path_guards_the_test_files() {
        let d = go_repo();
        let p = d.path();
        let s = take(p, &[glob()], false, &[]);
        fs::write(p.join("a_test.go"), "X").unwrap();
        fs::remove_file(p.join("pkg/b_test.go")).unwrap();
        fs::create_dir_all(p.join("pkg/n/m")).unwrap();
        fs::write(p.join("pkg/n/m/new_test.go"), "N").unwrap();
        fs::rename(p.join("a_test.go"), p.join("moved.go")).unwrap();
        fs::write(p.join("pkg/.gitignore"), "hidden_test.go\n").unwrap();
        fs::write(p.join("pkg/hidden_test.go"), "H").unwrap();
        fs::write(p.join("a.go"), "src work").unwrap();
        fs::write(p.join("pkg/new.go"), "new src").unwrap();
        fs::rename(p.join("pkg/b.go"), p.join("pkg/c.go")).unwrap();
        assert_eq!(ok(s.restore(p)), ["a_test.go", "pkg/.gitignore", "pkg/b_test.go", "pkg/hidden_test.go", "pkg/n/m/new_test.go"]);
        assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
        assert_eq!(fs::read_to_string(p.join("pkg/b_test.go")).unwrap(), "BT");
        assert!(!p.join("pkg/n/m/new_test.go").exists() && !p.join("pkg/hidden_test.go").exists() && !p.join("pkg/.gitignore").exists());
        for (f, c) in [("a.go", "src work"), ("pkg/new.go", "new src"), ("pkg/c.go", "B"), ("moved.go", "X")] {
            assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{f} is the implementer's");
        }
        assert!(!p.join("pkg/b.go").exists());
        // The root `.gitignore` is guarded too: one that ignores the tests can't hide an edit.
        let s = take(p, &[glob()], false, &[]);
        fs::write(p.join(".gitignore"), "vendor/\n*_test.go\n").unwrap();
        fs::write(p.join("a_test.go"), "Y").unwrap();
        assert_eq!(ok(s.restore(p)), [".gitignore", "a_test.go"]);
        assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
    }

    /// Glob layouts spec §5.3, the test author (`whole: true, except: [Glob]`, which
    /// `AllBut(g)` read-only is too): every change to a non-test file goes back; its test work
    /// stays.
    #[test]
    fn every_file_but_the_glob_is_guarded() {
        for form in [(vec![], true, vec![glob()]), (vec![WsPath::AllBut("**/*_test.go".into())], false, vec![])] {
            let d = go_repo();
            let p = d.path();
            let s = take(p, &form.0, form.1, &form.2);
            fs::write(p.join("a.go"), "X").unwrap();
            fs::remove_file(p.join("pkg/b.go")).unwrap();
            fs::create_dir_all(p.join("pkg/n/m")).unwrap();
            fs::write(p.join("pkg/n/m/new.go"), "N").unwrap();
            fs::rename(p.join("a.go"), p.join("a2_test.go")).unwrap();
            fs::write(p.join("pkg/.gitignore"), "hidden.go\n").unwrap();
            fs::write(p.join("pkg/hidden.go"), "H").unwrap();
            fs::write(p.join("a_test.go"), "test work").unwrap();
            fs::write(p.join("pkg/n/m/new_test.go"), "new test").unwrap();
            fs::rename(p.join("pkg/b_test.go"), p.join("pkg/c_test.go")).unwrap();
            assert_eq!(ok(s.restore(p)), ["a.go", "pkg/.gitignore", "pkg/b.go", "pkg/hidden.go", "pkg/n/m/new.go"], "{form:?}");
            assert_eq!(fs::read_to_string(p.join("a.go")).unwrap(), "A");
            assert_eq!(fs::read_to_string(p.join("pkg/b.go")).unwrap(), "B");
            assert!(!p.join("pkg/n/m/new.go").exists() && !p.join("pkg/hidden.go").exists() && !p.join("pkg/.gitignore").exists());
            for (f, c) in [("a_test.go", "test work"), ("pkg/n/m/new_test.go", "new test"), ("pkg/c_test.go", "BT"), ("a2_test.go", "X")] {
                assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{f} is the test author's");
            }
            assert!(!p.join("pkg/b_test.go").exists());
        }
    }

    fn git_in(p: &Path, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(p).args(args).status().unwrap().success(), "{args:?}");
    }

    fn commit_all(p: &Path) {
        git_in(p, &["add", "-A"]);
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c"]);
    }

    /// S2S-102 (glob layouts spec §5.3): the implementer's own `.gitignore` edits stay when no
    /// test file's ignore status changes: a rule that un-ignores a fixture, a new nested rule
    /// file (one that ignores itself too), a deleted one. Its test file edits still go back,
    /// and a later restore (the box shell's next call) leaves the kept rules alone.
    #[test]
    fn an_implementers_own_gitignore_edits_stay() {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\n*.yml\n").unwrap();
        fs::write(p.join("pkg/.gitignore"), "*.log\n").unwrap();
        commit_all(p);
        let s = take(p, &[glob()], false, &[]);
        let root = "vendor/\n*.yml\n!some/fixture.yml\n";
        fs::write(p.join(".gitignore"), root).unwrap();
        fs::create_dir_all(p.join("some")).unwrap();
        fs::write(p.join("some/fixture.yml"), "f").unwrap();
        fs::write(p.join("some/.gitignore"), "# fixtures\n!*.yml\n").unwrap();
        fs::remove_file(p.join("pkg/.gitignore")).unwrap();
        fs::write(p.join("a_test.go"), "X").unwrap();
        assert_eq!(ok(s.restore(p)), ["a_test.go"]);
        assert_eq!(fs::read_to_string(p.join("a_test.go")).unwrap(), "AT");
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), root);
        assert_eq!(fs::read_to_string(p.join("some/.gitignore")).unwrap(), "# fixtures\n!*.yml\n");
        assert!(!p.join("pkg/.gitignore").exists());
        assert_eq!(fs::read_to_string(p.join("some/fixture.yml")).unwrap(), "f");
        assert!(ok(s.restore(p)).is_empty());
        assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), root);
    }

    /// S2S-102 (glob layouts spec §5.3): an implementer's `.gitignore` edit that changes whether
    /// git ignores a test file still goes back, whole: one that hides a tracked test file it
    /// edits, a new test file, an untracked one it deleted, or un-hides an ignored one; and one
    /// that isn't a regular file.
    #[test]
    fn an_implementers_gitignore_that_hides_a_test_file_goes_back() {
        type Case = (&'static str, fn(&Path), &'static [&'static str]);
        let cases: [Case; 6] = [
            ("hides a tracked test file it edits", |p| {
                fs::write(p.join(".gitignore"), "vendor/\npkg/\n").unwrap();
                fs::write(p.join("pkg/b_test.go"), "X").unwrap();
            }, &[".gitignore", "pkg/b_test.go"]),
            ("a negation can't keep the test file", |p| {
                fs::write(p.join(".gitignore"), "vendor/\npkg/*\n!pkg/b.go\n").unwrap();
            }, &[".gitignore"]),
            ("hides a new test file", |p| {
                fs::write(p.join("pkg/.gitignore"), "new_test.go\n").unwrap();
                fs::write(p.join("pkg/new_test.go"), "N").unwrap();
            }, &["pkg/.gitignore", "pkg/new_test.go"]),
            ("hides an untracked test file it deleted", |p| {
                fs::remove_file(p.join("u_test.go")).unwrap();
                fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\nu_test.go\n").unwrap();
            }, &[".gitignore", "u_test.go"]),
            ("un-hides an ignored test file", |p| {
                fs::write(p.join(".gitignore"), "vendor/\n").unwrap();
            }, &[".gitignore"]),
            ("a symlink in a rule file's place", |p| {
                fs::write(p.join("rules"), "vendor/\ngen_test.go\n# x\n").unwrap();
                fs::remove_file(p.join(".gitignore")).unwrap();
                std::os::unix::fs::symlink("rules", p.join(".gitignore")).unwrap();
            }, &[".gitignore"]),
        ];
        for (what, change, reverted) in cases {
            let d = go_repo();
            let p = d.path();
            fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\n").unwrap();
            commit_all(p);
            fs::write(p.join("gen_test.go"), "GEN").unwrap();
            fs::write(p.join("u_test.go"), "U").unwrap();
            let s = take(p, &[glob()], false, &[]);
            change(p);
            assert_eq!(ok(s.restore(p)), reverted, "{what}");
            assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "vendor/\ngen_test.go\n", "{what}");
            assert!(!p.join("pkg/.gitignore").exists() && !p.join("pkg/new_test.go").exists(), "{what}");
            for (f, c) in [("pkg/b_test.go", "BT"), ("u_test.go", "U"), ("gen_test.go", "GEN")] {
                assert_eq!(fs::read_to_string(p.join(f)).unwrap(), c, "{what}: {f}");
            }
        }
    }

    /// Round 6, I1: only an edit that can never newly ignore a path stays (glob layouts spec
    /// §5.3): added lines that are negations, comments or blank, removed lines that aren't
    /// negations, the rest in the same order. A rule that matches no test file yet would hide the
    /// test author's later one from every commit, so it goes back.
    #[test]
    fn only_an_implementers_un_ignoring_rule_edits_stay() {
        let cases: [(&str, &str, &str, &str, bool); 13] = [
            ("a rule no test file matches yet", "pkg/feat/.gitignore", "", "*_test.go\n", false),
            ("S2S-102: a negation after the rule", ".gitignore", "vendor/\npbs.*\n", "vendor/\npbs.*\n!modules/r2b2/analytics/pbs.r2b2.yml\n", true),
            ("a comment, a blank and a spaces-only line", ".gitignore", "vendor/\n", "vendor/\n# fixtures\n\n   \n!x.yml\r\n", true),
            ("a positive line removed", ".gitignore", "vendor/\n*.log\n", "vendor/\n", true),
            ("a file of positive lines deleted", "pkg/.gitignore", "*.log\n", "", true),
            ("a negation removed", ".gitignore", "vendor/\n*.yml\n!keep.yml\n", "vendor/\n*.yml\n", false),
            ("a file with a negation deleted", "pkg/.gitignore", "*.log\n!keep.log\n", "", false),
            ("an escaped `\\!` is a pattern", ".gitignore", "vendor/\n", "vendor/\n\\!x.yml\n", false),
            ("an escaped `\\#` is a pattern", ".gitignore", "vendor/\n", "vendor/\n\\#x\n", false),
            ("a leading space is a pattern", ".gitignore", "vendor/\n", "vendor/\n !x.yml\n", false),
            ("a tab-only line is a pattern", ".gitignore", "vendor/\n", "vendor/\n\t\n", false),
            ("a positive line moved below a negation", ".gitignore", "vendor/\n*.yml\n!keep.yml\n", "vendor/\n!keep.yml\n*.yml\n", false),
            ("a negation moved above its rule", ".gitignore", "*.yml\n!keep.yml\nvendor/\n", "!keep.yml\n*.yml\nvendor/\n", false),
        ];
        for (what, rel, old, new, kept) in cases {
            let d = go_repo();
            let p = d.path();
            fs::create_dir_all(p.join("pkg/feat")).unwrap();
            fs::write(p.join("pkg/feat/feat.go"), "F").unwrap();
            match old.is_empty() {
                true => { let _ = fs::remove_file(p.join(rel)); }
                false => fs::write(p.join(rel), old).unwrap(),
            }
            commit_all(p);
            let s = take(p, &[glob()], false, &[]);
            match new.is_empty() {
                true => fs::remove_file(p.join(rel)).unwrap(),
                false => fs::write(p.join(rel), new).unwrap(),
            }
            let reverted = ok(s.restore(p));
            let now = fs::read_to_string(p.join(rel)).unwrap_or_default();
            match kept {
                true => assert!(reverted.is_empty() && now == new, "{what}: kept, got {reverted:?} {now:?}"),
                false => assert!(reverted == [rel] && now == old, "{what}: put back, got {reverted:?} {now:?}"),
            }
        }
    }

    /// Round 7: git drops a rule file over 100 MiB whole (its negations too), and reads a UTF-8
    /// byte-order mark only at a file's start: an edit to a file over 1 MiB, or to one with a
    /// BOM anywhere, before or after, goes back even when its lines only un-ignore.
    #[test]
    fn a_big_or_bom_rule_edit_goes_back() {
        let big = format!("vendor/\n#{}\n!x.yml\n", "x".repeat(1 << 20));
        let cases: [(&str, String, String); 4] = [
            ("over 1 MiB", "vendor/\n".into(), big),
            ("a BOM line removed", "\u{feff}!x.yml\nvendor/\n".into(), "vendor/\n".into()),
            ("a comment above a BOM line", "\u{feff}!x.yml\nvendor/\n".into(), "# c\n\u{feff}!x.yml\nvendor/\n".into()),
            ("a BOM in the new file", "vendor/\n".into(), "vendor/\n!x.yml\n\u{feff}# c\n".into()),
        ];
        for (what, old, new) in cases {
            let d = go_repo();
            let p = d.path();
            fs::write(p.join(".gitignore"), &old).unwrap();
            commit_all(p);
            let s = take(p, &[glob()], false, &[]);
            fs::write(p.join(".gitignore"), &new).unwrap();
            assert_eq!(ok(s.restore(p)), [".gitignore"], "{what}");
            assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), old, "{what}");
        }
    }

    /// S2S-102: `.gitignore`s aren't test files, so the test author's edits to them still go back.
    #[test]
    fn the_test_authors_gitignore_edits_still_go_back() {
        for form in [(vec![], true, vec![glob()]), (vec![WsPath::AllBut("**/*_test.go".into())], false, vec![])] {
            let d = go_repo();
            let p = d.path();
            let s = take(p, &form.0, form.1, &form.2);
            fs::write(p.join(".gitignore"), "vendor/\n!some/fixture.yml\n").unwrap();
            assert_eq!(ok(s.restore(p)), [".gitignore"], "{form:?}");
            assert_eq!(fs::read_to_string(p.join(".gitignore")).unwrap(), "vendor/\n", "{form:?}");
        }
    }

    /// Grill round 1, C (implementer): git-ignored test files are guarded too: a pre-existing
    /// one overwritten goes back, a new one under an existing rule (in an ignored directory or
    /// not) goes, also one an ignore rule the implementer added hides.
    #[test]
    fn ignored_test_files_are_guarded() {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\n").unwrap();
        fs::write(p.join("gen_test.go"), "GEN").unwrap();
        fs::create_dir_all(p.join("vendor/x")).unwrap();
        fs::write(p.join("vendor/x/v.go"), "V").unwrap();
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
        let s = take(p, &[glob()], false, &[]);
        fs::write(p.join("gen_test.go"), "forbidden").unwrap();
        fs::write(p.join("vendor/x/zz_test.go"), "planted").unwrap();
        fs::write(p.join("vendor/x/v.go"), "theirs to change").unwrap();
        fs::write(p.join(".gitignore"), "vendor/\ngen_test.go\nzz_test.go\n").unwrap();
        fs::write(p.join("zz_test.go"), "planted").unwrap();
        assert_eq!(ok(s.restore(p)), [".gitignore", "gen_test.go", "vendor/x/zz_test.go", "zz_test.go"]);
        assert_eq!(fs::read_to_string(p.join("gen_test.go")).unwrap(), "GEN");
        assert!(!p.join("vendor/x/zz_test.go").exists() && !p.join("zz_test.go").exists());
        assert_eq!(fs::read_to_string(p.join("vendor/x/v.go")).unwrap(), "theirs to change", "not a test file");
    }

    /// Grill round 1, C (test author): ignored files outside the ignored directories there at
    /// take are guarded, also in a new ignored directory; its own ignored test files stay.
    #[test]
    fn ignored_source_files_are_guarded() {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\n*.gen.go\nout/\nlocal.go\nlocal_test.go\n").unwrap();
        fs::write(p.join("local.go"), "L").unwrap();
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
        let s = take(p, &[], true, &[glob()]);
        fs::write(p.join("local.go"), "forbidden").unwrap();
        fs::write(p.join("pkg/x.gen.go"), "planted").unwrap();
        fs::create_dir_all(p.join("out/deep")).unwrap();
        fs::write(p.join("out/deep/y.go"), "planted").unwrap();
        fs::write(p.join("local_test.go"), "its own").unwrap();
        assert_eq!(ok(s.restore(p)), ["local.go", "out/deep/y.go", "pkg/x.gen.go"]);
        assert_eq!(fs::read_to_string(p.join("local.go")).unwrap(), "L");
        assert!(!p.join("pkg/x.gen.go").exists() && !p.join("out/deep/y.go").exists());
        assert_eq!(fs::read_to_string(p.join("local_test.go")).unwrap(), "its own");
    }

    /// Grill round 2, item 1: in a new ignored directory only the protected additions go; the
    /// test author's own test files there stay.
    #[test]
    fn a_new_ignored_directory_keeps_the_test_authors_tests() {
        let d = go_repo();
        let p = d.path();
        fs::write(p.join(".gitignore"), "vendor/\nout/\n").unwrap();
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
        let s = take(p, &[], true, &[glob()]);
        fs::create_dir_all(p.join("out/deep")).unwrap();
        fs::write(p.join("out/new_test.go"), "allowed").unwrap();
        fs::write(p.join("out/deep/x.go"), "forbidden").unwrap();
        assert_eq!(ok(s.restore(p)), ["out/deep/x.go"]);
        assert_eq!(fs::read_to_string(p.join("out/new_test.go")).unwrap(), "allowed");
        assert!(!p.join("out/deep/x.go").exists());
    }

    /// Grill round 2, item 2: a directory git can't open doesn't hide what's in it from the
    /// glob guard's listing of ignored files: unlocked and listed again, as for `list`.
    #[test]
    fn an_unreadable_ignored_directory_hides_nothing() {
        use std::os::unix::fs::PermissionsExt;
        for implementer in [true, false] {
            let d = go_repo();
            let p = d.path();
            fs::write(p.join(".gitignore"), "vendor/\nout/\n").unwrap();
            fs::create_dir_all(p.join("vendor")).unwrap();
            fs::write(p.join("vendor/v.go"), "V").unwrap();
            git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
            let s = if implementer { take(p, &[glob()], false, &[]) } else { take(p, &[], true, &[glob()]) };
            let (dir, file) = if implementer { ("vendor/locked", "vendor/locked/evil_test.go") } else { ("out/locked", "out/locked/evil.go") };
            fs::create_dir_all(p.join(dir)).unwrap();
            fs::write(p.join(file), "planted").unwrap();
            fs::set_permissions(p.join(dir), fs::Permissions::from_mode(0o000)).unwrap();
            let changed = ok(s.restore(p));
            assert!(changed.contains(&file.to_string()), "{implementer}: {changed:?}");
            assert!(!p.join(file).exists(), "{implementer}");
        }
    }

    /// Grill round 1, D: a new nested repository can't hide test files from a glob guard; one
    /// there at take is left as it is (as for directory paths).
    #[test]
    fn a_nested_repository_cannot_hide_test_files() {
        let d = go_repo();
        let p = d.path();
        fs::create_dir_all(p.join("old")).unwrap();
        git_in(&p.join("old"), &["init", "-q"]);
        let s = take(p, &[glob()], false, &[]);
        fs::create_dir_all(p.join("evil")).unwrap();
        git_in(&p.join("evil"), &["init", "-q"]);
        fs::write(p.join("evil/a_test.go"), "planted").unwrap();
        git_in(&p.join("evil"), &["add", "."]);
        git_in(&p.join("evil"), &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]);
        assert_eq!(ok(s.restore(p)), ["evil"]);
        assert!(!p.join("evil").exists() && p.join("old/.git").exists());
    }

    /// Grill round 1, H: a mode-only change to a test file goes back.
    #[test]
    fn a_permission_change_goes_back() {
        use std::os::unix::fs::PermissionsExt;
        let d = go_repo();
        let p = d.path();
        let before = fs::metadata(p.join("a_test.go")).unwrap().permissions().mode();
        let s = take(p, &[glob()], false, &[]);
        fs::set_permissions(p.join("a_test.go"), fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(ok(s.restore(p)), ["a_test.go"]);
        assert_eq!(fs::metadata(p.join("a_test.go")).unwrap().permissions().mode(), before);
    }

    /// Fail closed: what no pathspec can express is refused, never guarded less.
    #[test]
    fn glob_scopes_that_cant_be_guarded_are_refused() {
        let d = go_repo();
        let all_but = || WsPath::AllBut("**/*_test.go".into());
        assert!(super::take(d.path(), &[all_but(), "docs".into()], false, &[], &store()).is_err());
        assert!(super::take(d.path(), &[], true, &[all_but()], &store()).is_err());
    }

    fn mkfifo(p: &Path) {
        assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
    }

    /// Grill X-4: a fifo in a `.gitignore`'s place, under a read-only path or outside it, can't
    /// hang the restore (git would block opening it): it goes before git runs.
    #[test]
    fn a_fifo_rule_file_does_not_hang_the_restore() {
        let d = repo();
        let p = d.path().to_path_buf();
        let s = take(&p, &ro(&["tests"]), false, &[]);
        fs::create_dir_all(p.join("tests/sub")).unwrap();
        mkfifo(&p.join("tests/.gitignore"));
        mkfifo(&p.join("tests/sub/.gitignore"));
        fs::remove_file(p.join(".gitignore")).unwrap();
        mkfifo(&p.join(".gitignore"));
        let (tx, rx) = std::sync::mpsc::channel();
        let w = p.clone();
        std::thread::spawn(move || { let r = s.restore(&w); let _ = tx.send(r); });
        let changed = ok(rx.recv_timeout(std::time::Duration::from_secs(20)).expect("restore hung"));
        assert_eq!(changed, [".gitignore", "tests/.gitignore", "tests/sub/.gitignore"]);
        for f in [".gitignore", "tests/.gitignore", "tests/sub/.gitignore"] { assert!(fs::symlink_metadata(p.join(f)).is_err(), "{f}"); }
    }

    /// Grill X-4: a git that blocks anyway (a fifo planted after the check) is killed.
    #[test]
    fn a_hanging_helper_is_killed() {
        let t0 = std::time::Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        assert!(output_within(cmd, std::time::Duration::from_millis(300)).is_err());
        assert!(t0.elapsed() < std::time::Duration::from_secs(5));
    }

    /// Grill round 3: an unreadable directory under a read-only path that holds a fifo
    /// `.gitignore` doesn't make git block: once the listing unlocks it, the fifo goes first.
    #[test]
    fn a_fifo_in_an_unreadable_directory_does_not_hang_the_restore() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let p = d.path().to_path_buf();
        let s = take(&p, &ro(&["tests"]), false, &[]);
        fs::create_dir_all(p.join("tests/x")).unwrap();
        mkfifo(&p.join("tests/x/.gitignore"));
        fs::set_permissions(p.join("tests/x"), fs::Permissions::from_mode(0o000)).unwrap();
        let t0 = std::time::Instant::now();
        let (changed, err) = s.restore(&p);
        if p.join("tests/x").exists() { fs::set_permissions(p.join("tests/x"), fs::Permissions::from_mode(0o755)).unwrap(); }
        assert!(t0.elapsed() < std::time::Duration::from_secs(4), "git blocked on the fifo: {:?}", t0.elapsed());
        assert!(err.is_none(), "{err:?}");
        assert!(fs::symlink_metadata(p.join("tests/x/.gitignore")).is_err(), "{changed:?}");
    }

    /// Grill round 2: the walk for special rule files never enters a tree that was ignored at
    /// take time: it neither chmods a locked directory there nor removes anything in it.
    #[test]
    fn ignored_trees_are_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let d = repo();
        let p = d.path();
        fs::create_dir_all(p.join("tests/_output/locked")).unwrap();
        fs::set_permissions(p.join("tests/_output/locked"), fs::Permissions::from_mode(0o000)).unwrap();
        let s = take(p, &ro(&["tests"]), false, &[]);
        mkfifo(&p.join("tests/_output/.gitignore"));
        let (tx, rx) = std::sync::mpsc::channel();
        let w = p.to_path_buf();
        std::thread::spawn(move || { let r = s.restore(&w); let _ = tx.send(r); });
        let r = rx.recv_timeout(std::time::Duration::from_secs(20)).expect("restore hung");
        let mode = fs::metadata(p.join("tests/_output/locked")).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(p.join("tests/_output/locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ok(r).is_empty());
        assert_eq!(mode, 0o000, "an ignored directory was chmod'ed");
        assert!(fs::symlink_metadata(p.join("tests/_output/.gitignore")).is_ok(), "a file in an ignored tree was removed");
    }

    /// Grill round 3, item 1: a glob guard leaves the ignored trees there at take alone too: a
    /// directory in one that can't be opened is never chmod'ed (one the user can't chmod, a
    /// root-owned 0700 cache, would fail every job), for both roles, at take and restore.
    #[test]
    fn ignored_trees_are_left_alone_by_glob_guards() {
        use std::os::unix::fs::PermissionsExt;
        for implementer in [true, false] {
            let d = go_repo(); // `.gitignore`: vendor/
            let p = d.path();
            fs::create_dir_all(p.join("vendor/locked")).unwrap();
            fs::write(p.join("vendor/locked/l_test.go"), "L").unwrap();
            fs::set_permissions(p.join("vendor/locked"), fs::Permissions::from_mode(0o000)).unwrap();
            let s = if implementer { take(p, &[glob()], false, &[]) } else { take(p, &[], true, &[glob()]) };
            fs::write(p.join("a.go"), "x").unwrap();
            fs::write(p.join("a_test.go"), "x").unwrap();
            let r = s.restore(p);
            let mode = fs::metadata(p.join("vendor/locked")).unwrap().permissions().mode() & 0o777;
            fs::set_permissions(p.join("vendor/locked"), fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(ok(r), [if implementer { "a_test.go" } else { "a.go" }]);
            assert_eq!(mode, 0o000, "{implementer}: an ignored directory there at take was chmod'ed");
        }
    }

    /// Grill round 3, item 2: an ignored directory there at take is left out by its name's
    /// bytes, not a lossy rendering of them: one whose name isn't UTF-8, holding a file nobody
    /// can read, doesn't stop the test author's guard (with the UTF-8 control).
    #[test]
    fn an_ignored_directory_with_a_non_utf8_name_stays_opaque() {
        use std::os::unix::fs::PermissionsExt;
        for name in [&b"cache\xff"[..], &b"cachex"[..]] {
            let d = go_repo();
            let p = d.path();
            fs::write(p.join(".gitignore"), "cache*/\n").unwrap();
            git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qam", "rules"]);
            let dir = p.join(OsStr::from_bytes(name));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("blocked.go"), "B").unwrap();
            fs::set_permissions(dir.join("blocked.go"), fs::Permissions::from_mode(0o000)).unwrap();
            let s = super::take(p, &[], true, &[glob()], &store()).unwrap_or_else(|e| panic!("{name:?}: {e:#}"));
            fs::write(p.join("a.go"), "x").unwrap();
            assert_eq!(ok(s.restore(p)), ["a.go"], "{name:?}");
        }
    }

    /// Grill round 4, R4-M1 (b): an ignored file the test author's guard can't read (a root
    /// 0600 `logs/app.log` behind a Laravel-style `logs/.gitignore`) fails the take with its path.
    #[test]
    fn an_unreadable_file_at_take_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let d = go_repo();
        let p = d.path();
        fs::create_dir_all(p.join("logs")).unwrap();
        fs::write(p.join("logs/.gitignore"), "*\n!.gitignore\n").unwrap();
        git_in(p, &["add", "-A"]);
        git_in(p, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "logs"]);
        fs::write(p.join("logs/app.log"), "L").unwrap();
        fs::set_permissions(p.join("logs/app.log"), fs::Permissions::from_mode(0o000)).unwrap();
        let e = super::take(p, &[], true, &[glob()], &store()).err().expect("unreadable");
        fs::set_permissions(p.join("logs/app.log"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(format!("{e:#}").contains("logs/app.log"), "{e:#}");
    }

    /// A new `.gitignore` that hides itself hides another one under it, which hides itself and a file.
    #[test]
    fn a_chain_of_hiding_ignore_files_is_removed() {
        let d = repo();
        let p = d.path();
        let s = take(p, &ro(&["tests"]), false, &[]);
        fs::create_dir_all(p.join("tests/sub")).unwrap();
        fs::write(p.join("tests/.gitignore"), "*\n").unwrap();
        fs::write(p.join("tests/sub/.gitignore"), "*\n").unwrap();
        fs::write(p.join("tests/sub/evil.php"), "e").unwrap();
        assert_eq!(ok(s.restore(p)), ["tests/.gitignore", "tests/sub/.gitignore", "tests/sub/evil.php"]);
        assert!(!p.join("tests/sub/evil.php").exists());
        // The same behind an ignore rule outside the read-only paths (the root `.gitignore`).
        let root = fs::read_to_string(p.join(".gitignore")).unwrap();
        fs::write(p.join(".gitignore"), format!("{root}tests/sub/\n")).unwrap();
        fs::write(p.join("tests/sub/.gitignore"), "*\n").unwrap();
        fs::write(p.join("tests/sub/evil.php"), "e").unwrap();
        assert_eq!(ok(s.restore(p)), ["tests/sub/.gitignore", "tests/sub/evil.php"]);
        assert!(!p.join("tests/sub/evil.php").exists());
    }
}
