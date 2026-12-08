use super::*;

impl Run<'_> {
    /// Step 1: install.lock, state.lock, the state (or decision 23's rebuild), no open attempt, the link
    /// following the state, the sweep of this installation's staging tags, decision 8 and the downgrade check.
    pub(super) async fn exclusion(&mut self) -> Go<Held> {
        let mut install = state::try_install_lock(self.layout);
        if matches!(install, Ok(None)) {
            // `state::installing` probes by taking the lock for an instant: one short retry.
            tokio::time::sleep(Duration::from_millis(50)).await;
            install = state::try_install_lock(self.layout);
        }
        let Some(install) = self.s.check("exclusion", install)? else {
            return Err(self.s.fail("exclusion", &format!("another `setup --local` runs for {}, or the connector is cleaning up after an \
                update, or an update that ended in repair is still waiting for running jobs before it stops the daemon \
                (`journalctl --user -u dat-worker-update`); try again in a moment", self.layout.home.display())));
        };
        let l = self.layout.clone();
        let locked = tokio::task::spawn_blocking(move || state::lock(&l, Duration::from_secs(5))).await
            .unwrap_or_else(|e| Err(anyhow!("taking update/state.lock: {e}")));
        let state_lock = self.s.check("exclusion", locked)?;
        let (state, keep_all) = match state::read(self.layout) {
            Ok(st) => (st, false),
            Err(e) => self.set_aside(e)?,
        };
        if let Some(a) = &state.attempt {
            return Err(self.s.fail("exclusion", &format!("an update to {} is in progress: `dat worker update status`", a.to)));
        }
        self.same_root(state.root.as_deref())?;
        // A `releases/<current>` removed by hand: its own tarball copies it back in step 3 (step 5's `follow_state`
        // then points the link at it); any other release would install over a current that isn't there.
        let lost = state.current.as_deref().and_then(|c| Release::parse(c).ok()).filter(|c| !self.layout.release(c).is_dir());
        match lost {
            Some(c) if self.source.release.as_ref().is_some_and(|(v, _)| *v == c) => {}
            Some(c) => {
                return Err(self.s.fail("exclusion", &format!("update/state.json names current {c}, but {} is missing: run `setup \
                    --local` from the {c} release tarball (unpacked outside {}) first, which copies it back, or restore {}",
                    self.layout.release(&c).display(), self.layout.home.display(), self.layout.release(&c).display())));
            }
            None => {
                let followed = self.layout.follow_state(&state);
                self.s.check("exclusion", followed)?;
            }
        }
        self.sweep();
        let current = state.current.as_deref().map(Release::parse).transpose();
        let current = self.s.check("exclusion", current)?;
        match (self.source.release.clone(), current) {
            (None, Some(cur)) => {
                return Err(self.s.fail("exclusion", &format!("this worker runs release {cur} with self-update; run `setup --local` from a \
                    release tarball, or remove {} first", self.layout.home.display())));
            }
            (Some((v, _)), Some(cur)) if v < cur => {
                if !self.o.allow_downgrade {
                    return Err(self.s.fail("exclusion", &format!("{v} is older than the installed {cur}: add --allow-downgrade")));
                }
                if self.layout.release_info(&cur).is_some_and(|i| !i.rollback_to_previous) {
                    self.confirm("exclusion", &format!("{cur} doesn't allow going back: {v} can't read what {cur} wrote; install anyway? [y/N]"))?;
                }
            }
            _ => {}
        }
        self.s.ok("exclusion", "holding update/install.lock and update/state.lock");
        Ok(Held { _install: install, _state: state_lock, state, keep_all })
    }

    /// Decision 23: a broken state.json, set aside after a yes and rebuilt from the link and `releases/`.
    fn set_aside(&mut self, e: anyhow::Error) -> Go<(State, bool)> {
        let path = self.layout.state_json();
        if self.source.release.is_none() {
            return Err(self.s.fail("state", &format!("{e:#}: run `setup --local` from a release tarball to set {} aside", path.display())));
        }
        let attempt = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|v| v.get("attempt").is_some_and(|a| !a.is_null()));
        if attempt || self.systemd.is_active(UPDATE_UNIT) {
            return Err(self.s.fail("state", &format!("{e:#}; an update may be running: `dat worker update status`; stop `dat-worker-update` first")));
        }
        self.s.warn("state", &format!("{e:#}"));
        let aside = self.layout.update_dir().join(format!("state.json.broken-{}", unix_now()));
        self.confirm("state", &format!("set {} aside as {} and rebuild it from {}? [y/N]", path.display(),
            aside.display(), self.layout.home.display()))?;
        let moved = std::fs::rename(&path, &aside).with_context(|| format!("moving {} aside", path.display()));
        self.s.check("state", moved)?;
        let current = self.layout.current();
        let others: Vec<Release> = std::fs::read_dir(self.layout.releases()).into_iter().flatten().flatten()
            .filter_map(|e| Release::parse(e.file_name().to_str()?).ok())
            .filter(|r| Some(r) != current.as_ref())
            .collect();
        let st = State {
            root: Some(self.root.clone()),
            current: current.as_ref().map(Release::as_str),
            previous: if others.len() == 1 { Some(others[0].as_str()) } else { None },
            ..Default::default()
        };
        let written = state::write(self.layout, &st);
        self.s.check("state", written)?;
        let name = |v: &Option<String>| v.clone().unwrap_or_else(|| "none".into());
        self.s.ok("state", &format!("set aside as {}; rebuilt: current {}, previous {}{}", aside.display(), name(&st.current),
            name(&st.previous), if others.len() > 1 { "; this run keeps every release" } else { "" }));
        Ok((st, others.len() > 1))
    }

    /// Decision 20: this installation's `staging-local-<ns>-*` tags a killed run left.
    fn sweep(&mut self) {
        let prefix = format!("staging-local-{}-", namespace(self.layout));
        for image in SETUP_IMAGES {
            match self.docker.tags(image, &prefix) {
                Ok(tags) => drop_tags(self.docker, &tags.iter().map(|t| format!("{image}:{t}")).collect::<Vec<_>>()),
                Err(e) => self.s.warn("exclusion", &format!("couldn't list {image}'s staging tags: {e:#}")),
            }
        }
    }

    /// Step 2 (decision 12).
    pub(super) async fn which(&mut self) -> Go<Running> {
        let seen = which_daemon(&self.root, &self.worker).await;
        match self.s.check("daemon", seen)? {
            Seen::Old(text) => Err(self.s.fail("daemon", &text)),
            Seen::Silent => Err(self.s.fail("daemon", "the daemon didn't answer; run this again")),
            Seen::None(lock) => {
                self.s.ok("daemon", "none runs");
                drop(lock);
                Ok(Running::None)
            }
            Seen::Drainable => {
                self.s.ok("daemon", "running, with self-update");
                Ok(Running::Drainable)
            }
        }
    }
}
