//! Worktree per team; the orchestrator is the only git writer that pushes.

use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// Create (or reuse) a worktree of `source` at `wt` on `branch`, from the
/// freshly fetched base.
pub fn prepare(source: &Path, wt: &Path, branch: &str, base: &str) -> Result<()> {
    if wt.join(".git").exists() {
        return Ok(());
    }
    let has_origin = git(source, &["remote"])?.lines().any(|r| r == "origin");
    let start = if has_origin {
        git(source, &["fetch", "origin", base])?;
        format!("origin/{base}")
    } else {
        base.to_string()
    };
    std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
    git(source, &["worktree", "add", "-B", branch, &wt.display().to_string(), &start])?;
    Ok(())
}

pub fn head(wt: &Path) -> Result<String> {
    git(wt, &["rev-parse", "HEAD"])
}

/// Commit everything; None when there was nothing to commit. Hooks are skipped:
/// gates already ran the checks in containers.
pub fn commit_all(wt: &Path, message: &str) -> Result<Option<String>> {
    git(wt, &["add", "-A"])?;
    if git(wt, &["status", "--porcelain"])?.is_empty() {
        return Ok(None);
    }
    git(wt, &["-c", "core.hooksPath=/dev/null", "commit", "-q", "-m", message])?;
    head(wt).map(Some)
}

/// Back to a checkpoint after a killed job (§8.3).
pub fn reset_to(wt: &Path, sha: &str) -> Result<()> {
    git(wt, &["reset", "-q", "--hard", sha])?;
    git(wt, &["clean", "-qfd"])?;
    Ok(())
}

pub fn diff(wt: &Path, base: &str, stat: bool) -> Result<String> {
    let range = format!("{base}...HEAD");
    if stat {
        git(wt, &["diff", "--stat", &range])
    } else {
        git(wt, &["diff", &range])
    }
}

/// Collapse the WIP commits since `base` into one.
pub fn squash(wt: &Path, base: &str, message: &str) -> Result<()> {
    git(wt, &["reset", "-q", "--soft", base])?;
    git(wt, &["-c", "core.hooksPath=/dev/null", "commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}

pub fn push(wt: &Path, branch: &str) -> Result<()> {
    git(wt, &["push", "-q", "--force-with-lease", "-u", "origin", branch])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_commit_and_reset() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        for args in [
            &["init", "-q", "-b", "master"][..],
            &["config", "user.email", "t@t"],
            &["config", "user.name", "t"],
        ] {
            git(&src, args).unwrap();
        }
        std::fs::write(src.join("a.txt"), "1").unwrap();
        git(&src, &["add", "."]).unwrap();
        git(&src, &["commit", "-qm", "init"]).unwrap();

        let wt = tmp.path().join("wt/PL-1");
        prepare(&src, &wt, "shelly-PL-1", "master").unwrap();
        prepare(&src, &wt, "shelly-PL-1", "master").unwrap(); // idempotent
        let base = head(&wt).unwrap();
        assert_eq!(commit_all(&wt, "nothing").unwrap(), None);

        std::fs::write(wt.join("b.txt"), "2").unwrap();
        let c = commit_all(&wt, "add b").unwrap().unwrap();
        assert_ne!(c, base);

        std::fs::write(wt.join("junk.txt"), "x").unwrap();
        std::fs::write(wt.join("b.txt"), "changed").unwrap();
        reset_to(&wt, &c).unwrap();
        assert!(!wt.join("junk.txt").exists());
        assert_eq!(std::fs::read_to_string(wt.join("b.txt")).unwrap(), "2");
    }
}
