//! Host git on agent-writable worktrees. A worktree's `.git` file is the agent's to rewrite,
//! so host git takes the worktree's git dir from its pin instead: `<wt>.gitdir`, a sibling
//! written by dat when it created the worktree, which agents never mount.

use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// `<wt>.gitdir`: the worktree's absolute git dir.
pub fn pin_path(wt: &Path) -> PathBuf {
    let mut p = wt.as_os_str().to_owned();
    p.push(".gitdir");
    p.into()
}

/// The pinned git dir of `wt`, if it has a pin.
pub fn read_pin(wt: &Path) -> io::Result<Option<PathBuf>> {
    match std::fs::read(pin_path(wt)) {
        Ok(bytes) => Ok(Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

static WORKER_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process is a LAN worker's (`dat worker …`): from now on `hardened` git ignores the
/// worker owner's system and global config. On a worker, git runs on content a laptop chose,
/// and that config could name filter drivers (`git lfs install`), credential helpers or hooks
/// the laptop's `.gitattributes` picks. Only the repository's own config stays, which dat writes.
pub fn set_worker_mode() {
    WORKER_MODE.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn worker_mode() -> bool {
    WORKER_MODE.load(std::sync::atomic::Ordering::SeqCst)
}

/// Host git that ignores repository hooks and fsmonitor commands; in worker mode also the
/// system and global config, the global attributes file and `-c` settings from the environment.
pub fn hardened() -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"]);
    if worker_mode() {
        cmd.args(["-c", "core.attributesFile=/dev/null"])
            .env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_CONFIG_PARAMETERS").env_remove("GIT_CONFIG_COUNT");
    }
    cmd
}

/// Hardened git in `dir`, on `git_dir` when given (git then never reads `dir/.git`).
pub fn cmd_in(dir: &Path, git_dir: Option<&Path>) -> io::Result<Command> {
    let mut cmd = hardened();
    cmd.arg("-C").arg(dir);
    if let Some(git_dir) = git_dir {
        cmd.env("GIT_DIR", git_dir).env("GIT_WORK_TREE", std::path::absolute(dir)?).env_remove("GIT_COMMON_DIR");
    }
    Ok(cmd)
}

/// Hardened git in worktree `wt`, on its pinned git dir. Refuses a worktree without a pin.
pub fn pinned_cmd(wt: &Path) -> io::Result<Command> {
    match read_pin(wt)? {
        Some(git_dir) => cmd_in(wt, Some(&git_dir)),
        None => Err(io::Error::other(format!("{} has no git dir pin; open the run in dat once to migrate it", wt.display()))),
    }
}

fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Hardened `git diff base...head` in `repo` (a checkout or bare clone, never a run's
/// worktree), without external drivers or textconv; `extra` before the range.
pub fn range_diff_cmd(repo: &Path, extra: &[&str], base: &str, head: &str) -> io::Result<Command> {
    if !is_sha(base) || !is_sha(head) {
        return Err(io::Error::other("a diff range takes two commit ids"));
    }
    let mut cmd = cmd_in(repo, None)?;
    cmd.args(["diff", "--no-ext-diff", "--no-textconv"]).args(extra).arg(format!("{base}...{head}"));
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_cmd_needs_a_pin_and_uses_it() {
        let tmp = std::env::temp_dir().join(format!("dat-core-pin-{}", std::process::id()));
        let wt = tmp.join("K-1");
        std::fs::create_dir_all(&wt).unwrap();
        assert!(pinned_cmd(&wt).unwrap_err().to_string().contains("open the run in dat once"));
        std::fs::write(pin_path(&wt), "/src/.git/worktrees/K-1").unwrap();
        let cmd = pinned_cmd(&wt).unwrap();
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("GIT_DIR".as_ref(), Some("/src/.git/worktrees/K-1".as_ref()))));
        assert!(envs.contains(&("GIT_WORK_TREE".as_ref(), Some(wt.as_os_str()))));
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.contains(&"core.fsmonitor=false".as_ref()) && args.contains(&"core.hooksPath=/dev/null".as_ref()));
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn range_diffs_take_commit_ids_only() {
        let p = std::path::Path::new("/tmp");
        assert!(range_diff_cmd(p, &[], "--output=/x", &"a".repeat(40)).is_err());
        assert!(range_diff_cmd(p, &[], &"a".repeat(40), "HEAD").is_err());
        assert!(range_diff_cmd(p, &[], &"A".repeat(40), &"b".repeat(40)).is_err());
        let cmd = range_diff_cmd(p, &["-U5"], &"a".repeat(40), &"b".repeat(64)).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        let range = format!("{}...{}", "a".repeat(40), "b".repeat(64));
        assert!(args.ends_with(&["diff", "--no-ext-diff", "--no-textconv", "-U5", &range]), "{args:?}");
        assert!(args.contains(&"core.hooksPath=/dev/null"));
    }
}
