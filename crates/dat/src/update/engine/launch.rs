use super::*;

impl Updater {
    /// Decision 11: `systemd-run --user --unit dat-worker-update --collect --quiet --setenv=DAT_WORKER_HOME=<home>
    /// <home>/releases/<from>/…/dat --root <root> worker update apply <id>`.
    async fn run_apply(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<()> {
        let from = Release::parse(&a.from)?;
        let env = vec![("DAT_WORKER_HOME".to_string(), self.layout.home.display().to_string())];
        let argv: Vec<String> = [self.layout.dat(&from).display().to_string(), "--root".into(), self.root.display().to_string(),
            "worker".into(), "update".into(), "apply".into(), a.id.clone()].into();
        self.blocking(move |me| me.systemd.run_transient(UPDATE_UNIT, &env, &argv)).await?
    }

    /// Step 4's launch. A failed `systemd-run` ends the attempt only when decision 26's checks all pass under
    /// state.lock; anything else is left to the watch. `true`: the watch follows.
    pub(super) async fn launch(self: &Arc<Self>, id: &str) -> anyhow::Result<bool> {
        let Some(a) = state::read(&self.layout)?.attempt.filter(|a| a.id == id && a.step == Step::Applying) else { return Ok(false) };
        *self.running.relaunches.lock().unwrap() = (id.to_string(), 0);
        let Err(e) = self.run_apply(&a).await else { return Ok(true) };
        let why = format!("couldn't start the apply unit: {e:#}");
        let id2 = id.to_string();
        let ended = self.locked(move |me, s| {
            // Held across all of these and the write: a delayed `apply` waits for the lock, then finds nothing open.
            if me.systemd.is_active(UPDATE_UNIT) || me.layout.apply_started(&id2).exists()
                || !s.attempt.as_ref().is_some_and(|a| a.id == id2 && a.step == Step::Applying) {
                return Ok(false);
            }
            #[cfg(test)]
            if let Some(p) = &me.running.launch_failed {
                p.reached.notify_one();
                tokio::runtime::Handle::current().block_on(p.go.notified());
            }
            if let Some(a) = s.attempt.as_ref() {
                stage::drop_tags(&*me.docker, &a.staged);
            }
            let Some(a) = attempt::end_applying(s, &id2, Ending::Failed(why.clone())) else { return Ok(false) };
            state::write(&me.layout, s)?;
            me.clean_up(&a, s);
            eprintln!("update: attempt {id2} to {} ended: {why}", a.to);
            Ok(true)
        }).await;
        match ended {
            Ok(true) => {
                self.lift(id);
                Ok(false)
            }
            Ok(false) => {
                eprintln!("update: attempt {id}: {e:#}; the apply unit may have started, so the watch follows it");
                Ok(true)
            }
            Err(e2) => {
                eprintln!("update: attempt {id}: {e:#}, and its ending failed: {e2:#}; the watch follows it");
                Ok(true)
            }
        }
    }

    /// Decision 12: every `watch`, an apply unit that isn't active while the attempt is still applying or rolling
    /// back is launched again, at most 3 times; then the attempt is ended here. An attempt ended by `apply` (or by
    /// anything else) lifts the drain session.
    pub(super) async fn watch(self: &Arc<Self>, id: &str) -> anyhow::Result<bool> {
        #[cfg(test)]
        self.running.watching.store(true, Ordering::SeqCst);
        loop {
            tokio::time::sleep(self.tuning.watch).await;
            // Activity first: `apply` ends the attempt before its unit exits, so an inactive unit with the attempt
            // still open afterwards means the apply died.
            let active = self.blocking(|me| me.systemd.is_active(UPDATE_UNIT)).await?;
            let open = state::read(&self.layout)?.attempt.filter(|a| a.id == id && matches!(a.step, Step::Applying | Step::RollingBack));
            let Some(a) = open else {
                self.lift(id);
                return Ok(false);
            };
            if active || self.relaunch(&a).await? {
                continue;
            }
            return Ok(false);
        }
    }

    /// Decision 12's count, per connector process: the apply unit of attempt `a` (applying or rolling back, its unit
    /// not active) is launched again while fewer than 3 relaunches were spent on it; then the attempt is ended
    /// (`give_up`). `true`: launched (a failed `systemd-run` is logged and counts too); `false`: ended.
    pub(super) async fn relaunch(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<bool> {
        let id = &a.id;
        let again = {
            let mut r = self.running.relaunches.lock().unwrap();
            if r.0 != *id {
                *r = (id.clone(), 0);
            }
            r.1 += 1;
            r.1 <= 3
        };
        if again {
            eprintln!("update: attempt {id}: the apply unit isn't running; launching it again");
            if let Err(e) = self.run_apply(a).await {
                eprintln!("update: attempt {id}: launching the apply unit again: {e:#}");
            }
            return Ok(true);
        }
        self.give_up(a).await?;
        self.lift(id);
        Ok(false)
    }

    /// Tests: the next lost drain session pauses before the drain is sent again.
    #[cfg(test)]
    pub(crate) fn pause_when_drain_lost(&self) -> Arc<Pause> {
        let p = Arc::new(Pause::default());
        *self.running.lost_pause.lock().unwrap() = Some(p.clone());
        p
    }

    /// Tests: `n` relaunches of attempt `id` were spent already.
    #[cfg(test)]
    pub(crate) fn spent_relaunches(&self, id: &str, n: u32) {
        *self.running.relaunches.lock().unwrap() = (id.to_string(), n);
    }
}
