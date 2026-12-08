use super::*;

/// `data/worktrees/chat` holds the chat's worktrees and `data/worktrees/peers` the peer
/// worktrees (and their pins): no run may use either.
pub(super) fn check_run_worktree(wt: &Path) -> Result<()> {
    if !wt.parent().is_some_and(|p| p.ends_with("data/worktrees")) { return Ok(()); }
    for (key, what) in [("chat", "chat"), ("peers", "peer")] {
        ensure!(wt.file_name().is_none_or(|n| n != key), "the key `{key}` is reserved for dat's {what} worktrees");
    }
    Ok(())
}

/// A worktree dat creates: `data/worktrees/<key>`, `data/worktrees/chat/<repo>` or
/// `data/worktrees/peers/<repo>/<key>`.
pub(super) fn dat_worktree(dir: &Path) -> bool {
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
pub(super) fn trusted_git_dir(wt: &Path) -> Result<PathBuf> {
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
pub(super) fn pin_new(wt: &Path) -> Result<()> {
    let out = hardened().arg("-C").arg(wt).args(["rev-parse", "--absolute-git-dir"]).output()?;
    ensure!(out.status.success(), "git rev-parse --absolute-git-dir: {}", String::from_utf8_lossy(&out.stderr).trim());
    let mut dir = out.stdout;
    while dir.last() == Some(&b'\n') { dir.pop(); }
    write_pin(wt, Path::new(std::ffi::OsStr::from_bytes(&dir)))
}
