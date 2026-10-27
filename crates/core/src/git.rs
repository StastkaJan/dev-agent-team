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

/// Host git that ignores repository hooks and fsmonitor commands.
pub fn hardened() -> Command {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"]);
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
}
