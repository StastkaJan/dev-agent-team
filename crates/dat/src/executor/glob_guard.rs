use super::*;

/// The write limits of a glob role's job without a box shell (Grill round 1, C–F, H): no
/// mount enforces a glob, so the box shell guard's filesystem baseline is taken before the
/// container starts and restored after it ends, before anything commits the worktree. It
/// covers what git can't see (ignored files, nested repositories) and modes. A restore that
/// fails resets the worktree to HEAD (`boxshell::discard_work`, marked until that works); a
/// guard dropped unrestored (a cancelled job) marks the worktree, and its next use resets it
/// (`settle_worktree`), after the container is gone. Cost (Grill round 2, item 8): a test
/// author's baseline copies every tracked file into the store (a reflink where the filesystem
/// has them), as a box shell job's already does; accepted, see glob layouts spec §5.3.
pub(crate) struct GlobGuard {
    snap: Option<crate::boxshell::guard::Snapshot>,
    wt: PathBuf,
    /// Tests: the restore waits for a message before it starts.
    #[cfg(test)]
    pub(super) pause: Option<std::sync::mpsc::Receiver<()>>,
}

impl GlobGuard {
    /// `None` for a role whose paths are all directories.
    pub(crate) fn take(root: &Path, job_id: &str, a: &Agent, wt: &Path) -> Result<Option<GlobGuard>> {
        let ws = &a.workspace;
        if !ws.has_glob() { return Ok(None); }
        ws.check_globs()?;
        stack::check_key(job_id)?;
        let store = root.join("data/jobs").join(format!("{job_id}.guard"));
        std::fs::create_dir_all(root.join("data/jobs"))?;
        let snap = crate::boxshell::guard::take(wt, &ws.readonly, ws.mode == "ro", &ws.writable, &store)?;
        Ok(Some(GlobGuard { snap: Some(snap), wt: wt.into(), #[cfg(test)] pause: None }))
    }

    /// Puts the read-only files back; how many differed. The worktree is marked before anything
    /// and owned (`boxshell::worktree_lock`) by the blocking restore until it ends, so a caller
    /// cancelled meanwhile leaves no writer behind that the next use doesn't wait for
    /// (`settle_worktree` waits for the lock, then resets a worktree still marked) (Grill round
    /// 2, item 3). The marker goes only once the restore, or the reset after a failed one, worked.
    pub(crate) async fn restore(mut self) -> Result<Vec<String>> {
        // A marker that can't be written doesn't skip the restore (Grill round 3, item 4): the
        // restore below still runs, and one that fails still resets the worktree.
        let _ = std::fs::write(crate::boxshell::taint_marker(&self.wt), b"");
        let owned = crate::boxshell::worktree_lock(&self.wt).lock_owned().await;
        let (snap, wt) = (self.snap.take().expect("restored once"), self.wt.clone());
        #[cfg(test)]
        let pause = self.pause.take();
        let done = tokio::task::spawn_blocking(move || {
            let _owned = owned;
            #[cfg(test)]
            if let Some(p) = pause { let _ = p.recv(); }
            let (changed, err) = snap.restore(&wt);
            let Some(e) = err else {
                match std::fs::remove_file(crate::boxshell::taint_marker(&wt)) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(anyhow::Error::new(e).context("unmarking the worktree")),
                    _ => {}
                }
                return Ok(changed);
            };
            Err(match crate::boxshell::discard_work(&wt) {
                Ok(()) => e.context("the worktree was reset to HEAD"),
                Err(r) => e.context(format!("resetting the worktree failed too: {r:#}")),
            })
        }).await;
        done.unwrap_or_else(|e| Err(anyhow::anyhow!("restoring the read-only files: {e}")))
            .map_err(|e| e.context("putting the role's read-only files back"))
    }
}

impl Drop for GlobGuard {
    fn drop(&mut self) {
        if self.snap.is_some() {
            let _ = std::fs::write(crate::boxshell::taint_marker(&self.wt), b"");
        }
    }
}

/// A sweep's and the restore after it's outcome: the restore runs either way, and neither
/// error hides the other (Grill round 3, item 5).
pub(super) fn sweep_then_restore<T>(swept: Result<()>, restored: Result<T>) -> Result<T> {
    match (swept, restored) {
        (Ok(()), r) => r,
        (Err(s), Ok(_)) => Err(s),
        (Err(s), Err(r)) => Err(r.context(format!("{s:#}"))),
    }
}

/// A sweep's and the take after it's outcome (Grill round 4, R4-M1): the take runs either way,
/// and a sweep that failed matters only when the take failed too (it may be why).
pub(super) fn sweep_then_take<T>(swept: Result<()>, taken: Result<T>) -> Result<T> {
    match (swept, taken) {
        (_, Ok(t)) => Ok(t),
        (Ok(()), Err(e)) => Err(e),
        (Err(s), Err(e)) => Err(e.context(format!("the box's sweep before it failed too: {s:#}"))),
    }
}
