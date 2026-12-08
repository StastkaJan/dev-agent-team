use super::*;

/// One lock per worktree in this process: a gateway holds it from its start until it is gone,
/// its close (or a dropped one's background close) done. Another gateway on the worktree, and
/// the executor's git and gate work there, wait for it (`wait_closed`).
pub(crate) fn worktree_lock(wt: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        std::sync::LazyLock::new(Default::default);
    LOCKS.lock().unwrap().entry(wt.to_path_buf()).or_default().clone()
}

/// Waits until no box shell gateway of this process is open on `wt` or closing it: a
/// cancelled job's gateway restores the read-only paths in the background after its job is
/// gone, and nothing may use the worktree before that is done.
pub async fn wait_closed(wt: &Path) {
    drop(worktree_lock(wt).lock_owned().await);
}

/// Next to worktree `wt`: there while a box shell on it is open, and after one that never
/// closed (dat died): its box may still run what the agent started there.
pub fn shell_marker(wt: &Path) -> PathBuf {
    let mut name = wt.file_name().unwrap_or_default().to_os_string();
    name.push(".box-shell");
    wt.with_file_name(name)
}

/// Run `key`'s worktree `wt` before git, gate or agent work on it: once no gateway of this
/// process is open or closing on it (`wait_closed`), a worktree a box shell never closed
/// cleanly (dat died, its stop or reset failed; its markers say so) has its box stopped and is
/// reset to HEAD. An error while that fails: the worktree must not be used.
pub async fn settle_worktree(root: &Path, key: &str, wt: &Path) -> Result<()> {
    let marked = |wt: &Path| [shell_marker(wt), taint_marker(wt)].iter().any(|m| std::fs::symlink_metadata(m).is_ok());
    if !marked(wt) {
        return Ok(wait_closed(wt).await);
    }
    let _worktree = worktree_lock(wt).lock_owned().await;
    if !marked(wt) { return Ok(()); }
    anyhow::ensure!(stack::valid_key(key), "worktree {} has a box shell that never closed and no box key to stop it with", wt.display());
    {
        let _lock = stack::lock_key(root, key).await?;
        crate::gates::stop_checks(root, key).await?;
        let quiet: Sink = Arc::new(|_: &str, _: Value| {});
        stack::stop_box(root, key, &quiet).await
            .context("a box shell on this worktree never closed, and its box can't be stopped: not using the worktree")?;
    }
    let w = wt.to_path_buf();
    tokio::task::spawn_blocking(move || discard_work(&w)).await?
        .context("a box shell on this worktree never closed, and resetting it to HEAD fails: not using the worktree")?;
    let _ = std::fs::remove_file(shell_marker(wt));
    Ok(())
}

/// After a restart of dat (or the worker daemon): a box shell on run `key`'s worktree `wt` that
/// never closed may have left writers in the box. They are stopped (`stack::stop_box`) before
/// anything uses the worktree again; the marker stays, so the next box shell on it also
/// resets the worktree to HEAD before it takes its baseline.
pub async fn stop_after_crash(root: &Path, key: &str, wt: &Path) -> Result<()> {
    if std::fs::symlink_metadata(shell_marker(wt)).is_err() || !stack::valid_key(key) { return Ok(()); }
    let _lock = stack::lock_key(root, key).await?;
    crate::gates::stop_checks(root, key).await?;
    let quiet: Sink = Arc::new(|_: &str, _: Value| {});
    stack::stop_box(root, key, &quiet).await
}

/// The socket dirs (`data/jobs/<id>.box`, `data/b/<random>`) and guard stores (`….guard`) of
/// box shells a dead dat left behind. Only while no gateway of this process is open.
pub fn reap_leftovers(root: &Path) {
    if LIVE.load(std::sync::atomic::Ordering::SeqCst) == 0 { reap_leftovers_in(root); }
}

pub(super) fn reap_leftovers_in(root: &Path) {
    let entries = |d: &str| std::fs::read_dir(root.join(d)).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let ours = |p: &Path| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".box") || n.ends_with(".box.guard"));
    for p in entries("data/jobs").into_iter().filter(|p| ours(p)).chain(entries("data/b")) {
        let gone = match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p),
            Ok(_) => std::fs::remove_file(&p),
            Err(_) => continue,
        };
        if let Err(e) = gone { eprintln!("removing the leftover box shell dir {}: {e}", p.display()); }
    }
}

/// Next to worktree `wt`: there while its read-only paths may still hold a failed job's
/// changes (a box shell could not put them back, and the reset after that hasn't worked).
pub fn taint_marker(wt: &Path) -> PathBuf {
    let mut name = wt.file_name().unwrap_or_default().to_os_string();
    name.push(".box-tainted");
    wt.with_file_name(name)
}

/// Drops every uncommitted change in `wt` (`git reset --hard HEAD`, `git clean -fd`), after a
/// box shell could not put the read-only paths back. Until that worked `taint_marker` stays,
/// and the next box shell on `wt` tries again first and refuses to start if it still fails.
/// Rule files git would block on go first: git reads them for `clean`.
///
/// A marker that can't be written doesn't stop the reset, and a failed reset's error says
/// whether the next use retries it (Grill round 4, R4-M2).
pub fn discard_work(wt: &Path) -> Result<()> {
    let marker = taint_marker(wt);
    let marking = std::fs::write(&marker, b"").with_context(|| marker.display().to_string());
    let reset = guard::remove_special_rule_files(wt, &[], true, &Default::default()).context("removing special rule files")
        .and_then(|_| crate::git::reset_to(wt, "HEAD").context("resetting the worktree to HEAD"));
    match reset {
        Ok(()) => match std::fs::remove_file(&marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(anyhow::Error::new(e).context(marker.display().to_string())),
            _ => Ok(()),
        },
        Err(e) if std::fs::symlink_metadata(&marker).is_ok() => Err(e.context("the worktree stays marked: its next use retries the reset")),
        Err(e) => {
            let why = marking.err().unwrap_or_else(|| anyhow::anyhow!("the marker is gone"));
            // A box shell's own marker (dat died, or this is its close) makes the next use
            // reset too (`settle_worktree`), so only without it is there no retry.
            Err(e.context(if std::fs::symlink_metadata(shell_marker(wt)).is_ok() {
                format!("the worktree could not be marked ({why:#}), but its box shell marker stays: its next use retries the reset")
            } else {
                format!("the worktree could not be marked ({why:#}): its next use does not retry the reset")
            }))
        }
    }
}
