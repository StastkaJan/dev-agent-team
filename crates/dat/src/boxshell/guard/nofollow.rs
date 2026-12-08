use super::*;

pub(super) const DIR: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// `f` on `dir`; on EACCES/EPERM once more after giving the owner rwx on `dir` (a command in
/// the box may have made a directory read-only to keep its files from being removed).
pub(super) fn retry<T>(dir: &OwnedFd, f: impl Fn() -> rustix::io::Result<T>) -> rustix::io::Result<T> {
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
pub(super) fn unlock_dir(dir: &OwnedFd, name: &OsStr) -> rustix::io::Result<()> {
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
pub(super) fn parent(root: &Path, rel: &Path, create: bool) -> Result<Option<(OwnedFd, OsString)>> {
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
pub(super) fn read(wt: &Path, rel: &Path, store: &Path, n: &mut usize) -> Result<Option<Entry>> {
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

pub(super) fn same_bytes(mut a: std::fs::File, mut b: std::fs::File) -> Result<bool> {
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
pub(super) fn set(root: &Path, rel: &Path, want: Option<&Entry>, store: &Path) -> Result<()> {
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
pub(super) fn move_aside(root: &Path, rel: &Path) -> Result<Option<OsString>> {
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
pub(super) fn move_back(root: &Path, rel: &Path, aside: Option<&OsStr>, store: &Path) -> Result<()> {
    set(root, rel, None, store)?;
    let Some(aside) = aside else { return Ok(()) };
    let (d, n) = parent(root, rel, false)?.with_context(|| format!("{}: its directory is gone", rel.display()))?;
    retry(&d, || rustix::fs::renameat(&d, aside, &d, &n)).with_context(|| format!("moving {} back", rel.display()))?;
    Ok(())
}
