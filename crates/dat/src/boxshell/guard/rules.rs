use super::*;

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
pub(super) fn only_unignores(old: &[u8], new: &[u8]) -> bool {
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
