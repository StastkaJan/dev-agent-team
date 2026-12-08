use super::*;

/// `close`; when it fails, none of the job's work may stay: the worktree goes back to HEAD
/// (`discard_work`), or stays marked for the next use of it to retry.
/// The other checkouts too: none of them holds work of its own between jobs (each job's is
/// committed in its own worktree).
pub(super) async fn finish(ctx: &Arc<Ctx>) -> Result<Closed> {
    let e = match close(ctx).await {
        Ok(c) => return Ok(c),
        Err(e) => e,
    };
    let c = ctx.clone();
    Err(match tokio::task::spawn_blocking(move || discard_all(&c)).await {
        Ok(Ok(())) => e.context("the worktree was reset to HEAD"),
        Ok(Err(r)) => e.context(format!("resetting the worktree failed too: {r:#}")),
        Err(r) => e.context(format!("resetting the worktree failed too: {r}")),
    })
}

/// `discard_work` on the target's worktree and every other checkout; each one tried, the
/// first failure returned.
fn discard_all(ctx: &Ctx) -> Result<()> {
    let mut first = None;
    for wt in std::iter::once(&ctx.job_wt).chain(ctx.others.iter().map(|o| &o.wt)) {
        if let Err(e) = discard_work(wt) {
            first.get_or_insert(e.context(wt.display().to_string()));
        }
    }
    first.map_or(Ok(()), Err)
}

/// A dropped gateway (a cancelled or stopped job) whose read-only paths couldn't be put back:
/// as after a failed close, the worktrees go back to HEAD, or stay marked for the next start.
pub(super) fn discard_after_drop(ctx: &Ctx) {
    if let Err(e) = discard_all(ctx) {
        eprintln!("box shell {}: {e:#}", ctx.job_id);
    }
}

/// What `shutdown` did.
#[derive(Debug)]
pub struct Closed {
    /// Read-only paths put back, as they are (the `box_shell_closed` event has them redacted),
    /// then other checkouts' paths as `<repo>:<path>`.
    #[allow(dead_code)]
    pub reverted: Vec<String>,
    /// Every read-only path of the target put back during the job (each call's and the
    /// close's), counted once.
    pub put_back: usize,
    /// Those paths as the events show them (redacted); empty when the names are withheld.
    pub put_back_names: Vec<String>,
}

/// The guard's file copies: next to the socket's private directory, not in it (that one is
/// mounted into the agent's container).
pub(super) fn guard_store(sock: &Path) -> Result<PathBuf> {
    let dir = sock.parent().context("the socket's directory")?;
    let mut name = dir.file_name().context("the socket's directory")?.to_os_string();
    name.push(".guard");
    Ok(dir.with_file_name(name))
}

/// `restore_now`, off the async runtime: it reads and writes files.
pub(super) async fn restore(ctx: &Arc<Ctx>) -> (Vec<String>, Vec<String>, Option<anyhow::Error>) {
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || restore_now(&c)).await
        .unwrap_or_else(|e| (vec![], vec![], Some(anyhow::anyhow!("restoring: {e}"))))
}

/// The target's read-only paths (`baseline`), then every other checkout whole. Returns the
/// target's paths put back, the others' as `<repo>:<path>`, and the errors.
pub(super) fn restore_now(ctx: &Ctx) -> (Vec<String>, Vec<String>, Option<anyhow::Error>) {
    let (own, err) = ctx.baseline.restore(&ctx.job_wt);
    let mut errs: Vec<String> = err.into_iter().map(|e| format!("{e:#}")).collect();
    let mut others = vec![];
    for o in &ctx.others {
        let (paths, err) = o.snap.restore(&o.wt);
        others.extend(paths.into_iter().map(|p| format!("{}:{p}", o.repo)));
        if let Some(e) = err { errs.push(format!("{}: {e:#}", o.repo)); }
    }
    (own, others, (!errs.is_empty()).then(|| anyhow::anyhow!("{}", errs.join("; "))))
}

/// `stack::box_secrets` for `t`, off the async runtime: it runs git.
pub(super) async fn secrets_off_runtime(t: &Target) -> Result<Vec<String>> {
    if t.repo.stack.is_none() { return Ok(vec![]); }
    let t = t.clone();
    tokio::task::spawn_blocking(move || stack::box_secrets(&t)).await?
}

/// Paths as the agent and the events see them: a file name may hold a mounted value.
pub(super) fn shown_paths(paths: &[String], secrets: &[String]) -> Vec<String> {
    paths.iter().map(|p| redact(p, secrets)).collect()
}

/// Every call's secrets and the close's, for the job's names: once each, longest first, as
/// `redact` needs (one may be a prefix of another; Round 7, M-2).
pub(super) fn every_secret(calls: &std::collections::BTreeSet<String>, close: &[String]) -> Vec<String> {
    let mut all: Vec<String> = calls.iter().chain(close).cloned().collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.len()));
    all
}

async fn close(ctx: &Arc<Ctx>) -> Result<Closed> {
    let _turn = ctx.turn.lock().await;
    let t = &ctx.target;
    // What the box mounted, or what the last call redacted with.
    let secrets = match secrets_off_runtime(t).await {
        Ok(s) => Some(s),
        Err(_) => Some(ctx.secrets.lock().unwrap().clone()).filter(|s| !s.is_empty()),
    };
    let lock = stack::lock_key(&t.root, &t.key).await;
    let mut errs = vec![];
    // Without the lock a cancelled call may still be running: the restore can't be trusted.
    let stopped = match (&lock, ctx.called.load(std::sync::atomic::Ordering::SeqCst)) {
        // No call ever reached the box: nothing of this job runs there.
        (Ok(_), false) => None,
        // Nothing that can write the worktree may run past this point, so stop it all: every
        // service (also one only reached through another), what ran in them, and what they
        // started. Then the sweep: a root-owned directory would keep the restore from working.
        (Ok(_), true) => Some((ctx.stop)(t.clone()).await),
        (Err(e), _) => Some(Err(anyhow::anyhow!("box lock: {e:#}"))),
    };
    if let Some(Err(e)) = &stopped { errs.push(format!("stopping the box: {e:#}")); }
    let (own, others, err) = restore(ctx).await;
    let reverted = [own.clone(), others].concat();
    drop(lock);
    if let Some(e) = err { errs.push(format!("restoring read-only paths: {e:#}")); }
    let shown = match &secrets {
        Some(s) => shown_paths(&reverted, s),
        None if reverted.is_empty() => vec![],
        None => vec![format!("{} paths (names withheld: the mounted files could not be read)", reverted.len())],
    };
    // The whole job's, for the role's next job (glob layouts spec §5.2): named as the events
    // name them, or not at all. Its layout's paths only: another checkout's are not the role's.
    let all: Vec<String> = { let mut a = ctx.put_back.lock().unwrap(); a.extend(own.iter().cloned()); a.iter().cloned().collect() };
    let put_back_names = secrets.as_ref().map(|s| shown_paths(&all, &every_secret(&ctx.call_secrets.lock().unwrap(), s))).unwrap_or_default();
    (t.sink)("box_shell_closed", json!({"job_id": ctx.job_id, "reverted": shown,
        "stopped": stopped.as_ref().map(Result::is_ok)}));
    let errs = match (&secrets, errs.is_empty()) {
        (_, true) => String::new(),
        (Some(s), false) => redact(&errs.join("; "), s),
        (None, false) => "details withheld: the mounted files could not be read".into(),
    };
    anyhow::ensure!(errs.is_empty(), "closing the box shell: {errs}");
    // Closed cleanly: nothing of this shell runs any more.
    for wt in std::iter::once(&ctx.job_wt).chain(ctx.others.iter().map(|o| &o.wt)) {
        let _ = std::fs::remove_file(shell_marker(wt));
    }
    Ok(Closed { reverted, put_back: all.len(), put_back_names })
}
