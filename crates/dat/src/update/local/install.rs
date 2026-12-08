use super::*;

impl Run<'_> {
    /// Step 4: no daemon (asked again, and its daemon.lock taken), or an idle drain, both units stopped and
    /// daemon.lock taken.
    pub(super) async fn quiesce(&mut self, seen: Running) -> Go<std::fs::File> {
        if let Running::None = seen {
            let seen = which_daemon(&self.root, &self.worker).await;
            match self.s.check("quiesce", seen)? {
                Seen::None(lock) => return Ok(lock),
                Seen::Drainable => self.s.info("quiesce", "a daemon started during the build"),
                Seen::Old(text) => return Err(self.s.fail("quiesce", &text)),
                Seen::Silent => return Err(self.s.fail("quiesce", "a daemon started meanwhile and didn't answer; run this again")),
            }
        }
        let to = self.source.release.as_ref().map_or_else(|| "a local install".to_string(), |(v, _)| v.as_str());
        let quiet = drain_if_idle(&self.root, &to).await;
        let drain = match self.s.check("quiesce", quiet)? {
            Quiet::Busy(n) => {
                let why = format!("{} has {n} running jobs; run this again when they end", self.worker);
                return Err(self.s.fail("quiesce", &why));
            }
            Quiet::Granted(drain) => drain,
        };
        let stopped = if self.systemd.is_active(DAEMON_UNIT) {
            let r = self.systemd.systemctl(&["stop", CONNECTOR_UNIT, DAEMON_UNIT]);
            // A failed stop may still have stopped one of them.
            self.stopped = r.is_ok() || !self.systemd.is_active(CONNECTOR_UNIT) || !self.systemd.is_active(DAEMON_UNIT);
            r.map(|()| format!("stopped {CONNECTOR_UNIT} and {DAEMON_UNIT}"))
        } else {
            self.stop_by_pid()
        };
        let stopped = self.after_stop("quiesce", stopped)?;
        let root = self.root.clone();
        let lock = tokio::task::spawn_blocking(move || take_daemon_lock(&root, DAEMON_STOP_WAIT)).await
            .unwrap_or_else(|e| Err(anyhow!("taking daemon.lock: {e}")));
        let lock = self.after_stop("quiesce", lock)?;
        // The drain ends with its daemon; the session closes here.
        drop(drain);
        self.s.ok("quiesce", &format!("drained; {stopped}"));
        Ok(lock)
    }

    /// Decision 14: a daemon outside systemd (an SSH `dat worker rpc` started it), drained and idle.
    /// Its pid is checked before anything stops, so a refusal leaves the connector running.
    fn stop_by_pid(&mut self) -> anyhow::Result<String> {
        let file = self.root.join("data/worker/daemon.pid");
        let pid = std::fs::read_to_string(&file).ok().and_then(|p| p.trim().parse::<u32>().ok())
            .with_context(|| format!("the daemon runs outside systemd and {} names no process: stop it by hand", file.display()))?;
        (self.daemon_check)(pid, &self.root)?;
        if self.systemd.is_active(CONNECTOR_UNIT) {
            let r = self.systemd.systemctl(&["stop", CONNECTOR_UNIT]);
            self.stopped = r.is_ok() || !self.systemd.is_active(CONNECTOR_UNIT);
            r?;
        }
        (self.signal)(pid, &self.root)?;
        self.stopped = true;
        Ok(format!("stopped the daemon outside systemd (pid {pid})"))
    }

    /// `r`, failed with decision 15's text once something was stopped.
    fn after_stop<T>(&mut self, step: &str, r: anyhow::Result<T>) -> Go<T> {
        r.map_err(|e| {
            let tail = if self.stopped { format!("; {STOPPED}") } else { String::new() };
            self.s.fail(step, &format!("{e:#}{tail}"))
        })
    }

    /// Step 5: tags, state, link, retention, units; then daemon.lock and state.lock go and both units restart
    /// (install.lock is held until the restarted daemon answered).
    pub(super) async fn install(&mut self, held: Held, daemon_lock: std::fs::File, staged: &Staged<'_>, built: Built,
        daemon_answer: &Answer<'_>) -> Go<bool> {
        let r = self.install_files(&held, staged, &built);
        self.after_stop("install", r)?;
        // The daemon needs daemon.lock to start; state.lock guards only the files just written. install.lock stays
        // held through the restart and its check: another `setup --local` that installed and restarted in between
        // would have its admitted job killed by this run's restart. (Rust opens every fd `O_CLOEXEC`, so systemctl
        // inherits none of these locks.)
        let Held { _install: install_lock, _state: state_lock, .. } = held;
        drop(daemon_lock);
        drop(state_lock);
        for args in [&["daemon-reload"][..], &["enable", DAEMON_UNIT, CONNECTOR_UNIT], &["restart", DAEMON_UNIT, CONNECTOR_UNIT]] {
            let r = self.systemd.systemctl(args);
            self.after_stop("restart", r)?;
        }
        let want = self.source.release.as_ref().map(|(v, _)| v.as_str());
        let answered = self.wait_for(daemon_answer, want.as_deref()).await;
        let linger = self.systemd.linger();
        let line = crate::worker::connector::cli::linger_line(linger);
        if linger == Some(true) {
            self.s.ok("linger", line);
        } else {
            self.s.warn("linger", line);
        }
        drop(install_lock);
        answered
    }

    fn install_files(&mut self, held: &Held, staged: &Staged<'_>, built: &Built) -> anyhow::Result<()> {
        let v = self.source.release.as_ref().map(|(v, _)| v.clone());
        let tags = staged.list();
        promote(self.docker, &tags, v.as_ref())?;
        staged.drop_all();
        let mut st = held.state.clone();
        st.root = Some(self.root.clone());
        if let Some(v) = &v {
            // Decision 21: an image whose live tag is right gets its missing or wrong `:dat-<v>`.
            for c in built.ctxs.iter().filter(|c| !tags.iter().any(|t| t.starts_with(&format!("{}:", c.image)))) {
                let kept = format!("{}:{}", c.image, v.image_tag());
                let right = |tag: &str| -> anyhow::Result<bool> { Ok(self.docker.label(tag)?.as_deref() == Some(c.digest.as_str())) };
                if right(&c.image)? && !right(&kept)? {
                    self.docker.tag(&c.image, &kept)?;
                }
            }
            st.repair = None;
            st.failed.remove(&v.as_str());
            if st.current.as_deref() != Some(v.as_str().as_str()) {
                st.previous = st.current.take();
                st.current = Some(v.as_str());
            }
        }
        // The state first, then the link that follows it (decision 19).
        state::write(self.layout, &st)?;
        if let Some(v) = &v {
            self.layout.follow_state(&st)?;
            let previous = st.previous.as_deref().map(Release::parse).transpose()?;
            let keep: Vec<Release> = if held.keep_all {
                std::fs::read_dir(self.layout.releases())?.flatten().filter_map(|e| Release::parse(e.file_name().to_str()?).ok()).collect()
            } else {
                [Some(v.clone()), previous].into_iter().flatten().collect()
            };
            retain(self.layout, self.docker, &keep.iter().collect::<Vec<_>>(), None)?;
            let previous = st.previous.as_deref().map(|p| format!(", previous {p}")).unwrap_or_default();
            self.s.ok("install", &format!("current is {v}{previous}"));
        } else {
            self.s.ok("install", "the checkout's images are live");
        }
        for note in write_units(&self.systemd.unit_dir(), &built.units, built.mode)? {
            self.s.info("units", &note);
        }
        self.s.ok("units", &format!("{DAEMON_UNIT} and {CONNECTOR_UNIT} written"));
        Ok(())
    }

    /// Decision 18: the restarted daemon's hello must name `want` (`None`: a checkout).
    async fn wait_for(&mut self, daemon_answer: &Answer<'_>, want: Option<&str>) -> Go<bool> {
        let until = tokio::time::Instant::now() + self.o.restart_wait;
        loop {
            match daemon_answer(&self.root).await {
                Ok(DaemonSeen::Speaks(_, release)) if release.as_deref() == want => {
                    self.s.ok("restart", &format!("{DAEMON_UNIT} and {CONNECTOR_UNIT} restarted; the daemon answers"));
                    return Ok(true);
                }
                Ok(DaemonSeen::Speaks(..)) => {
                    return Err(self.s.fail("restart", "a daemon started over SSH took this root; stop it when idle and run \
                        `systemctl --user restart dat-worker`"));
                }
                _ if tokio::time::Instant::now() >= until => {
                    return Err(self.s.fail("restart", "the daemon didn't start: `journalctl --user -u dat-worker`"));
                }
                _ => tokio::time::sleep(Duration::from_millis(100).min(self.o.restart_wait)).await,
            }
        }
    }
}
