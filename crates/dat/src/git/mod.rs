//! Worktree per team; the orchestrator is the only git writer that pushes.

use anyhow::{bail, ensure, Context, Result};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use dat_core::git::pin_path;
use dat_core::git::hardened;

mod pin;
mod push;
mod refname;
mod review_refs;
pub use pin::*;
pub use push::*;
pub use refname::*;
pub use review_refs::*;

/// Host git in `dir`, hardened, and pinned to the recorded git dir when `dir` is one of
/// dat's worktrees. A dat worktree without a pin gets one if its `.git` is trustworthy;
/// otherwise this refuses.
pub fn git_cmd(dir: &Path) -> Result<Command> {
    Ok(dat_core::git::cmd_in(dir, pinned_git_dir(dir)?.as_deref())?)
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let mut out = git_cmd(dir)?.args(args).output()?;
    // A fetch of `origin` also updates `refs/remotes/origin/*`, racing the background
    // `fetch_all` of the same repo for its ref locks; wait that one out.
    for _ in 0..5 {
        if out.status.success() || args.first() != Some(&"fetch") || !String::from_utf8_lossy(&out.stderr).contains("cannot lock ref") { break; }
        std::thread::sleep(std::time::Duration::from_secs(1));
        out = git_cmd(dir)?.args(args).output()?;
    }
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
    let run = tokio::process::Command::from(hardened())
        .arg("--git-dir").arg(dir).args(["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"])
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
    check_run_worktree(wt)?;
    if existing(wt)? {
        return Ok(());
    }
    let start = fetch_start(source, base)?;
    std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
    clear_stale(source, wt)?;
    git(source, &["worktree", "add", "-B", branch, &wt.display().to_string(), &start])?;
    pin_new(wt)
}

/// Whether `wt` exists, to be reused. A path that exists without a `.git` (an agent may delete
/// it), or with an untrusted one and no pin, is refused: only a missing path is (re)created.
fn existing(wt: &Path) -> Result<bool> {
    if std::fs::symlink_metadata(wt).is_err() {
        return Ok(false);
    }
    let key = wt.file_name().unwrap_or_default().to_string_lossy();
    ensure!(std::fs::symlink_metadata(wt.join(".git")).is_ok(), "worktree {key} has an untrusted .git; recreate it");
    pinned_git_dir(wt)?;
    Ok(true)
}

/// Before creating the missing `wt`: drop the registration of a worktree at `wt` deleted
/// without git (it would block `worktree add`) and any pin it left. Like `git worktree prune`,
/// but only for `wt`: the user's own worktrees on an unmounted disk keep theirs.
fn clear_stale(source: &Path, wt: &Path) -> Result<()> {
    let name = wt.file_name().context("worktree name")?;
    let parent = std::fs::canonicalize(wt.parent().context("worktree parent")?)?;
    let ours = parent.join(name).join(".git");
    if let Ok(entries) = std::fs::read_dir(common_dir(source)?.join("worktrees")) {
        for admin in entries.flatten().map(|e| e.path()) {
            let named = std::fs::read_to_string(admin.join("gitdir")).unwrap_or_default();
            // Absolute, or relative to the admin dir (worktree.useRelativePaths); `wt` is gone,
            // so resolve its parent only.
            let named = admin.join(named.trim());
            let resolved = named.parent().and_then(|w| Some(std::fs::canonicalize(w.parent()?).ok()?.join(w.file_name()?).join(".git")));
            if named == wt.join(".git") || resolved.is_some_and(|p| p == ours) {
                std::fs::remove_dir_all(&admin)?;
            }
        }
    }
    match std::fs::remove_file(pin_path(wt)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Point an existing worktree's `branch` at freshly fetched `base` (discards its work).
pub fn restart(wt: &Path, branch: &str, base: &str) -> Result<()> {
    let start = fetch_start(wt, base)?;
    git(wt, &["checkout", "-q", "-f", "-B", branch, &start])?;
    git(wt, &["clean", "-qfd"])?;
    Ok(())
}

fn fetch_start(repo: &Path, base: &str) -> Result<String> {
    if !has_origin(repo)? {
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
    git_within(wt, &["add", "-A"])?;
    if git_within(wt, &["status", "--porcelain"])?.is_empty() {
        return Ok(None);
    }
    git_within(wt, &["commit", "-q", "-m", message])?;
    head(wt).map(Some)
}

/// After a git command was killed at its limit: the index lock it held goes, or every later
/// git command in `dir` fails on it (Grill round 3, item 3). Only dat's own commands run there
/// while it does this, so the lock is the killed one's.
fn drop_stale_index_lock(dir: &Path) {
    if let Ok(p) = git(dir, &["rev-parse", "--git-path", "index.lock"]) {
        let p = if Path::new(&p).is_absolute() { PathBuf::from(p) } else { dir.join(p) };
        let _ = std::fs::remove_file(p);
    }
}

/// `index`'s lock file (`<index>.lock`): a killed command's on a scratch index.
fn lock_of(index: &Path) -> PathBuf {
    let mut name = index.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// `git`, bounded (`guard::GIT_LIMIT`): for commands that read an agent's tree, where a fifo
/// rule or attributes file would block git forever (Grill round 2, item 9).
fn git_within(dir: &Path, args: &[&str]) -> Result<String> {
    use crate::boxshell::guard::{output_within, GIT_LIMIT};
    let mut cmd = git_cmd(dir)?;
    cmd.args(args);
    let out = output_within(cmd, GIT_LIMIT).inspect_err(|_| drop_stale_index_lock(dir)).with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

/// The worktree as a tree object (everything `add -A` would commit), without touching the
/// index: built in a scratch index under the git dir. Its id.
///
/// It reads the agent-reachable tree at every `mode: ro` job's start, so like `put_back` a rule
/// file git would block on goes first and every git call is bounded; a killed one's lock on
/// the scratch index goes too (Grill round 4, R4-M3). `put_back` removes the same files from
/// the same whole tree before that job's commit, so removing them here changes nothing else.
pub fn snapshot_tree(wt: &Path) -> Result<String> {
    use crate::boxshell::guard::{output_within, remove_special_rule_files, GIT_LIMIT};
    let index = git(wt, &["rev-parse", "--git-path", "dat-snapshot.index"])?;
    let index = if Path::new(&index).is_absolute() { PathBuf::from(index) } else { wt.join(index) };
    // A lock a killed dat left on the scratch index: no one else uses it.
    let _ = std::fs::remove_file(&index);
    let _ = std::fs::remove_file(lock_of(&index));
    remove_special_rule_files(wt, &[], true, &Default::default()).context("removing special rule files")?;
    // Git's stderr names files (one may hold a mounted value; a worker stores op results).
    let run = |args: &[&str]| -> Result<String> {
        let mut cmd = git_cmd(wt)?;
        cmd.env("GIT_INDEX_FILE", &index).args(args);
        // With `GIT_INDEX_FILE` git locks the scratch index, never `index.lock`.
        let out = output_within(cmd, GIT_LIMIT).inspect_err(|_| { let _ = std::fs::remove_file(lock_of(&index)); }).with_context(|| format!("git {} in {}", args.join(" "), wt.display()))?;
        ensure!(out.status.success(), "git {} failed in {} ({})", args.join(" "), wt.display(), out.status);
        Ok(String::from_utf8(out.stdout)?.trim().to_string())
    };
    let tree = run(&["read-tree", "HEAD"]).and_then(|_| run(&["add", "-A"])).and_then(|_| run(&["write-tree"]));
    let _ = std::fs::remove_file(&index);
    tree
}

/// Paths under `specs` (pathspecs) that differ from commit `base`, in the worktree or the
/// index, go back to what `base` holds: changed and deleted files are checked out from it,
/// new ones (not ignored) are removed. Returns their names. The caller commits after.
///
/// Returns how many: the names stay here (one may hold a mounted value, and a worker stores op
/// results). They reach git on stdin, not argv (thousands of them), and no error quotes one.
/// The tree is untrusted (Grill round 1): a rule file git would block on goes first, every git
/// call is bounded, names are bytes, and specs that match nothing are zero changes.
pub fn put_back(wt: &Path, base: &str, specs: &[String]) -> Result<usize> {
    use crate::boxshell::guard::{output_within, remove_special_rule_files, GIT_LIMIT};
    if specs.is_empty() { return Ok(0); }
    remove_special_rule_files(wt, &[], true, &Default::default()).context("removing special rule files")?;
    let with = |args: &[&str]| -> Vec<String> { args.iter().map(|s| s.to_string()).chain(["--".into()]).chain(specs.iter().cloned()).collect() };
    let run = |args: Vec<String>| -> Result<Vec<u8>> {
        let mut cmd = git_cmd(wt)?;
        cmd.args(&args);
        // Not git's stderr: it names files.
        let out = output_within(cmd, GIT_LIMIT).inspect_err(|_| drop_stale_index_lock(wt)).with_context(|| format!("git {} in {}", args[0], wt.display()))?;
        ensure!(out.status.success(), "git {} failed in {} ({})", args[0], wt.display(), out.status);
        Ok(out.stdout)
    };
    let split = |out: Vec<u8>| -> Vec<Vec<u8>> { out.split(|b| *b == 0).filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect() };
    // `add` refuses specs that match no file; nothing there to stage then (a deletion from the
    // index still shows in the diff).
    if !split(run(with(&["ls-files", "-z", "--cached", "--others", "--exclude-standard"]))?).is_empty() {
        run(with(&["add", "-A"]))?;
    }
    // Status, name, status, name…: `A` (added; no renames) is what `base` doesn't hold.
    let listed = split(run(with(&["diff", "--cached", "--name-status", "-z", "--no-renames", base]))?);
    ensure!(listed.len() % 2 == 0, "git diff: unexpected output");
    let (mut old, mut new) = (vec![], vec![]);
    for pair in listed.chunks(2) {
        if pair[0] == b"A" { new.push(pair[1].clone()) } else { old.push(pair[1].clone()) }
    }
    let names = listed.len() / 2;
    let from_stdin = |args: &[&str], names: &[Vec<u8>]| -> Result<()> {
        if names.is_empty() { return Ok(()); }
        let list: Vec<u8> = names.iter().flat_map(|n| n.iter().copied().chain([0])).collect();
        let dir = tempfile::tempdir().context("a scratch directory")?;
        let file = dir.path().join("names");
        std::fs::write(&file, &list).context("writing names for git")?;
        let mut cmd = git_cmd(wt)?;
        cmd.env("GIT_LITERAL_PATHSPECS", "1").args(args).arg(format!("--pathspec-from-file={}", file.display())).arg("--pathspec-file-nul");
        let out = output_within(cmd, GIT_LIMIT).inspect_err(|_| drop_stale_index_lock(wt)).with_context(|| format!("git {}", args[0]))?;
        ensure!(out.status.success(), "git {} of {} read-only paths failed ({})", args[0], names.len(), out.status);
        Ok(())
    };
    from_stdin(&["checkout", base], &old)?;
    from_stdin(&["rm", "-q", "-r", "-f"], &new)?;
    Ok(names)
}

/// Back to a checkpoint after a killed job (§8.3).
pub fn reset_to(wt: &Path, sha: &str) -> Result<()> {
    git_within(wt, &["reset", "-q", "--hard", sha])?;
    git_within(wt, &["clean", "-qfd"])?;
    Ok(())
}

/// Every diff of an agent-written tree passes `--no-ext-diff --no-textconv`: its
/// `.gitattributes` could otherwise pick any diff driver the host user's git config defines.
/// With a `prefix`, every path sits under it (`a/<prefix>/…`, `b/<prefix>/…`): the repo's name
/// in a multi-repo run, so a file is unique across repos.
pub fn diff(wt: &Path, base: &str, stat: bool, prefix: Option<&str>) -> Result<String> {
    let range = format!("{base}...HEAD");
    let mut args = vec!["diff".to_string(), "--no-ext-diff".into(), "--no-textconv".into()];
    if stat {
        args.push("--stat".into());
    }
    if let Some(p) = prefix {
        args.push(format!("--src-prefix=a/{p}/"));
        args.push(format!("--dst-prefix=b/{p}/"));
    }
    args.push(range);
    git(wt, &args.iter().map(String::as_str).collect::<Vec<_>>())
}

/// Diff of `branch` against its merge base with `base`, from any checkout of the repo.
pub fn diff_refs(repo: &Path, base: &str, branch: &str) -> Result<String> {
    git(repo, &["diff", "--no-ext-diff", "--no-textconv", &format!("{base}...{branch}")])
}

/// What a review shows and tiers (ADR 0039 §0): `-U5` and rename detection, the same as the
/// app's diff (`crates/api/src/review.rs`), so hunk ids match one to one.
pub const REVIEW_DIFF_ARGS: &[&str] = &["--no-ext-diff", "--no-textconv", "-U5", "-M"];

/// `git diff base...head` as a review shows it, from any checkout of the repo.
pub fn review_diff(repo: &Path, base: &str, head: &str) -> Result<String> {
    let range = format!("{base}...{head}");
    git(repo, &[&["diff"], REVIEW_DIFF_ARGS, &[range.as_str()]].concat())
}

/// Collapse the WIP commits since `base` into one.
pub fn squash(wt: &Path, base: &str, message: &str) -> Result<()> {
    git(wt, &["reset", "-q", "--soft", base])?;
    git(wt, &["commit", "-q", "--allow-empty", "-m", message])?;
    Ok(())
}

/// Replay the commits since `from` onto `onto`. A conflict aborts the rebase and returns the
/// conflicting paths; empty when the rebase went through.
// ponytail: merge drivers an agent's `.gitattributes` names still come from the host's config
// (worker mode drops it); force `merge=text` through `info/attributes` if that ever matters.
pub fn rebase(wt: &Path, from: &str, onto: &str) -> Result<Vec<String>> {
    let Err(e) = git(wt, &["rebase", "-q", "--autostash", "--onto", onto, from]) else {
        return Ok(vec![]);
    };
    let files = git(wt, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
    if git(wt, &["rebase", "--abort"]).is_err() || files.is_empty() {
        return Err(e);
    }
    Ok(files.lines().map(String::from).collect())
}

/// A detached checkout of `sha`, which `source` already has: made, or an existing one moved
/// (forced, untracked files cleaned). Never fetches.
pub fn prepare_detached(source: &Path, wt: &Path, sha: &str) -> Result<()> {
    check_run_worktree(wt)?;
    ensure!(valid_sha(sha), "{sha:?} is not a commit id");
    if existing(wt)? {
        git(wt, &["checkout", "-q", "-f", "--detach", sha])?;
        git(wt, &["clean", "-qfd"])?;
    } else {
        std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
        clear_stale(source, wt)?;
        git(source, &["worktree", "add", "-q", "--detach", &wt.display().to_string(), sha])?;
        pin_new(wt)?;
    }
    let at = head(wt)?;
    ensure!(at == sha, "the checkout is at {at}, not {sha}");
    Ok(())
}

/// Creates `branch` at `sha` in the worktree, or reuses an existing branch that equals `sha` or is an
/// ancestor of it (moved up to `sha`); the worktree ends on the branch. Files stay as they are:
/// the worktree is at `sha` already. Err "branch {branch} already exists in {repo} at {tip}, not
/// on this run's base {sha}", `repo` read from a peer worktree's path (`peers/<repo>/<key>`).
pub fn start_run_branch(wt: &Path, branch: &str, sha: &str) -> Result<()> {
    check_branch(branch)?;
    ensure!(valid_sha(sha), "{sha:?} is not a commit id");
    if let Ok(tip) = git(wt, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}^{{commit}}")]) {
        if !is_ancestor(wt, &tip, sha) {
            let repo = wt.parent().and_then(|p| p.file_name()).map_or_else(|| wt.display().to_string(), |n| n.to_string_lossy().into_owned());
            bail!("branch {branch} already exists in {repo} at {tip}, not on this run's base {sha}");
        }
    }
    set_branch(wt, branch, sha)
}

/// Puts `branch` at `sha` (made, or moved whatever it held) and checks it out in the worktree.
pub fn set_branch(wt: &Path, branch: &str, sha: &str) -> Result<()> {
    check_branch(branch)?;
    ensure!(valid_sha(sha), "{sha:?} is not a commit id");
    git(wt, &["checkout", "-q", "-B", branch, sha])?;
    Ok(())
}

/// `repo` has a remote named `origin`.
pub fn has_origin(repo: &Path) -> Result<bool> {
    Ok(git(repo, &["remote"])?.lines().any(|r| r == "origin"))
}

pub fn merge_base(wt: &Path, branch: &str) -> Result<String> {
    git(wt, &["merge-base", "HEAD", branch]).or_else(|_| git(wt, &["merge-base", "HEAD", &format!("origin/{branch}")]))
}

pub fn rev_parse(dir: &Path, rev: &str) -> Result<String> {
    git(dir, &["rev-parse", rev])
}

pub fn is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    git_cmd(dir).and_then(|mut c| Ok(c.args(["merge-base", "--is-ancestor", a, b]).status()?)).is_ok_and(|s| s.success())
}

/// `path` as committed at `rev` (a branch, tag or sha); `None` when it isn't there.
pub fn show_file(repo: &Path, rev: &str, path: &str) -> Option<String> {
    git(repo, &["show", &format!("{rev}:{path}")]).ok()
}

/// The commit that last changed each line of `path` at HEAD; `None` for lines from `base` or before.
pub fn blame(wt: &Path, base: &str, path: &str) -> Result<Vec<Option<String>>> {
    Ok(git(wt, &["blame", "-l", "-s", &format!("{base}..HEAD"), "--", path])?.lines()
        .map(|l| (!l.starts_with('^')).then(|| l.split(' ').next().unwrap_or_default().to_string())).collect())
}

/// Commits in `range` (`a..b`), only those touching `path` when given.
pub fn rev_list(dir: &Path, range: &str, path: Option<&str>) -> Result<Vec<String>> {
    let mut args = vec!["rev-list", range];
    if let Some(p) = path { args.extend(["--", p]); }
    Ok(git(dir, &args)?.lines().map(String::from).collect())
}

pub fn changed_files(wt: &Path, base: &str) -> Result<Vec<String>> {
    Ok(git(wt, &["diff", "--no-ext-diff", "--no-textconv", "--name-only", &format!("{base}...HEAD")])?.lines().map(String::from).collect())
}

/// Names in `base...head`, from any checkout or bare clone of the repo.
pub fn changed_files_refs(repo: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    Ok(git(repo, &["diff", "--no-ext-diff", "--no-textconv", "--name-only", &format!("{base}...{head}")])?
        .lines().map(String::from).collect())
}

/// Tree hash of `path` at HEAD: the identity of an image's build context.
pub fn tree_hash(wt: &Path, path: &str) -> Result<String> {
    git(wt, &["rev-parse", &format!("HEAD:{path}")])
}

fn diff_quiet(wt: &Path, rev: &str, path: &str) -> Result<bool> {
    let o = git_cmd(wt)?.args(["diff", "--no-ext-diff", "--no-textconv", "--quiet", rev, "--", path]).output()?;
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
/// Its pin goes with it. One with an untrusted `.git` or a pinned admin dir that is gone is
/// just deleted (no git runs in it).
pub fn remove_worktree(wt: &Path) -> Result<()> {
    let orphan = matches!(dat_core::git::read_pin(wt), Ok(Some(d)) if !d.is_dir());
    if std::fs::symlink_metadata(wt).is_ok() && orphan {
        std::fs::remove_dir_all(wt)?;
    } else if std::fs::symlink_metadata(wt).is_ok() {
        match common_dir(wt) {
            Ok(common) => {
                let out = hardened().arg("--git-dir").arg(&common).args(["worktree", "remove", "--force"]).arg(wt).output()?;
                if !out.status.success() {
                    std::fs::remove_dir_all(wt)?;
                    let _ = hardened().arg("--git-dir").arg(&common).args(["worktree", "prune"]).output();
                }
            }
            Err(e) if dat_worktree(wt) && pinned_git_dir(wt).is_err() => {
                eprintln!("git: deleting {} without git: {e:#}", wt.display());
                std::fs::remove_dir_all(wt)?;
            }
            Err(e) => return Err(e),
        }
    }
    match std::fs::remove_file(pin_path(wt)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

pub fn update_ref(dir: &Path, name: &str, target: &str) -> Result<()> {
    check_own_ref(name)?;
    ensure!(valid_sha(target), "{target:?} is not a commit id");
    git(dir, &["update-ref", name, target]).map(drop)
}

/// Deletes local branch `branch` of `source`; one already gone is fine.
pub fn delete_branch(source: &Path, branch: &str) -> Result<()> {
    check_branch(branch)?;
    if git(source, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")]).is_err() {
        return Ok(());
    }
    git(source, &["branch", "-D", branch]).map(drop)
}

/// Detaches `wt` at its commit (files untouched) when it is a worktree of `source` on `branch`,
/// so the branch can be deleted. Anything else (gone, another repository's) is left alone.
pub fn detach_from(source: &Path, wt: &Path, branch: &str) -> Result<()> {
    if std::fs::symlink_metadata(wt).is_err() || common_dir(wt).ok() != Some(common_dir(source)?) {
        return Ok(());
    }
    if git(wt, &["symbolic-ref", "-q", "HEAD"]).ok() == Some(format!("refs/heads/{branch}")) {
        git(wt, &["checkout", "-q", "--detach"])?;
    }
    Ok(())
}

pub fn delete_ref(dir: &Path, name: &str) -> Result<()> {
    check_own_ref(name)?;
    git(dir, &["update-ref", "-d", name]).map(drop)
}

/// Every object reachable from `sha` is present (spec §5: before `synced_sha` moves).
pub fn fsck_connectivity(dir: &Path, sha: &str) -> Result<()> {
    ensure!(valid_sha(sha), "{sha:?} is not a commit id");
    git(dir, &["fsck", "--connectivity-only", "--no-dangling", sha]).map(drop)
}

/// The commit `base` points at, fetched from origin first if the checkout has one: what a
/// worker syncs as a run's start point.
pub fn fresh_start(source: &Path, base: &str) -> Result<String> {
    check_branch(base)?;
    let start = fetch_start(source, base)?;
    git(source, &["rev-parse", "--verify", "-q", &format!("{start}^{{commit}}")])
}

/// `fresh_start` for a peer's branch: `None` when `base` names no commit after the fetch. A
/// failed fetch is an error, as there (peer repos ruling F20).
pub fn branch_start(source: &Path, base: &str) -> Result<Option<String>> {
    check_branch(base)?;
    let start = fetch_start(source, base)?;
    let out = git_cmd(source)?.args(["rev-parse", "--verify", "-q", &format!("{start}^{{commit}}")]).output()?;
    if out.status.success() {
        return Ok(Some(String::from_utf8(out.stdout)?.trim().to_string()));
    }
    // `-q`: a name that doesn't resolve fails silently; anything else says why.
    ensure!(out.stderr.is_empty(), "git rev-parse {start}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(None)
}

/// Origin answers that it has no branch `name` (`ls-remote --exit-code` exits 2); `false` for
/// one that has it, or that couldn't be asked. Locale-independent, unlike a fetch's message.
pub fn origin_lacks_branch(source: &Path, name: &str) -> Result<bool> {
    check_branch(name)?;
    let out = git_cmd(source)?.args(["ls-remote", "--exit-code", "origin", &format!("refs/heads/{name}")]).output()?;
    Ok(out.status.code() == Some(2))
}

/// Nothing to show in `git status --porcelain` (ignored files don't count). Bounded: box
/// services may have written anything there.
pub fn is_clean(wt: &Path) -> Result<bool> {
    Ok(git_within(wt, &["status", "--porcelain"])?.is_empty())
}

/// Run commits need `user.name` and `user.email` in `source` (its own config or this
/// machine's global one). Workers read no global config: theirs come from here (spec §11a),
/// so this one check covers them too.
pub fn commit_identity(source: &Path) -> Result<()> {
    let missing: Vec<&str> = ["user.name", "user.email"].into_iter().filter(|k| config_get(source, k).is_none()).collect();
    ensure!(missing.is_empty(), "{} has no {} for commits; set it with `git -C {} config <key> <value>` \
        (or `git config --global`), then retry", source.display(), missing.join(" or "), source.display());
    Ok(())
}

/// A git config value of `dir`; `None` when unset or empty.
pub fn config_get(dir: &Path, key: &str) -> Option<String> {
    git(dir, &["config", "--get", key]).ok().filter(|v| !v.is_empty())
}

/// Branch tips of a git dir for a worker's `/refs` (spec §11a): `refs/remotes/origin/*`, as
/// agents read them here, or the local branches of a repository without an origin. Only
/// commits, and only names a worker accepts; a name that isn't UTF-8 is left out. More than
/// `MAX_REF_BRANCHES` is an error, found before any ref is looked at.
pub fn branch_tips(git_dir: &Path) -> Result<std::collections::BTreeMap<String, String>> {
    use crate::executor::MAX_REF_BRANCHES;
    let list = |prefix: &str| -> Result<std::collections::BTreeMap<String, String>> {
        // One more than the cap, and `origin/HEAD`, is all it takes to know.
        let out = hardened().arg("--git-dir").arg(git_dir)
            .args(["for-each-ref", &format!("--count={}", MAX_REF_BRANCHES + 2), "--format=%(objectname) %(objecttype) %(refname)", prefix])
            .output()?;
        ensure!(out.status.success(), "git for-each-ref {prefix}: {}", String::from_utf8_lossy(&out.stderr).trim());
        let head = format!("{prefix}HEAD");
        let lines: Vec<&[u8]> = out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty() && !l.ends_with(head.as_bytes())).collect();
        ensure!(lines.len() <= MAX_REF_BRANCHES, "more than {MAX_REF_BRANCHES} branches, more than a worker takes");
        Ok(lines.into_iter().filter_map(|l| {
            let mut f = std::str::from_utf8(l).ok()?.splitn(3, ' ');
            let (sha, kind, name) = (f.next()?, f.next()?, f.next()?);
            let branch = name.strip_prefix(prefix)?;
            (kind == "commit" && valid_sha(sha) && branch != "HEAD" && branch_ok(branch)).then(|| (branch.to_string(), sha.to_string()))
        }).collect())
    };
    let remote = list("refs/remotes/origin/")?;
    if !remote.is_empty() {
        return Ok(remote);
    }
    list("refs/heads/")
}

#[cfg(test)]
mod tests;
