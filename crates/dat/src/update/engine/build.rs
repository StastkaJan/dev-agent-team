use super::*;

impl Updater {
    /// Step 2 with its retries (decision 6); `true` once the attempt moved to `draining`.
    pub(super) async fn build_step(self: &Arc<Self>, id: &str, cancel: &Cancel) -> anyhow::Result<bool> {
        let Some(a) = self.open(id)? else { return Ok(false) };
        let to = Release::parse(&a.to)?;
        let ctxs = match stage::contexts(&Install::Layout { layout: self.layout.clone(), version: to.clone() }) {
            Ok(c) => c,
            Err(e) if self.due(&a, Work::Build).is_none() => {
                self.end(id, End::Fail(format!("release {to} can't be built here: {e:#}"))).await?;
                return Ok(false);
            }
            Err(_) => vec![],
        };
        let mut delay = self.tuning.retry_first;
        let mut last: Option<String> = None;
        loop {
            let Some(a) = self.open(id)? else { return Ok(false) };
            if let Some(end) = self.due(&a, Work::Build) {
                return self.end_step(id, end).await;
            }
            let which = match self.to_build(&a, &to, &ctxs) {
                Ok(w) => w,
                Err(e) => {
                    self.note_error(id, format!("{e:#}")).await?;
                    self.back_off(&mut delay).await;
                    continue;
                }
            };
            if which.is_empty() {
                return self.advance(id, Step::Draining).await;
            }
            let ring = Arc::new(Mutex::new(Ring::default()));
            let unrecorded = Arc::new(AtomicBool::new(false));
            let r = {
                let (me, rid, rr, un) = (self.clone(), id.to_string(), ring.clone(), unrecorded.clone());
                let mut record = move |tag: &str| -> anyhow::Result<()> {
                    *rr.lock().unwrap() = Ring { image: tag.rsplit_once(':').map_or(tag, |(i, _)| i).to_string(), lines: VecDeque::new() };
                    let r = me.record_staged(&rid, tag);
                    un.store(r.is_err(), Ordering::SeqCst);
                    r
                };
                let re = ring.clone();
                let emit = move |line: &str| {
                    let mut r = re.lock().unwrap();
                    if r.lines.len() == RING {
                        r.lines.pop_front();
                    }
                    r.lines.push_back(line.to_string());
                };
                stage::stage(&*self.docker, &self.root, &ctxs, &a.id, Some(&which), &mut record, &emit).await
            };
            let Err(e) = r else { return self.advance(id, Step::Draining).await };
            if cancel.stopped() || self.open(id)?.is_none() {
                return Ok(false);
            }
            if unrecorded.load(Ordering::SeqCst) {
                // The tag couldn't be put on record (state.lock, state.json): nothing was built, nothing to classify.
                return Err(e);
            }
            let (image, lines) = {
                let r = ring.lock().unwrap();
                (r.image.clone(), r.lines.iter().cloned().collect::<Vec<_>>())
            };
            let line = lines.iter().rev().find(|l| !l.trim().is_empty()).map_or_else(|| format!("{e:#}"), |l| l.trim().to_string());
            let why = format!("image {image} failed to build: {line}");
            if network(&lines) {
                self.note_error(id, why).await?;
                self.back_off(&mut delay).await;
                continue;
            }
            match last.replace(why.clone()) {
                Some(prev) if prev == why => {
                    self.end(id, End::Fail(why)).await?;
                    return Ok(false);
                }
                // The first failure is retried at once.
                None => self.note_error(id, why).await?,
                Some(_) => {
                    self.note_error(id, why).await?;
                    self.back_off(&mut delay).await;
                }
            }
        }
    }

    /// The images step 2 still has to stage: for a return to `previous`, those whose `:dat-<to>` doesn't carry its
    /// label; of the rest, those not staged by this attempt with the right label (a resumed attempt reuses them).
    fn to_build(&self, a: &Attempt, to: &Release, ctxs: &[crate::worker::setup::Context]) -> anyhow::Result<Vec<String>> {
        let back = if a.back { stage::mismatched(&*self.docker, ctxs, |i| format!("{i}:{}", to.image_tag()))? } else { vec![] };
        let mut which = vec![];
        for c in ctxs {
            if a.back && !back.contains(&c.image) {
                continue;
            }
            let tag = format!("{}:staging-{}", c.image, a.id);
            if !a.staged.contains(&tag) || self.docker.label(&tag)?.as_deref() != Some(c.digest.as_str()) {
                which.push(c.image.clone());
            }
        }
        Ok(which)
    }

    /// Decision 8: a staging tag is on record before its build starts. Errors when the attempt isn't open any more.
    /// `stage` calls it synchronously from the driver: on the connector's multi-thread runtime (`#[tokio::main]`) the
    /// wait for state.lock runs in `block_in_place`, so it never stalls a worker's other tasks; a current-thread
    /// runtime can't hand its thread over and waits in place.
    fn record_staged(&self, id: &str, tag: &str) -> anyhow::Result<()> {
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => tokio::task::block_in_place(|| self.record_locked(id, tag)),
            _ => self.record_locked(id, tag),
        }
    }

    fn record_locked(&self, id: &str, tag: &str) -> anyhow::Result<()> {
        let _held = state::lock(&self.layout, self.running.lock_wait())?;
        let mut s = state::read(&self.layout)?;
        match s.attempt.as_mut() {
            Some(a) if a.id == id && a.step == Step::Building => {
                if !a.staged.iter().any(|t| t == tag) {
                    a.staged.push(tag.to_string());
                    state::write(&self.layout, &s)?;
                }
                Ok(())
            }
            _ => anyhow::bail!("attempt {id} is not building any more"),
        }
    }
}
