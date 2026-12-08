use super::*;

impl Updater {
    /// The attempt's steps from its current one; through the drain and the apply's launch to the watch, or ends in fail/manual/abandon.
    pub(super) async fn drive(self: Arc<Self>, id: String, generation: u64, cancel: Arc<Cancel>, mut upgrades: mpsc::UnboundedReceiver<()>) {
        self.steps(&id, &cancel, &mut upgrades).await;
        let mut slot = self.running.driver.lock().unwrap();
        if slot.as_ref().is_some_and(|d| d.generation == generation) {
            *slot = None;
        }
    }

    /// Runs the steps until the attempt leaves the driver's hands. A local error (state.lock held too long, an
    /// unreadable state.json, a docker query) never ends the driver: it is noted in `last_error` when possible and
    /// the step is retried after a backoff; each step's own check of the 6 h bound still fails the attempt.
    async fn steps(self: &Arc<Self>, id: &str, cancel: &Cancel, upgrades: &mut mpsc::UnboundedReceiver<()>) {
        let mut delay = self.tuning.retry_first;
        loop {
            match self.step(id, cancel, upgrades).await {
                Ok(true) => delay = self.tuning.retry_first,
                Ok(false) => return,
                Err(_) if cancel.stopped() => return,
                Err(e) => {
                    #[cfg(test)]
                    self.running.errors.fetch_add(1, Ordering::SeqCst);
                    eprintln!("update: attempt {id}: {e:#}; retrying");
                    let _ = self.note_error(id, format!("{e:#}")).await;
                    self.back_off(&mut delay).await;
                }
            }
        }
    }

    /// One step from where the attempt is; `true` when it moved on.
    async fn step(self: &Arc<Self>, id: &str, cancel: &Cancel, upgrades: &mut mpsc::UnboundedReceiver<()>) -> anyhow::Result<bool> {
        let Some(a) = state::read(&self.layout)?.attempt.filter(|a| a.id == id) else { return Ok(false) };
        #[cfg(test)]
        if self.running.stop_before == Some(a.step) {
            return Ok(false);
        }
        match a.step {
            Step::Fetching => self.fetch_step(id, cancel).await,
            Step::Building => self.build_step(id, cancel).await,
            Step::Draining => self.drain_step(id, upgrades).await,
            Step::Applying | Step::RollingBack => self.watch(id).await,
            Step::Unknown => Ok(false),
        }
    }

    /// `f` on a blocking thread (a real `systemctl`, `systemd-run` or `journalctl`).
    pub(super) async fn blocking<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&Updater) -> T + Send + 'static) -> anyhow::Result<T> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || f(&me)).await.context("a blocking update call failed")
    }

    /// Decision 12's ending, decided on what runs: `Failed` only when the link is `from` and the daemon answers
    /// `from` (after `live_from(from)` and `swap_current(from)`, which undo a killed apply's retag); else `Repair`
    /// at the release the link points at, stopping nothing.
    pub(crate) async fn give_up(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<()> {
        let from = Release::parse(&a.from)?;
        let journal = self.blocking(|me| me.systemd.journal_tail(UPDATE_UNIT, 20)).await?;
        let why = format!("the apply unit kept ending: {}", journal.trim());
        let runs_from = self.layout.current().as_ref() == Some(&from)
            && matches!(probe_daemon(&self.root).await, DaemonSeen::Speaks(_, Some(r)) if r == from.as_str());
        let (id, to) = (a.id.clone(), a.to.clone());
        self.locked(move |me, s| {
            if !s.attempt.as_ref().is_some_and(|o| o.id == id && matches!(o.step, Step::Applying | Step::RollingBack)) {
                return Ok(());
            }
            let repair = |why: String| Ending::Repair { why, at: me.layout.current().or_else(|| Release::parse(&to).ok()).unwrap_or_else(|| from.clone()) };
            let how = if runs_from {
                match stage::live_from(&*me.docker, &from).and_then(|()| me.layout.swap_current(&from)) {
                    Ok(()) => Ending::Failed(why),
                    Err(e) => repair(format!("{why}; {from} couldn't be restored: {e:#}")),
                }
            } else {
                repair(why)
            };
            eprintln!("update: attempt {id}: giving up on the apply unit: {how:?}");
            if let Some(a) = s.attempt.as_ref() {
                stage::drop_tags(&*me.docker, &a.staged);
            }
            let Some(ended) = attempt::end_applying(s, &id, how) else { return Ok(()) };
            state::write(&me.layout, s)?;
            me.clean_up(&ended, s);
            Ok(())
        })
        .await
    }

    /// Attempt `id` while it is open in `fetching`, `building` or `draining`.
    pub(super) fn open(&self, id: &str) -> anyhow::Result<Option<Attempt>> {
        let s = state::read(&self.layout)?;
        Ok(s.attempt.filter(|a| a.id == id && matches!(a.step, Step::Fetching | Step::Building | Step::Draining)))
    }

    /// `f` on the state under `state.lock`, on a blocking thread.
    pub(super) async fn locked<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&Updater, &mut State) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let _held = state::lock(&me.layout, me.running.lock_wait())?;
            let mut s = state::read(&me.layout)?;
            f(&me, &mut s)
        })
        .await
        .context("an update step's state change failed")?
    }

    /// For tests (the driver ends its own attempt with `end`): stops attempt `id`'s driver (cancel flag, abort, drain
    /// slot) and ends it with `how`; `false` when it wasn't open any more.
    #[cfg(test)]
    pub(crate) async fn finish(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        self.stop_driver(id);
        self.end(id, how).await
    }

    /// The driver's own ending (it must not abort itself; others call `finish`). Ends attempt `id` (when it is still open) and cleans up after it; `false` when it wasn't open any more.
    pub(super) async fn end(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        let id = id.to_string();
        self.locked(move |me, s| me.end_locked(s, &id, &how)).await
    }

    /// `end`'s change, under state.lock.
    fn end_locked(&self, s: &mut State, id: &str, how: &End) -> anyhow::Result<bool> {
        if let Some(a) = s.attempt.as_ref().filter(|a| a.id == id) {
            if *how == End::AutoOff && (a.by != By::Controller || self.settings().auto) {
                return Ok(false);
            }
        }
        let staged = s.attempt.as_ref().filter(|a| a.id == id).map(|a| a.staged.clone());
        let ended = match how {
            End::Fail(why) => attempt::fail(s, id, why),
            End::Manual(why) => attempt::manual(s, id, why),
            End::AutoOff => attempt::abandon(s, id),
        };
        let Some(a) = ended else { return Ok(false) };
        // Before the write: a crash after it leaves no tag that nothing knows of.
        stage::drop_tags(&*self.docker, &staged.unwrap_or_default());
        state::write(&self.layout, s)?;
        self.lift(id);
        self.clean_up(&a, s);
        eprintln!("update: attempt {id} to {} ended: {how:?}", a.to);
        Ok(true)
    }

    /// R2d's hello with `update.auto` off (spec §9.4): ends controller attempt `id` without a mark, but only when,
    /// under state.lock (`try_lock`: a busy lock leaves it to the engine's next step), it is still that attempt, a
    /// controller's, at a step this build may change (not applying/rolling_back/unknown), `still` (the laptop is still
    /// a controller) holds and auto, read last, is still off. The ending is written before its driver is stopped:
    /// declined or failed, the attempt stays open and driven. It never starts or supersedes anything. `true`: it ended.
    pub async fn abandon_if(self: &Arc<Self>, id: &str, still: impl Fn() -> bool + Send + 'static) -> bool {
        let (me, id) = (self.clone(), id.to_string());
        let ended = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let Some(_held) = state::try_lock(&me.layout)? else { return Ok(false) };
            let mut s = state::read(&me.layout)?;
            let mine = s.attempt.as_ref().is_some_and(|a| a.id == id && a.by == By::Controller
                && matches!(a.step, Step::Fetching | Step::Building | Step::Draining));
            if !mine || !still() || me.settings().auto {
                return Ok(false);
            }
            let staged = s.attempt.as_ref().map(|a| a.staged.clone()).unwrap_or_default();
            let Some(a) = attempt::abandon(&mut s, &id) else { return Ok(false) };
            // Before the write, as every ending (a crash after it leaves no tag that nothing knows of); a build that
            // finds its staging tag gone builds it again.
            stage::drop_tags(&*me.docker, &staged);
            #[cfg(test)]
            if me.running.fail_ending_write.load(Ordering::SeqCst) {
                anyhow::bail!("the ending's write failed (test)");
            }
            state::write(&me.layout, &s)?;
            me.stop_driver(&id);
            me.clean_up(&a, &s);
            eprintln!("update: attempt {id} to {} ended: {:?}", a.to, End::AutoOff);
            Ok(true)
        })
        .await;
        match ended {
            Ok(Ok(ended)) => ended,
            Ok(Err(e)) => {
                eprintln!("update: abandoning attempt with automatic updates off failed: {e:#}");
                false
            }
            Err(_) => false,
        }
    }

    /// A step's ending: `false` (the driver is done), except for an `AutoOff` that found the attempt taken over by
    /// its owner: `true`, the step runs again.
    pub(super) async fn end_step(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        let again = how == End::AutoOff;
        let ended = self.end(id, how).await?;
        Ok(again && !ended)
    }

    /// Moves attempt `id` to `step` (clearing its `last_error`); `false` when it isn't open any more.
    pub(super) async fn advance(self: &Arc<Self>, id: &str, step: Step) -> anyhow::Result<bool> {
        let id = id.to_string();
        self.locked(move |me, s| {
            if attempt::advance(s, &id, step).is_err() {
                return Ok(false);
            }
            if let Some(a) = s.attempt.as_mut() {
                a.last_error = None;
            }
            state::write(&me.layout, s)?;
            Ok(true)
        })
        .await
    }

    /// Records a transient error in the attempt (`update status` shows it).
    pub(super) async fn note_error(self: &Arc<Self>, id: &str, why: String) -> anyhow::Result<()> {
        let id = id.to_string();
        self.locked(move |me, s| {
            match s.attempt.as_mut() {
                Some(a) if a.id == id && a.last_error.as_deref() != Some(why.as_str()) => a.last_error = Some(why),
                _ => return Ok(()),
            }
            state::write(&me.layout, s)
        })
        .await
    }

    /// Before each try: past the bound, the attempt fails; with `update.auto` off, a controller's is abandoned.
    pub(super) fn due(&self, a: &Attempt, work: Work) -> Option<End> {
        if attempt::out_of_time(a, (self.now)(), self.tuning.give_up) {
            let last = a.last_error.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
            let h = hours(self.tuning.give_up);
            return Some(End::Fail(match work {
                Work::Download => format!("couldn't download {} for {h} h{last}", a.to),
                Work::Build => format!("couldn't build images for {h} h{last}"),
            }));
        }
        (a.by == By::Controller && !self.settings().auto).then_some(End::AutoOff)
    }

    /// Decision 7: `fut` raced against a watcher of the bound (and of `update.auto` for a controller's attempt),
    /// which sets `cancel` before the future is dropped.
    pub(super) async fn bounded<T>(&self, a: &Attempt, cancel: &AtomicBool, fut: impl Future<Output = T>) -> Result<T, Cut> {
        let watch = async {
            loop {
                let cut = if attempt::out_of_time(a, (self.now)(), self.tuning.give_up) {
                    Some(Cut::Time)
                } else if self.auto_off_for(&a.id) {
                    // The attempt's owner as state.json has it now: an owner who took it over keeps it.
                    Some(Cut::AutoOff)
                } else {
                    None
                };
                if let Some(cut) = cut {
                    cancel.store(true, Ordering::SeqCst);
                    return cut;
                }
                tokio::time::sleep(self.tuning.poll).await;
            }
        };
        tokio::select! {
            biased;
            r = fut => Ok(r),
            cut = watch => Err(cut),
        }
    }

    /// The backoff after a transient failure: `delay`, then doubled up to `retry_max`.
    pub(super) async fn back_off(&self, delay: &mut Duration) {
        tokio::time::sleep(*delay).await;
        *delay = (*delay * 2).min(self.tuning.retry_max);
    }
}
