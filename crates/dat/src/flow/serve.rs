use super::*;

/// How long after a worker's last run finished the reaper still asks it to clean up.
const REAP_ASK_SECS: i64 = 86_400;

/// From (key, state, worker, updated_at) of every run: the box keys this machine's reaper keeps,
/// and the workers to ask, each with the keys whose boxes stay there. Worker runs are never
/// reaped here: on a Docker the laptop shares with a worker (loopback) their boxes look local.
pub(crate) fn box_keep(rows: &[(String, String, Option<String>, i64)], now: i64) -> (HashSet<String>, BTreeMap<String, Vec<String>>) {
    let mut local = HashSet::new();
    let mut workers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, state, worker, updated) in rows {
        let live = parse_state(state).is_ok_and(needs_box);
        match worker {
            Some(w) => {
                local.insert(key.clone());
                if state != "DONE" || now - updated < REAP_ASK_SECS {
                    let keep = workers.entry(w.clone()).or_default();
                    if live {
                        keep.push(key.clone());
                    }
                }
            }
            None if live => {
                local.insert(key.clone());
            }
            None => {}
        }
    }
    (local, workers)
}

/// The boxes a starting `dat serve` sweeps: this root's (or unlabelled) running managed boxes,
/// minus worker runs' (a loopback worker on this Docker sweeps its own).
pub(super) fn startup_sweep_keys(root: &Path, boxes: Vec<crate::stack::BoxInfo>, remote: &HashSet<String>) -> Vec<String> {
    boxes.into_iter()
        .filter(|b| b.managed && b.running && !remote.contains(&b.key))
        .filter(|b| crate::runner::root_match_columns(root, &b.root) != crate::runner::RootMatch::Theirs)
        .map(|b| b.key)
        .collect()
}

/// `docker ps` lines `<id>\t<root id>\t<root path>` of `dat.job` containers: those a restarted
/// `root` removes. Another root's stay; unlabelled ones go (they predate the labels).
pub(super) fn jobs_to_recover(root: &std::path::Path, ps: &str) -> Vec<String> {
    ps.lines()
        .filter_map(|l| {
            let (id, cols) = l.split_once('\t').unwrap_or((l, ""));
            let ours = crate::runner::root_match_columns(root, cols) != crate::runner::RootMatch::Theirs;
            (ours && !id.trim().is_empty()).then(|| id.trim().to_string())
        })
        .collect()
}

/// Tests: runs once in the next `step_cancellable` on the root it names, after the run's op
/// cancel is durable and before DONE is saved; an error there stands for a crash at that point.

impl App {
    pub async fn poll(&self) -> Result<()> {
        let keyword = &self.profile.tracker.trigger_keyword;
        for issue in self.tracker.search(&self.profile.tracker.jql).await? {
            if !issue.triggered(keyword) {
                continue;
            }
            let hash = issue.content_hash();
            let known: Option<String> = self.db(|c| {
                Ok(c.query_row("SELECT content_hash FROM issues WHERE key = ?1", [&issue.key], |r| r.get(0)).optional()?)
            })?;
            match known {
                None => {
                    self.start_default_run(|c| {
                        enqueue(c, &issue, "trigger comment")?;
                        Ok(issue.key.clone())
                    })?;
                }
                Some(h) if h != hash => {
                    // Claimed like a step, so none starts from the old text meanwhile.
                    if !self.active.lock().unwrap().insert(issue.key.clone()) {
                        continue; // picked up next poll, after the running step saved
                    }
                    let updated = self.update_issue(&issue, &hash);
                    self.active.lock().unwrap().remove(&issue.key);
                    updated?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The ticket's new text, for a run no step is working on.
    fn update_issue(&self, issue: &Issue, hash: &str) -> Result<()> {
        let (state, prev, mut ctx) = self.load(&issue.key)?;
        ctx.issue = Some(issue.clone());
        let next = if state == IssueState::NeedsInfo { IssueState::Triage } else { state };
        self.save(&issue.key, state, next, prev, &ctx)?;
        self.db(|c| {
            c.execute("UPDATE issues SET content_hash=?2 WHERE key=?1", params![issue.key, hash])?;
            db::event(c, Some(&issue.key), None, "issue_updated", &json!({}))
        })
    }

    /// Asks the tracker and the Git hosts for new work beside the main loop, one pass at a time:
    /// one that waits out a hung service doesn't hold up steps.
    pub(super) fn poll_beside(self: &Arc<Self>, polling: &mut Option<tokio::task::JoinHandle<()>>) {
        if polling.as_ref().is_some_and(|p| !p.is_finished()) { return; }
        let app = self.clone();
        *polling = Some(tokio::spawn(async move {
            if let Err(e) = if app.profile.features().coding { app.poll().await } else { Ok(()) } {
                eprintln!("poll failed: {e:#}");
            }
            if let Err(e) = if app.profile.features().reviews { app.poll_reviews().await } else { Ok(()) } {
                eprintln!("review poll failed: {e:#}");
            }
        }));
    }

    /// Boxes that outlived a serve restart may have left root-owned files that would make
    /// `recover`'s reset/clean fail. Best effort: a failure is logged, startup goes on.
    /// Worker runs' boxes are the worker's (a loopback worker shares this Docker).
    async fn sweep_surviving_boxes(&self) {
        let boxes = match crate::stack::list() {
            Ok(b) => b,
            Err(e) => return eprintln!("startup sweep: {e:#}"),
        };
        let remote: Result<HashSet<String>> = self.db(|c| {
            let mut s = c.prepare("SELECT key FROM issues WHERE json_extract(ctx, '$.worker') IS NOT NULL")?;
            let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        });
        // Without knowing which runs are a worker's, none is swept.
        let remote = match remote {
            Ok(r) => r,
            Err(e) => return eprintln!("startup sweep: {e:#}"),
        };
        // Gates the dead dat ran in its boxes still run in there; its runs redo them. Once per
        // process: `serve` runs again on every settings reload, while this process's gates run.
        static KILLED_LEFTOVERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let first = !KILLED_LEFTOVERS.swap(true, std::sync::atomic::Ordering::SeqCst);
        let local: Vec<String> = if !first { vec![] } else { boxes.iter()
            .filter(|b| b.running && !remote.contains(&b.key))
            .filter(|b| crate::runner::root_match_columns(&self.root, &b.root) != crate::runner::RootMatch::Theirs)
            .map(|b| b.key.clone()).collect() };
        let root = self.root.clone();
        let _ = tokio::task::spawn_blocking(move || for key in local {
            crate::stack::stop_leftover_gates_with("docker", &root, &key, std::time::Duration::from_secs(60));
        }).await;
        for key in startup_sweep_keys(&self.root, boxes, &remote) {
            if let Err(e) = crate::stack::sweep_now(&self.root, &key, &self.box_sink(&key)).await {
                eprintln!("startup sweep of {key}: {e:#}");
            }
        }
    }

    /// Unpauses this root's boxes a crashed dat or a late `docker pause` left frozen
    /// (`runner::thaw_stranded`); a frozen box would otherwise be reused as if it ran.
    async fn thaw_stranded_boxes(&self) {
        let root = self.root.clone();
        match tokio::task::spawn_blocking(move || crate::runner::thaw_stranded(&root, true)).await {
            Ok(thawed) => for b in thawed { eprintln!("thawed {b}: it was left frozen"); },
            Err(e) => eprintln!("thaw of frozen boxes: {e}"),
        }
    }

    /// A box shell that never closed (dat died under its job) may have left writers in its
    /// box: stopped before `recover` resets the worktree, so they can't write it again.
    /// Best effort: a failure is logged, and the run's next box shell stops the box first.
    async fn stop_crashed_shells(&self) {
        let rows: Result<Vec<(String, String)>> = self.db(|c| {
            let mut s = c.prepare("SELECT key, ctx FROM issues WHERE state != 'DONE'")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => return eprintln!("stopping crashed box shells: {e:#}"),
        };
        for (key, ctx) in rows {
            let Ok(ctx) = serde_json::from_str::<Ctx>(&ctx) else { continue };
            // A worker's: its daemon does this when it restarts.
            if ctx.worker.is_some() { continue }
            for wt in writable_worktrees(&ctx) {
                if let Err(e) = crate::boxshell::stop_after_crash(&self.root, &key, &wt).await {
                    eprintln!("stopping the box a crashed box shell of {key} left: {e:#}");
                }
            }
        }
    }

    /// After a crash/kill: jobs that were running are gone, their partial work
    /// too (HEAD is always the last finished job, §8.3). States re-run.
    fn recover(&self) -> Result<()> {
        // Their box shells' socket dirs and guard stores too.
        crate::boxshell::reap_leftovers(&self.root);
        // Only this root's: a loopback worker on the same Docker runs its own. Unlabelled ones
        // predate the labels, when there was one root.
        let format = format!("{{{{.ID}}}}\t{}", crate::runner::PS_ROOT_COLUMNS);
        let out = std::process::Command::new("docker").args(["ps", "-a", "--filter", "label=dat.job", "--format", &format]).output()?;
        for id in jobs_to_recover(&self.root, &String::from_utf8_lossy(&out.stdout)) {
            let _ = std::process::Command::new("docker").args(["rm", "-f", &id]).output();
        }
        crate::mcp::sweep_expired_grants(&self.root, db::now() as u64)?;
        self.reset_checkouts()
    }

    /// Every run's own checkouts back to their last commit. One that can't be is its run's
    /// problem: that run escalates and the others go on. A waiting run had no work cut off: it
    /// keeps its card, and escalates when its next step needs the checkout.
    pub(super) fn reset_checkouts(&self) -> Result<()> {
        let keys: Vec<String> = self.db(|c| {
            let mut s = c.prepare("SELECT key FROM issues WHERE state != 'DONE'")?;
            let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for key in keys {
            let (state, prev, mut ctx) = match self.load(&key) {
                Ok(run) => run,
                Err(e) => { eprintln!("{key}: {e:#}"); continue }
            };
            let features = self.profile.features();
            if (ctx.review.is_some() && !features.reviews) || (ctx.review.is_none() && !features.coding) {
                continue;
            }
            if ctx.worker.is_some() {
                continue; // the worker's worktree: settled on the run's first step (`settle_remote`)
            }
            for wt in writable_worktrees(&ctx).into_iter().filter(|w| w.exists()) {
                let Err(e) = git::head(&wt).and_then(|head| git::reset_to(&wt, &head)) else { continue };
                let reason = format!("the checkout {} is damaged: {e:#}. Repair it and answer `retry`, or `stop` the run", wt.display());
                eprintln!("{key}: {reason}");
                if state.suspension_kind().is_none() {
                    let resume = crate::workflow::resume_state(state, prev, ctx.track());
                    self.save_escalation(&key, state, Some(resume), &mut ctx, &reason)?;
                }
                break;
            }
        }
        Ok(())
    }

    /// Removes boxes whose run is DONE, gone, or in a state without gates; each worker reaps
    /// its own runs' boxes (and only this laptop's) on request.
    async fn reap_boxes(self: Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.reaping.swap(true, Ordering::SeqCst) { return; }
        // Cleared on drop, so a panic in a pass can't switch the reaper off for good.
        let _pass = ClearOnDrop(&self.reaping);
        self.thaw_stranded_boxes().await;
        let rows: Result<Vec<(String, String, Option<String>, i64)>> = self.db(|c| {
            let mut s = c.prepare("SELECT key, state, json_extract(ctx, '$.worker'), updated_at FROM issues")?;
            let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => return eprintln!("box reaper: {e:#}"),
        };
        let (keep, workers) = box_keep(&rows, db::now());
        match crate::stack::reap(&self.root, |k| keep.contains(k), false).await {
            Ok((removed, failed)) => {
                for key in removed { let _ = self.event(&key, "box_down", json!({})); }
                // Retried with backoff (1, 2, 4 … 30 min); the event only when the error changes.
                for (key, err, changed) in failed {
                    eprintln!("box reaper: {key}: {err}");
                    if changed { let _ = self.event(&key, "box_teardown_failed", json!({"error": err})); }
                }
            }
            Err(e) => eprintln!("box reaper: {e:#}"),
        }
        for (name, keep) in workers {
            let reaped = match self.remote(&name) {
                Ok(r) => match tokio::time::timeout(std::time::Duration::from_secs(60), r.reap(keep)).await {
                    Ok(r) => r,
                    Err(_) => Err(anyhow::anyhow!("no answer within 60 s")),
                },
                Err(e) => Err(e),
            };
            match reaped {
                Ok(r) => {
                    for key in r.removed { let _ = self.event(&key, "box_down", json!({"worker": name})); }
                    for (key, err, changed) in r.failed {
                        eprintln!("box reaper on {name}: {key}: {err}");
                        if changed { let _ = self.event(&key, "box_teardown_failed", json!({"error": err, "worker": name})); }
                    }
                }
                Err(e) => eprintln!("box reaper on {name}: {e:#}"),
            }
        }
    }

    pub async fn serve(self: Arc<Self>) -> Result<()> {
        // Before the sweep, which only sees running (not paused) boxes.
        self.thaw_stranded_boxes().await;
        if self.profile.features().coding || self.profile.features().reviews {
            self.sweep_surviving_boxes().await;
            self.stop_crashed_shells().await;
            self.recover()?;
        }
        tokio::spawn(self.clone().reap_boxes());
        let revision = crate::settings::revision(&self.root)?;
        let mut next_poll = 0;
        let mut next_reap = db::now() + 60;
        let mut next_cleanup = 0;
        let mut next_mcp_check = 0;
        // One effect pass at a time; a pass that waits out a hung tracker doesn't hold up steps.
        let mut effects: Option<tokio::task::JoinHandle<()>> = None;
        let mut polling: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            if crate::settings::revision(&self.root)? != revision {
                if self.active.lock().unwrap().is_empty() {
                    eprintln!("settings changed; reloading profile and credentials");
                    // A poll under the old settings starts nothing once the new ones run.
                    if let Some(p) = polling {
                        p.abort();
                        let _ = p.await;
                    }
                    return Ok(());
                }
                // Stop scheduling; let current steps persist their results first.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
            if db::now() >= next_poll {
                self.poll_beside(&mut polling);
                if let Err(e) = self.guardrail_answers() {
                    eprintln!("guardrail proposals: {e:#}");
                }
                if let Err(e) = self.fact_answers() {
                    eprintln!("fact proposals: {e:#}");
                }
                if let Err(e) = self.cleanup_answers() {
                    eprintln!("cleanup proposals: {e:#}");
                }
                if let Err(e) = self.effect_answers() {
                    eprintln!("failed effects: {e:#}");
                }
                next_poll = db::now() + POLL_SECS;
            }
            if db::now() >= next_reap {
                next_reap = db::now() + 60;
                tokio::spawn(self.clone().reap_boxes());
            }
            if db::now() >= next_cleanup {
                next_cleanup = db::now() + 60;
                tokio::spawn(self.clone().run_cleanups());
            }
            if effects.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
                let app = self.clone();
                effects = Some(tokio::spawn(async move {
                    if let Err(e) = app.run_effects().await { eprintln!("effects: {e:#}"); }
                }));
            }
            if db::now() >= next_mcp_check {
                next_mcp_check = db::now() + 60;
                if let Err(e) = self.mcp_recheck().await {
                    eprintln!("mcp health check failed: {e:#}");
                }
                if let Err(e) = self.login_recheck() {
                    eprintln!("login check failed: {e:#}");
                }
            }
            let keys: Vec<String> = self.db(|c| {
                let mut s = c.prepare("SELECT key FROM issues WHERE state != 'DONE' ORDER BY created_at")?;
                let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
                Ok(rows)
            })?;
            for key in keys {
                if !self.active.lock().unwrap().insert(key.clone()) {
                    continue;
                }
                let app = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = app.step_cancellable(&key).await {
                        eprintln!("{key}: {e:#}");
                    }
                    app.active.lock().unwrap().remove(&key);
                });
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    }
}
