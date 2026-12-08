use super::*;

/// Sweeps /work back to the host user, then checks. `Ok(Some(path))` is a file the sweep left
/// behind; `Err` means the check itself could not run (host-safety: unverified is not clean).
/// What a sweep of a running box left behind. Setuid/setgid files are fatal. Files a running
/// service re-created as root right after the sweep are not: teardown verifies the worktree
/// from the host once the box is gone.
pub(super) struct Swept {
    pub(super) setuid: Option<String>,
    pub(super) owner: Option<String>,
}

/// The box paths a sweep covers: the worktree of every checkout, the peers' as `state.json`
/// recorded them. An unreadable `state.json` is an error: its peers would go unswept.
pub(super) fn sweep_roots(root: &Path, key: &str) -> Result<Vec<String>> {
    let peers = read_state(&box_dir(root, key))?.map(|s| s.peers).unwrap_or_default();
    Ok(std::iter::once("/work".to_string()).chain(peers.iter().map(|p| format!("/peers/{}", p.repo))).collect())
}

pub(super) async fn sweep(root: &Path, key: &str) -> Result<Swept> {
    let (uid, gid) = ids()?;
    let roots = sweep_roots(root, key)?;
    let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
    let check = |script: String| async move {
        let (ok, out) = in_box(key, &script, Duration::from_secs(120)).await?;
        anyhow::ensure!(ok, "sweep check could not run in {}: {}", box_name(key), out.trim());
        let left = out.trim();
        anyhow::Ok((!left.is_empty()).then(|| left.to_string()))
    };
    in_box(key, &sweep_script(uid, gid, &roots), Duration::from_secs(300)).await?;
    let mut owner = check(owner_check_script(uid, &roots)).await?;
    if owner.is_some() {
        tokio::time::sleep(Duration::from_secs(2)).await; // a starting service may still be writing
        in_box(key, &sweep_script(uid, gid, &roots), Duration::from_secs(300)).await?;
        owner = check(owner_check_script(uid, &roots)).await?;
    }
    Ok(Swept { setuid: check(setuid_check(&roots)).await?, owner })
}

/// A sweep's outcome for a running box: setuid/setgid left behind (or a sweep that could not
/// run) is fatal and drops `ready`, so the next gate rebuilds the box; files a service
/// re-created as root are a `box_sweep_incomplete` event.
pub(super) fn settle_sweep(root: &Path, key: &str, swept: Result<Swept>, sink: &Sink) -> Result<()> {
    if !matches!(swept, Ok(Swept { setuid: None, .. })) {
        let _ = std::fs::remove_file(box_dir(root, key).join("ready")); // next call rebuilds
    }
    // File names and docker output may hold a mounted value.
    let swept = swept.map_err(|e| anyhow::anyhow!(scrub(root, key, &format!("{e:#}"))))?;
    if let Some(left) = swept.setuid {
        bail!("sweep left setuid/setgid {} in the worktree of {}; refusing to continue", scrub(root, key, &left), box_name(key));
    }
    if let Some(left) = swept.owner {
        sink("box_sweep_incomplete", json!({"path": scrub(root, key, &left)}));
    }
    Ok(())
}

/// Sweeps the worktree of a running box now, before the host runs git on it: a service may
/// have created root-owned files since the last gate. No-op when no box runs for `key`. If
/// the key lock is busy, an `exec` is running and sweeps when it finishes.
pub async fn sweep_now(root: &Path, key: &str, sink: &Sink) -> Result<()> {
    if !box_running(key)? {
        return Ok(());
    }
    let Some(_lock) = try_lock_key(root, key)? else { return Ok(()) };
    sweep_locked(root, key, sink).await
}

/// `sweep_now`, but a busy key lock is waited for (at most `wait`) instead of skipped: for a
/// caller that needs the sweep done before it goes on, as a box shell's close does (Grill
/// round 3, item 5).
pub async fn sweep_waiting(root: &Path, key: &str, sink: &Sink, wait: std::time::Duration) -> Result<()> {
    if !box_running(key)? {
        return Ok(());
    }
    let _lock = tokio::time::timeout(wait, lock_key(root, key)).await
        .with_context(|| format!("box lock {key}: busy for {} s", wait.as_secs()))??;
    sweep_locked(root, key, sink).await
}

/// The sweep, with `key`'s lock held.
async fn sweep_locked(root: &Path, key: &str, sink: &Sink) -> Result<()> {
    let swept = sweep(root, key).await;
    if tolerate_sweep_error(swept.is_ok(), box_running(key).unwrap_or(true)) {
        // The box died (crash, OOM) between the check and the sweep: nothing writes as root
        // any more, so let the caller's git run; teardown verifies the worktree from the host.
        eprintln!("sweep of {} skipped: the box stopped ({})", box_name(key), scrub(root, key, &format!("{:#}", swept.err().unwrap())));
        let _ = std::fs::remove_file(box_dir(root, key).join("ready"));
        return Ok(());
    }
    settle_sweep(root, key, swept, sink)
}

/// A sweep that could not run is not an error once the box is gone. A sweep that ran and
/// found setuid files is always fatal (`settle_sweep`).
pub(super) fn tolerate_sweep_error(sweep_ran: bool, still_running: bool) -> bool {
    !sweep_ran && !still_running
}
