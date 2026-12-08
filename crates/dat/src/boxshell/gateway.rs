use super::*;

/// A job's socket. `shutdown` closes it; dropping it does the same in the background (best effort).
pub struct Gateway {
    sock: PathBuf,
    ctx: Arc<Ctx>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    accept: Option<tokio::task::JoinHandle<()>>,
}

impl Gateway {
    pub async fn start(sock: &Path, job_id: String, target: Target, spec: ShellSpec) -> Result<Gateway> {
        let run: Runner = Arc::new(|c: ShellCall| Box::pin(async move {
            let mut on_out = c.on_out;
            if c.target.repo.stack.is_some() {
                stack::shell(&c.target, c.repo.as_deref(), c.service.as_deref(), c.workdir.as_deref(), &c.command, c.timeout, &mut *on_out).await
            } else {
                anyhow::ensure!(c.service.is_none() && c.repo.is_none(), "plain repository checks do not accept --service or --repo");
                crate::gates::check(&c.target, &c.command, c.timeout, &mut *on_out).await
            }
        }));
        let stop: Stopper = Arc::new(|t: Target| Box::pin(async move {
            if t.repo.stack.is_some() { stack::stop_box(&t.root, &t.key, &t.sink).await }
            else { crate::gates::stop_checks(&t.root, &t.key).await }
        }));
        Self::start_with(sock, job_id, target, spec, run, stop).await
    }

    pub async fn start_with(sock: &Path, job_id: String, target: Target, spec: ShellSpec, run: Runner, stop: Stopper) -> Result<Gateway> {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        // An earlier gateway on these worktrees (a cancelled job's) may still be closing. Locked
        // in path order: two gateways never wait on each other.
        let job_wt = target.job_wt()?;
        let others = other_checkouts(&target, &job_wt);
        let mut all: Vec<&Path> = std::iter::once(job_wt.as_path()).chain(others.iter().map(|(_, w)| w.as_path())).collect();
        all.sort();
        let mut worktrees = vec![];
        for wt in &all {
            worktrees.push(worktree_lock(wt).lock_owned().await);
        }
        // The baseline must never be taken from a failed job's tampered read-only paths, nor
        // from a tree that a crashed box shell's leftovers may still be writing: that goes for
        // every checkout a box shell guarded.
        let marked: Vec<PathBuf> = all.iter().filter(|wt| [shell_marker(wt), taint_marker(wt)].iter().any(|m| std::fs::symlink_metadata(m).is_ok()))
            .map(|wt| wt.to_path_buf()).collect();
        if !marked.is_empty() {
            {
                let _lock = stack::lock_key(&target.root, &target.key).await?;
                stop(target.clone()).await.context("an earlier box shell on this worktree did not close, and its box can't be stopped: not starting")?;
            }
            for wt in marked {
                tokio::task::spawn_blocking(move || discard_work(&wt)).await?.context(
                    "an earlier box shell could not put this worktree's read-only paths back, and resetting it to HEAD fails: not starting")?;
            }
        }
        let (wt, s, store) = (job_wt.clone(), spec.clone(), guard_store(sock)?);
        let baseline = tokio::task::spawn_blocking(move || guard::take(&wt, &s.readonly, s.whole_ro, &s.writable, &store)).await?
            .context("recording read-only paths")?;
        // After the baseline: its `take` makes the store afresh.
        let store = guard_store(sock)?;
        let others = tokio::task::spawn_blocking(move || others.into_iter().enumerate().map(|(i, (repo, wt))| {
            let snap = guard::take(&wt, &[], true, &[], &store.join(format!("o{i}"))).with_context(|| format!("recording {repo}'s checkout"))?;
            Ok(Other { repo, wt, snap })
        }).collect::<Result<Vec<_>>>()).await??;
        if std::fs::symlink_metadata(sock).is_ok_and(|m| m.file_type().is_socket()) {
            std::fs::remove_file(sock).with_context(|| format!("removing stale {}", sock.display()))?;
        }
        // Each guarded checkout: a crash before the close leaves it to be reset.
        let markers: Vec<PathBuf> = std::iter::once(&job_wt).chain(others.iter().map(|o| &o.wt)).map(|w| shell_marker(w)).collect();
        let unmark = || for m in &markers { let _ = std::fs::remove_file(m); };
        for m in &markers {
            if let Err(e) = std::fs::write(m, b"") {
                unmark();
                return Err(e).with_context(|| m.display().to_string());
            }
        }
        let listener = match UnixListener::bind(sock) {
            Ok(l) => l,
            Err(e) => {
                unmark();
                return Err(e).with_context(|| format!("binding {}", sock.display()));
            }
        };
        std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
        LIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let ctx = Arc::new(Ctx { job_id, job_wt, target, run, stop, baseline, others, turn: Default::default(), secrets: Default::default(), called: Default::default(), put_back: Default::default(), call_secrets: Default::default(), _worktrees: worktrees });
        let (stop, mut stopped) = tokio::sync::oneshot::channel::<()>();
        let c = ctx.clone();
        let accept = tokio::spawn(async move {
            let mut calls = tokio::task::JoinSet::new();
            let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    r = listener.accept() => match r {
                        Ok((conn, _)) => {
                            while calls.try_join_next().is_some() {}
                            match slots.clone().try_acquire_owned() {
                                Ok(slot) => { calls.spawn(serve(conn, c.clone(), slot)); }
                                // Refused without a task: one line into the socket's buffer
                                // (a non-blocking write), then closed.
                                Err(_) => if let Ok(mut s) = conn.into_std() {
                                    let _ = std::io::Write::write(&mut s, Done { error: Some(format!("too many dat-box connections at once \
                                        (at most {MAX_CONNECTIONS}); calls run one at a time")), ..Done::default() }.line().as_bytes());
                                },
                            }
                        }
                        // Out of descriptors, say: the gateway stays, and tries again shortly.
                        Err(e) => {
                            eprintln!("box shell {}: accept: {e}", c.job_id);
                            tokio::select! {
                                _ = &mut stopped => break,
                                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                            }
                        }
                    },
                }
            }
            // Cancels the calls in flight: each drops its run future (stack::shell kills it).
            calls.shutdown().await;
        });
        Ok(Gateway { sock: sock.into(), ctx, stop: Some(stop), accept: Some(accept) })
    }

    /// Closes the socket and cancels calls in flight, stops everything in the box that can
    /// write the worktree (every service, called or not, and what ran in them) and sweeps it,
    /// then restores the read-only paths to the job's start. Call before the job's changes are
    /// used. An error means the read-only paths may not be as they were, or something may
    /// still write them: the job's work must not be used.
    ///
    /// The close runs as a task of its own, which holds the worktree until it is done: dropping
    /// this future (a job cancelled while it closes) doesn't stop it halfway. A failed close
    /// resets the worktree to HEAD (`discard_work`) before the task ends.
    pub async fn shutdown(mut self) -> Result<Closed> {
        let accept = self.stop_accepting();
        let ctx = self.ctx.clone();
        tokio::spawn(async move {
            if let Some(accept) = accept { let _ = accept.await; }
            finish(&ctx).await
        }).await.unwrap_or_else(|e| Err(anyhow::anyhow!("closing the box shell: {e}")))
    }

    pub fn sock(&self) -> &Path {
        &self.sock
    }

    /// `None` once already stopped.
    fn stop_accepting(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let _ = std::fs::remove_file(&self.sock);
        if let Some(s) = self.stop.take() { let _ = s.send(()); }
        self.accept.take()
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let Some(accept) = self.stop_accepting() else { return };
        let ctx = self.ctx.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                // ponytail: lost if the runtime is shutting down; callers should use `shutdown`.
                // The task holds `ctx`, so the worktree stays locked until it is done.
                rt.spawn(async move {
                    let _ = accept.await;
                    if let Err(e) = finish(&ctx).await { eprintln!("box shell {}: {e:#}", ctx.job_id); }
                });
            }
            Err(_) => {
                // A cancelled call may still run until its box lock is free: restore after that.
                // Without a runtime the box isn't stopped: the shell marker stays, so the next
                // box shell on this worktree stops it and resets the worktree first.
                let t = &ctx.target;
                let failed = match stack::lock_key_blocking(&t.root, &t.key) {
                    Ok(_lock) => restore_now(&ctx).2.map(|e| format!("{e:#}")),
                    Err(e) => Some(format!("box lock: {e:#}; read-only paths not restored")),
                };
                if let Some(e) = failed {
                    eprintln!("box shell {}: {}", ctx.job_id, redact(&e, &ctx.secrets.lock().unwrap()));
                    discard_after_drop(&ctx);
                }
            }
        }
    }
}
