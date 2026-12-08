use super::*;

impl Updater {
    /// Attempt `a`'s session from the drain slot, else a new one in the attempt's recorded mode, put in the slot.
    /// A new session is published under state.lock and the slot's mutex (where a supersede takes the slot), only while
    /// `a` is still the open attempt in `draining`, and never over another attempt's slot; otherwise it is dropped,
    /// which closes it and lifts its drain (`Gone`).
    pub(super) async fn session(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<Session> {
        if let Some(s) = self.running.drain.lock().unwrap().as_ref().filter(|s| s.id == a.id) {
            return Ok(Session::Open(s.if_idle, s.drain.clone()));
        }
        let if_idle = a.mode == Mode::Optional;
        let Some(d) = Drain::open_retrying(&self.root, &a.to, if_idle).await? else { return Ok(Session::NoDaemon) };
        #[cfg(test)]
        let opened = self.running.opened.lock().unwrap().take();
        #[cfg(test)]
        if let Some(p) = opened {
            p.reached.notify_one();
            p.go.notified().await;
        }
        let drain = Arc::new(tokio::sync::Mutex::new(d));
        let (me, id, mine) = (self.clone(), a.id.clone(), drain.clone());
        let published = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(bool, Arc<tokio::sync::Mutex<Drain>>)>> {
            let _held = state::lock(&me.layout, me.running.lock_wait())?;
            if !state::read(&me.layout)?.attempt.is_some_and(|o| o.id == id && o.step == Step::Draining) {
                return Ok(None);
            }
            let mut slot = me.running.drain.lock().unwrap();
            match slot.as_ref() {
                Some(s) if s.id == id => Ok(Some((s.if_idle, s.drain.clone()))),
                Some(_) => Ok(None),
                None => {
                    *slot = Some(Slot { id, if_idle, drain: mine.clone() });
                    Ok(Some((if_idle, mine)))
                }
            }
        })
        .await
        .context("publishing the drain session failed")??;
        Ok(match published {
            Some((if_idle, d)) => Session::Open(if_idle, d),
            None => {
                eprintln!("update: attempt {}: it changed while its drain was being set; that drain is lifted", a.id);
                Session::Gone
            }
        })
    }

    /// Step 3 (spec "Drain modes"): the drain in the attempt's mode until the daemon's flag is set and nothing runs,
    /// then `advance(Applying)` and the apply unit's launch. No daemon, a refused open or a closed session (the
    /// daemon restarted) is retried every `poll` with the mode as recorded; it never fails the attempt. An upgrade
    /// reopens the session as needed only while the drain still waits for its grant (decision 10).
    pub(super) async fn drain_step(self: &Arc<Self>, id: &str, upgrades: &mut mpsc::UnboundedReceiver<()>) -> anyhow::Result<bool> {
        enum Ev {
            Upgrade,
            Push(Option<DrainEvent>),
            /// `poll` passed: the settings are read again.
            Tick,
        }
        /// However the step ends (returned, or the driver aborted), a lost drain no longer closes admission.
        struct Found<'a>(&'a Updater, &'a str);
        impl Drop for Found<'_> {
            fn drop(&mut self) {
                self.0.note_lost(self.1, false);
            }
        }
        let _found = Found(self, id);
        let (mut drained, mut n) = (false, None::<u64>);
        let mut session: Option<(bool, Arc<tokio::sync::Mutex<Drain>>)> = None;
        let mut delay = self.tuning.retry_first;
        // Local errors are retried here, never returned: `drained` and the count live only in this call, so a
        // re-entered step would wait for a grant the daemon already sent.
        loop {
            let a = match self.open(id) {
                Ok(Some(a)) if a.step == Step::Draining => a,
                Ok(_) => return Ok(false),
                Err(e) => {
                    eprintln!("update: attempt {id}: {e:#}; trying again in {} s", delay.as_secs());
                    self.back_off(&mut delay).await;
                    continue;
                }
            };
            delay = self.tuning.retry_first;
            // Spec §9.2/§9.4: `update.auto` off abandons a controller's attempt at its next step, this one included.
            if a.by == By::Controller && !self.settings().auto {
                match self.end(id, End::AutoOff).await {
                    Ok(true) => return Ok(false),
                    // Taken over by the owner meanwhile, or gone: the next pass reads it again.
                    Ok(false) => continue,
                    Err(e) => {
                        eprintln!("update: attempt {id}: abandoning it: {e:#}; trying again");
                        tokio::time::sleep(self.tuning.poll).await;
                        continue;
                    }
                }
            }
            if drained && n == Some(0) {
                break;
            }
            let (if_idle, drain) = match &session {
                Some(s) => s.clone(),
                None => match self.session(&a).await {
                    Ok(Session::Open(if_idle, d)) => {
                        self.note_lost(id, false);
                        (drained, n) = (false, None);
                        session = Some((if_idle, d.clone()));
                        (if_idle, d)
                    }
                    // No daemon yet, or the attempt changed (the next pass reads it again).
                    Ok(Session::NoDaemon | Session::Gone) => {
                        tokio::time::sleep(self.tuning.poll).await;
                        continue;
                    }
                    Err(e) => {
                        eprintln!("update: attempt {id}: the drain: {e:#}; trying again");
                        tokio::time::sleep(self.tuning.poll).await;
                        continue;
                    }
                },
            };
            let ev = tokio::select! {
                biased;
                Some(()) = upgrades.recv() => Ev::Upgrade,
                ev = async { drain.lock().await.next().await } => Ev::Push(ev),
                () = tokio::time::sleep(self.tuning.poll) => Ev::Tick,
            };
            match ev {
                Ev::Tick => {}
                // Decision 10: a granted drain is as strong as a needed one, and a needed session stays; the mode is
                // already recorded.
                Ev::Upgrade if drained || !if_idle => {}
                Ev::Upgrade => {
                    self.lift(id);
                    session = None;
                }
                Ev::Push(Some(DrainEvent::Running(k))) => {
                    n = Some(k);
                    if let Err(e) = self.note_waiting(id, k).await {
                        eprintln!("update: attempt {id}: recording the running count: {e:#}");
                    }
                }
                Ev::Push(Some(DrainEvent::Drained)) => drained = true,
                Ev::Push(Some(DrainEvent::Error(e))) => {
                    eprintln!("update: attempt {id}: the daemon ended the drain: {e}; sending it again");
                    self.note_lost(id, true);
                    self.lift(id);
                    session = None;
                    tokio::time::sleep(self.tuning.poll).await;
                }
                // The daemon restarted: its drain went with the session.
                Ev::Push(None) => {
                    self.note_lost(id, true);
                    self.lift(id);
                    session = None;
                    #[cfg(test)]
                    {
                        let p = self.running.lost_pause.lock().unwrap().take();
                        if let Some(p) = p {
                            p.reached.notify_one();
                            p.go.notified().await;
                        }
                    }
                }
            }
        }
        drop(session);
        #[cfg(test)]
        if let Some(p) = &self.running.granted {
            p.reached.notify_one();
            p.go.notified().await;
        }
        // The on-disk gate closes with this write; the session stays in the slot (the daemon's restart ends it). The
        // last check of `update.auto` for a controller's attempt is made under the same lock.
        let moved = loop {
            let id2 = id.to_string();
            let r = self.locked(move |me, s| {
                let Some(a) = s.attempt.clone().filter(|a| a.id == id2 && a.step == Step::Draining) else { return Ok(false) };
                if a.by == By::Controller && !me.settings().auto {
                    stage::drop_tags(&*me.docker, &a.staged);
                    attempt::abandon(s, &id2);
                    state::write(&me.layout, s)?;
                    me.lift(&id2);
                    me.clean_up(&a, s);
                    eprintln!("update: attempt {id2} to {} ended: automatic updates are off", a.to);
                    return Ok(false);
                }
                attempt::advance(s, &id2, Step::Applying)?;
                if let Some(a) = s.attempt.as_mut() {
                    a.last_error = None;
                }
                state::write(&me.layout, s)?;
                Ok(true)
            });
            match r.await {
                Ok(moved) => break moved,
                Err(e) => {
                    #[cfg(test)]
                    self.running.errors.fetch_add(1, Ordering::SeqCst);
                    eprintln!("update: attempt {id}: moving to applying: {e:#}; trying again");
                    tokio::time::sleep(self.tuning.poll).await;
                }
            }
        };
        if !moved {
            return Ok(false);
        }
        *self.running.waiting.lock().unwrap() = None;
        if !self.wait_idle(id).await {
            return Ok(false);
        }
        self.launch(id).await
    }

    /// Before the launch: the daemon's live count, on a fresh admin session, until it is 0. The on-disk gate refuses
    /// every new start from `advance(Applying)` on, so the count only falls; this catches a start admitted after a
    /// daemon restart lost the drain between "done" and that write (D23). No daemon, or no answer, is asked again.
    /// `false`: the attempt isn't applying any more.
    pub(super) async fn wait_idle(self: &Arc<Self>, id: &str) -> bool {
        let (mut delay, mut said) = (self.tuning.retry_first, String::new());
        loop {
            match state::read(&self.layout) {
                Ok(s) if !s.attempt.as_ref().is_some_and(|a| a.id == id && a.step == Step::Applying) => return false,
                Ok(_) => delay = self.tuning.retry_first,
                Err(e) => {
                    eprintln!("update: attempt {id}: {e:#}; trying again");
                    self.back_off(&mut delay).await;
                    continue;
                }
            }
            let now = match crate::update::drain::running(&self.root).await {
                Ok(Some(0)) => return true,
                Ok(Some(n)) => format!("waiting for {n} running job(s) before the apply"),
                // No admin socket and daemon.lock free: no daemon runs, so nothing runs (decision 20, as the apply's
                // own wait). The apply then waits again.
                Ok(None) => match crate::worker::daemon::lock_root(&self.root) {
                    Ok(Some(_free)) => return true,
                    Ok(None) => "the daemon holds daemon.lock but doesn't answer on connector.sock yet".into(),
                    Err(e) => format!("{e:#}"),
                },
                Err(e) => format!("asking the daemon for its running count: {e:#}"),
            };
            if now != said {
                eprintln!("update: attempt {id}: {now}");
                said = now;
            }
            tokio::time::sleep(self.tuning.poll).await;
        }
    }

    /// The running count, in memory and in the attempt (`update status`), when it changed.
    async fn note_waiting(self: &Arc<Self>, id: &str, n: u64) -> anyhow::Result<()> {
        *self.running.waiting.lock().unwrap() = Some(n);
        let id = id.to_string();
        self.locked(move |me, s| match s.attempt.as_mut() {
            Some(a) if a.id == id && a.step == Step::Draining && a.waiting_for != Some(n) => {
                a.waiting_for = Some(n);
                state::write(&me.layout, s)
            }
            _ => Ok(()),
        })
        .await
    }
}
