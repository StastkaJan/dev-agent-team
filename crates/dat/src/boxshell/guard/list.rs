use super::*;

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

pub(super) fn ls(wt: &Path, flags: &[&str], specs: &[String]) -> Result<Vec<PathBuf>> {
    Ok(ls_entries(wt, &["--cached"], flags, specs, &mut |_| false)?.iter().map(|p| entry_path(p)).collect())
}

/// An `ls-files` entry as a path: a nested repository's `dir/` without the slash.
pub(super) fn entry_path(p: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(p.strip_suffix(b"/").unwrap_or(p)))
}

/// `git ls-files -z <which> --others <flags> -- <specs>`, entries as git prints them (a nested
/// repository as `dir/`). A directory git can't open is unlocked and the listing taken again:
/// nothing in one stays hidden. Except one `leave` says to leave alone (it is told each such
/// directory): a locked directory in an ignored tree that was there at take (Grill round 3,
/// item 1). Specs are bytes: a name needn't be UTF-8.
pub(super) fn ls_entries<S: AsRef<OsStr>>(wt: &Path, which: &[&str], flags: &[&str], specs: &[S], leave: &mut dyn FnMut(&Path) -> bool)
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
pub(super) fn unopened_dirs(stderr: &[u8]) -> Vec<Option<&[u8]>> {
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
pub(super) fn list(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<PathBuf>> {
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
pub(super) fn hidden(wt: &Path, specs: &[String], whole: bool, except: &[String], opaque: &BTreeSet<PathBuf>,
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
pub(super) fn ignored_dirs(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<BTreeSet<PathBuf>> {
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
pub(super) fn ro_ignore_files(wt: &Path, paths: &[String], whole: bool, except: &[String]) -> Result<Vec<PathBuf>> {
    let specs: Vec<String> = if whole { vec![":(glob)**/.gitignore".into()] }
        else { paths.iter().map(|p| format!(":(glob){}/**/.gitignore", p.trim_end_matches('/'))).collect() };
    if specs.is_empty() { return Ok(vec![]); }
    ls(wt, &["--exclude-standard", "-x", "!.gitignore"], &excluding(specs, except))
}

/// Rule files in the worktree that reach the read-only paths from outside them: ancestor
/// `.gitignore`s and, in a repository's own checkout, `.git/info/exclude`. A linked worktree's
/// `info/exclude` is in the common git dir: shared with the user's checkout and every other
/// run, and out of the box's reach, so it is never touched.
pub(super) fn outside_rules(wt: &Path, paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = paths.iter().flat_map(|p| Path::new(p).ancestors().skip(1).map(|a| a.join(".gitignore")).collect::<Vec<_>>()).collect();
    let out = crate::git::git_cmd(wt)?.args(["rev-parse", "--git-path", "info/exclude"]).output()?;
    ensure!(out.status.success(), "git rev-parse --git-path: {}", String::from_utf8_lossy(&out.stderr).trim());
    let ex = wt.join(String::from_utf8(out.stdout)?.trim());
    if let Ok(rel) = ex.strip_prefix(wt) { v.push(rel.to_path_buf()); }
    v.sort();
    v.dedup();
    Ok(v)
}
