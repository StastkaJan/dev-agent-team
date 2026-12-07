//! Worktree per team; the orchestrator is the only git writer that pushes.

use anyhow::{bail, ensure, Context, Result};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use dat_core::git::pin_path;
use dat_core::git::hardened;

/// Host git in `dir`, hardened, and pinned to the recorded git dir when `dir` is one of
/// dat's worktrees. A dat worktree without a pin gets one if its `.git` is trustworthy;
/// otherwise this refuses.
pub fn git_cmd(dir: &Path) -> Result<Command> {
    Ok(dat_core::git::cmd_in(dir, pinned_git_dir(dir)?.as_deref())?)
}

/// `data/worktrees/chat` holds the chat's worktrees and `data/worktrees/peers` the peer
/// worktrees (and their pins): no run may use either.
fn check_run_worktree(wt: &Path) -> Result<()> {
    if !wt.parent().is_some_and(|p| p.ends_with("data/worktrees")) { return Ok(()); }
    for (key, what) in [("chat", "chat"), ("peers", "peer")] {
        ensure!(wt.file_name().is_none_or(|n| n != key), "the key `{key}` is reserved for dat's {what} worktrees");
    }
    Ok(())
}

/// A worktree dat creates: `data/worktrees/<key>`, `data/worktrees/chat/<repo>` or
/// `data/worktrees/peers/<repo>/<key>`.
fn dat_worktree(dir: &Path) -> bool {
    dir.parent().is_some_and(|p| p.ends_with("data/worktrees") || p.ends_with("data/worktrees/chat")
        || p.parent().is_some_and(|d| d.ends_with("data/worktrees/peers")))
}

/// The pinned git dir of `wt`; None for anything but a dat worktree.
pub fn pinned_git_dir(wt: &Path) -> Result<Option<PathBuf>> {
    if let Some(git_dir) = dat_core::git::read_pin(wt).with_context(|| pin_path(wt).display().to_string())? {
        return Ok(Some(git_dir));
    }
    if !dat_worktree(wt) {
        return Ok(None);
    }
    let key = wt.file_name().unwrap_or_default().to_string_lossy();
    let git_dir = trusted_git_dir(wt).with_context(|| format!("worktree {key} has an untrusted .git; recreate it"))?;
    write_pin(wt, &git_dir)?;
    Ok(Some(git_dir))
}

/// The git dir a pre-pin worktree's `.git` names, if git's own records agree: a regular
/// `.git` file naming an admin dir outside the worktree, in a `worktrees` dir, whose
/// backlink names this worktree's `.git`.
fn trusted_git_dir(wt: &Path) -> Result<PathBuf> {
    let dot_git = wt.join(".git");
    ensure!(std::fs::symlink_metadata(&dot_git)?.is_file(), ".git is not a regular file");
    let text = std::fs::read_to_string(&dot_git)?;
    let named = text.strip_prefix("gitdir:").map(str::trim).filter(|s| !s.is_empty() && !s.contains('\n'))
        .context(".git is not a gitdir link")?;
    let git_dir = std::fs::canonicalize(wt.join(named))?;
    let wt_real = std::fs::canonicalize(wt)?;
    ensure!(!git_dir.starts_with(&wt_real), ".git points inside the worktree");
    // Agents write only below `data` (their worktrees, jobs, boxes): an admin dir there was
    // planted, unless it's in a repository dat manages itself.
    let data = wt.ancestors().find(|a| a.ends_with("data/worktrees")).and_then(Path::parent).context("not a dat worktree")?;
    let data = std::fs::canonicalize(data)?;
    ensure!(!git_dir.starts_with(&data) || git_dir.starts_with(data.join("repos")), ".git points at an admin dir inside dat's data");
    ensure!(git_dir.parent().and_then(Path::file_name).is_some_and(|n| n == "worktrees"), ".git does not name a worktree admin dir");
    let back = std::fs::read_to_string(git_dir.join("gitdir"))?;
    let back = std::fs::canonicalize(git_dir.join(back.trim()))?;
    ensure!(back == std::fs::canonicalize(&dot_git)?, "the admin dir belongs to another worktree");
    // Git's layout, `<common>/worktrees/<name>`: commondir must name that same common dir, or
    // an admin dir could hand git a planted repository (and its config).
    let common = git_dir.parent().and_then(Path::parent).context("admin dir without a common dir")?;
    let named = std::fs::read_to_string(git_dir.join("commondir"))?;
    ensure!(std::fs::canonicalize(git_dir.join(named.trim()))? == common, "the admin dir names another common dir");
    ensure!(!common.starts_with(&data) || common.starts_with(data.join("repos")), "the common dir is inside dat's data");
    Ok(git_dir)
}

/// Atomically (re)writes `wt`'s pin.
fn write_pin(wt: &Path, git_dir: &Path) -> Result<()> {
    let pin = pin_path(wt);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.subsec_nanos();
    let mut tmp = pin.clone().into_os_string();
    tmp.push(format!(".{}-{nanos}.tmp", std::process::id()));
    std::fs::write(&tmp, git_dir.as_os_str().as_bytes())?;
    std::fs::rename(&tmp, &pin).inspect_err(|_| { let _ = std::fs::remove_file(&tmp); })?;
    Ok(())
}

/// Pins a worktree git just created: its `.git` is still git's own.
fn pin_new(wt: &Path) -> Result<()> {
    let out = hardened().arg("-C").arg(wt).args(["rev-parse", "--absolute-git-dir"]).output()?;
    ensure!(out.status.success(), "git rev-parse --absolute-git-dir: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut dir = out.stdout;
    while dir.last() == Some(&b'\n') { dir.pop(); }
    write_pin(wt, Path::new(std::ffi::OsStr::from_bytes(&dir)))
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

/// `remote` differs from `branch` when continuing someone's existing PR branch. `expected`:
/// see `leased_push`. Returns the commit pushed.
pub fn push(wt: &Path, branch: &str, remote: &str, expected: Option<&str>) -> Result<String> {
    leased_push(wt, branch, remote, expected, &["-u"])
}

/// Pushes `local` to origin's `remote` branch, expecting it to hold `expected`: what the run
/// itself knows (the PR tip it built on, then its own last push), never a tracking ref a
/// background fetch may have moved past someone else's commit. `None`: the branch must not
/// exist. A branch the run expects but that is gone on the remote (deleted on merge) is pushed
/// as new: nothing is there to overwrite. Returns the commit pushed.
fn leased_push(repo: &Path, local: &str, remote: &str, expected: Option<&str>, extra: &[&str]) -> Result<String> {
    if let Some(e) = expected { ensure!(valid_sha(e), "push lease {e:?} is not a commit id"); }
    let sha = git(repo, &["rev-parse", "--verify", "-q", &format!("{local}^{{commit}}")])?;
    let attempt = |lease: &str| -> Result<String> {
        let lease = format!("--force-with-lease=refs/heads/{remote}:{lease}");
        let mut args = vec!["push", "-q", lease.as_str()];
        args.extend_from_slice(extra);
        let spec = format!("{local}:refs/heads/{remote}");
        args.extend(["origin", spec.as_str()]);
        git(repo, &args)
    };
    let e = match attempt(expected.unwrap_or_default()) {
        Ok(_) => return Ok(sha),
        Err(e) => e,
    };
    let Some(expected) = expected else { return Err(e) };
    // Git's own reason stays unless the branch really holds something else (Grill round 2, item 6).
    match remote_branch_tip(repo, remote) {
        Ok(None) => attempt("").map(|_| sha),
        Ok(Some(tip)) if tip != expected => Err(e.context(format!("push to {remote}: the branch moved on the remote since this run built on it (stale info)"))),
        _ => Err(e),
    }
}

/// What origin's branch `remote` holds now; `None` when there is no such branch.
pub fn remote_branch_tip(repo: &Path, remote: &str) -> Result<Option<String>> {
    let out = git(repo, &["ls-remote", "origin", &format!("refs/heads/{remote}")])?;
    let tip = out.lines().find_map(|l| l.split_once('\t').filter(|(_, r)| *r == format!("refs/heads/{remote}")).map(|(s, _)| s.to_string()));
    if let Some(t) = &tip { ensure!(valid_sha(t), "ls-remote: {t:?} is not a commit id"); }
    Ok(tip)
}

/// A review pass's commits, pinned on this machine (spec §5.2).
#[derive(Debug, Clone, PartialEq)]
pub struct PrPins {
    pub head: String,
    pub merge_base: String,
    pub since: Option<String>,
}

/// Fetches PR `provider_ref` and its destination `dest` into `source` and pins them as
/// `refs/dat/<key>/<gen>/head` and `/base`; with `last_reviewed` an ancestor of the new head
/// (and not it), that as `/since` too. No origin (a local fixture): the names are local refs.
pub fn fetch_pr(source: &Path, key: &str, gen: u32, provider_ref: &str, dest: &str, last_reviewed: Option<&str>) -> Result<PrPins> {
    check_review_key(key)?;
    let pin = |what: &str| format!("refs/dat/{key}/{gen}/{what}");
    let (head_ref, base_ref) = (pin("head"), pin("base"));
    check_branch(dest)?;
    // A full ref (`refs/pull/7/head`) or a branch name; never revision syntax or a refspec.
    let branch = if provider_ref.starts_with("refs/") {
        ensure!(refname_ok(provider_ref), "invalid PR ref {provider_ref:?}");
        provider_ref.to_string()
    } else {
        check_branch(provider_ref)?;
        format!("refs/heads/{provider_ref}")
    };
    if has_origin(source)? {
        git(source, &["fetch", "-q", "origin", &format!("+{branch}:{head_ref}"), &format!("+refs/heads/{dest}:{base_ref}")])?;
    } else {
        update_ref(source, &head_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("{branch}^{{commit}}")])?)?;
        update_ref(source, &base_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("refs/heads/{dest}^{{commit}}")])?)?;
    }
    let head = git(source, &["rev-parse", &head_ref])?;
    let merge_base = git(source, &["merge-base", &base_ref, &head])?;
    let since = last_reviewed.filter(|s| valid_sha(s) && *s != head && is_ancestor(source, s, &head)).map(String::from);
    if let Some(s) = &since {
        update_ref(source, &pin("since"), s)?;
    }
    Ok(PrPins { head, merge_base, since })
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

/// A review key names one directory under `refs/dat/`: `a/7` would pin inside key `a`'s
/// generations, and `drop_review_refs` for `a` would take it for one.
fn check_review_key(key: &str) -> Result<()> {
    crate::stack::check_key(key)?;
    ensure!(!key.starts_with(['-', '.']) && refname_ok(&format!("refs/dat/{key}")), "invalid review key {key:?}");
    Ok(())
}

/// Drops review `key`'s pinned refs of generations below `below`, and the flat ones a review
/// made before passes had generations.
pub fn drop_review_refs(source: &Path, key: &str, below: u32) -> Result<()> {
    check_review_key(key)?;
    let prefix = format!("refs/dat/{key}/");
    for name in git(source, &["for-each-ref", "--format=%(refname)", &prefix])?.lines() {
        let rest = &name[prefix.len()..];
        let old = match rest.split_once('/') {
            Some((g, _)) => g.parse::<u32>().is_ok_and(|g| g < below),
            None => rest == "head" || rest == "base",
        };
        if old {
            delete_ref(source, name)?;
        }
    }
    Ok(())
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

/// A full commit id (SHA-1 or SHA-256), as a worker accepts revisions from the laptop: never a
/// name or anything that could pass for an option.
pub fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A branch name git accepts and that can't pass for an option, as `refs/heads/<name>` (never
/// `--branch`, which expands `@{-N}` against a repository). Checked in Rust: no git process.
pub fn check_branch(name: &str) -> Result<()> {
    if !branch_ok(name) {
        bail!("invalid branch name {name:?}");
    }
    Ok(())
}

fn branch_ok(name: &str) -> bool {
    !name.is_empty() && !name.starts_with('-') && !name.contains("@{") && refname_ok(&format!("refs/heads/{name}"))
}

/// git's `check_refname_format` for a full ref name, without options: every `/`-component is
/// non-empty, doesn't start with `.` and doesn't end in `.lock`; no `..`, `@{`, control
/// character, DEL, space or any of `~ ^ : ? * [ \`; no trailing `.`; not the name `@`.
pub fn refname_ok(name: &str) -> bool {
    let bad_byte = |b: u8| b < 0x20 || b == 0x7f || b" ~^:?*[\\".contains(&b);
    name != "@" && !name.ends_with('.') && !name.contains("..") && !name.contains("@{") && !name.bytes().any(bad_byte)
        && name.split('/').all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// Ref names dat makes itself: full, under `refs/`, never an option.
fn check_own_ref(name: &str) -> Result<()> {
    ensure!(name.starts_with("refs/") && !name.contains("@{"), "invalid ref name {name:?}");
    Ok(())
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

/// Pushes a laptop ref (a worker run's `refs/dat/run/<key>`) to origin's `remote` branch.
pub fn push_ref(source: &Path, local_ref: &str, remote: &str, expected: Option<&str>) -> Result<String> {
    check_own_ref(local_ref)?;
    check_branch(remote)?;
    leased_push(source, local_ref, remote, expected, &[])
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
mod tests {
    use super::*;

    fn init_repo(dir: &Path, branch: &str) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q", "-b", branch]).unwrap();
        git(dir, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(dir, &["config", "user.name", "Test"]).unwrap();
    }

    #[test]
    fn commit_identity_needs_a_name_and_an_email() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("r");
        init_repo(&dir, "main");
        commit_identity(&dir).unwrap();
        // Empty overrides whatever this machine's global config holds.
        git(&dir, &["config", "user.email", ""]).unwrap();
        let err = format!("{:#}", commit_identity(&dir).unwrap_err());
        assert!(err.contains("user.email") && err.contains(&dir.display().to_string()), "{err}");
        git(&dir, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&dir, &["config", "user.name", ""]).unwrap();
        assert!(format!("{:#}", commit_identity(&dir).unwrap_err()).contains("user.name"));
    }

    /// Grill round 2: a job's commit doesn't adopt changes to its role's read-only paths that
    /// something else made (a service the last gate started): they go back to the job's start;
    /// the job's own work stays.
    #[test]
    fn put_back_restores_only_the_given_paths() {
        put_back_restores_only_the_given_paths_inner();
    }

    /// Grill round 3: against the worktree as it was at job start, uncommitted changes from
    /// before the job (a lockfile setup wrote) stay; what came after goes.
    #[test]
    fn put_back_to_the_job_start_keeps_earlier_uncommitted_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        for (f, c) in [("package-lock.json", "1"), ("src/a.js", "a"), ("tests/qa/t.js", "t")] {
            std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
            std::fs::write(wt.join(f), c).unwrap();
        }
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        std::fs::write(wt.join("package-lock.json"), "2").unwrap();
        let start = snapshot_tree(&wt).unwrap();
        assert_eq!(git(&wt, &["status", "--porcelain"]).unwrap(), "M package-lock.json", "the index is untouched");
        std::fs::write(wt.join("src/a.js"), "evil").unwrap();
        std::fs::write(wt.join("tests/qa/t.js"), "qa work").unwrap();
        let specs = [":/".to_string(), ":(exclude)tests/qa".into()];
        assert_eq!(put_back(&wt, &start, &specs).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(wt.join("package-lock.json")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(wt.join("src/a.js")).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(wt.join("tests/qa/t.js")).unwrap(), "qa work");
    }

    /// Glob layouts spec §5.2: the implementer's `:(glob)` and the test author's `:/` +
    /// `:(exclude,glob)` put back edits, new files, deletions and renames of the other role's
    /// files, in and across the boundary, at any depth; their own files stay.
    #[test]
    fn put_back_with_glob_pathspecs() {
        let g = "**/*_test.go";
        let setup = || {
            let tmp = tempfile::tempdir().unwrap();
            let wt = tmp.path().join("wt");
            init_repo(&wt, "main");
            for (f, c) in [("a.go", "a"), ("a_test.go", "at"), ("pkg/b.go", "b"), ("pkg/deep/c_test.go", "ct"), ("pkg/d_test.go", "dt")] {
                std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
                std::fs::write(wt.join(f), c).unwrap();
            }
            git(&wt, &["add", "-A"]).unwrap();
            git(&wt, &["commit", "-qm", "base"]).unwrap();
            let base = head(&wt).unwrap();
            (tmp, wt, base)
        };
        let read = |wt: &Path, f: &str| std::fs::read_to_string(wt.join(f)).ok();
        let work = |wt: &Path| {
            std::fs::write(wt.join("a.go"), "src edit").unwrap();
            std::fs::write(wt.join("a_test.go"), "test edit").unwrap();
            std::fs::write(wt.join("pkg/new.go"), "new src").unwrap();
            std::fs::create_dir_all(wt.join("pkg/n")).unwrap();
            std::fs::write(wt.join("pkg/n/new_test.go"), "new test").unwrap();
            std::fs::remove_file(wt.join("pkg/deep/c_test.go")).unwrap();
            std::fs::remove_file(wt.join("pkg/b.go")).unwrap();
            // Across the boundary both ways.
            std::fs::rename(wt.join("pkg/d_test.go"), wt.join("pkg/d.go")).unwrap();
        };

        // Implementer: the tests go back; its source work stays.
        let (_t, wt, base) = setup();
        work(&wt);
        assert_eq!(put_back(&wt, &base, &[format!(":(glob){g}")]).unwrap(), 4);
        assert_eq!(read(&wt, "a_test.go").as_deref(), Some("at"));
        assert_eq!(read(&wt, "pkg/deep/c_test.go").as_deref(), Some("ct"));
        assert_eq!(read(&wt, "pkg/d_test.go").as_deref(), Some("dt"));
        assert_eq!(read(&wt, "pkg/n/new_test.go"), None);
        assert_eq!(read(&wt, "a.go").as_deref(), Some("src edit"));
        assert_eq!(read(&wt, "pkg/new.go").as_deref(), Some("new src"));
        assert_eq!(read(&wt, "pkg/d.go").as_deref(), Some("dt"), "the renamed copy is its source file now");
        assert_eq!(read(&wt, "pkg/b.go"), None);

        // Test author: everything but the tests goes back; its test work stays.
        let (_t, wt, base) = setup();
        work(&wt);
        std::fs::rename(wt.join("a.go"), wt.join("a2_test.go")).unwrap();
        assert_eq!(put_back(&wt, &base, &[":/".into(), format!(":(exclude,glob){g}")]).unwrap(), 4);
        assert_eq!(read(&wt, "a.go").as_deref(), Some("a"));
        assert_eq!(read(&wt, "pkg/b.go").as_deref(), Some("b"));
        assert_eq!(read(&wt, "pkg/new.go"), None);
        assert_eq!(read(&wt, "pkg/d.go"), None);
        assert_eq!(read(&wt, "a_test.go").as_deref(), Some("test edit"));
        assert_eq!(read(&wt, "pkg/n/new_test.go").as_deref(), Some("new test"));
        assert_eq!(read(&wt, "pkg/deep/c_test.go"), None);
        assert_eq!(read(&wt, "a2_test.go").as_deref(), Some("src edit"), "the renamed copy is its test file now");
    }

    /// Grill round 1, G/F/E: no test file at all is zero changes, not a failed job; a name
    /// that isn't UTF-8 is put back like any other; a fifo `.gitignore` can't hang the put-back.
    #[test]
    fn put_back_survives_empty_globs_odd_names_and_fifos() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        std::fs::write(wt.join("a.go"), "a").unwrap();
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        std::fs::write(wt.join("a.go"), "its own").unwrap();
        assert_eq!(put_back(&wt, &base, &[":(glob)**/*_test.go".into()]).unwrap(), 0, "no test file matches");
        // The test author's specs: an odd name it may not create goes, with its source edit.
        let odd = wt.join(std::ffi::OsStr::from_bytes(b"bad\xff.go"));
        std::fs::write(&odd, "x").unwrap();
        assert_eq!(put_back(&wt, &base, &[":/".into(), ":(exclude,glob)**/*_test.go".into()]).unwrap(), 2);
        assert!(!odd.exists());
        assert_eq!(std::fs::read_to_string(wt.join("a.go")).unwrap(), "a");
        // A fifo where git reads rules: removed first, never opened.
        assert!(Command::new("mkfifo").arg(wt.join(".gitignore")).status().unwrap().success());
        std::fs::write(wt.join("a.go"), "again").unwrap();
        let t0 = std::time::Instant::now();
        assert_eq!(put_back(&wt, &base, &[":/".into(), ":(exclude,glob)**/*_test.go".into()]).unwrap(), 1);
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
        assert!(std::fs::symlink_metadata(wt.join(".gitignore")).is_err());
    }

    /// Grill round 2, item 9: a fifo `.gitattributes` (git opens it in `add` and `checkout`)
    /// is removed before a put-back, and can't hang a checkpoint commit or a reset: those are
    /// bounded and fail instead.
    #[test]
    fn a_fifo_gitattributes_hangs_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        std::fs::write(wt.join("a_test.go"), "t").unwrap();
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        let fifo = || assert!(Command::new("mkfifo").arg(wt.join(".gitattributes")).status().unwrap().success());
        fifo();
        std::fs::write(wt.join("a_test.go"), "changed").unwrap();
        let t0 = std::time::Instant::now();
        assert_eq!(put_back(&wt, &base, &[":(glob)**/*_test.go".into()]).unwrap(), 1);
        assert!(std::fs::symlink_metadata(wt.join(".gitattributes")).is_err(), "removed first");
        fifo();
        std::fs::write(wt.join("a_test.go"), "again").unwrap();
        // Each fails for the fifo, after its limit, and leaves no `index.lock` that would fail
        // every later git command (Grill round 3, item 3).
        let lock = wt.join(git(&wt, &["rev-parse", "--git-path", "index.lock"]).unwrap());
        let e = format!("{:#}", commit_all(&wt, "wip").unwrap_err());
        assert!(e.contains("did not finish"), "{e}");
        assert!(!lock.exists(), "a stale index.lock");
        let e = format!("{:#}", reset_to(&wt, &base).unwrap_err());
        assert!(e.contains("did not finish"), "{e}");
        assert!(!lock.exists(), "a stale index.lock");
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "{:?}", t0.elapsed());
    }

    /// A review fetch while the background refs fetch holds `origin/main`'s lock waits for it
    /// instead of escalating the review (sales-agent-pr144, 2026-11-06).
    #[test]
    fn fetch_waits_out_a_concurrent_ref_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let (up, clone) = (tmp.path().join("up"), tmp.path().join("clone"));
        init_repo(&up, "main");
        git(&up, &["commit", "-q", "--allow-empty", "-m", "one"]).unwrap();
        git(tmp.path(), &["clone", "-q", up.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
        git(&up, &["commit", "-q", "--allow-empty", "-m", "two"]).unwrap();
        let lock = clone.join(".git/refs/remotes/origin/main.lock");
        std::fs::write(&lock, "").unwrap();
        let held = lock.clone();
        let release = std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(1500)); std::fs::remove_file(held).unwrap(); });
        git(&clone, &["fetch", "-q", "origin", "+refs/heads/main:refs/dat/t/1/base"]).unwrap();
        release.join().unwrap();
        assert_eq!(git(&clone, &["rev-parse", "refs/dat/t/1/base"]).unwrap(), git(&up, &["rev-parse", "HEAD"]).unwrap());
    }

    /// Grill round 3: thousands of names don't overflow git's argument list.
    #[test]
    fn put_back_takes_many_files() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        std::fs::create_dir_all(wt.join("tests")).unwrap();
        std::fs::write(wt.join("tests/keep"), "k").unwrap();
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        // ~700-byte names: 3,200 of them are over the 2 MiB a command line may hold.
        let deep = wt.join("tests").join("a".repeat(250)).join("b".repeat(250));
        std::fs::create_dir_all(&deep).unwrap();
        let long = "n".repeat(190);
        for i in 0..3_200 { std::fs::write(deep.join(format!("{long}{i}")), "").unwrap(); }
        let argv: usize = std::fs::read_dir(&deep).unwrap().map(|e| e.unwrap().path().strip_prefix(&wt).unwrap().as_os_str().len() + 1).sum();
        assert!(argv > 2 * 1024 * 1024, "{argv} bytes: would fit on a command line");
        assert_eq!(put_back(&wt, &base, &["tests".into()]).unwrap(), 3_200);
        assert_eq!(std::fs::read_dir(wt.join("tests")).unwrap().count(), 1);
    }

    /// Grill round 4, R4-M3: a fifo `.gitattributes` at the start of a `mode: ro` job (planted
    /// by gate code or a box service) doesn't hang `snapshot_tree`: it goes first, and git is
    /// bounded. One git blocks on anyway (here the git dir's own attributes file) fails after
    /// the limit and leaves no lock on the scratch index or the real one.
    #[test]
    fn a_fifo_gitattributes_does_not_hang_the_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        std::fs::write(wt.join("a"), "a").unwrap();
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let fifo = |p: &Path| assert!(Command::new("mkfifo").arg(p).status().unwrap().success());
        let t0 = std::time::Instant::now();
        fifo(&wt.join(".gitattributes"));
        std::fs::write(wt.join("a"), "b").unwrap();
        // Run off this thread: a hang fails the test instead of wedging it.
        let w = wt.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send(snapshot_tree(&w).map_err(|e| format!("{e:#}"))); });
        let r = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("snapshot_tree hung");
        assert!(r.is_ok(), "{r:?}");
        assert!(std::fs::symlink_metadata(wt.join(".gitattributes")).is_err(), "removed first");
        let attrs = wt.join(".git/info/attributes");
        std::fs::create_dir_all(attrs.parent().unwrap()).unwrap();
        fifo(&attrs);
        let w = wt.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send(snapshot_tree(&w).map_err(|e| format!("{e:#}"))); });
        let e = rx.recv_timeout(std::time::Duration::from_secs(30)).expect("snapshot_tree hung").unwrap_err();
        std::fs::remove_file(&attrs).unwrap();
        assert!(e.contains("did not finish"), "{e}");
        for lock in ["dat-snapshot.index.lock", "index.lock"] {
            assert!(!wt.join(".git").join(lock).exists(), "a stale {lock}");
        }
        assert!(t0.elapsed() < std::time::Duration::from_secs(30), "{:?}", t0.elapsed());
    }

    /// Grill round 4: git's errors name files (one may hold a mounted value), and a worker
    /// stores op results: `snapshot_tree` and `put_back` errors don't carry them.
    #[test]
    fn snapshot_and_put_back_errors_name_no_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        std::fs::write(wt.join("a"), "a").unwrap();
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        let f = wt.join("glpat-abcdefgh12345");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
        let e1 = format!("{:#}", snapshot_tree(&wt).unwrap_err());
        let e2 = format!("{:#}", put_back(&wt, &base, &[":/".into()]).unwrap_err());
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        for e in [e1, e2] { assert!(!e.contains("glpat"), "{e}"); }
    }

    fn put_back_restores_only_the_given_paths_inner() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        init_repo(&wt, "main");
        for (f, c) in [("tests/a.php", "A"), ("tests/c.php", "C"), ("src/b.php", "B"), (".gitignore", "tests/_out/\n")] {
            std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
            std::fs::write(wt.join(f), c).unwrap();
        }
        git(&wt, &["add", "-A"]).unwrap();
        git(&wt, &["commit", "-qm", "base"]).unwrap();
        let base = head(&wt).unwrap();
        std::fs::write(wt.join("tests/a.php"), "evil").unwrap();
        std::fs::remove_file(wt.join("tests/c.php")).unwrap();
        std::fs::write(wt.join("tests/[x].php"), "new").unwrap();
        std::fs::create_dir_all(wt.join("tests/_out")).unwrap();
        std::fs::write(wt.join("tests/_out/log"), "ignored").unwrap();
        std::fs::write(wt.join("src/b.php"), "work").unwrap();
        assert_eq!(put_back(&wt, &base, &["tests".into()]).unwrap(), 3);
        assert_eq!(std::fs::read_to_string(wt.join("tests/a.php")).unwrap(), "A");
        assert_eq!(std::fs::read_to_string(wt.join("tests/c.php")).unwrap(), "C");
        assert!(!wt.join("tests/[x].php").exists());
        assert!(wt.join("tests/_out/log").exists(), "ignored files stay");
        assert_eq!(commit_all(&wt, "job").unwrap().is_some(), true);
        assert_eq!(git(&wt, &["diff", "--name-only", &base, "HEAD"]).unwrap(), "src/b.php");
        assert_eq!(put_back(&wt, &base, &[]).unwrap(), 0);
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
    fn diffs_never_run_diff_drivers_an_agent_selects() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("r");
        init_repo(&repo, "main");
        let marker = tmp.path().join("ran");
        // Defined in the host user's config (here the repo's); the agent's `.gitattributes` picks it.
        let driver = format!("sh -c 'touch {}; cat \"$1\"' -", marker.display());
        git(&repo, &["config", "diff.evil.textconv", &driver]).unwrap();
        git(&repo, &["config", "diff.evil.command", &driver]).unwrap();
        std::fs::write(repo.join("f"), "1").unwrap();
        let base = commit_all(&repo, "base").unwrap().unwrap();
        std::fs::write(repo.join(".gitattributes"), "* diff=evil\n").unwrap();
        std::fs::write(repo.join("f"), "2").unwrap();
        commit_all(&repo, "agent").unwrap();
        assert!(diff(&repo, &base, false, None).unwrap().contains("+2"));
        diff(&repo, &base, true, None).unwrap();
        assert!(diff(&repo, &base, false, Some("r")).unwrap().contains("+++ b/r/"));
        diff_refs(&repo, &base, "HEAD").unwrap();
        changed_files(&repo, &base).unwrap();
        assert!(path_changed(&repo, &base, "f").unwrap());
        assert!(!marker.exists(), "a diff driver ran");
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

    fn pr_origin(tmp: &Path) -> (PathBuf, String) {
        let origin = tmp.join("origin");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]).unwrap();
        git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(&origin, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(origin.join("file"), "base").unwrap();
        let base = commit_all(&origin, "base").unwrap().unwrap();
        (origin, base)
    }

    fn push_pr(origin: &Path, content: &str) -> String {
        git(origin, &["checkout", "-qB", "fork-branch"]).unwrap();
        std::fs::write(origin.join("file"), content).unwrap();
        let head = commit_all(origin, content).unwrap().unwrap();
        git(origin, &["update-ref", "refs/pull/7/head", &head]).unwrap();
        git(origin, &["checkout", "-q", "main"]).unwrap();
        head
    }

    #[test]
    fn fetch_pr_pins_each_generation_apart() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, base) = pr_origin(tmp.path());
        let h1 = push_pr(&origin, "one");
        let source = tmp.path().join("clone");
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
        let p1 = fetch_pr(&source, "repo-pr7", 1, "refs/pull/7/head", "main", None).unwrap();
        assert_eq!((p1.head.as_str(), p1.merge_base.as_str(), p1.since.as_deref()), (h1.as_str(), base.as_str(), None));
        // Force-pushed: generation 2 has the new head, generation 1 keeps the old one.
        git(&origin, &["branch", "-qD", "fork-branch"]).unwrap();
        let h2 = push_pr(&origin, "rewritten");
        let p2 = fetch_pr(&source, "repo-pr7", 2, "refs/pull/7/head", "main", Some(&h1)).unwrap();
        assert_eq!(p2.head, h2);
        assert_eq!(p2.since, None, "the old head is no ancestor after a force-push");
        assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/1/head").unwrap(), h1);
        assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/2/head").unwrap(), h2);
        // A plain push on top: `since` is pinned too.
        git(&origin, &["checkout", "-q", "fork-branch"]).unwrap();
        std::fs::write(origin.join("file2"), "more").unwrap();
        let h3 = commit_all(&origin, "more").unwrap().unwrap();
        git(&origin, &["update-ref", "refs/pull/7/head", &h3]).unwrap();
        git(&origin, &["checkout", "-q", "main"]).unwrap();
        let p3 = fetch_pr(&source, "repo-pr7", 3, "refs/pull/7/head", "main", Some(&h2)).unwrap();
        assert_eq!(p3.since.as_deref(), Some(h2.as_str()));
        assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/since").unwrap(), h2);
        drop_review_refs(&source, "repo-pr7", 3).unwrap();
        assert!(rev_parse(&source, "refs/dat/repo-pr7/1/head").is_err() && rev_parse(&source, "refs/dat/repo-pr7/2/base").is_err());
        assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/head").unwrap(), h3);
    }

    #[test]
    fn fetch_pr_works_without_an_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, base) = pr_origin(tmp.path());
        let head = push_pr(&repo, "one");
        let p = fetch_pr(&repo, "calc-pr1", 1, "fork-branch", "main", None).unwrap();
        assert_eq!((p.head, p.merge_base), (head.clone(), base));
        assert_eq!(rev_parse(&repo, "refs/dat/calc-pr1/1/head").unwrap(), head);
    }

    #[test]
    fn a_detached_prepare_moves_an_existing_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, base) = pr_origin(tmp.path());
        let head = push_pr(&repo, "one");
        let wt = tmp.path().join("data/worktrees/calc-pr1");
        prepare_detached(&repo, &wt, &base).unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "base");
        std::fs::write(wt.join("stray"), "x").unwrap();
        std::fs::write(wt.join("file"), "dirty").unwrap();
        prepare_detached(&repo, &wt, &head).unwrap();
        assert_eq!(head_of(&wt), head);
        assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "one");
        assert!(!wt.join("stray").exists());
        assert!(prepare_detached(&repo, &wt, "main").is_err(), "a commit id, never a branch to fetch");
    }

    #[test]
    fn review_refs_refuse_keys_that_are_no_single_name() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = pr_origin(tmp.path());
        push_pr(&repo, "one");
        for key in ["a/7", "..", "-x", ""] {
            assert!(fetch_pr(&repo, key, 1, "fork-branch", "main", None).is_err(), "{key:?}");
            assert!(drop_review_refs(&repo, key, 9).is_err(), "{key:?}");
        }
    }

    #[test]
    fn dropping_review_refs_keeps_other_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, base) = pr_origin(tmp.path());
        for name in ["refs/dat/a/1/head", "refs/dat/a/head", "refs/dat/a-b/1/head", "refs/dat/ab/1/head", "refs/dat/ab/head"] {
            update_ref(&repo, name, &base).unwrap();
        }
        drop_review_refs(&repo, "a", 5).unwrap();
        assert!(rev_parse(&repo, "refs/dat/a/1/head").is_err() && rev_parse(&repo, "refs/dat/a/head").is_err());
        for kept in ["refs/dat/a-b/1/head", "refs/dat/ab/1/head", "refs/dat/ab/head"] {
            assert_eq!(rev_parse(&repo, kept).unwrap(), base, "{kept}");
        }
    }

    #[test]
    fn fetch_pr_takes_only_ref_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (origin, _) = pr_origin(tmp.path());
        push_pr(&origin, "one");
        let source = tmp.path().join("clone");
        git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
        for bad in ["refs/pull/7/head:refs/heads/main", "fork-branch:x", "-x"] {
            assert!(fetch_pr(&source, "repo-pr7", 1, bad, "main", None).is_err(), "{bad:?}");
        }
        for bad in ["fork-branch~1", "fork-branch^", "main@{1}", "refs/heads/main:x", "-x", "HEAD:file"] {
            assert!(fetch_pr(&origin, "calc-pr1", 1, bad, "main", None).is_err(), "{bad:?}");
        }
        assert!(fetch_pr(&origin, "calc-pr1", 1, "refs/pull/7/head", "main", None).is_ok());
    }

    fn head_of(wt: &Path) -> String {
        super::head(wt).unwrap()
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
    fn rebase_moves_the_run_onto_a_newer_base_and_aborts_on_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        init_repo(&src, "main");
        std::fs::write(src.join("a.txt"), "1").unwrap();
        commit_all(&src, "init").unwrap();
        let wt = tmp.path().join("wt/RB-1");
        prepare(&src, &wt, "dat-RB-1", "main").unwrap();
        let base = head(&wt).unwrap();
        std::fs::write(wt.join("b.txt"), "run").unwrap();
        commit_all(&wt, "run").unwrap();
        std::fs::write(wt.join("gate-output"), "untracked").unwrap();

        std::fs::write(src.join("c.txt"), "moved").unwrap();
        let onto = commit_all(&src, "main moved").unwrap().unwrap();
        assert!(rebase(&wt, &base, &onto).unwrap().is_empty());
        assert!(is_ancestor(&wt, &onto, &head(&wt).unwrap()));
        assert!(wt.join("b.txt").exists() && wt.join("c.txt").exists());

        std::fs::write(wt.join("a.txt"), "run").unwrap();
        let mine = commit_all(&wt, "run edits a").unwrap().unwrap();
        std::fs::write(src.join("a.txt"), "main").unwrap();
        let theirs = commit_all(&src, "main edits a").unwrap().unwrap();
        assert_eq!(rebase(&wt, &onto, &theirs).unwrap(), ["a.txt"]);
        assert_eq!(head(&wt).unwrap(), mine, "a conflict leaves the run as it was");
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

    /// A committed repository at `<tmp>/src` and the path of run K-1's worktree.
    fn source_and_wt(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let src = tmp.join("src");
        init_repo(&src, "master");
        std::fs::write(src.join("a.txt"), "1").unwrap();
        commit_all(&src, "init").unwrap();
        (src, tmp.join("data/worktrees/K-1"))
    }

    /// Plants a git dir inside `wt` whose config runs a script touching `marker` on any
    /// status/diff, and points `wt/.git` at it: what an agent with a rw worktree can do.
    fn plant_hostile_git_dir(wt: &Path, marker: &Path) {
        let evil = wt.join("evil");
        init_repo(&evil, "master");
        std::fs::write(evil.join("x"), "x").unwrap();
        commit_all(&evil, "evil").unwrap();
        let script = wt.join("fsmonitor.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        git(&evil, &["config", "core.fsmonitor", &script.display().to_string()]).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", evil.join(".git").display())).unwrap();
    }

    #[test]
    fn the_pin_wins_over_a_hostile_dot_git() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        let real = std::fs::canonicalize(src.join(".git/worktrees/K-1")).unwrap();
        assert_eq!(std::fs::canonicalize(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap(), real);
        let real_head = head(&src).unwrap();

        let marker = tmp.path().join("pwned");
        plant_hostile_git_dir(&wt, &marker);
        // The hazard is real: plain host git in the worktree runs the agent's script.
        Command::new("git").arg("-C").arg(&wt).args(["status", "--porcelain"]).output().unwrap();
        assert!(marker.exists(), "unpinned git ran the planted fsmonitor");
        std::fs::remove_file(&marker).unwrap();

        assert_eq!(head(&wt).unwrap(), real_head);
        std::fs::write(wt.join("b.txt"), "2").unwrap();
        let c = commit_all(&wt, "add b").unwrap().unwrap();
        assert_eq!(rev_parse(&src, "dat-K-1").unwrap(), c, "the commit landed in the real repository");
        assert!(diff(&wt, &real_head, true, None).unwrap().contains("b.txt"));
        assert!(!path_dirty(&wt, "b.txt").unwrap());
        assert!(!marker.exists(), "pinned git never read the planted config");
    }

    #[test]
    fn unpinned_worktrees_get_a_pin_only_with_a_trusted_dot_git() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(&src, &["worktree", "add", "-q", "-B", "dat-K-1", &wt.display().to_string(), "master"]).unwrap();
        assert!(!pin_path(&wt).exists(), "created by older dat");
        assert_eq!(head(&wt).unwrap(), head(&src).unwrap());
        let real = std::fs::canonicalize(src.join(".git/worktrees/K-1")).unwrap();
        assert_eq!(std::fs::canonicalize(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap(), real);

        let bad = tmp.path().join("data/worktrees/K-2");
        git(&src, &["worktree", "add", "-q", "-B", "dat-K-2", &bad.display().to_string(), "master"]).unwrap();
        let marker = tmp.path().join("pwned");
        plant_hostile_git_dir(&bad, &marker);
        let e = head(&bad).unwrap_err().to_string();
        assert!(e.contains("worktree K-2 has an untrusted .git; recreate it"), "{e}");
        assert!(!pin_path(&bad).exists() && !marker.exists());

        // Pointing at another worktree's real admin dir fails git's own backlink.
        std::fs::write(bad.join(".git"), format!("gitdir: {}\n", real.display())).unwrap();
        assert!(head(&bad).unwrap_err().to_string().contains("untrusted .git"));
        assert!(!pin_path(&bad).exists());
    }

    #[test]
    fn migration_refuses_an_admin_dir_planted_in_another_runs_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, a) = source_and_wt(tmp.path());
        let b = tmp.path().join("data/worktrees/K-2");
        std::fs::create_dir_all(a.parent().unwrap()).unwrap();
        for (wt, branch) in [(&a, "dat-K-1"), (&b, "dat-K-2")] {
            git(&src, &["worktree", "add", "-q", "-B", branch, &wt.display().to_string(), "master"]).unwrap();
        }
        // Agent A plants a full admin dir for K-2 in its own worktree, backlink included;
        // agent B points K-2's .git at it.
        let fake = a.join("evil/worktrees/K-2");
        std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
        let real = src.join(".git/worktrees/K-2");
        assert!(Command::new("cp").arg("-r").arg(&real).arg(&fake).status().unwrap().success());
        std::fs::write(fake.join("commondir"), src.join(".git").display().to_string()).unwrap();
        std::fs::write(fake.join("gitdir"), b.join(".git").display().to_string()).unwrap();
        std::fs::write(b.join(".git"), format!("gitdir: {}\n", fake.display())).unwrap();
        let e = head(&b).unwrap_err().to_string();
        assert!(e.contains("worktree K-2 has an untrusted .git"), "{e}");
        assert!(!pin_path(&b).exists());
    }

    #[test]
    fn a_deleted_dot_git_keeps_the_pin_and_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        let pin = std::fs::read(pin_path(&wt)).unwrap();
        std::fs::remove_file(wt.join(".git")).unwrap();
        let master = git(&src, &["rev-parse", "master"]).unwrap();
        for e in [prepare(&src, &wt, "dat-K-1", "master").unwrap_err(), prepare_detached(&src, &wt, &master).unwrap_err()] {
            assert!(e.to_string().contains("worktree K-1 has an untrusted .git; recreate it"), "{e}");
        }
        assert_eq!(std::fs::read(pin_path(&wt)).unwrap(), pin, "the live pin stays");
        // Unpinned, with no .git: refused too.
        let bare = tmp.path().join("data/worktrees/K-2");
        std::fs::create_dir_all(&bare).unwrap();
        assert!(prepare(&src, &bare, "dat-K-2", "master").unwrap_err().to_string().contains("worktree K-2 has an untrusted .git"));
    }

    #[test]
    fn migration_refuses_an_admin_dir_naming_a_planted_common_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(&src, &["worktree", "add", "-q", "-B", "dat-K-1", &wt.display().to_string(), "master"]).unwrap();
        // An admin dir in a git-shaped place outside data, whose commondir names a common dir
        // planted in the worktree.
        let fake = tmp.path().join("elsewhere/worktrees/K-1");
        std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
        assert!(Command::new("cp").arg("-r").arg(src.join(".git/worktrees/K-1")).arg(&fake).status().unwrap().success());
        let planted = wt.join("evil-common");
        assert!(Command::new("cp").arg("-r").arg(src.join(".git")).arg(&planted).status().unwrap().success());
        std::fs::write(fake.join("commondir"), planted.display().to_string()).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", fake.display())).unwrap();
        let e = head(&wt).unwrap_err().to_string();
        assert!(e.contains("worktree K-1 has an untrusted .git"), "{e}");
        assert!(!pin_path(&wt).exists());
        // Git's own layout (`../..` or the absolute common dir) passes.
        for common in ["../..".to_string(), fake.parent().unwrap().parent().unwrap().display().to_string()] {
            std::fs::write(fake.join("commondir"), &common).unwrap();
            assert_eq!(trusted_git_dir(&wt).unwrap(), std::fs::canonicalize(&fake).unwrap(), "{common}");
        }
    }

    #[test]
    fn worktrees_deleted_without_git_can_be_recreated() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        // Deleted without git: the registration stays, and so does the pin.
        std::fs::remove_dir_all(&wt).unwrap();
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        assert_eq!(head(&wt).unwrap(), head(&src).unwrap());

        // The pinned admin dir is gone: remove_worktree deletes the worktree without git.
        std::fs::remove_dir_all(std::fs::read_to_string(pin_path(&wt)).unwrap()).unwrap();
        remove_worktree(&wt).unwrap();
        assert!(!wt.exists() && !pin_path(&wt).exists());
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        assert!(pin_path(&wt).exists());
    }

    #[test]
    fn the_chat_key_is_reserved() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        let chat = wt.parent().unwrap().join("chat");
        assert!(prepare(&src, &chat, "dat-chat", "master").unwrap_err().to_string().contains("reserved"));
        let master = git(&src, &["rev-parse", "master"]).unwrap();
        assert!(prepare_detached(&src, &chat, &master).unwrap_err().to_string().contains("reserved"));
        prepare(&src, &chat.join("repo"), "dat-chat", "master").unwrap();
    }

    /// `data/worktrees/peers` holds the peer worktrees (`peers/<repo>/<key>`): no run may use it.
    #[test]
    fn the_peers_key_is_reserved() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        let peers = wt.parent().unwrap().join("peers");
        let e = prepare(&src, &peers, "dat-peers", "master").unwrap_err().to_string();
        assert!(e.contains("`peers` is reserved"), "{e}");
        let master = git(&src, &["rev-parse", "master"]).unwrap();
        assert!(prepare_detached(&src, &peers, &master).unwrap_err().to_string().contains("reserved"));
        // A peer worktree itself is made there, and pinned like any dat worktree.
        let pr = peers.join("pr/K-1");
        prepare_detached(&src, &pr, &master).unwrap();
        assert!(pin_path(&pr).exists());
    }

    #[test]
    fn start_run_branch_reuses_only_an_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        crate::worker::testing::repo_with_commits(&src, 3);
        let at = |r: &str| git(&src, &["rev-parse", r]).unwrap();
        let (old, mid, top) = (at("master~2"), at("master~1"), at("master"));
        let wt = tmp.path().join("data/worktrees/peers/pr/K-1");
        let on = |wt: &Path| (git(wt, &["symbolic-ref", "--short", "HEAD"]).unwrap(), head(wt).unwrap());
        // New: made at the sha, the worktree on it.
        prepare_detached(&src, &wt, &mid).unwrap();
        start_run_branch(&wt, "feat/K-1", &mid).unwrap();
        assert_eq!(on(&wt), ("feat/K-1".into(), mid.clone()));
        // Existing and equal (a resumed switch, detached again by a refresh): reused.
        prepare_detached(&src, &wt, &mid).unwrap();
        start_run_branch(&wt, "feat/K-1", &mid).unwrap();
        assert_eq!(on(&wt), ("feat/K-1".into(), mid.clone()));
        // Existing and an ancestor (an earlier run of the key): moved up to the sha.
        prepare_detached(&src, &wt, &top).unwrap();
        start_run_branch(&wt, "feat/K-1", &top).unwrap();
        assert_eq!(on(&wt), ("feat/K-1".into(), top.clone()));
        // Existing and not an ancestor: refused, the branch left alone.
        prepare_detached(&src, &wt, &old).unwrap();
        let e = start_run_branch(&wt, "feat/K-1", &old).unwrap_err().to_string();
        assert_eq!(e, format!("branch feat/K-1 already exists in pr at {top}, not on this run's base {old}"));
        assert_eq!(at("feat/K-1"), top);
    }

    /// Ruling F20: only a name that resolves to nothing is "not found"; a failed fetch is an error.
    #[test]
    fn a_peer_branch_is_found_missing_or_unfetchable() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let head = crate::worker::testing::repo_with_commits(&src, 1);
        assert_eq!(branch_start(&src, "master").unwrap(), Some(head));
        assert_eq!(branch_start(&src, "nope").unwrap(), None);
        crate::worker::testing::git(&src, &["remote", "add", "origin", &tmp.path().join("gone").display().to_string()]);
        let e = branch_start(&src, "master").unwrap_err().to_string();
        assert!(e.starts_with("git fetch origin"), "{e}");
    }

    #[test]
    fn peer_worktrees_are_dat_worktrees() {
        assert!(dat_worktree(Path::new("/r/data/worktrees/peers/pr/K-1")));
        assert!(!dat_worktree(Path::new("/r/data/elsewhere/pr/K-1")));
    }

    #[test]
    fn removing_a_worktree_removes_its_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, wt) = source_and_wt(tmp.path());
        prepare(&src, &wt, "dat-K-1", "master").unwrap();
        assert!(pin_path(&wt).exists());
        remove_worktree(&wt).unwrap();
        assert!(!wt.exists() && !pin_path(&wt).exists());
        assert!(!git(&src, &["worktree", "list"]).unwrap().contains("K-1"));
    }

    #[test]
    fn a_fetched_run_ref_is_pushed_to_origin() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]).unwrap();
        let work = tmp.path().join("work");
        init_repo(&work, "main");
        std::fs::write(work.join("f"), "1").unwrap();
        let c = commit_all(&work, "one").unwrap().unwrap();
        git(&work, &["remote", "add", "origin", origin.to_str().unwrap()]).unwrap();
        git(&work, &["push", "-q", "origin", "main"]).unwrap();
        assert_eq!(fresh_start(&work, "main").unwrap(), c, "the commit origin's main points at");
        update_ref(&work, "refs/dat/run/K-1", &c).unwrap();
        push_ref(&work, "refs/dat/run/K-1", "dat-K-1", None).unwrap();
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-1"]).unwrap(), c);
        assert_eq!(config_get(&work, "user.name").as_deref(), Some("Test"));
        assert_eq!(config_get(&work, "no.such-key"), None);
        // Names that could pass for options never reach git.
        assert!(push_ref(&work, "refs/dat/run/K-1", "-x", None).is_err());
        assert!(push_ref(&work, "--force", "dat-K-1", None).is_err());
        assert!(push_ref(&work, "refs/dat/run/K-1", "dat-K-1", Some("--force")).is_err(), "a lease is a commit id");
        assert!(fresh_start(&work, "-x").is_err());
    }

    /// A bare origin, a contributor's clone pushing `main` and `feature/x`, and dat's bare clone
    /// (no `remote.origin.fetch`; branches fetched by explicit refspec, as `fetch_all` does) with
    /// a worktree on branch `dat-K-1` at `feature/x`.
    fn push_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        git(tmp.path(), &["init", "-q", "--bare", origin.to_str().unwrap()]).unwrap();
        let other = tmp.path().join("other");
        init_repo(&other, "main");
        std::fs::write(other.join("f"), "1").unwrap();
        commit_all(&other, "one").unwrap();
        git(&other, &["remote", "add", "origin", origin.to_str().unwrap()]).unwrap();
        git(&other, &["push", "-q", "origin", "main:main", "main:feature/x"]).unwrap();
        let clone = tmp.path().join("clone.git");
        git(tmp.path(), &["clone", "-q", "--bare", origin.to_str().unwrap(), clone.to_str().unwrap()]).unwrap();
        assert!(config_get(&clone, "remote.origin.fetch").is_none());
        git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
        let wt = tmp.path().join("wt");
        git(&clone, &["worktree", "add", "-q", "-b", "dat-K-1", wt.to_str().unwrap(), "refs/remotes/origin/feature/x"]).unwrap();
        git(&wt, &["config", "user.name", "Test"]).unwrap();
        git(&wt, &["config", "user.email", "t@example.com"]).unwrap();
        (tmp, origin, other, clone, wt)
    }

    /// Someone else's commit on `feature/x`, on top of what the branch holds now.
    fn push_theirs(other: &Path) -> String {
        git(other, &["fetch", "-q", "origin", "feature/x"]).unwrap();
        git(other, &["checkout", "-q", "-B", "x", "FETCH_HEAD"]).unwrap();
        std::fs::write(other.join("g"), "theirs").unwrap();
        let c = commit_all(other, "theirs").unwrap().unwrap();
        git(other, &["push", "-q", "origin", "x:feature/x"]).unwrap();
        c
    }

    /// The lease is the tip the run built on, then its own last push: never the shared
    /// tracking ref (Grill round 1, A).
    #[test]
    fn a_run_pushes_onto_an_existing_pr_branch_from_a_bare_clone() {
        let (_t, origin, other, _clone, wt) = push_fixture();
        let mut tip = git(&wt, &["rev-parse", "HEAD"]).unwrap();
        for n in ["2", "3"] {
            std::fs::write(wt.join("f"), n).unwrap();
            let c = commit_all(&wt, n).unwrap().unwrap();
            tip = push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap();
            assert_eq!(tip, c);
            assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), c, "push {n}");
        }
        // Someone pushes to the branch and dat hasn't fetched since: the lease refuses to clobber it.
        let theirs = push_theirs(&other);
        std::fs::write(wt.join("f"), "4").unwrap();
        commit_all(&wt, "4").unwrap();
        assert!(push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap_err().to_string().contains("stale info"));
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs);
    }

    /// Grill round 1, A: a background `fetch_all` between the run's rebase and its push moves
    /// `refs/remotes/origin/feature/x` to someone else's commit. The push still expects the tip
    /// the run built on, so it fails instead of force-pushing over their commit.
    #[test]
    fn a_fetch_before_the_push_does_not_renew_the_lease() {
        let (_t, origin, other, clone, wt) = push_fixture();
        let start = git(&wt, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(wt.join("f"), "ours").unwrap();
        commit_all(&wt, "ours").unwrap();
        let theirs = push_theirs(&other);
        git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
        assert_eq!(git(&clone, &["rev-parse", "refs/remotes/origin/feature/x"]).unwrap(), theirs, "the discovery fetch moved it");
        assert!(push(&wt, "dat-K-1", "feature/x", Some(&start)).unwrap_err().to_string().contains("stale info"));
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs, "their commit stays");
        assert!(push_ref(&clone, "refs/heads/dat-K-1", "feature/x", Some(&start)).is_err(), "the worker path too");
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/feature/x"]).unwrap(), theirs);
    }

    /// A new branch must not exist yet; one deleted on the remote (merged with "delete source
    /// branch") doesn't wedge a run, even with a stale tracking ref (Grill round 1, B).
    #[test]
    fn new_and_deleted_branches() {
        let (_t, origin, other, clone, wt) = push_fixture();
        git(&other, &["push", "-q", "origin", "main:dat-K-2"]).unwrap();
        std::fs::write(wt.join("f"), "run").unwrap();
        commit_all(&wt, "run").unwrap();
        assert!(push(&wt, "dat-K-1", "dat-K-2", None).is_err(), "a branch dat never saw must not exist yet");
        let first = push(&wt, "dat-K-1", "dat-K-3", None).unwrap();
        git(&clone, &["fetch", "-q", "origin", "+refs/heads/*:refs/remotes/origin/*"]).unwrap();
        git(&other, &["push", "-q", "origin", ":dat-K-3"]).unwrap();
        assert!(git(&clone, &["rev-parse", "-q", "--verify", "refs/remotes/origin/dat-K-3"]).is_ok(), "the tracking ref is stale");
        std::fs::write(wt.join("f"), "again").unwrap();
        let c = commit_all(&wt, "again").unwrap().unwrap();
        assert_eq!(push(&wt, "dat-K-1", "dat-K-3", Some(&first)).unwrap(), c, "the run's lease names a branch that is gone");
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-3"]).unwrap(), c);
        // A fresh run of the same key (no lease) after the branch went: must not exist, and it doesn't.
        git(&other, &["push", "-q", "origin", ":dat-K-3"]).unwrap();
        assert_eq!(push(&wt, "dat-K-1", "dat-K-3", None).unwrap(), c);
    }

    /// Grill round 2, item 5: after a crash that lost the run's record of a push, the retry
    /// re-squashes into another commit; the remote tip (the commit it pushed) is found and leased
    /// against, so the run's own push doesn't wedge it.
    #[test]
    fn a_run_recovers_its_own_unrecorded_push() {
        let (_t, origin, _other, _clone, wt) = push_fixture();
        std::fs::write(wt.join("f"), "ours").unwrap();
        let c = commit_all(&wt, "ours").unwrap().unwrap();
        assert_eq!(push(&wt, "dat-K-1", "dat-K-1", None).unwrap(), c);
        // The crash: the run still thinks the branch must not exist. The retry squashes again.
        git(&wt, &["-c", "user.name=T", "-c", "user.email=t@t", "commit", "-q", "--amend", "--no-edit", "--date=2001-01-01T00:00:00"]).unwrap();
        let d = head(&wt).unwrap();
        assert_ne!(c, d);
        assert!(push(&wt, "dat-K-1", "dat-K-1", None).is_err(), "the stale lease refuses");
        assert_eq!(remote_branch_tip(&wt, "dat-K-1").unwrap().as_deref(), Some(c.as_str()));
        assert_eq!(remote_branch_tip(&wt, "dat-K-9").unwrap(), None);
        assert_eq!(push(&wt, "dat-K-1", "dat-K-1", Some(&c)).unwrap(), d);
        assert_eq!(git(&origin, &["rev-parse", "refs/heads/dat-K-1"]).unwrap(), d);
    }

    /// Grill round 2, item 6: a leased push refused for another reason (a hook, a permission)
    /// keeps git's own error; "moved" only when the remote tip differs from the lease.
    #[test]
    fn a_refused_push_keeps_gits_reason() {
        let (_t, origin, _other, _clone, wt) = push_fixture();
        let tip = git(&wt, &["rev-parse", "HEAD"]).unwrap();
        let hook = origin.join("hooks/pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho protected branch, ask an admin >&2\nexit 1\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(wt.join("f"), "ours").unwrap();
        commit_all(&wt, "ours").unwrap();
        let e = format!("{:#}", push(&wt, "dat-K-1", "feature/x", Some(&tip)).unwrap_err());
        assert!(e.contains("protected branch") && !e.contains("moved"), "{e}");
        let e = format!("{:#}", push(&wt, "dat-K-1", "feature/x", Some(&"e".repeat(40))).unwrap_err());
        assert!(e.contains("moved"), "{e}");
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
        assert!(branch_ok("dat-K-1"));
        for bad in ["@{-1}", "-x", "a..b", "a b", ""] {
            assert!(!branch_ok(bad), "{bad:?}");
        }
    }

    /// The Rust check accepts exactly what git does: `check-ref-format refs/heads/<name>` (what
    /// `check_branch` asked git before), and `--branch` outside a repository, except `HEAD`,
    /// which `--branch` refuses and `refs/heads/HEAD` doesn't.
    #[test]
    fn branch_names_are_checked_as_git_checks_them() {
        let tmp = tempfile::tempdir().unwrap();
        let names = ["main", "feature/x", "a/b/c", "dat-K-1", "@", "a/@", "a@b", "é", "x.y", "v1.2", "a.lock/b", "a.lockx",
            "-x", "a..b", "a b", "", "x.lock", "a/x.lock", ".a", "a/.b", "a.", "a/", "/a", "a//b", "a@{1}", "@{-1}", "a~1", "a^",
            "a:b", "a?", "a*", "a[b", "a\\b", "a\tb", "a\u{7f}", "a\u{1}", "HEAD", "refs/heads/x", ".", "..", "a/./b", "a/../b", "-"];
        for n in names {
            let git_says = |args: &[&str]| Command::new("git").current_dir(tmp.path()).args(args).output().unwrap().status.success();
            let before = !n.starts_with('-') && !n.contains("@{") && !n.is_empty() && git_says(&["check-ref-format", &format!("refs/heads/{n}")]);
            assert_eq!(branch_ok(n), before, "{n:?} as refs/heads/<name>");
            if n != "HEAD" {
                assert_eq!(branch_ok(n), git_says(&["check-ref-format", "--branch", n]), "{n:?} as --branch");
            }
        }
    }

    #[test]
    fn branch_tips_skip_bad_names_and_refuse_too_many() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_repo(repo, "main");
        std::fs::write(repo.join("f"), "1").unwrap();
        commit_all(repo, "init").unwrap();
        let sha = git(repo, &["rev-parse", "HEAD"]).unwrap();
        // A loose ref whose name isn't UTF-8: that one is left out, the rest stay.
        let heads = repo.join(".git/refs/heads");
        std::fs::write(heads.join(std::ffi::OsStr::from_bytes(b"bad\xff")), format!("{sha}\n")).unwrap();
        let tips = branch_tips(&repo.join(".git")).unwrap();
        assert_eq!(tips.into_iter().collect::<Vec<_>>(), [("main".to_string(), sha.clone())]);
        let script: String = (0..crate::executor::MAX_REF_BRANCHES).map(|i| format!("update refs/remotes/origin/b{i} {sha}\n")).collect();
        crate::worker::tunnel::update_refs(&repo.join(".git"), &script).unwrap();
        git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/b0"]).unwrap();
        assert_eq!(branch_tips(&repo.join(".git")).unwrap().len(), crate::executor::MAX_REF_BRANCHES, "origin/HEAD isn't a branch");
        git(repo, &["update-ref", "refs/remotes/origin/one-more", &sha]).unwrap();
        let e = branch_tips(&repo.join(".git")).unwrap_err().to_string();
        assert!(e.contains("more than 1000 branches"), "{e}");
    }
}
