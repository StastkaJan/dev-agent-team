use super::*;

impl Run<'_> {
    /// Step 3: the release copied into the layout, its images staged, the unit question asked.
    pub(super) async fn build_first(&mut self, state: &State, source_ctxs: Vec<Context>, staged: &Staged<'_>) -> Go<Built> {
        let (ctxs, which) = match self.source.release.clone() {
            Some((v, info)) => {
                self.s.run("release", &format!("copying {v} into {}", self.layout.release(&v).display()));
                let copied = copy_release(self.layout, &v, &self.source.asset_root, &info);
                self.s.check("release", copied)?;
                self.s.ok("release", &format!("{v} is in {}", self.layout.release(&v).display()));
                let ctxs = contexts(&Install::Layout { layout: self.layout.clone(), version: v.clone() });
                let ctxs = self.s.check("images", ctxs)?;
                // Decision 21: a re-run builds only the images whose live tag is wrong; step 5 retags the rest.
                let which = if state.current.as_deref() == Some(v.as_str().as_str()) {
                    let m = mismatched(self.docker, &ctxs, |i| i.to_string());
                    Some(self.s.check("images", m)?)
                } else {
                    None
                };
                (ctxs, which)
            }
            None => (source_ctxs, None),
        };
        let suffix = format!("local-{}-{}-{}", namespace(self.layout), unix_now(), std::process::id());
        let n = which.as_ref().map_or(ctxs.len(), Vec::len);
        if n > 0 {
            self.s.run("images", &format!("building {n} image(s) as <image>:staging-{suffix}"));
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (docker, root, ctxs_ref, steps) = (self.docker, &self.root, &ctxs, &mut self.s);
        let build = async move {
            let log = move |l: &str| {
                let _ = tx.send(l.to_string());
            };
            let mut record = |t: &str| {
                staged.add(t);
                Ok(())
            };
            stage(docker, root, ctxs_ref, &suffix, which.as_deref(), &mut record, &log).await
            // `log` (and `tx`) go here, which ends the forwarding below.
        };
        let forward = async {
            while let Some(l) = rx.recv().await {
                (steps.emit)(json!({"log": l}));
            }
        };
        let (built, ()) = tokio::join!(build, forward);
        self.s.check("images", built)?;
        self.s.ok("images", &if n > 0 { format!("{n} built") } else { "up to date".to_string() });
        // The unit question comes before step 4 stops anything: a no there leaves the worker as it was.
        let units = match &self.source.release {
            Some(_) => units(&self.root, &self.layout.current_dat(), Some(&self.layout.home)),
            None => units(&self.root, &self.source.exe, None),
        };
        let units = self.s.check("units", units)?;
        let differing = differing_units(&self.systemd.unit_dir(), &units);
        let differing = self.s.check("units", differing)?;
        let mode = if differing.is_empty() {
            Differing::Keep
        } else {
            for (name, old, new) in &differing {
                self.s.info("units", &format!("{name} differs:\n--- now ---\n{old}--- becomes ---\n{new}"));
            }
            self.confirm("units", "replace these units? [y/N]")?;
            Differing::Replace
        };
        Ok(Built { ctxs, units, mode })
    }

    /// A re-run with nothing to do: the source is the installed release, nothing was built, every live and retained
    /// tag is right, the units are as written and running, and step 5 would change no state. Then, if the running
    /// daemon's hello names `v`, steps 4-5 are skipped (no restart for the laptops). `Some(v)` when so. A checkout
    /// is never a no-op (its hello names no release to compare).
    pub(super) fn up_to_date(&self, st: &State, built: &Built, staged: &Staged<'_>) -> Option<Release> {
        let (v, _) = self.source.release.as_ref()?;
        let installed = st.current.as_deref() == Some(v.as_str().as_str()) && self.layout.current().as_ref() == Some(v)
            && st.root.as_deref() == Some(self.root.as_path()) && st.repair.is_none() && !st.failed.contains_key(&v.as_str());
        let right = |tag: &str, digest: &str| self.docker.label(tag).ok().flatten().as_deref() == Some(digest);
        let images = staged.list().is_empty()
            && built.ctxs.iter().all(|c| right(&c.image, &c.digest) && right(&format!("{}:{}", c.image, v.image_tag()), &c.digest));
        let written = |name: &str| std::fs::read_to_string(self.systemd.unit_dir().join(name)).ok();
        let units = built.units.iter().all(|(name, text)| written(name).as_ref() == Some(text))
            && [DAEMON_UNIT, CONNECTOR_UNIT].iter().all(|u| self.systemd.is_active(u));
        (installed && images && units).then(|| v.clone())
    }
}
