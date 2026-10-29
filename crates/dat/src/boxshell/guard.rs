//! Write-limit guard: snapshot a role's read-only paths before a shell call, revert any change after it.

use anyhow::{ensure, Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::collections::BTreeMap;
use std::path::Path;

/// What one path held: file bytes + unix mode, a symlink's target, or nothing.
#[derive(Debug, PartialEq)]
enum Entry { File(Vec<u8>, u32), Link(std::path::PathBuf) }

pub struct Snapshot {
    paths: Vec<String>,
    whole: bool,
    files: BTreeMap<String, Option<Entry>>,
}

/// Tracked and untracked-not-ignored files under `paths` (the whole tree when `whole`).
fn list(wt: &Path, paths: &[String], whole: bool) -> Result<Vec<String>> {
    let mut cmd = crate::git::git_cmd(wt)?;
    cmd.args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"]);
    if !whole {
        if paths.is_empty() { return Ok(vec![]); }
        cmd.arg("--").args(paths);
    }
    let out = cmd.output()?;
    ensure!(out.status.success(), "git ls-files: {}", String::from_utf8_lossy(&out.stderr).trim());
    out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| Ok(String::from_utf8(p.to_vec())?)).collect()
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

pub fn take(wt: &Path, readonly: &[String], whole: bool) -> Result<Snapshot> {
    let files = list(wt, readonly, whole)?.into_iter().map(|p| Ok((p.clone(), read(wt, &p)?))).collect::<Result<_>>()?;
    Ok(Snapshot { paths: readonly.to_vec(), whole, files })
}

impl Snapshot {
    /// Put every changed path back as `take` saw it; returns the sorted paths it changed.
    pub fn restore(&self, wt: &Path) -> Result<Vec<String>> {
        let mut all: Vec<String> = list(wt, &self.paths, self.whole)?;
        all.extend(self.files.keys().cloned());
        all.sort();
        all.dedup();
        let mut changed = vec![];
        for rel in all {
            let want = self.files.get(&rel).and_then(Option::as_ref);
            if read(wt, &rel)?.as_ref() == want { continue; }
            let path = wt.join(&rel);
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&path).with_context(|| rel.clone())?,
                Ok(_) => std::fs::remove_file(&path).with_context(|| rel.clone())?,
                Err(_) => {}
            }
            match want {
                None => {}
                Some(Entry::Link(t)) => {
                    std::fs::create_dir_all(path.parent().unwrap())?;
                    std::os::unix::fs::symlink(t, &path).with_context(|| rel.clone())?;
                }
                Some(Entry::File(bytes, mode)) => {
                    std::fs::create_dir_all(path.parent().unwrap())?;
                    std::fs::write(&path, bytes).with_context(|| rel.clone())?;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(*mode)).with_context(|| rel.clone())?;
                }
            }
            changed.push(rel);
        }
        Ok(changed)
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

    #[test]
    fn reverts_edits_to_readonly_files() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false).unwrap();
        fs::write(d.path().join("tests/a.php"), "X").unwrap();
        assert_eq!(s.restore(d.path()).unwrap(), ["tests/a.php"]);
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn removes_new_and_restores_deleted() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false).unwrap();
        fs::write(d.path().join("tests/n.php"), "N").unwrap();
        fs::remove_file(d.path().join("tests/a.php")).unwrap();
        assert_eq!(s.restore(d.path()).unwrap(), ["tests/a.php", "tests/n.php"]);
        assert!(!d.path().join("tests/n.php").exists());
        assert_eq!(fs::read_to_string(d.path().join("tests/a.php")).unwrap(), "A");
    }

    #[test]
    fn ignores_ignored_and_writable_paths() {
        let d = repo();
        let s = take(d.path(), &ro(&["tests"]), false).unwrap();
        fs::create_dir_all(d.path().join("tests/_output")).unwrap();
        fs::write(d.path().join("tests/_output/x"), "x").unwrap();
        fs::write(d.path().join("src/b.php"), "changed").unwrap();
        assert!(s.restore(d.path()).unwrap().is_empty());
        assert!(d.path().join("tests/_output/x").exists());
        assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "changed");
    }

    #[test]
    fn whole_tree_for_ro_roles() {
        let d = repo();
        let s = take(d.path(), &[], true).unwrap();
        fs::write(d.path().join("src/b.php"), "X").unwrap();
        assert_eq!(s.restore(d.path()).unwrap(), ["src/b.php"]);
        assert_eq!(fs::read_to_string(d.path().join("src/b.php")).unwrap(), "B");
    }

    #[test]
    fn binary_files_round_trip() {
        let d = repo();
        let bin = vec![0u8, 1, 0, 255, 0, 7];
        fs::write(d.path().join("tests/bin.dat"), &bin).unwrap();
        let s = take(d.path(), &ro(&["tests"]), false).unwrap();
        fs::write(d.path().join("tests/bin.dat"), [9u8, 0, 0]).unwrap();
        assert_eq!(s.restore(d.path()).unwrap(), ["tests/bin.dat"]);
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
        let s = take(p, &ro(&["tests"]), false).unwrap();
        fs::write(p.join("tests/a.php"), "back").unwrap();
        fs::set_permissions(p.join("tests/run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(p.join("tests/link")).unwrap();
        fs::write(p.join("tests/real"), "secret").unwrap();
        symlink("real", p.join("tests/link")).unwrap();
        assert_eq!(s.restore(p).unwrap(), ["tests/a.php", "tests/link", "tests/real", "tests/run.sh"]);
        assert!(!p.join("tests/a.php").exists());
        assert_eq!(fs::metadata(p.join("tests/run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(p.join("tests/link")).unwrap(), Path::new("run.sh"));
    }
}
