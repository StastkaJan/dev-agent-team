use super::*;

impl Updater {
    /// Crash recovery's first half, before the connector waits for its daemon (decision 23; spec §9.4 "Crash
    /// recovery"). Under `state.lock`: `follow_state` (a no-op while an attempt is `applying`/`rolling_back`, decision
    /// 27) and `leftovers`. An attempt in `applying`/`rolling_back` whose `dat-worker-update` isn't active gets its
    /// apply launched at once (it counts toward decision 12's 3; the daemon may be the broken release the apply has
    /// to roll back); either way the watch starts. Needs no daemon.
    pub async fn resume_early(self: &Arc<Self>) -> anyhow::Result<()> {
        let s = self.locked(|me, s| {
            if let Err(e) = me.layout.follow_state(s) {
                eprintln!("update: pointing current at {:?}: {e:#}", s.current);
            }
            me.leftovers(s);
            Ok(s.clone())
        })
        .await?;
        let Some(a) = s.attempt.filter(|a| matches!(a.step, Step::Applying | Step::RollingBack)) else { return Ok(()) };
        let active = self.blocking(|me| me.systemd.is_active(UPDATE_UNIT)).await?;
        if !active {
            eprintln!("update: attempt {} is {:?} and its apply unit isn't running", a.id, a.step);
            if !self.relaunch(&a).await? {
                return Ok(());
            }
        }
        self.drive_if_open(&a.id, &[Step::Applying, Step::RollingBack]).await
    }

    /// Crash recovery's second half, once the daemon answers (spec §9.4 "Crash recovery"): an attempt in
    /// `fetching`/`building` gets its driver back with **no** drain; one in `draining` gets its drain re-sent first
    /// (`redrain`, which returns once the daemon set it; an `Err` leaves the driver unstarted, and the caller retries).
    /// A restart never marks a version failed (a resumed attempt past its 6 h still fails at its next step).
    pub async fn resume(self: &Arc<Self>) -> anyhow::Result<()> {
        let Some(a) = state::read(&self.layout)?.attempt else { return Ok(()) };
        match a.step {
            Step::Fetching | Step::Building => {}
            // `update.auto` turned off while the connector was down: abandoned, never drained again.
            Step::Draining if a.by == By::Controller && !self.settings().auto && self.end(&a.id, End::AutoOff).await? => return Ok(()),
            Step::Draining => self.redrain().await?,
            Step::Applying | Step::RollingBack | Step::Unknown => return Ok(()),
        }
        self.drive_if_open(&a.id, &[Step::Fetching, Step::Building, Step::Draining]).await
    }

    /// Starts attempt `id`'s driver under `state.lock` while it is open at one of `steps`: a request that superseded
    /// it meanwhile started its own driver under the same lock, which this must not replace.
    async fn drive_if_open(self: &Arc<Self>, id: &str, steps: &'static [Step]) -> anyhow::Result<()> {
        let (me, rt, id) = (self.clone(), tokio::runtime::Handle::current(), id.to_string());
        tokio::task::spawn_blocking(move || {
            let _held = state::lock(&me.layout, me.running.lock_wait())?;
            if state::read(&me.layout)?.attempt.is_some_and(|a| a.id == id && steps.contains(&a.step)) {
                me.start_driver(&rt, &id);
            }
            Ok(())
        })
        .await
        .context("starting the update's driver failed")?
    }

    /// Under `state.lock` at recovery: the `healthy-*` and `apply-started-*` markers of every attempt but the open
    /// one (a crash between an ending's write and its cleanup leaves them); with no attempt open and no `repair`,
    /// retention of `current` and `previous` (what a commit or rollback cut short left), unless `setup --local`
    /// holds install.lock. Idempotent; failures are logged.
    fn leftovers(&self, s: &State) {
        let open = s.attempt.as_ref().map(|a| a.id.as_str());
        if let Ok(entries) = std::fs::read_dir(self.layout.update_dir()) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some(id) = name.strip_prefix("healthy-").or_else(|| name.strip_prefix("apply-started-")) else { continue };
                if Some(id) != open {
                    if let Err(err) = std::fs::remove_file(e.path()) {
                        eprintln!("update: removing {}: {err}", e.path().display());
                    }
                }
            }
        }
        if s.attempt.is_some() || s.repair.is_some() {
            return;
        }
        let Some(current) = s.current.as_deref().and_then(|v| Release::parse(v).ok()) else { return };
        let keep: Vec<Release> = std::iter::once(current).chain(s.previous.as_deref().and_then(|v| Release::parse(v).ok())).collect();
        match state::try_install_lock(&self.layout) {
            Ok(Some(_held)) => {
                if let Err(e) = install::retain(&self.layout, &*self.docker, &keep.iter().collect::<Vec<_>>(), None) {
                    eprintln!("update: retention at start: {e:#}");
                }
            }
            Ok(None) => eprintln!("update: retention at start skipped: `dat worker setup --local` is installing"),
            Err(e) => eprintln!("update: retention at start skipped: {e:#}"),
        }
    }

    /// This updater's own release (`None`: a development build).
    pub(super) fn own_release(&self) -> Option<Release> {
        match &self.install {
            Install::Layout { version, .. } => Some(version.clone()),
            Install::Checkout { .. } => crate::update::version::this(),
        }
    }

    /// Spec §9.4 step 4, run by the connector once its loops are up: while an attempt to **this** release is
    /// `applying`, waits (every `poll`) until the daemon's hello names this release, then writes
    /// `update/healthy-<id>`. Relay registration is not required. Returns once written, or when no such attempt is
    /// open any more.
    pub async fn healthy_marker(self: &Arc<Self>) {
        let Some(own) = self.own_release() else { return };
        let mut said = String::new();
        loop {
            let a = match state::read(&self.layout) {
                Ok(s) => s.attempt,
                Err(e) => {
                    let e = format!("{e:#}");
                    if e != said {
                        eprintln!("update: the health marker: {e}; trying again");
                        said = e;
                    }
                    tokio::time::sleep(self.tuning.poll).await;
                    continue;
                }
            };
            let Some(a) = a.filter(|a| a.step == Step::Applying && Release::parse(&a.to).is_ok_and(|to| to == own)) else { return };
            if matches!(probe_daemon(&self.root).await, DaemonSeen::Speaks(_, Some(r)) if r == a.to) {
                let marker = self.layout.healthy(&a.id);
                match std::fs::write(&marker, b"") {
                    Ok(()) => {
                        eprintln!("update: attempt {}: {} answers; wrote {}", a.id, a.to, marker.display());
                        return;
                    }
                    Err(e) => {
                        let e = format!("writing {}: {e}", marker.display());
                        if e != said {
                            eprintln!("update: {e}; trying again");
                            said = e;
                        }
                    }
                }
            }
            tokio::time::sleep(self.tuning.poll).await;
        }
    }
}
