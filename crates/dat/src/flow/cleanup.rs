use super::*;

pub type CleanupTurns = Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>;

/// What every `App` of one `dat serve` shares: it rebuilds `App` on a settings change while
/// the old one's cleanup pass may still be running (an old forget must not land on a reused
/// key's new checkout, spec §5.6).
#[derive(Default, Clone)]
pub struct ServeShared {
    pub cleaning: Arc<std::sync::atomic::AtomicBool>,
    pub cleanup_turns: CleanupTurns,
}

impl ServeShared {
    pub fn give(&self, app: &mut App) {
        app.cleaning = self.cleaning.clone();
        app.cleanup_turns = self.cleanup_turns.clone();
    }
}

/// A key's cleanup turn; its map entry goes with its last holder.
pub(crate) struct CleanupTurn {
    turns: CleanupTurns,
    key: String,
    mutex: Option<Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for CleanupTurn {
    fn drop(&mut self) {
        self.guard.take();
        self.mutex.take();
        if let Ok(mut turns) = self.turns.lock() {
            if turns.get(&self.key).is_some_and(|m| Arc::strong_count(m) == 1) {
                turns.remove(&self.key);
            }
        }
    }
}

/// How long a DONE issue or chat run keeps its worktree (requested changes, a rerun of the
/// key) before the cleanup loop removes it.
pub(super) const KEEP_DONE_SECS: i64 = 7 * 24 * 3600;

/// How long job transcripts (data/jobs/<id>) outlive their run's DONE, so data/ stops growing.
pub(super) const KEEP_JOBS_SECS: i64 = 14 * 24 * 3600;

/// Writable peers' local run branches, on this machine (P8): deleted when the remote has them
/// (head at `pushed_sha`/`remote_tip`) or the MR is merged or closed, after a worktree still on
/// the branch is detached; one with unpushed work (a run DONE by `stop`) is kept and returned
/// as (repo, branch). A worker run's branches live on the worker: nothing here.
pub(super) fn drop_safe_peer_branches(peers: &[peers::Peer]) -> Result<Vec<(String, String)>> {
    let mut kept = vec![];
    for p in peers {
        let Some(st) = &p.state else { continue };
        let (Some(src), Some(branch)) = (&st.source, &st.branch) else { continue };
        let Ok(head) = git::rev_parse(src, &format!("refs/heads/{branch}")) else { continue };
        if st.merged || st.closed || [&st.pushed_sha, &st.remote_tip].into_iter().any(|s| s.as_deref() == Some(head.as_str())) {
            if let Some(wt) = &st.worktree {
                git::detach_from(src, wt, branch)?;
            }
            git::delete_branch(src, branch)?;
        } else {
            kept.push((p.repo.clone(), branch.clone()));
        }
    }
    Ok(kept)
}

impl App {
    /// A PR review that ends with a checkout (or one being made) or pinned refs: what removes
    /// them. Issue runs keep their worktree at DONE (requested changes resume them) until
    /// `queue_stale_cleanups` finds them idle for `KEEP_DONE_SECS`.
    pub(super) fn cleanup_intent(&self, key: &str, ctx: &Ctx) -> Option<db::Cleanup> {
        let r = ctx.review.as_ref()?;
        if ctx.main.worktree.is_none() && ctx.worktree_intent.is_none() && ctx.main.source.is_none() {
            return None;
        }
        Some(self.checkout_cleanup(key, ctx, r.pending.as_ref().map_or(r.gen, |p| p.gen.max(r.gen))))
    }

    /// What removes `ctx`'s checkout (on its machine), its op and, for a review, its refs.
    fn checkout_cleanup(&self, key: &str, ctx: &Ctx, gen: u32) -> db::Cleanup {
        let host = ctx.worktree_intent.clone().unwrap_or_else(|| self.run_host(ctx));
        let root = host.worker().and_then(|w| self.profile.workers.get(w)).map(|w| w.root.clone()).unwrap_or_default();
        // An op is followed on the worker it was recorded on (Plan 1), whatever the host.
        let (op, op_worker) = ctx.remote_op.as_ref().map_or((None, None), |o| (Some(o.op.clone()), o.worker.clone()));
        db::Cleanup { key: key.into(), gen, host: host.name().into(), root, source: ctx.main.source.clone(), op, op_worker }
    }

    /// DONE runs that still hold a checkout and have no cleanup queued get one: a review at
    /// once (one that ended before cleanups existed), an issue or chat run once idle for
    /// `KEEP_DONE_SECS`. A finished cleanup drops `worktree` from the ctx, so each is queued once.
    fn queue_stale_cleanups(&self) -> Result<()> {
        self.db(|c| {
            let tx = write_tx(c)?;
            let rows: Vec<(String, String, i64)> = tx.prepare(
                "SELECT key, ctx, updated_at FROM issues WHERE state = 'DONE'
                   AND (json_extract(ctx, '$.worktree') IS NOT NULL OR json_extract(ctx, '$.worktree_intent') IS NOT NULL)
                   AND key NOT IN (SELECT key FROM cleanup)")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
            for (key, ctx, updated) in rows {
                let Ok(ctx) = serde_json::from_str::<Ctx>(&ctx) else { continue };
                let row = match ctx.review {
                    Some(_) => self.cleanup_intent(&key, &ctx),
                    None if updated <= db::now() - KEEP_DONE_SECS => Some(self.checkout_cleanup(&key, &ctx, 0)),
                    None => None,
                };
                if let Some(row) = row {
                    db::add_cleanup(&tx, &row)?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Drops job dirs (input.json + transcript) older than `KEEP_JOBS_SECS` unless their run
    /// (the `<key>-` prefix) is still going or DONE more recently than that. The app shows a
    /// pruned job's outcome (from events) with an empty transcript.
    fn prune_job_dirs(&self) -> Result<()> {
        let cutoff = db::now() - KEEP_JOBS_SECS;
        let live: Vec<String> = self.db(|c| Ok(c
            .prepare("SELECT key FROM issues WHERE state != 'DONE' OR updated_at > ?1")?
            .query_map([cutoff], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?))?;
        let Ok(dir) = std::fs::read_dir(self.root.join("data/jobs")) else { return Ok(()) };
        let max_age = std::time::Duration::from_secs(KEEP_JOBS_SECS as u64);
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if live.iter().any(|k| name.strip_prefix(k.as_str()).is_some_and(|r| r.starts_with('-'))) {
                continue;
            }
            if e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a > max_age)) {
                if let Err(err) = std::fs::remove_dir_all(e.path()) {
                    eprintln!("cleanup: job dir {name}: {err}");
                }
            }
        }
        Ok(())
    }

    /// Runs the cleanups of `key` (on `host` only, when given): its op cancelled, its checkout
    /// forgotten, its pinned refs dropped, then the row. Under the key's cleanup turn, so the
    /// loop and a new run of the key never interleave. A failure counts toward the row's backoff.
    pub(crate) async fn finish_cleanups(&self, key: &str, host: Option<&Host>) -> Result<()> {
        // A run waits for the key's turn; the loop skips a busy key until its next pass, so a
        // run stuck on a hung worker can't stall every other cleanup.
        let Some(_turn) = self.cleanup_turn(key, host.is_some()).await else {
            eprintln!("cleanup {key}: busy, next pass");
            return Ok(());
        };
        let rows = self.db(|c| db::cleanups_on(c, key, host.map(Host::name)))?;
        for row in rows {
            let on = |name: &str| -> Result<Arc<dyn Executor>> {
                Ok(match Host::parse(name) {
                    Host::Local => self.local_executor(),
                    Host::Worker(w) => self.remote(&w)?,
                })
            };
            let done = async {
                if let Some(op) = &row.op {
                    let exec = on(row.op_worker.as_deref().unwrap_or(&row.host))?;
                    exec.cancel(op).await?;
                    exec.ack(op)?;
                }
                on(&row.host)?.forget(key).await?;
                self.drop_peer_branches(key)?;
                if let Some(src) = &row.source {
                    git::drop_review_refs(src, key, row.gen + 1)?;
                }
                anyhow::Ok(())
            };
            // The loop doesn't wait out an outage; a run does, and gets the worker's own error
            // (`WorkerLost` waits as WAITING_HOST).
            let done = match host {
                None => tokio::time::timeout(std::time::Duration::from_secs(60), done).await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within 60 s"))),
                Some(_) => done.await,
            };
            match done {
                Ok(()) => self.db(|c| {
                    let tx = write_tx(c)?;
                    tx.execute("DELETE FROM cleanup WHERE key = ?1 AND gen = ?2", params![key, row.gen])?;
                    // A finished run no longer has the checkout; a new run of the key has a fresh ctx.
                    tx.execute("UPDATE issues SET ctx = json_remove(ctx, '$.worktree', '$.worktree_intent')
                                WHERE key = ?1 AND state = 'DONE'", [key])?;
                    tx.commit()?;
                    Ok(())
                })?,
                Err(e) => {
                    let err = format!("{e:#}");
                    self.db(|c| {
                        c.execute(
                            "UPDATE cleanup SET tries = tries + 1, error = ?3,
                               next_at = ?4 + 60 * MIN(30, 1 << MIN(tries, 5)) WHERE key = ?1 AND gen = ?2",
                            params![key, row.gen, err, db::now()],
                        )?;
                        Ok(())
                    })?;
                    return Err(e.context(format!("cleaning up {key} (generation {}) on {}", row.gen, row.host)));
                }
            }
        }
        Ok(())
    }

    /// A DONE run's writable peers' run branches (P8), on this machine, once their worktrees are
    /// gone: deleted when the remote has them (head at `pushed_sha`/`remote_tip`) or the MR is
    /// merged or closed; one with unpushed work (a run DONE by `stop`) is kept.
    fn drop_peer_branches(&self, key: &str) -> Result<()> {
        // A key with no run left has nothing to drop; a run that can't be read fails the cleanup.
        let done = self.db(|c| Ok(c.query_row("SELECT state = 'DONE' FROM issues WHERE key = ?1", [key], |r| r.get::<_, bool>(0)).optional()?))?;
        if done != Some(true) { return Ok(()) }
        let (_, _, ctx) = self.load(key)?;
        for (repo, branch) in drop_safe_peer_branches(&ctx.peers)? {
            self.event(key, "peer_branch_kept", json!({"repo": repo, "branch": branch}))?;
        }
        Ok(())
    }

    /// The cleanup turn of `key`: waited for, or `None` at once when it's taken and `!wait`.
    pub(crate) async fn cleanup_turn(&self, key: &str, wait: bool) -> Option<CleanupTurn> {
        let mutex = self.cleanup_turns.lock().unwrap().entry(key.to_string()).or_default().clone();
        let mut turn = CleanupTurn { turns: self.cleanup_turns.clone(), key: key.into(), mutex: Some(mutex), guard: None };
        let m = turn.mutex.clone()?;
        turn.guard = Some(if wait { m.lock_owned().await } else { m.try_lock_owned().ok()? });
        Some(turn)
    }

    /// Every minute from `serve`: due cleanups, each on its own machine; failures wait their
    /// backoff (1, 2, 4 … 30 min).
    pub(crate) async fn run_cleanups(self: Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.cleaning.swap(true, Ordering::SeqCst) { return; }
        let _pass = ClearOnDrop(&self.cleaning);
        if let Err(e) = self.queue_stale_cleanups() {
            eprintln!("cleanup: {e:#}");
        }
        if let Err(e) = self.prune_job_dirs() {
            eprintln!("cleanup: {e:#}");
        }
        let keys: Vec<String> = match self.db(|c| db::due_cleanups(c, db::now())) {
            Ok(rows) => {
                let mut keys: Vec<String> = rows.into_iter().map(|r| r.key).collect();
                keys.sort();
                keys.dedup();
                keys
            }
            Err(e) => return eprintln!("cleanup: {e:#}"),
        };
        for key in keys {
            if let Err(e) = self.finish_cleanups(&key, None).await {
                eprintln!("cleanup: {e:#}");
            }
        }
    }
}
