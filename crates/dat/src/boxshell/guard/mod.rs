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

mod list;
mod nofollow;
mod rules;
pub(crate) use list::*;
pub use nofollow::*;
pub use rules::*;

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
mod tests;
