//! Write-limit guard: snapshot a role's read-only paths before a shell call, revert any change after it.

use anyhow::{ensure, Result};
use std::os::unix::fs::PermissionsExt;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What one path held: file bytes + unix mode, a symlink's target, or nothing.
#[derive(Debug, PartialEq)]
enum Entry { File(Vec<u8>, u32), Link(std::path::PathBuf) }

pub struct Snapshot {
    paths: Vec<String>,
    whole: bool,
    /// Writable paths inside the read-only ones (a `mode: ro` role's `writable`): never checked.
    except: Vec<String>,
    files: BTreeMap<String, Option<Entry>>,
    /// Ignore-rule files outside the read-only paths, as `take` saw them: `restore` lists with these rules.
    rules: Vec<(PathBuf, Option<Vec<u8>>)>,
}

fn ls(wt: &Path, flags: &[&str], specs: &[String]) -> Result<Vec<String>> {
    let mut cmd = crate::git::git_cmd(wt)?;
    cmd.args(["ls-files", "-z", "--cached", "--others"]).args(flags);
    if !specs.is_empty() { cmd.arg("--").args(specs); }
    let out = cmd.output()?;
    ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
    out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| Ok(String::from_utf8(p.to_vec())?)).collect()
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

/// Rule files that reach the read-only paths from outside them: ancestor `.gitignore`s and `info/exclude`.
fn outside_rules(wt: &Path, paths: &[String]) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = paths.iter().flat_map(|p| Path::new(p).ancestors().skip(1).map(|a| wt.join(a).join(".gitignore")).collect::<Vec<_>>()).collect();
    let out = crate::git::git_cmd(wt)?.args(["rev-parse", "--git-path", "info/exclude"]).output()?;
    ensure!(out.status.success(), "git rev-parse --git-path: {}", String::from_utf8_lossy(&out.stderr).trim());
    v.push(wt.join(String::from_utf8(out.stdout)?.trim()));
    v.sort();
    v.dedup();
    Ok(v)
}

fn read_raw(p: &Path) -> Option<Vec<u8>> { std::fs::read(p).ok() }

fn put_raw(p: &Path, c: &Option<Vec<u8>>) -> Result<()> {
    match c {
        Some(b) => { if let Some(d) = p.parent() { std::fs::create_dir_all(d)?; } std::fs::write(p, b)?; }
        None => { let _ = std::fs::remove_file(p); }
    }
    Ok(())
}

/// The current state of `rel`: None when absent (or a directory, which git never lists as a file).
fn read(wt: &Path, rel: &str) -> Result<Option<Entry>> {
    let path = wt.join(rel);
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return Ok(None) };
    let t = meta.file_type();
    if t.is_symlink() { return Ok(Some(Entry::Link(std::fs::read_link(&path)?))); }
    if !t.is_file() { return Ok(None); }
    // ponytail: whole files held in memory; stream to a temp dir if read-only trees get large.
    Ok(Some(Entry::File(std::fs::read(&path)?, meta.permissions().mode() & 0o7777)))
}

/// `except`: paths under the read-only ones that stay writable (`tests/qa` of a `mode: ro` qa).
pub fn take(wt: &Path, readonly: &[String], whole: bool, except: &[String]) -> Result<Snapshot> {
    let mut names = list(wt, readonly, whole, except)?;
    names.extend(ro_ignore_files(wt, readonly, whole, except)?);
    let files = names.into_iter().map(|p| Ok((p.clone(), read(wt, &p)?))).collect::<Result<_>>()?;
    let rules = outside_rules(wt, if whole { &[] } else { readonly })?.into_iter().map(|p| { let c = read_raw(&p); (p, c) }).collect();
    Ok(Snapshot { paths: readonly.to_vec(), whole, except: except.to_vec(), files, rules })
}

impl Snapshot {
    /// Put `rel` back as `take` saw it; true when it differed.
    fn fix(&self, wt: &Path, rel: &str) -> Result<bool> {
        let want = self.files.get(rel).and_then(Option::as_ref);
        // An unreadable file counts as changed.
        if matches!(read(wt, rel), Ok(ref c) if c.as_ref() == want) { return Ok(false); }
        let path = wt.join(rel);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&path)?,
            Ok(_) => std::fs::remove_file(&path)?,
            Err(_) => {}
        }
        match want {
            None => {}
            Some(Entry::Link(t)) => {
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::os::unix::fs::symlink(t, &path)?;
            }
            Some(Entry::File(bytes, mode)) => {
                std::fs::create_dir_all(path.parent().unwrap())?;
                std::fs::write(&path, bytes)?;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode))?;
            }
        }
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
        let mut errs = vec![];
        let mut go = |rel: String, snap: &Snapshot| match snap.fix(wt, &rel) {
            Ok(true) => { changed.insert(rel); }
            Ok(false) => {}
            Err(e) => errs.push(format!("{rel}: {e}")),
        };
        // Ignore files under the read-only paths first, so a new one can't hide files from the listing.
        let mut ig = ro_ignore_files(wt, &self.paths, self.whole, &self.except)?;
        ig.extend(self.files.keys().filter(|k| k.ends_with(".gitignore")).cloned());
        ig.sort();
        ig.dedup();
        for rel in ig { go(rel, self); }
        // List with the take-time rules outside the read-only paths, then put the current ones back.
        let now: Vec<_> = self.rules.iter().map(|(p, _)| (p, read_raw(p))).collect();
        let mut applied = Ok(());
        for (p, c) in &self.rules { if let Err(e) = put_raw(p, c) { applied = Err(e); break; } }
        let listed = applied.and_then(|_| list(wt, &self.paths, self.whole, &self.except));
        let mut back = Ok(());
        for (p, c) in &now { if let Err(e) = put_raw(p, c) { back = Err(e); } }
        let mut all = listed?;
        back?;
        all.extend(self.files.keys().cloned());
        all.sort();
        all.dedup();
        for rel in all { go(rel, self); }
        ensure!(errs.is_empty(), "could not restore: {}", errs.join("; "));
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
