use super::*;

impl Updater {
    /// `update:` in the worker profile (re-read at each step); a problem is logged when it changes (decision 18).
    pub fn settings(&self) -> settings::UpdateSettings {
        let now = settings::read(&self.root);
        let mut last = self.running.problem.lock().unwrap();
        if *last != now.problem {
            match &now.problem {
                Some(p) => eprintln!("update: automatic updates are off: {p}"),
                None => eprintln!("update: the worker profile's update settings read again"),
            }
            last.clone_from(&now.problem);
        }
        now
    }

    /// `update.auto` is off and attempt `id`, as state.json has it now, is a controller's.
    pub(super) fn auto_off_for(&self, id: &str) -> bool {
        !self.settings().auto
            && state::read(&self.layout).is_ok_and(|s| s.attempt.is_some_and(|a| a.id == id && a.by == By::Controller))
    }

    /// A draining attempt lost its drain (the daemon restarted) and it isn't set again yet: the admission barrier is
    /// closed meanwhile.
    pub fn drain_lost(&self) -> bool {
        self.running.lost.lock().unwrap().is_some()
    }

    /// Marks attempt `id`'s drain lost (`true`) or set again (`false`).
    pub(super) fn note_lost(&self, id: &str, lost: bool) {
        let mut l = self.running.lost.lock().unwrap();
        if lost {
            *l = Some(id.to_string());
        } else if l.as_deref() == Some(id) {
            *l = None;
        }
    }

    /// The daemon's running count while draining (`waiting_for`), for R2d's hello answers.
    pub fn waiting_for(&self) -> Option<u64> {
        *self.running.waiting.lock().unwrap()
    }

    /// Re-sends the drain of an attempt recorded in `draining` and returns once the daemon set or accepted it
    /// (crash recovery, before any laptop is admitted). No-op otherwise, and when the attempt was superseded while the
    /// drain was being set (its session is closed, never published). A redrain racing the driver's own session can
    /// fail with "already held" (after `open_retrying`'s 5 s); `resume`'s caller retries it, and then finds the
    /// driver's session in the slot.
    pub async fn redrain(self: &Arc<Self>) -> anyhow::Result<()> {
        let Some(a) = state::read(&self.layout)?.attempt.filter(|a| a.step == Step::Draining) else { return Ok(()) };
        match self.session(&a).await? {
            Session::Open(..) | Session::Gone => Ok(()),
            Session::NoDaemon => anyhow::bail!("no daemon serves data/worker/connector.sock yet"),
        }
    }

    /// Drops attempt `id`'s drain session (the daemon lifts its drain when the session closes).
    pub(super) fn lift(&self, id: &str) {
        let slot = self.running.drain.lock().unwrap().take_if(|d| d.id == id);
        if slot.is_some() {
            *self.running.waiting.lock().unwrap() = None;
        }
    }

    /// Under `state.lock` (on a blocking thread): `attempt::begin`; for a superseded, cancelled or abandoned attempt
    /// its driver is stopped (cancel flag, abort, drain slot cleared), its staging tags and partial dropped and
    /// `retain` run; state.json written; the new attempt's driver started, or the running one told of the upgrade
    /// (decision 10). `Err` is the refusal text (an abandoned attempt: "automatic updates are off").
    pub async fn request(self: &Arc<Self>, req: Request) -> Result<Outcome, String> {
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        tokio::task::spawn_blocking(move || {
            let _held = state::lock(&me.layout, me.running.lock_wait()).map_err(|e| format!("{e:#}"))?;
            me.request_locked(&rt, &req)
        })
        .await
        .map_err(|e| format!("the update request failed: {e}"))?
    }

    /// `request` with `state::try_lock`: `Ok(None)` when the lock is held (R2d's hello never waits on it), or when
    /// `still` (the requester is still a controller), asked under the lock, says no: nothing changed then.
    pub async fn try_request(self: &Arc<Self>, req: Request, still: impl Fn() -> bool + Send + 'static) -> Result<Option<Outcome>, String> {
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        tokio::task::spawn_blocking(move || match state::try_lock(&me.layout).map_err(|e| format!("{e:#}"))? {
            Some(_held) if still() => me.request_locked(&rt, &req).map(Some),
            _ => Ok(None),
        })
        .await
        .map_err(|e| format!("the update request failed: {e}"))?
    }

    fn request_locked(self: &Arc<Self>, rt: &tokio::runtime::Handle, req: &Request) -> Result<Outcome, String> {
        let mut s = state::read(&self.layout).map_err(|e| format!("{e:#}"))?;
        let before = s.clone();
        let settings = self.settings();
        // Decision 18: never a silent fall back to the default source; a cancellation (`--to <current>`) fetches nothing.
        if let Some(p) = settings.problem.as_ref().filter(|_| req.by == By::Owner && s.current.as_deref() != Some(req.to.as_str().as_str())) {
            return Err(format!("the worker profile's update settings are wrong ({p}): fix config/local/worker/profile.yaml first"));
        }
        let now = (self.now)();
        let begun = attempt::begin(&mut s, &self.layout, &settings, self.own_release().as_ref(), req, now, || new_id(now))?;
        let ended = match &begun {
            Begun::Started { superseded, .. } => superseded.clone(),
            Begun::Cancelled(a) | Begun::Abandoned(a) => Some(a.clone()),
            Begun::Upgraded(_) | Begun::Same(_) | Begun::Confirm { .. } => None,
        };
        // Before the write: a crash after it leaves no tag that nothing knows of.
        if let Some(old) = &ended {
            stage::drop_tags(&*self.docker, &old.staged);
        }
        if s != before {
            state::write(&self.layout, &s).map_err(|e| format!("{e:#}"))?;
        }
        if let Some(old) = &ended {
            self.stop_driver(&old.id);
            self.clean_up(old, &s);
        }
        match begun {
            Begun::Started { attempt, .. } => {
                self.start_driver(rt, &attempt.id);
                Ok(Outcome::Started(attempt))
            }
            Begun::Upgraded(a) => {
                self.start_driver(rt, &a.id);
                if let Some(d) = self.running.driver.lock().unwrap().as_ref().filter(|d| d.id == a.id) {
                    let _ = d.upgrade.send(());
                }
                Ok(Outcome::Upgraded(a))
            }
            Begun::Same(a) => {
                // An attempt nobody drives (its driver stopped, or none was started since a restart) moves again.
                self.start_driver(rt, &a.id);
                Ok(Outcome::Same(a))
            }
            Begun::Cancelled(a) => Ok(Outcome::Cancelled(a)),
            Begun::Confirm { warning, current } => Ok(Outcome::Confirm { warning, current }),
            Begun::Abandoned(_) => Err("automatic updates are off".into()),
        }
    }

    /// Decision 9/21: cancel flag first, then abort, then the drain slot.
    pub(super) fn stop_driver(&self, id: &str) {
        if let Some(d) = self.running.driver.lock().unwrap().take_if(|d| d.id == id) {
            d.cancel.stop();
            d.abort.abort();
        }
        self.lift(id);
    }

    /// An ended attempt's leftovers, under `state.lock`: its recorded staging tags (dropped before the ending's write
    /// too; again here, after its driver stopped, for a build it had in flight), its partial, and every release that
    /// is neither `current`, `previous` nor the open attempt's target (decision 25).
    pub(super) fn clean_up(&self, a: &Attempt, s: &State) {
        stage::drop_tags(&*self.docker, &a.staged);
        if let Ok(to) = Release::parse(&a.to) {
            let _ = std::fs::remove_dir_all(self.layout.partial(&to, &a.id));
        }
        let open = s.attempt.as_ref().and_then(|o| Release::parse(&o.to).ok().map(|to| (to, o.id.clone())));
        let keep: Vec<Release> = [s.current.as_deref(), s.previous.as_deref()].into_iter().flatten()
            .filter_map(|v| Release::parse(v).ok())
            .chain(open.as_ref().map(|(to, _)| to.clone()))
            .collect();
        let in_flight = open.map(|(to, id)| self.layout.partial(&to, &id));
        if let Err(e) = install::retain(&self.layout, &*self.docker, &keep.iter().collect::<Vec<_>>(), in_flight.as_deref()) {
            eprintln!("update: retention after attempt {} failed: {e:#}", a.id);
        }
    }

    /// Starts the driver of attempt `id` unless it runs already. The slot is written before the task can end.
    pub(super) fn start_driver(self: &Arc<Self>, rt: &tokio::runtime::Handle, id: &str) {
        let mut slot = self.running.driver.lock().unwrap();
        if slot.as_ref().is_some_and(|d| d.id == id) {
            return;
        }
        if let Some(old) = slot.take() {
            old.cancel.stop();
            old.abort.abort();
        }
        let generation = self.running.generation.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(Cancel::default());
        let (upgrade, upgrades) = mpsc::unbounded_channel();
        let task = rt.spawn(self.clone().drive(id.to_string(), generation, cancel.clone(), upgrades));
        *slot = Some(Driver { id: id.to_string(), generation, abort: task.abort_handle(), cancel, upgrade });
    }
}
