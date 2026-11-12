//! git's smart protocol through the RPC (spec §5). Both sides run plain git: the fetching side
//! uses an `ext::` URL whose command is `dat worker git-pipe`, which pipes git's stdio into a dat
//! socket; the other side runs `git upload-pack`, showing only what the fetch may take. Bytes
//! travel as `chunk` messages. No bundles, and the worker never holds credentials or contacts a
//! forge. The tunnel speaks protocol v0: git sets no `GIT_PROTOCOL` for `ext::` commands, and
//! upload-pack never gets one from the other side (v2's `fetch` serves hidden objects by id).

use super::proto::Msg;
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// Bytes per chunk message, well under `proto::CHUNK_MAX`.
const PUMP_BUF: usize = 64 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(1800);
/// Host git ignores repository hooks and fsmonitor commands, and on a worker the owner's
/// config (`dat_core::git::hardened`).
fn host_git() -> std::process::Command {
    dat_core::git::hardened()
}

fn host_git_async() -> tokio::process::Command {
    tokio::process::Command::from(host_git())
}

/// `ext::` URL running `argv` (git splits on spaces; `% ` is a space, `%%` a percent sign).
pub fn ext_url(argv: &[String]) -> String {
    let esc = |a: &String| a.replace('%', "%%").replace(' ', "% ");
    format!("ext::{}", argv.iter().map(esc).collect::<Vec<_>>().join(" "))
}

/// `dat worker git-pipe` for tunnel `id`; callers check `id` with `ops::valid_id`.
pub fn pipe_argv(exe: &Path, socket: &Path, id: &str) -> Vec<String> {
    debug_assert!(super::ops::valid_id(id), "tunnel id {id:?}");
    vec![exe.display().to_string(), "worker".into(), "git-pipe".into(), "--socket".into(), socket.display().to_string(), "--id".into(), id.into()]
}

pub fn has_commit(git_dir: &Path, sha: &str) -> bool {
    crate::git::valid_sha(sha)
        && host_git().arg("--git-dir").arg(git_dir).args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .output().is_ok_and(|o| o.status.success())
}

pub fn init_bare(dir: &Path) -> Result<()> {
    if dir.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let out = host_git().args(["init", "-q", "--bare"]).arg(dir).output()?;
    ensure!(out.status.success(), "git init --bare {}: {}", dir.display(), String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// `key = value` in `git_dir`'s config; `value` is the laptop's and may look like an option.
pub fn set_config(git_dir: &Path, key: &str, value: &str) -> Result<()> {
    let out = host_git().arg("--git-dir").arg(git_dir).args(["config", "--", key, value]).output()?;
    ensure!(out.status.success(), "git config {key}: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// One `git update-ref --stdin` transaction (`update`/`delete` lines): all of it or nothing,
/// one process however many refs.
pub fn update_refs(git_dir: &Path, script: &str) -> Result<()> {
    use std::io::Write;
    let mut child = host_git().arg("--git-dir").arg(git_dir).args(["update-ref", "--stdin"])
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    // A git that stops at a bad line closes its stdin: its stderr says why, not the broken pipe.
    let wrote = child.stdin.take().context("update-ref stdin")?.write_all(script.as_bytes());
    let out = child.wait_with_output()?;
    let why: String = String::from_utf8_lossy(&out.stderr).trim().chars().take(1000).collect();
    ensure!(out.status.success(), "git update-ref: {why}");
    wrote.context("git update-ref stdin")?;
    Ok(())
}

/// A `/refs` copy's branches become exactly `branches`, as `refs/remotes/origin/<branch>`, and
/// the fetch's `refs/dat-sync/*` go. Callers check names and commits first. One transaction;
/// git refuses to make `a/b` in the one that deletes `a`, so then the deletes go first.
pub fn set_origin_branches(git_dir: &Path, branches: &BTreeMap<String, String>) -> Result<()> {
    let out = host_git().arg("--git-dir").arg(git_dir)
        .args(["for-each-ref", "--format=%(refname)", "refs/remotes/origin/", "refs/dat-sync/"]).output()?;
    ensure!(out.status.success(), "git for-each-ref: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut deletes = String::new();
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        if !name.strip_prefix("refs/remotes/origin/").is_some_and(|b| branches.contains_key(b)) {
            deletes.push_str(&format!("delete {name}\n"));
        }
    }
    let updates: String = branches.iter().map(|(b, sha)| format!("update refs/remotes/origin/{b} {sha}\n")).collect();
    if update_refs(git_dir, &format!("{deletes}{updates}")).is_ok() {
        return Ok(());
    }
    ensure!(!deletes.is_empty(), "git update-ref: the branches don't apply");
    update_refs(git_dir, &deletes)?;
    update_refs(git_dir, &updates)
}

/// `refs/dat-peer/<sha>` for each of `shas` (present in the repository) and no other: the
/// peers' commits of a `/refs` copy, which `git show <sha>:<path>` can then read.
pub fn set_peer_refs(git_dir: &Path, shas: &[String]) -> Result<()> {
    let out = host_git().arg("--git-dir").arg(git_dir).args(["for-each-ref", "--format=%(refname)", "refs/dat-peer/"]).output()?;
    ensure!(out.status.success(), "git for-each-ref: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut script = String::new();
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        if !name.strip_prefix("refs/dat-peer/").is_some_and(|s| shas.iter().any(|w| w == s)) {
            script.push_str(&format!("delete {name}\n"));
        }
    }
    for sha in shas {
        script.push_str(&format!("update refs/dat-peer/{sha} {sha}\n"));
    }
    update_refs(git_dir, &script)
}

/// `refs/dat-export/<export>/<sha>` for each want: the only refs the laptop's upload-pack
/// shows for this sync attempt. Pair it with an `Unexport` made first.
pub fn export(git_dir: &Path, export: &str, wants: &[String]) -> Result<()> {
    ensure!(super::ops::valid_id(export), "invalid export id {export:?}");
    for w in wants {
        ensure!(crate::git::valid_sha(w), "{w:?} is not a commit id");
    }
    let script: String = wants.iter().map(|w| format!("update refs/dat-export/{export}/{w} {w}\n")).collect();
    update_refs(git_dir, &script).context("export")
}

pub fn unexport(git_dir: &Path, export: &str) {
    if !super::ops::valid_id(export) {
        return;
    }
    let Ok(out) = host_git().arg("--git-dir").arg(git_dir)
        .args(["for-each-ref", "--format=%(refname)", &format!("refs/dat-export/{export}/")]).output() else { return };
    let names = String::from_utf8_lossy(&out.stdout);
    let script: String = names.lines().map(|name| format!("delete {name}\n")).collect();
    if !script.is_empty() && update_refs(git_dir, &script).is_err() {
        // One ref that won't go (a held lock) mustn't keep the others: each on its own.
        for name in names.lines() {
            let _ = host_git().arg("--git-dir").arg(git_dir).args(["update-ref", "-d", name]).output();
        }
    }
}

/// Removes one attempt's exports when dropped: on errors and dropped callers too.
pub struct Unexport {
    git_dir: PathBuf,
    export: String,
}

impl Unexport {
    pub fn new(git_dir: &Path, export: &str) -> Self {
        Self { git_dir: git_dir.to_path_buf(), export: export.to_string() }
    }
}

impl Drop for Unexport {
    fn drop(&mut self) {
        unexport(&self.git_dir, &self.export);
    }
}

/// `git fetch` through `url` into `dir` (a bare repo or a checkout). Objects are checked on
/// arrival; FETCH_HEAD stays untouched (it is the laptop's `fetch_all` stamp). `ext::` is
/// allowed for this one command only, no hook runs, and no submodule is fetched.
pub async fn fetch(dir: &Path, url: &str, refspecs: &[String], depth: Option<u32>) -> Result<()> {
    let mut cmd = host_git_async();
    cmd.arg("-C").arg(dir)
        .args(["-c", "protocol.ext.allow=always", "-c", "fetch.fsckObjects=true",
            "fetch", "-q", "--no-tags", "--no-write-fetch-head", "--no-recurse-submodules"]);
    if let Some(d) = depth {
        cmd.arg(format!("--depth={d}")).arg("--update-shallow");
    }
    cmd.arg(url).args(refspecs).env("GIT_TERMINAL_PROMPT", "0").stdin(Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(FETCH_TIMEOUT, cmd.output()).await
        .map_err(|_| anyhow::anyhow!("git fetch through the worker tunnel timed out"))??;
    ensure!(out.status.success(), "git fetch through the worker tunnel: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// Arguments of hardened `git` for one tunnel's upload-pack, advertising only refs under `show` (the
/// run branch on a worker, one attempt's exports on the laptop). Without
/// `allow*SHA1InWant`, nothing else can be asked for by commit; these come last on the command
/// line, so the repository's own config can't turn them back on. `hideRefs=refs/` doesn't
/// cover `HEAD`, which would leave the checked-out branch tip fetchable, so `HEAD` is hidden
/// too. `--strict`: `git_dir` is the git dir itself, no `.git` lookup.
pub fn upload_pack_args(git_dir: &Path, show: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![];
    for c in ["uploadpack.allowAnySHA1InWant=false", "uploadpack.allowReachableSHA1InWant=false", "uploadpack.allowTipSHA1InWant=false",
        "uploadpack.allowRefInWant=false", "uploadpack.hideRefs=refs/", "uploadpack.hideRefs=HEAD"] {
        args.extend(["-c".to_string(), c.to_string()]);
    }
    args.extend(["-c".into(), format!("uploadpack.hideRefs=!{show}"),
        "upload-pack".into(), "--strict".into(), "--timeout=600".into(), git_dir.display().to_string()]);
    args
}

/// `git upload-pack` for one tunnel, its stdio piped. Always protocol v0: v2's `fetch` takes
/// any object id, hidden refs or not, so `GIT_PROTOCOL` never reaches it from the other side.
pub fn upload_pack_cmd(git_dir: &Path, show: &str) -> tokio::process::Command {
    let mut cmd = host_git_async();
    cmd.args(upload_pack_args(git_dir, show)).env_remove("GIT_PROTOCOL")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    cmd
}

/// A local end's output as chunks of tunnel `id`, then an `eof` chunk. Waits while the
/// connection's queue is full.
pub async fn pump_out(id: String, mut r: impl AsyncRead + Unpin, out: mpsc::Sender<Msg>) {
    let mut buf = vec![0u8; PUMP_BUF];
    let mut seq = 0;
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => {
                let _ = out.send(Msg::chunk_eof(&id, seq)).await;
                return;
            }
            Ok(n) => {
                if out.send(Msg::chunk(&id, seq, &buf[..n])).await.is_err() {
                    return;
                }
                seq += 1;
            }
        }
    }
}

/// Chunks from the other side into a local end; `None` (or a dropped sender) closes it.
pub async fn pump_in(mut rx: mpsc::Receiver<Option<Vec<u8>>>, mut w: impl AsyncWrite + Unpin) {
    while let Some(Some(bytes)) = rx.recv().await {
        if w.write_all(&bytes).await.is_err() {
            return;
        }
        let _ = w.flush().await;
    }
    let _ = w.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::{git, repo_with_commits};

    fn direct(args: Vec<String>) -> String {
        ext_url(&std::iter::once("git".to_string()).chain(args).collect::<Vec<_>>())
    }

    /// Loose plus packed objects of a repository.
    fn objects(dir: &Path) -> u64 {
        git(dir, &["count-objects", "-v"]).lines()
            .filter_map(|l| l.strip_prefix("count: ").or(l.strip_prefix("in-pack: ")))
            .map(|n| n.parse::<u64>().unwrap()).sum()
    }

    #[test]
    fn ext_urls_escape_spaces_and_percent_signs() {
        let argv = ["/a b/dat", "worker", "git-pipe", "--id", "x%y"].map(String::from);
        assert_eq!(ext_url(&argv), "ext::/a% b/dat worker git-pipe --id x%%y");
        assert_eq!(pipe_argv(Path::new("/bin/dat"), Path::new("/s.sock"), "t1"), ["/bin/dat", "worker", "git-pipe", "--socket", "/s.sock", "--id", "t1"]);
    }

    #[tokio::test]
    async fn the_first_fetch_is_shallow_and_later_ones_incremental() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let base = repo_with_commits(&src, 30);
        let git_dir = crate::git::common_dir(&src).unwrap();
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e1/"));
        export(&git_dir, "e1", &[base.clone()]).unwrap();
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e1/{base}:refs/dat-sync/{base}")], Some(20)).await.unwrap();
        unexport(&git_dir, "e1");
        assert!(has_commit(&bare, &base));
        assert_eq!(git(&bare, &["rev-list", "--count", &base]), "20");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "exports are removed after the sync");
        std::fs::write(src.join("f"), "next").unwrap();
        git(&src, &["commit", "-qam", "next"]);
        let next = git(&src, &["rev-parse", "HEAD"]);
        let before = objects(&bare);
        export(&git_dir, "e2", &[next.clone()]).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e2/"));
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e2/{next}:refs/dat-sync/{next}")], Some(20)).await.unwrap();
        assert!(has_commit(&bare, &next));
        let added = objects(&bare) - before;
        assert!(added <= 6, "an incremental fetch sends the new commit's objects, not history again: {added} objects");
    }

    #[tokio::test]
    async fn the_laptop_shows_only_the_exported_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let base = repo_with_commits(&src, 2);
        git(&src, &["checkout", "-qb", "secret"]);
        std::fs::write(src.join("secret"), "x").unwrap();
        git(&src, &["add", "secret"]);
        git(&src, &["commit", "-qm", "secret"]);
        let secret = git(&src, &["rev-parse", "HEAD"]);
        let git_dir = crate::git::common_dir(&src).unwrap();
        export(&git_dir, "e1", &[base.clone()]).unwrap();
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let laptop = direct(upload_pack_args(&git_dir, "refs/dat-export/e1/"));
        assert!(fetch(&bare, &laptop, &["+refs/heads/secret:refs/x".into()], None).await.is_err(), "branches are hidden");
        assert!(fetch(&bare, &laptop, &[format!("+{secret}:refs/x")], None).await.is_err(), "and not fetchable by commit");
        // The repository's own config can't open it up again.
        for (k, v) in [("uploadpack.allowAnySHA1InWant", "true"), ("uploadpack.allowReachableSHA1InWant", "true"),
            ("uploadpack.allowTipSHA1InWant", "true"), ("uploadpack.hideRefs", "!refs/heads/"), ("transfer.hideRefs", "!HEAD")] {
            git(&src, &["config", "--add", k, v]);
        }
        assert!(fetch(&bare, &laptop, &["+refs/heads/secret:refs/x".into()], None).await.is_err(), "branches stay hidden");
        assert!(fetch(&bare, &laptop, &[format!("+{secret}:refs/x")], None).await.is_err(), "commits stay unfetchable");
        assert!(fetch(&bare, &laptop, &["+HEAD:refs/x".into()], None).await.is_err(), "HEAD is hidden too");
        fetch(&bare, &laptop, &[format!("+refs/dat-export/e1/{base}:refs/dat-sync/{base}")], None).await.unwrap();
        assert!(has_commit(&bare, &base) && !has_commit(&bare, &secret));
    }

    #[tokio::test]
    async fn a_worker_shows_only_the_run_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 2);
        let bare = tmp.path().join("w.git");
        init_bare(&bare).unwrap();
        let git_dir = crate::git::common_dir(&src).unwrap();
        export(&git_dir, "e1", &[tip.clone()]).unwrap();
        fetch(&bare, &direct(upload_pack_args(&git_dir, "refs/dat-export/e1/")), &[format!("+refs/dat-export/e1/{tip}:refs/heads/run")], None).await.unwrap();
        git(&bare, &["branch", "stray", &tip]);
        let dst = tmp.path().join("dst");
        repo_with_commits(&dst, 1);
        fetch(&dst, &direct(upload_pack_args(&bare, "refs/heads/run")), &["+refs/heads/*:refs/x/*".into()], None).await.unwrap();
        assert_eq!(git(&dst, &["for-each-ref", "--format=%(refname)", "refs/x"]), "refs/x/run");
    }

    /// Protocol v2's `fetch` takes any object id, hidden or not; the tunnel speaks v0 whatever
    /// the other side asks for.
    #[test]
    fn upload_pack_never_speaks_protocol_v2() {
        let cmd = upload_pack_cmd(Path::new("/r.git"), "refs/heads/run");
        assert!(cmd.as_std().get_envs().any(|(k, v)| k == "GIT_PROTOCOL" && v.is_none()), "GIT_PROTOCOL is cleared");
        let args: Vec<String> = cmd.as_std().get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        for off in ["uploadpack.allowAnySHA1InWant=false", "uploadpack.allowReachableSHA1InWant=false", "uploadpack.allowTipSHA1InWant=false"] {
            assert!(args.iter().any(|a| a == off), "{off} in {args:?}");
        }
    }

    #[test]
    fn origin_branches_are_set_exactly_even_when_a_branch_becomes_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 1);
        let git_dir = crate::git::common_dir(&src).unwrap();
        git(&src, &["update-ref", &format!("refs/dat-sync/{tip}"), &tip]);
        set_origin_branches(&git_dir, &BTreeMap::from([("a".to_string(), tip.clone()), ("b".to_string(), tip.clone())])).unwrap();
        assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/remotes", "refs/dat-sync"]), "refs/remotes/origin/a\nrefs/remotes/origin/b");
        set_origin_branches(&git_dir, &BTreeMap::from([("a/b".to_string(), tip.clone())])).unwrap();
        assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/remotes"]), "refs/remotes/origin/a/b");
    }

    #[test]
    fn a_refused_ref_update_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 1);
        let git_dir = crate::git::common_dir(&src).unwrap();
        // Long enough that git is gone before the rest is written.
        let script = format!("bogus\n{}", format!("update refs/y {tip}\n").repeat(20_000));
        let e = format!("{:#}", update_refs(&git_dir, &script).unwrap_err());
        assert!(e.contains("git update-ref: fatal") && !e.contains("Broken pipe"), "{e}");
        assert!(e.len() < 1100, "capped: {} bytes", e.len());
        assert_eq!(git(&src, &["for-each-ref", "refs/y"]), "", "all or nothing");
    }

    #[test]
    fn unexport_removes_what_it_can_when_the_transaction_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 2);
        let old = git(&src, &["rev-parse", "HEAD~1"]);
        let git_dir = crate::git::common_dir(&src).unwrap();
        export(&git_dir, "e1", &[tip.clone(), old.clone()]).unwrap();
        // A held lock on one export fails the transaction.
        let lock = git_dir.join(format!("refs/dat-export/e1/{tip}.lock"));
        std::fs::write(&lock, "").unwrap();
        unexport(&git_dir, "e1");
        assert_eq!(git(&src, &["for-each-ref", "--format=%(refname)", "refs/dat-export"]), format!("refs/dat-export/e1/{tip}"));
        std::fs::remove_file(&lock).unwrap();
        unexport(&git_dir, "e1");
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "");
    }

    #[test]
    fn exports_take_only_commit_ids_and_go_with_their_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let tip = repo_with_commits(&src, 1);
        let git_dir = crate::git::common_dir(&src).unwrap();
        assert!(export(&git_dir, "../e", std::slice::from_ref(&tip)).is_err());
        assert!(export(&git_dir, "e1", &["HEAD".into()]).is_err());
        {
            let _guard = Unexport::new(&git_dir, "e1");
            // The second want is bad: the first one's ref is made, and still goes.
            assert!(export(&git_dir, "e1", &[tip.clone(), "--all".into()]).is_err());
        }
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "");
        {
            let _guard = Unexport::new(&git_dir, "e2");
            export(&git_dir, "e2", std::slice::from_ref(&tip)).unwrap();
            assert_ne!(git(&src, &["for-each-ref", "refs/dat-export"]), "");
        }
        assert_eq!(git(&src, &["for-each-ref", "refs/dat-export"]), "", "dropped on every path out");
    }
}
