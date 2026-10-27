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

pub fn default_branch(source: &Path) -> Result<String> {
    if let Ok(branch) = git(source, &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]) {
        return Ok(branch.trim_start_matches("origin/").to_string());
    }
    // A working checkout's HEAD is whatever branch its user is on; ask the remote instead.
    if let Ok(out) = git(source, &["ls-remote", "--symref", "origin", "HEAD"]) {
        if let Some(branch) = out.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.split_whitespace().next()) {
            return Ok(branch.to_string());
        }
    }
    git(source, &["symbolic-ref", "--short", "HEAD"])
}

/// Git dir shared by a checkout and its worktrees (the repository itself when bare).
pub fn common_dir(source: &Path) -> Result<std::path::PathBuf> {
    Ok(git(source, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?.into())
}

/// Fetch every branch of `dir` into `origin/*`, at most every 10 minutes (FETCH_HEAD's
/// mtime is the stamp). A failed fetch keeps the stale refs and waits for the next window.
pub async fn fetch_all(dir: &Path) -> Result<()> {
    let stamp = dir.join("FETCH_HEAD");
    let fresh = std::fs::metadata(&stamp).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() < 600);
    if fresh { return Ok(()); }
    let run = tokio::process::Command::new("git").arg("--git-dir").arg(dir)
        .args(["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"])
        .env("GIT_TERMINAL_PROMPT", "0").env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes").kill_on_drop(true).output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(120), run).await;
    std::fs::File::options().create(true).append(true).open(&stamp)?.set_modified(std::time::SystemTime::now())?;
    let out = out.context("git fetch timed out")??;
    if !out.status.success() { bail!("git fetch: {}", String::from_utf8_lossy(&out.stderr).trim()); }
    Ok(())
}

/// Create (or reuse) a worktree of `source` at `wt` on `branch`, from the
/// freshly fetched base.
pub fn prepare(source: &Path, wt: &Path, branch: &str, base: &str) -> Result<()> {
    if wt.join(".git").exists() {
        return Ok(());
    }
    let start = fetch_start(source, base)?;
    std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
    git(source, &["worktree", "add", "-B", branch, &wt.display().to_string(), &start])?;
    Ok(())
}

/// Point an existing worktree's `branch` at freshly fetched `base` (discards its work).
pub fn restart(wt: &Path, branch: &str, base: &str) -> Result<()> {
    let start = fetch_start(wt, base)?;
    git(wt, &["checkout", "-q", "-f", "-B", branch, &start])?;
    git(wt, &["clean", "-qfd"])?;
    Ok(())
}

fn fetch_start(repo: &Path, base: &str) -> Result<String> {
    if !git(repo, &["remote"])?.lines().any(|r| r == "origin") {
        return Ok(base.to_string());
    }
    git(repo, &["fetch", "origin", &format!("+refs/heads/{base}:refs/remotes/origin/{base}")])?;
    Ok(format!("origin/{base}"))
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

/// Diff of `branch` against its merge base with `base`, from any checkout of the repo.
pub fn diff_refs(repo: &Path, base: &str, branch: &str) -> Result<String> {
    git(repo, &["diff", &format!("{base}...{branch}")])
}

/// Collapse the WIP commits since `base` into one.
pub fn squash(wt: &Path, base: &str, message: &str) -> Result<()> {
    git(wt, &["reset", "-q", "--soft", base])?;
    git(wt, &["-c", "core.hooksPath=/dev/null", "commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}

/// `remote` differs from `branch` when continuing someone's existing PR branch.
pub fn push(wt: &Path, branch: &str, remote: &str) -> Result<()> {
    git(wt, &["push", "-q", "--force-with-lease", "-u", "origin", &format!("{branch}:{remote}")])?;
    Ok(())
}

/// Detached worktree at the head of someone else's PR branch. Returns
/// (head sha, merge base with `dest`).
pub fn checkout_pr(source: &Path, wt: &Path, branch: &str, dest: &str) -> Result<(String, String)> {
    let has_origin = git(source, &["remote"])?.lines().any(|r| r == "origin");
    let (head_ref, dest_ref) = if has_origin {
        let key = wt.file_name().and_then(|s| s.to_str()).context("worktree name")?;
        let head_ref = format!("refs/dat/{key}/head");
        let dest_ref = format!("refs/dat/{key}/base");
        let branch = if branch.starts_with("refs/") { branch.to_string() } else { format!("refs/heads/{branch}") };
        git(source, &["fetch", "-q", "origin", &format!("+{branch}:{head_ref}"), &format!("+refs/heads/{dest}:{dest_ref}")])?;
        (head_ref, dest_ref)
    } else {
        (branch.to_string(), dest.to_string())
    };
    let head = git(source, &["rev-parse", &head_ref])?;
    if wt.join(".git").exists() {
        git(wt, &["checkout", "-q", "--detach", &head])?;
    } else {
        std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
        git(source, &["worktree", "add", "-q", "--detach", &wt.display().to_string(), &head])?;
    }
    let base = git(source, &["merge-base", &dest_ref, &head])?;
    Ok((head, base))
}

pub fn merge_base(wt: &Path, branch: &str) -> Result<String> {
    git(wt, &["merge-base", "HEAD", branch]).or_else(|_| git(wt, &["merge-base", "HEAD", &format!("origin/{branch}")]))
}

pub fn rev_parse(dir: &Path, rev: &str) -> Result<String> {
    git(dir, &["rev-parse", rev])
}

pub fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    Command::new("git").arg("-C").arg(dir).args(["merge-base", "--is-ancestor", a, b])
        .status().is_ok_and(|s| s.success())
}

pub fn changed_files(wt: &Path, base: &str) -> Result<Vec<String>> {
    Ok(git(wt, &["diff", "--name-only", &format!("{base}...HEAD")])?.lines().map(String::from).collect())
}

/// Tree hash of `path` at HEAD: the identity of an image's build context.
pub fn tree_hash(wt: &Path, path: &str) -> Result<String> {
    git(wt, &["rev-parse", &format!("HEAD:{path}")])
}

fn diff_quiet(wt: &Path, rev: &str, path: &str) -> Result<bool> {
    let o = Command::new("git").arg("-C").arg(wt).args(["diff", "--quiet", rev, "--", path]).output()?;
    diff_verdict(o.status.code(), &String::from_utf8_lossy(&o.stderr), rev, path)
}

fn diff_verdict(code: Option<i32>, stderr: &str, rev: &str, path: &str) -> Result<bool> {
    match code {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!("git diff {rev} -- {path} failed (exit {}): {}", code.map_or("signal".to_string(), |c| c.to_string()), stderr.trim()),
    }
}

/// Working tree differs from `base` under `path` (uncommitted changes included).
pub fn path_changed(wt: &Path, base: &str, path: &str) -> Result<bool> {
    diff_quiet(wt, base, path)
}

/// Uncommitted changes under `path`.
pub fn path_dirty(wt: &Path, path: &str) -> Result<bool> {
    diff_quiet(wt, "HEAD", path)
}

/// Removes a linked worktree and its registration in the repository. A worktree that is
/// already gone is fine.
pub fn remove_worktree(wt: &Path) -> Result<()> {
    if !wt.exists() {
        return Ok(());
    }
    let common = common_dir(wt)?;
    let out = Command::new("git").arg("--git-dir").arg(&common).args(["worktree", "remove", "--force"]).arg(wt).output()?;
    if !out.status.success() {
        std::fs::remove_dir_all(wt)?;
        let _ = Command::new("git").arg("--git-dir").arg(&common).args(["worktree", "prune"]).output();
    }
    Ok(())
}

/// A full commit id (SHA-1 or SHA-256), as a worker accepts revisions from the laptop: never a
/// name or anything that could pass for an option.
pub fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A branch name git accepts and that can't pass for an option. Checked as `refs/heads/<name>`:
/// `--branch` would expand `@{-N}` against the cwd's repository.
pub fn check_branch(name: &str) -> Result<()> {
    if !branch_ok(name, None) {
        bail!("invalid branch name {name:?}");
    }
    Ok(())
}

/// `check_branch`, with git run in `cwd` (tests pin that the result doesn't depend on it).
fn branch_ok(name: &str, cwd: Option<&Path>) -> bool {
    let mut cmd = Command::new("git");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    !name.is_empty() && !name.starts_with('-') && !name.contains("@{")
        && cmd.arg("check-ref-format").arg(format!("refs/heads/{name}")).output().is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path, branch: &str) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", branch]).unwrap();
        git(dir, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(dir, &["config", "user.name", "Test"]).unwrap();
    }

    #[test]
    fn merge_base_uses_the_local_branch_then_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        init_repo(&origin, "main");
        std::fs::write(origin.join("f"), "1").unwrap();
        let base = commit_all(&origin, "base").unwrap().unwrap();
        // Local branch: the fork point, not main's tip.
        git(&origin, &["checkout", "-qb", "feature"]).unwrap();
        std::fs::write(origin.join("f"), "2").unwrap();
        commit_all(&origin, "feature").unwrap();
        git(&origin, &["checkout", "-q", "main"]).unwrap();
        std::fs::write(origin.join("g"), "3").unwrap();
        commit_all(&origin, "main moves on").unwrap();
        git(&origin, &["checkout", "-q", "feature"]).unwrap();
        assert_eq!(merge_base(&origin, "main").unwrap(), base);

        // A clone has only origin/main, no local main: fall back to it.
        let work = tmp.path().join("work");
        git(tmp.path(), &["clone", "-q", "-b", "feature", origin.to_str().unwrap(), work.to_str().unwrap()]).unwrap();
        assert!(git(&work, &["rev-parse", "--verify", "-q", "main"]).is_err());
        assert_eq!(merge_base(&work, "main").unwrap(), base);
    }

    #[test]
    fn merge_base_errors_without_a_common_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo, "main");
        std::fs::write(repo.join("f"), "1").unwrap();
        commit_all(repo, "main").unwrap();
        git(repo, &["checkout", "-q", "--orphan", "unrelated"]).unwrap();
        std::fs::write(repo.join("f"), "2").unwrap();
        commit_all(repo, "unrelated").unwrap();
        assert!(merge_base(repo, "main").is_err());
        assert!(merge_base(repo, "no-such-branch").is_err());
    }

    #[test]
    fn working_checkout_on_feature_branch_reports_remote_default() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "trunk"]).unwrap();
        git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&origin, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(origin.join("file"), "base").unwrap();
        commit_all(&origin, "base").unwrap();
        let work = tmp.path().join("work");
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), work.to_str().unwrap()]).unwrap();
        git(&work, &["remote", "set-head", "origin", "-d"]).unwrap();
        git(&work, &["checkout", "-qb", "my-feature"]).unwrap();
        assert_eq!(default_branch(&work).unwrap(), "trunk");
    }

    #[test]
    fn diff_errors_carry_the_exit_code_and_stderr() {
        assert_eq!(diff_verdict(Some(0), "", "HEAD", "p").unwrap(), false);
        assert_eq!(diff_verdict(Some(1), "", "HEAD", "p").unwrap(), true);
        let e = diff_verdict(Some(128), "fatal: bad revision\n", "nope", "p").unwrap_err().to_string();
        assert_eq!(e, "git diff nope -- p failed (exit 128): fatal: bad revision");
    }

    #[test]
    fn managed_bare_checkout_discovers_default_branch_and_prepares_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "trunk"]).unwrap();
        git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&origin, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(origin.join("file"), "base").unwrap();
        commit_all(&origin, "base").unwrap();
        let source = tmp.path().join("managed.git");
        git(tmp.path(), &["clone", "--bare", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
        assert_eq!(default_branch(&source).unwrap(), "trunk");
        let wt = tmp.path().join("worktree");
        prepare(&source, &wt, "ticket-1", &default_branch(&source).unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "base");

        // An open PR found later: the untouched worktree moves onto its branch.
        git(&origin, &["checkout", "-qb", "pr-branch"]).unwrap();
        std::fs::write(origin.join("file"), "pr").unwrap();
        commit_all(&origin, "pr").unwrap();
        std::fs::write(wt.join("stray"), "x").unwrap();
        restart(&wt, "ticket-1", "pr-branch").unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "pr");
        assert!(!wt.join("stray").exists());
        assert_eq!(git(&wt, &["branch", "--show-current"]).unwrap(), "ticket-1");
    }

    #[test]
    fn checkout_pr_fetches_provider_head_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]).unwrap();
        git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&origin, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(origin.join("file"), "base").unwrap();
        let base = commit_all(&origin, "base").unwrap().unwrap();
        git(&origin, &["checkout", "-qb", "fork-branch"]).unwrap();
        std::fs::write(origin.join("file"), "fork change").unwrap();
        let expected = commit_all(&origin, "change").unwrap().unwrap();
        git(&origin, &["update-ref", "refs/pull/7/head", &expected]).unwrap();
        git(&origin, &["checkout", "-q", "main"]).unwrap();
        let source = tmp.path().join("clone");
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
        let wt = tmp.path().join("repo-pr7");
        let (head, merge_base) = checkout_pr(&source, &wt, "refs/pull/7/head", "main").unwrap();
        assert_eq!(head, expected);
        assert_eq!(merge_base, base);
        assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "fork change");
    }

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

    #[test]
    fn context_tree_hash_and_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        git(wt, &["init", "-q", "-b", "main"]).unwrap();
        git(wt, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(wt, &["config", "user.name", "Test"]).unwrap();
        std::fs::create_dir_all(wt.join("_docker/app")).unwrap();
        std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\n").unwrap();
        std::fs::write(wt.join("README"), "x").unwrap();
        commit_all(wt, "base").unwrap();
        let base = head(wt).unwrap();
        let tree = tree_hash(wt, "_docker/app").unwrap();
        assert_eq!(tree.len(), 40);
        std::fs::write(wt.join("README"), "y").unwrap();
        commit_all(wt, "docs").unwrap();
        assert!(!path_changed(wt, &base, "_docker/app").unwrap());
        assert_eq!(tree_hash(wt, "_docker/app").unwrap(), tree);
        std::fs::write(wt.join("_docker/app/Dockerfile"), "FROM alpine\nLABEL x=1\n").unwrap();
        assert!(path_dirty(wt, "_docker/app").unwrap());
        assert!(path_changed(wt, &base, "_docker/app").unwrap());
        commit_all(wt, "dockerfile").unwrap();
        assert!(!path_dirty(wt, "_docker/app").unwrap());
        assert_ne!(tree_hash(wt, "_docker/app").unwrap(), tree);
    }

    #[test]
    fn revs_and_branch_names_are_checked() {
        assert!(valid_sha(&"a".repeat(40)) && valid_sha(&"0".repeat(64)));
        assert!(!valid_sha("main") && !valid_sha(&"A".repeat(40)) && !valid_sha("--output=/tmp/x"));
        assert!(check_branch("dat-K-1").is_ok() && check_branch("feature/x").is_ok());
        for bad in ["-x", "a..b", "a b", "", "x.lock", "--output=/tmp/x", "@{-1}", "x@{-1}"] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
        // Again from inside a repository with a previous branch, where `--branch @{-1}` expands.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo, "main");
        std::fs::write(repo.join("f"), "1").unwrap();
        commit_all(repo, "init").unwrap();
        git(repo, &["checkout", "-q", "-b", "other"]).unwrap();
        git(repo, &["checkout", "-q", "main"]).unwrap();
        let expands = Command::new("git").current_dir(repo).args(["check-ref-format", "--branch", "@{-1}"]).output().unwrap();
        assert!(expands.status.success(), "the hazard: --branch expands @{{-1}} inside a repo");
        assert!(branch_ok("dat-K-1", Some(repo)));
        for bad in ["@{-1}", "-x", "a..b", "a b", ""] {
            assert!(!branch_ok(bad, Some(repo)), "{bad:?} inside a repo");
        }
    }
}
