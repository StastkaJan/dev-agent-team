use super::*;

impl Updater {
    /// Step 1 with its retries; `true` once the attempt moved to `building`.
    pub(super) async fn fetch_step(self: &Arc<Self>, id: &str, cancel: &Cancel) -> anyhow::Result<bool> {
        let mut delay = self.tuning.retry_first;
        loop {
            let Some(a) = self.open(id)? else { return Ok(false) };
            if let Some(end) = self.due(&a, Work::Download) {
                return self.end_step(id, end).await;
            }
            match self.download(&a, cancel).await {
                Ok(Got::Ready) => return self.advance(id, Step::Building).await,
                Ok(Got::Gone) => return Ok(false),
                Ok(Got::End(end)) => return self.end_step(id, end).await,
                // A cancelled download is never a failure (R2a): whoever stopped the driver ends the attempt.
                Err(_) if cancel.stopped() => return Ok(false),
                Err(why) => {
                    self.note_error(id, why).await?;
                    self.back_off(&mut delay).await;
                }
            }
        }
    }

    /// Decision 25: a verified `releases/<to>` is reused; else the manifest, the policy, the tarball, the rename.
    async fn download(self: &Arc<Self>, a: &Attempt, cancel: &Cancel) -> Result<Got, String> {
        let to = Release::parse(&a.to).map_err(|e| format!("{e:#}"))?;
        if let Some(info) = self.layout.release_info(&to).filter(|i| Release::parse(&i.version).is_ok_and(|v| v == to)) {
            // A half-written partial of this attempt (a run killed before an earlier rename) goes now.
            let _ = std::fs::remove_dir_all(self.layout.partial(&to, &a.id));
            return Ok(self.policy(a, &to, &info).map_or(Got::Ready, Got::End));
        }
        let settings = self.settings();
        if let Some(p) = &settings.problem {
            // Never the default source in place of the configured one: transient until the owner fixes it.
            return Err(format!("the worker profile's update settings are wrong: {p}"));
        }
        let partial = self.layout.partial(&to, &a.id);
        let cancel = cancel.fresh();
        let cut = |cut: Cut| {
            let _ = std::fs::remove_dir_all(&partial);
            Got::End(match cut {
                Cut::Time => End::Fail(format!("couldn't download {to} within {} h", hours(self.tuning.give_up))),
                Cut::AutoOff => End::AutoOff,
            })
        };
        let m = match self.bounded(a, &cancel, fetch_manifest(&*self.fetch, &settings.source, &to, &self.keys, &partial)).await {
            Err(c) => return Ok(cut(c)),
            Ok(Ok(m)) => m,
            Ok(Err(e)) => return classify(&to, &e),
        };
        if let Some(end) = self.policy(a, &to, &ReleaseInfo::from(&m)) {
            let _ = std::fs::remove_dir_all(&partial);
            return Ok(Got::End(end));
        }
        match self.bounded(a, &cancel, fetch_release(&*self.fetch, &settings.source, &m, &partial, cancel.clone())).await {
            Err(c) => return Ok(cut(c)),
            Ok(Ok(())) => {}
            Ok(Err(e)) => return classify(&to, &e),
        }
        // Under state.lock, and only while the attempt is still open: a superseding request's retention ran under
        // the same lock, so a release renamed after it would never be removed.
        let id = a.id.clone();
        self.locked(move |me, s| {
            if !s.attempt.as_ref().is_some_and(|a| a.id == id && a.step == Step::Fetching) {
                let _ = std::fs::remove_dir_all(&partial);
                return Ok(Ok(Got::Gone));
            }
            let dest = me.layout.release(&to);
            let local = |e: std::io::Error| format!("moving the release into {}: {e}", dest.display());
            match std::fs::remove_dir_all(&dest) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Ok(Err(local(e))),
                _ => {}
            }
            Ok(std::fs::rename(&partial, &dest).map(|()| Got::Ready).map_err(local))
        })
        .await
        .map_err(|e| format!("{e:#}"))?
    }

    /// The release's own policy, before its tarball is fetched (decision 16; round-1 cd-M4).
    fn policy(&self, a: &Attempt, to: &Release, info: &ReleaseInfo) -> Option<End> {
        if a.by == By::Controller && !info.auto {
            return Some(End::Manual(format!("{to} must be installed by its owner (auto: false)")));
        }
        attempt::installable(&info.min_updater, self.own_release().as_ref())
            .err()
            .map(|why| End::Manual(format!("install {to} by hand: `dat worker setup --local` from its tarball ({why})")))
    }
}

/// A download error: `Transient` → `Err(text)` (retried); `Rejected` ends the attempt, `UnknownKey` as manual.
fn classify(to: &Release, e: &anyhow::Error) -> Result<Got, String> {
    match e.downcast_ref::<FetchError>() {
        Some(FetchError::Rejected(why)) => Ok(Got::End(if matches!(e.downcast_ref::<Refused>(), Some(Refused::UnknownKey(_))) {
            End::Manual(format!("{to} is signed with a key this release doesn't know: install it by hand (`dat worker setup --local` from its tarball)"))
        } else {
            End::Fail(why.clone())
        })),
        Some(FetchError::Transient(why)) => Err(why.clone()),
        None => Err(format!("{e:#}")),
    }
}
