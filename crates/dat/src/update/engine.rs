//! The update engine (spec §9.4 steps 1-2): `request` starts, supersedes, upgrades or cancels an attempt under
//! `state.lock`; one driver task per open attempt downloads the release and stages its images.

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use tokio::sync::mpsc;

use super::attempt::{self, Begun, Request};
use super::drain::Drain;
use super::fetch::{fetch_manifest, fetch_release, Fetch, FetchError};
use super::install;
use super::layout::{Install, Layout};
use super::manifest::{Refused, ReleaseInfo};
use super::settings;
use super::stage;
use super::state::{self, Attempt, By, State, Step};
use super::sys::{Docker, Systemd};
use super::version::Release;

/// How long a request or a step waits for `state.lock`.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// Output lines kept per build for the failure's classification (decision 6).
const RING: usize = 50;

/// The engine's timings (decision 7, spec §9.4 step 5).
#[derive(Clone, Copy, Debug)]
pub struct UpdateTuning {
    pub retry_first: Duration,
    pub retry_max: Duration,
    /// The transient bound, counted from `started_at` with `Updater::now`.
    pub give_up: Duration,
    #[allow(dead_code)] // used by Task 4
    pub health: Duration,
    pub poll: Duration,
}

impl Default for UpdateTuning {
    fn default() -> UpdateTuning {
        UpdateTuning {
            retry_first: Duration::from_secs(30),
            retry_max: Duration::from_secs(30 * 60),
            give_up: Duration::from_secs(6 * 3600),
            health: Duration::from_secs(120),
            poll: Duration::from_secs(1),
        }
    }
}

/// The worker's updater: one per connector.
#[allow(dead_code)] // used by Task 4 and R2d
pub struct Updater {
    /// The state root (`update:` in its worker profile).
    pub root: PathBuf,
    pub layout: Layout,
    /// What runs this updater (its own release, for `min_updater`).
    pub install: Install,
    pub docker: Arc<dyn Docker>,
    pub systemd: Arc<dyn Systemd>,
    pub fetch: Arc<dyn Fetch>,
    pub keys: Vec<minisign_verify::PublicKey>,
    pub tuning: UpdateTuning,
    /// Unix seconds (tests: a settable clock).
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// The engine's own state; `Running::default()`.
    pub running: Running,
}

/// What the engine keeps between calls: the driver, the drain slot (decision 21), the apply relaunch count.
#[derive(Default)]
#[allow(dead_code)] // the drain slot and the relaunch count are used by Task 4
pub struct Running {
    driver: Mutex<Option<Driver>>,
    /// Decision 21: written only by the driver; `request`, `fail`, `manual` and `abandon` `take()` it.
    drain: Mutex<Option<(String, Drain)>>,
    relaunches: AtomicU32,
    generation: AtomicU64,
    /// The driver returns before running this step (Task 3's tests stop at `Draining`).
    #[cfg(test)]
    stop_before: Option<Step>,
    /// Shortens the state.lock wait (0: `LOCK_WAIT`).
    #[cfg(test)]
    lock_wait_ms: AtomicU64,
    /// Local errors the driver backed off from.
    #[cfg(test)]
    errors: AtomicU32,
}

impl Running {
    fn lock_wait(&self) -> Duration {
        #[cfg(test)]
        if let ms @ 1.. = self.lock_wait_ms.load(Ordering::SeqCst) {
            return Duration::from_millis(ms);
        }
        LOCK_WAIT
    }
}

/// A driver's stop signal and the cancel flag of its fetch in flight. `stop` (supersede, cancel, `finish`) marks the
/// driver stopped and sets the fetch's flag; a watcher's cut sets only the fetch's flag, so the driver goes on to end
/// the attempt (and retries that ending on a local error). Each fetch try gets a fresh flag under the same mutex, so
/// a stop never misses the fetch that runs.
#[derive(Default)]
struct Cancel {
    stopped: AtomicBool,
    fetch: Mutex<Arc<AtomicBool>>,
}

impl Cancel {
    fn stop(&self) {
        let fetch = self.fetch.lock().unwrap();
        self.stopped.store(true, Ordering::SeqCst);
        fetch.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// The flag for the next fetch: already set when the driver was stopped.
    fn fresh(&self) -> Arc<AtomicBool> {
        let mut fetch = self.fetch.lock().unwrap();
        *fetch = Arc::new(AtomicBool::new(self.stopped()));
        fetch.clone()
    }
}

/// The open attempt's driver task.
#[allow(dead_code)] // `upgrade` is read by Task 4's driver
struct Driver {
    id: String,
    generation: u64,
    abort: tokio::task::AbortHandle,
    /// Stopped before the task is aborted (R2a decision 16: a running unpack removes its own partial).
    cancel: Arc<Cancel>,
    /// Decision 10: an optional drain became needed.
    upgrade: mpsc::UnboundedSender<()>,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // used by R2d
pub enum Outcome {
    Started(Attempt),
    Upgraded(Attempt),
    Same(Attempt),
    Cancelled(Attempt),
}

/// How the engine ends an open attempt (spec §9.4 "Failed", "Superseded"; decision 16).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum End {
    Fail(String),
    Manual(String),
    Abandon,
}

/// Why a bounded fetch was cut (decision 7).
enum Cut {
    Time,
    AutoOff,
}

/// What a download try came to: the release is in place, or the attempt ends; `Err` is a transient error.
enum Got {
    Ready,
    End(End),
    /// The attempt isn't open any more (superseded meanwhile): nothing to do.
    Gone,
}

#[derive(Clone, Copy)]
enum Work {
    Download,
    Build,
}

/// Decision 6's network causes, matched case-insensitively.
const NETWORK: &[&str] = &["temporary failure resolving", "could not resolve", "tls handshake timeout", "toomanyrequests", "i/o timeout",
    "connection refused", "connection reset", "http 502", "http 503", "http 504", "failed to fetch", "network is unreachable", "unexpected eof"];

/// Decision 6: a build failure whose output names a network cause is transient.
fn network(lines: &[String]) -> bool {
    lines.iter().any(|l| {
        let low = l.to_ascii_lowercase();
        let padded = format!(" {low} ");
        NETWORK.iter().any(|n| low.contains(n)) || [" 502 ", " 503 ", " 504 "].iter().any(|c| padded.contains(c))
    })
}

/// `<unix seconds>-<8 hex>` (decision 5).
fn new_id(now: i64) -> String {
    let mut b = [0u8; 4];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        b = (nanos ^ std::process::id()).to_le_bytes();
    }
    format!("{}-{:08x}", now.max(0), u32::from_le_bytes(b))
}

/// `min_updater` against the updater's release (the text `Manifest::installable_by` gives).
fn installable(min_updater: &str, updater: Option<&Release>) -> Result<(), String> {
    let Some(updater) = updater else { return Err("this dat is a development build, which installs no release".into()) };
    match Release::parse(min_updater) {
        Ok(min) if min <= *updater => Ok(()),
        _ => Err(format!("needs an updater of {min_updater} or newer; this worker's is {updater}")),
    }
}

fn hours(d: Duration) -> u64 {
    d.as_secs() / 3600
}

/// The last `RING` output lines of the build that runs now, and its image.
#[derive(Default)]
struct Ring {
    image: String,
    lines: VecDeque<String>,
}

impl Updater {
    /// Under `state.lock` (on a blocking thread): `attempt::begin`; for a superseded, cancelled or abandoned attempt
    /// its driver is stopped (cancel flag, abort, drain slot cleared), its staging tags and partial dropped and
    /// `retain` run; state.json written; the new attempt's driver started, or the running one told of the upgrade
    /// (decision 10). `Err` is the refusal text (an abandoned attempt: "automatic updates are off").
    #[allow(dead_code)] // used by R2d
    pub async fn request(self: &Arc<Self>, req: Request) -> Result<Outcome, String> {
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        tokio::task::spawn_blocking(move || {
            let _held = state::lock(&me.layout, me.running.lock_wait()).map_err(|e| format!("{e:#}"))?;
            me.request_locked(&rt, &req)
        })
        .await
        .map_err(|e| format!("the update request failed: {e}"))?
    }

    /// `request` with `state::try_lock`: `Ok(None)` when the lock is held (R2d's hello never waits on it).
    #[allow(dead_code)] // used by R2d
    pub async fn try_request(self: &Arc<Self>, req: Request) -> Result<Option<Outcome>, String> {
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        tokio::task::spawn_blocking(move || match state::try_lock(&me.layout).map_err(|e| format!("{e:#}"))? {
            None => Ok(None),
            Some(_held) => me.request_locked(&rt, &req).map(Some),
        })
        .await
        .map_err(|e| format!("the update request failed: {e}"))?
    }

    fn request_locked(self: &Arc<Self>, rt: &tokio::runtime::Handle, req: &Request) -> Result<Outcome, String> {
        let mut s = state::read(&self.layout).map_err(|e| format!("{e:#}"))?;
        let before = s.clone();
        let settings = settings::read(&self.root);
        let now = (self.now)();
        let begun = attempt::begin(&mut s, &self.layout, &settings, req, now, || new_id(now))?;
        if s != before {
            state::write(&self.layout, &s).map_err(|e| format!("{e:#}"))?;
        }
        let ended = match &begun {
            Begun::Started { superseded, .. } => superseded.clone(),
            Begun::Cancelled(a) | Begun::Abandoned(a) => Some(a.clone()),
            Begun::Upgraded(_) | Begun::Same(_) => None,
        };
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
            Begun::Abandoned(_) => Err("automatic updates are off".into()),
        }
    }

    /// Decision 9/21: cancel flag first, then abort, then the drain slot.
    fn stop_driver(&self, id: &str) {
        if let Some(d) = self.running.driver.lock().unwrap().take_if(|d| d.id == id) {
            d.cancel.stop();
            d.abort.abort();
        }
        drop(self.running.drain.lock().unwrap().take_if(|d| d.0 == id));
    }

    /// An ended attempt's leftovers, under `state.lock`: its recorded staging tags, its partial, and every release
    /// that is neither `current`, `previous` nor the open attempt's target (decision 25).
    fn clean_up(&self, a: &Attempt, s: &State) {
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
    fn start_driver(self: &Arc<Self>, rt: &tokio::runtime::Handle, id: &str) {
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

    /// The attempt's steps from its current one; ends at `Draining` (Task 4 goes on), or in fail/manual/abandon.
    async fn drive(self: Arc<Self>, id: String, generation: u64, cancel: Arc<Cancel>, _upgrades: mpsc::UnboundedReceiver<()>) {
        self.steps(&id, &cancel).await;
        let mut slot = self.running.driver.lock().unwrap();
        if slot.as_ref().is_some_and(|d| d.generation == generation) {
            *slot = None;
        }
    }

    /// Runs the steps until the attempt leaves the driver's hands. A local error (state.lock held too long, an
    /// unreadable state.json, a docker query) never ends the driver: it is noted in `last_error` when possible and
    /// the step is retried after a backoff; each step's own check of the 6 h bound still fails the attempt.
    async fn steps(self: &Arc<Self>, id: &str, cancel: &Cancel) {
        let mut delay = self.tuning.retry_first;
        loop {
            match self.step(id, cancel).await {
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
    async fn step(self: &Arc<Self>, id: &str, cancel: &Cancel) -> anyhow::Result<bool> {
        let Some(a) = self.open(id)? else { return Ok(false) };
        #[cfg(test)]
        if self.running.stop_before == Some(a.step) {
            return Ok(false);
        }
        match a.step {
            Step::Fetching => self.fetch_step(id, cancel).await,
            Step::Building => self.build_step(id, cancel).await,
            _ => Ok(false),
        }
    }

    /// Attempt `id` while it is open in `fetching`, `building` or `draining`.
    fn open(&self, id: &str) -> anyhow::Result<Option<Attempt>> {
        let s = state::read(&self.layout)?;
        Ok(s.attempt.filter(|a| a.id == id && matches!(a.step, Step::Fetching | Step::Building | Step::Draining)))
    }

    /// `f` on the state under `state.lock`, on a blocking thread.
    async fn locked<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&Updater, &mut State) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || {
            let _held = state::lock(&me.layout, me.running.lock_wait())?;
            let mut s = state::read(&me.layout)?;
            f(&me, &mut s)
        })
        .await
        .context("an update step's state change failed")?
    }

    /// For callers other than the driver: stops attempt `id`'s driver (cancel flag, abort, drain slot) and ends it
    /// with `how`; `false` when it wasn't open any more.
    #[allow(dead_code)] // used by Task 4
    pub(crate) async fn finish(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        self.stop_driver(id);
        self.end(id, how).await
    }

    /// The driver's own ending (it must not abort itself; others call `finish`). Ends attempt `id` (when it is still open) and cleans up after it; `false` when it wasn't open any more.
    async fn end(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        let id = id.to_string();
        self.locked(move |me, s| {
            let ended = match &how {
                End::Fail(why) => attempt::fail(s, &id, why),
                End::Manual(why) => attempt::manual(s, &id, why),
                End::Abandon => attempt::abandon(s, &id),
            };
            let Some(a) = ended else { return Ok(false) };
            state::write(&me.layout, s)?;
            drop(me.running.drain.lock().unwrap().take_if(|d| d.0 == id));
            me.clean_up(&a, s);
            eprintln!("update: attempt {id} to {} ended: {how:?}", a.to);
            Ok(true)
        })
        .await
    }

    /// Moves attempt `id` to `step` (clearing its `last_error`); `false` when it isn't open any more.
    async fn advance(self: &Arc<Self>, id: &str, step: Step) -> anyhow::Result<bool> {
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
    async fn note_error(self: &Arc<Self>, id: &str, why: String) -> anyhow::Result<()> {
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
    fn due(&self, a: &Attempt, work: Work) -> Option<End> {
        if attempt::out_of_time(a, (self.now)(), self.tuning.give_up) {
            let last = a.last_error.as_deref().map(|e| format!(": {e}")).unwrap_or_default();
            let h = hours(self.tuning.give_up);
            return Some(End::Fail(match work {
                Work::Download => format!("couldn't download {} for {h} h{last}", a.to),
                Work::Build => format!("couldn't build images for {h} h{last}"),
            }));
        }
        (a.by == By::Controller && !settings::read(&self.root).auto).then_some(End::Abandon)
    }

    /// Decision 7: `fut` raced against a watcher of the bound (and of `update.auto` for a controller's attempt),
    /// which sets `cancel` before the future is dropped.
    async fn bounded<T>(&self, a: &Attempt, cancel: &AtomicBool, fut: impl Future<Output = T>) -> Result<T, Cut> {
        let watch = async {
            loop {
                let cut = if attempt::out_of_time(a, (self.now)(), self.tuning.give_up) {
                    Some(Cut::Time)
                } else if a.by == By::Controller && !settings::read(&self.root).auto {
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
    async fn back_off(&self, delay: &mut Duration) {
        tokio::time::sleep(*delay).await;
        *delay = (*delay * 2).min(self.tuning.retry_max);
    }

    /// Step 1 with its retries; `true` once the attempt moved to `building`.
    async fn fetch_step(self: &Arc<Self>, id: &str, cancel: &Cancel) -> anyhow::Result<bool> {
        let mut delay = self.tuning.retry_first;
        loop {
            let Some(a) = self.open(id)? else { return Ok(false) };
            if let Some(end) = self.due(&a, Work::Download) {
                self.end(id, end).await?;
                return Ok(false);
            }
            match self.download(&a, cancel).await {
                Ok(Got::Ready) => return self.advance(id, Step::Building).await,
                Ok(Got::Gone) => return Ok(false),
                Ok(Got::End(end)) => {
                    self.end(id, end).await?;
                    return Ok(false);
                }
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
        let settings = settings::read(&self.root);
        let partial = self.layout.partial(&to, &a.id);
        let cancel = cancel.fresh();
        let cut = |cut: Cut| {
            let _ = std::fs::remove_dir_all(&partial);
            Got::End(match cut {
                Cut::Time => End::Fail(format!("couldn't download {to} within {} h", hours(self.tuning.give_up))),
                Cut::AutoOff => End::Abandon,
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
        let own = match &self.install {
            Install::Layout { version, .. } => Some(version.clone()),
            Install::Checkout { .. } => super::version::this(),
        };
        installable(&info.min_updater, own.as_ref())
            .err()
            .map(|why| End::Manual(format!("install {to} by hand: `dat worker setup --local` from its tarball ({why})")))
    }

    /// Step 2 with its retries (decision 6); `true` once the attempt moved to `draining`.
    async fn build_step(self: &Arc<Self>, id: &str, cancel: &Cancel) -> anyhow::Result<bool> {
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
                self.end(id, end).await?;
                return Ok(false);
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


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use crate::update::fetch::release_url;
    use crate::update::manifest::{ReleaseInfo, MANIFEST};
    use crate::update::state::{By, Mode};
    use crate::update::testing::{publish_release, tree, Clock, FakeDocker, FakeFetch, FakeSystemd, TestKey};
    use crate::worker::status::SETUP_IMAGES;

    const SRC: &str = "https://mirror.example/releases";
    const POLICY: &str = r#"{"min_updater": "0.1.0"}"#;
    const NOT_AUTO: &str = r#"{"min_updater": "0.1.0", "not_auto": {"0.2.0": "x"}}"#;
    const NET: &str = "W: Failed to fetch http://deb.debian.org/debian/dists/bookworm/InRelease  Temporary failure resolving 'deb.debian.org'";
    const T0: i64 = 1_000_000;
    const SIX_H: Duration = Duration::from_secs(6 * 3600);

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    struct Fx {
        _d: tempfile::TempDir,
        up: Arc<Updater>,
        fetch: Arc<FakeFetch>,
        docker: Arc<FakeDocker>,
        clock: Clock,
        key: TestKey,
        layout: Layout,
        root: PathBuf,
    }

    /// Installs release `r` into the layout (tree and release.json) and gives every setup image its `:dat-<r>`
    /// tag, labelled right.
    fn install(l: &Layout, d: &FakeDocker, r: &str, policy: &str) {
        let at = l.asset_root(&v(r));
        tree(&at);
        std::fs::write(at.join("release/policy.json"), policy).unwrap();
        let info = ReleaseInfo { version: r.into(), proto: crate::worker::proto::VERSION, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
        std::fs::write(l.release(&v(r)).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        for c in stage::contexts(&Install::Layout { layout: l.clone(), version: v(r) }).unwrap() {
            d.put(&format!("{}:dat-{r}", c.image), &c.digest);
        }
    }

    fn fixture_with(previous: Option<&str>) -> Fx {
        let d = tempfile::tempdir().unwrap();
        let (home, root) = (d.path().join("home"), d.path().join("root"));
        std::fs::create_dir_all(&root).unwrap();
        let layout = Layout { home };
        let docker = Arc::new(FakeDocker::new());
        install(&layout, &docker, "0.1.0", POLICY);
        for i in SETUP_IMAGES {
            docker.tag(&format!("{i}:dat-0.1.0"), i).unwrap();
        }
        if let Some(p) = previous {
            install(&layout, &docker, p, POLICY);
        }
        layout.swap_current(&v("0.1.0")).unwrap();
        let s = State { root: Some(root.clone()), current: Some("0.1.0".into()), previous: previous.map(Into::into), ..Default::default() };
        state::write(&layout, &s).unwrap();
        profile(&root, "");
        let (fetch, key, clock) = (Arc::new(FakeFetch::new()), TestKey::new(), Clock::new(T0));
        publish_release(&fetch, SRC, &key, "0.2.0", POLICY);
        let up = Updater {
            root: root.clone(),
            layout: layout.clone(),
            install: Install::Layout { layout: layout.clone(), version: v("0.1.0") },
            docker: docker.clone(),
            systemd: Arc::new(FakeSystemd::new(d.path().join("units"))),
            fetch: fetch.clone(),
            keys: vec![key.public.clone()],
            tuning: UpdateTuning::fast(),
            now: clock.reader(),
            running: Running { stop_before: Some(Step::Draining), ..Default::default() },
        };
        Fx { _d: d, up: Arc::new(up), fetch, docker, clock, key, layout, root }
    }

    fn fixture() -> Fx {
        fixture_with(None)
    }

    /// The worker profile's `update:` with `extra` lines below the source.
    fn profile(root: &Path, extra: &str) {
        let p = root.join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, format!("update:\n  source: {SRC}\n{extra}")).unwrap();
    }

    fn req(to: &str, by: By) -> Request {
        Request { to: v(to), by, mode: Mode::Optional, allow_downgrade: false }
    }

    impl Fx {
        fn state(&self) -> State {
            state::read(&self.layout).unwrap()
        }

        /// Polls state.json (10 ms) until `f` holds; panics after 10 s.
        async fn until(&self, what: &str, f: impl Fn(&State) -> bool) -> State {
            for _ in 0..1000 {
                let s = self.state();
                if f(&s) {
                    return s;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never {what}: {:?}", self.state());
        }

        async fn until_step(&self, step: Step) -> Attempt {
            self.until(&format!("{step:?}"), |s| s.attempt.as_ref().is_some_and(|a| a.step == step)).await.attempt.unwrap()
        }

        async fn until_ended(&self) -> State {
            self.until("ended", |s| s.attempt.is_none()).await
        }

        async fn until_asked(&self, url: &str) {
            for _ in 0..1000 {
                if self.fetch.asked.lock().unwrap().iter().any(|u| u == url) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            panic!("{url} never asked");
        }

        async fn start(&self, r: Request) -> Attempt {
            match self.up.request(r).await {
                Ok(Outcome::Started(a)) => a,
                other => panic!("{other:?}"),
            }
        }

        /// Image id of every live and retained tag.
        fn kept(&self) -> Vec<(String, Option<String>)> {
            let tags = SETUP_IMAGES.iter().flat_map(|i| [i.to_string(), format!("{i}:dat-0.1.0")]);
            tags.map(|t| (t.clone(), self.docker.id(&t).unwrap())).collect()
        }

        fn staging(&self, id: &str) -> Vec<String> {
            self.docker.tags.lock().unwrap().keys().filter(|t| t.ends_with(&format!(":staging-{id}"))).cloned().collect()
        }

        fn any_staging(&self) -> Vec<String> {
            self.docker.tags.lock().unwrap().keys().filter(|t| t.contains(":staging-")).cloned().collect()
        }

        fn builds(&self) -> Vec<String> {
            self.docker.calls.lock().unwrap().iter().filter_map(|c| c.strip_prefix("build ")).map(str::to_owned).collect()
        }

        fn releases(&self) -> Vec<String> {
            let mut n: Vec<_> = std::fs::read_dir(self.layout.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            n.sort();
            n
        }

        fn url(&self, version: &str, file: &str) -> String {
            release_url(SRC, &v(version), file)
        }

        fn tarball_url(&self, version: &str) -> String {
            self.url(version, &format!("dev-agent-team-v{version}-linux-x86_64.tar.gz"))
        }

        /// Writes `attempt` into state.json and starts its driver (a restarted connector resuming it).
        fn resume(&self, a: Attempt) {
            let mut s = self.state();
            s.attempt = Some(a.clone());
            state::write(&self.layout, &s).unwrap();
            self.up.start_driver(&tokio::runtime::Handle::current(), &a.id);
        }
    }

    fn open(id: &str, step: Step, started_at: i64) -> Attempt {
        Attempt { id: id.into(), to: "0.2.0".into(), from: "0.1.0".into(), step, mode: Mode::Optional, by: By::Controller, started_at,
            staged: vec![], back: false, waiting_for: None, last_error: None }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_download_and_build_reach_draining_with_nothing_live_touched() {
        let fx = fixture();
        let kept = fx.kept();
        let a = fx.start(req("0.2.0", By::Controller)).await;
        assert_eq!((a.step, a.started_at), (Step::Fetching, T0));
        let a = fx.until_step(Step::Draining).await;
        assert!(fx.layout.release(&v("0.2.0")).join("release.json").is_file());
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"], "no partial left");
        assert_eq!(a.staged.len(), 5, "{:?}", a.staged);
        let mut built = fx.staging(&a.id);
        built.sort();
        let mut staged = a.staged.clone();
        staged.sort();
        assert_eq!(built, staged);
        let ctxs = stage::contexts(&Install::Layout { layout: fx.layout.clone(), version: v("0.2.0") }).unwrap();
        for c in &ctxs {
            assert_eq!(fx.docker.label(&format!("{}:staging-{}", c.image, a.id)).unwrap().as_deref(), Some(c.digest.as_str()));
        }
        assert_eq!(fx.kept(), kept);
        assert!(fx.state().failed.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_bad_signature_fails_at_once_and_marks_the_version() {
        let fx = fixture();
        // Our key over other bytes: a trusted key id with a bad signature.
        fx.fetch.put(&fx.url("0.2.0", "dat-release.json.minisig"), fx.key.sign(b"something else").into_bytes());
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert!(s.failed["0.2.0"].contains("signature"), "{:?}", s.failed);
        assert!(s.manual.is_empty());
        assert_eq!(fx.releases(), ["0.1.0"]);
        assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_source_is_retried_then_fails_after_six_hours() {
        let fx = fixture();
        fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
        fx.start(req("0.2.0", By::Controller)).await;
        let a = fx.until("a last_error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await.attempt.unwrap();
        assert!(a.last_error.unwrap().contains("connection refused"));
        fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
        fx.clock.advance(SIX_H + Duration::from_secs(1));
        let s = fx.until_ended().await;
        let why = &s.failed["0.2.0"];
        assert!(why.starts_with("couldn't download 0.2.0") && why.contains("connection refused"), "{why}");
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_deterministic_build_failure_after_two_images_fails_cleanly() {
        let fx = fixture();
        let kept = fx.kept();
        let line = "E: Package 'nope' has no installation candidate";
        fx.docker.fail_next("dat/proxy", &[line, line]);
        let a = fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert_eq!(s.failed["0.2.0"], format!("image dat/proxy failed to build: {line}"));
        assert_eq!(fx.builds().iter().filter(|b| b.starts_with("dat/proxy:")).count(), 2, "retried once at once: {:?}", fx.builds());
        assert!(fx.builds().contains(&format!("dat/egress:staging-{}", a.id)));
        assert!(fx.any_staging().is_empty(), "{:?}", fx.any_staging());
        assert_eq!(fx.kept(), kept);
        assert_eq!(fx.releases(), ["0.1.0"], "the downloaded release goes with the attempt");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_transient_build_failure_then_success_is_one_update_without_a_mark() {
        let fx = fixture();
        fx.docker.fail_next("dat/egress", &[&format!("#7 1.2 {NET}\nE: Unable to locate package curl")]);
        let a = fx.start(req("0.2.0", By::Controller)).await;
        let got = fx.until_step(Step::Draining).await;
        assert_eq!(got.id, a.id);
        assert!(fx.state().failed.is_empty());
        assert_eq!(fx.staging(&a.id).len(), 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_controller_attempt_for_an_auto_false_release_ends_manual() {
        let fx = fixture();
        publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", NOT_AUTO);
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
        assert!(s.failed.is_empty());
        fx.start(req("0.2.0", By::Owner)).await;
        fx.until_step(Step::Draining).await;
        assert!(fx.state().manual.is_empty(), "the owner's request cleared it");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_return_to_previous_with_intact_images_builds_nothing() {
        let fx = fixture_with(Some("0.0.9"));
        let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
        assert!(a.back);
        fx.until_step(Step::Draining).await;
        assert!(fx.fetch.asked.lock().unwrap().is_empty());
        assert!(fx.builds().is_empty(), "{:?}", fx.builds());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_building_attempt_reuses_matching_staged_images() {
        let fx = fixture();
        install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
        let id = "999-0000000a";
        let ctxs = stage::contexts(&Install::Layout { layout: fx.layout.clone(), version: v("0.2.0") }).unwrap();
        let mut a = open(id, Step::Building, T0);
        for c in &ctxs[..3] {
            let tag = format!("{}:staging-{id}", c.image);
            fx.docker.put(&tag, if c.image == "dat/egress" { "wrong" } else { &c.digest });
            a.staged.push(tag);
        }
        fx.resume(a);
        fx.until_step(Step::Draining).await;
        let mut builds = fx.builds();
        builds.sort();
        assert_eq!(builds, ["dat/agent-base", "dat/agent-playwright", "dat/egress"].map(|i| format!("{i}:staging-{id}")));
        assert!(fx.fetch.asked.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn superseding_drops_only_the_old_attempts_staging_tags() {
        let fx = fixture();
        fx.docker.put("dat/box:staging-other", "x");
        // The proxy build keeps failing on the network, so 0.2.0 stays in building.
        fx.docker.fail_next("dat/proxy", &[NET; 10000]);
        let old = fx.start(req("0.2.0", By::Controller)).await;
        fx.until("two images staged", |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Building && a.staged.len() >= 3)).await;
        publish_release(&fx.fetch, SRC, &fx.key, "0.2.1", POLICY);
        let new = fx.start(req("0.2.1", By::Owner)).await;
        fx.docker.fail_build.lock().unwrap().clear();
        assert!(fx.staging(&old.id).is_empty(), "{:?}", fx.staging(&old.id));
        let got = fx.until_step(Step::Draining).await;
        assert_eq!((got.id.as_str(), got.to.as_str()), (new.id.as_str(), "0.2.1"));
        assert_eq!(fx.staging(&new.id).len(), 5);
        assert!(fx.staging(&old.id).is_empty(), "{:?}", fx.staging(&old.id));
        assert!(fx.docker.id("dat/box:staging-other").unwrap().is_some(), "another attempt's tag stays");
        let s = fx.state();
        assert!(s.failed.is_empty() && s.manual.is_empty());
        assert_eq!(fx.releases(), ["0.1.0", "0.2.1"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_controller_request_with_auto_off_abandons_and_refuses() {
        let fx = fixture();
        fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
        profile(&fx.root, "  auto: false\n");
        assert_eq!(fx.up.request(req("0.2.0", By::Controller)).await.unwrap_err(), "automatic updates are off");
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty());
        assert!(fx.up.running.driver.lock().unwrap().is_none(), "the driver of {} was stopped", a.id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_off_abandons_a_controller_attempt_at_its_next_step() {
        let fx = fixture();
        fx.fetch.fail(&fx.url("0.2.0", MANIFEST), "connection refused");
        fx.start(req("0.2.0", By::Controller)).await;
        fx.until("a last_error", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await;
        profile(&fx.root, "  auto: false\n");
        let s = fx.until_ended().await;
        assert!(s.failed.is_empty() && s.manual.is_empty());
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_fetch_replaces_its_half_written_partial() {
        let fx = fixture();
        let id = "999-0000000b";
        let partial = fx.layout.partial(&v("0.2.0"), id);
        std::fs::create_dir_all(partial.join("dev-agent-team/junk")).unwrap();
        std::fs::write(partial.join("dev-agent-team/junk/half"), b"killed").unwrap();
        fx.resume(open(id, Step::Fetching, T0));
        fx.until_step(Step::Draining).await;
        assert!(!partial.exists());
        assert!(!fx.layout.asset_root(&v("0.2.0")).join("junk").exists());
        assert!(fx.layout.release(&v("0.2.0")).join("release.json").is_file());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_attempt_reuses_a_verified_release() {
        let fx = fixture();
        install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_step(Step::Draining).await;
        assert!(fx.fetch.asked.lock().unwrap().is_empty(), "{:?}", fx.fetch.asked.lock().unwrap());
        assert!(fx.up.finish(&a.id, End::Fail("x".into())).await.unwrap());
        assert_eq!(fx.state().failed["0.2.0"], "x");
        assert_eq!(fx.releases(), ["0.1.0"], "retention removed the release");
        assert!(fx.any_staging().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_manual_only_release_is_never_downloaded() {
        let fx = fixture();
        publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", NOT_AUTO);
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert!(s.manual.contains_key("0.2.0"));
        assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_release_needing_a_newer_updater_is_manual_for_the_owner_too() {
        let fx = fixture();
        publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", r#"{"min_updater": "0.1.5"}"#);
        fx.start(req("0.2.0", By::Owner)).await;
        let s = fx.until_ended().await;
        assert!(s.manual["0.2.0"].starts_with("install 0.2.0 by hand: `dat worker setup --local` from its tarball ("), "{:?}", s.manual);
        assert!(s.failed.is_empty());
        assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_key_is_manual_not_failed() {
        let fx = fixture();
        publish_release(&fx.fetch, SRC, &TestKey::new(), "0.2.0", POLICY);
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert_eq!(s.manual["0.2.0"],
            "0.2.0 is signed with a key this release doesn't know: install it by hand (`dat worker setup --local` from its tarball)");
        assert!(s.failed.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_identical_network_failures_stay_transient() {
        let fx = fixture();
        fx.docker.fail_next("dat/egress", &[NET, NET]);
        fx.start(req("0.2.0", By::Controller)).await;
        fx.until_step(Step::Draining).await;
        assert!(fx.state().failed.is_empty());
        assert_eq!(fx.builds().iter().filter(|b| b.starts_with("dat/egress:")).count(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hanging_fetch_is_cut_at_the_six_hour_bound() {
        let fx = fixture();
        fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
        assert!(fx.layout.partial(&v("0.2.0"), &a.id).exists());
        fx.clock.advance(SIX_H + Duration::from_secs(1));
        let s = fx.until_ended().await;
        assert_eq!(s.failed["0.2.0"], "couldn't download 0.2.0 within 6 h");
        assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
        assert!(!fx.fetch.asked.lock().unwrap().contains(&fx.tarball_url("0.2.0")));
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_trickling_tarball_is_cut_at_the_six_hour_bound() {
        let fx = fixture();
        let tgz = crate::update::testing::release_tarball("0.2.0", POLICY);
        fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(20));
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.tarball_url("0.2.0")).await;
        let cancel = fx.up.running.driver.lock().unwrap().as_ref().unwrap().cancel.fetch.lock().unwrap().clone();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let s2 = seen.clone();
        *fx.fetch.on_drop.lock().unwrap() = Some(Box::new(move || *s2.lock().unwrap() = Some(cancel.load(Ordering::SeqCst))));
        fx.clock.advance(SIX_H + Duration::from_secs(1));
        let s = fx.until_ended().await;
        assert_eq!(s.failed["0.2.0"], "couldn't download 0.2.0 within 6 h");
        assert_eq!(*seen.lock().unwrap(), Some(true), "the cancel flag was set before the get was dropped");
        assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_attempt_past_its_six_hours_fails_without_work() {
        let fx = fixture();
        fx.resume(open("999-0000000c", Step::Building, T0 - 7 * 3600));
        let s = fx.until_ended().await;
        assert!(s.failed["0.2.0"].starts_with("couldn't build images for 6 h"), "{:?}", s.failed);
        assert!(fx.builds().is_empty() && fx.fetch.asked.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_answered_same_restarts_a_missing_driver() {
        let fx = fixture();
        let mut s = fx.state();
        s.attempt = Some(open("999-0000000d", Step::Fetching, T0));
        state::write(&fx.layout, &s).unwrap();
        assert!(matches!(fx.up.request(req("0.2.0", By::Controller)).await, Ok(Outcome::Same(a)) if a.id == "999-0000000d"));
        fx.until_step(Step::Draining).await;
    }

    /// Holds state.lock from the test until the driver has run into its (shortened) wait at least once.
    async fn hold_lock_until_an_error(fx: &Fx, a: Attempt) {
        fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
        let l = fx.layout.clone();
        let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
        fx.resume(a);
        for _ in 0..1000 {
            if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the driver never hit the held lock");
        assert!(fx.up.running.driver.lock().unwrap().is_some(), "the driver lives");
        assert!(fx.builds().is_empty(), "nothing builds before its tag is on record");
        drop(held);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_timeout_after_a_download_keeps_the_driver_going() {
        let fx = fixture();
        hold_lock_until_an_error(&fx, open("999-0000000e", Step::Fetching, T0)).await;
        fx.until_step(Step::Draining).await;
        assert!(fx.state().failed.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_timeout_while_staging_is_not_a_build_failure() {
        let fx = fixture();
        install(&fx.layout, &FakeDocker::new(), "0.2.0", POLICY);
        hold_lock_until_an_error(&fx, open("999-0000000f", Step::Building, T0)).await;
        let a = fx.until_step(Step::Draining).await;
        assert!(fx.state().failed.is_empty());
        assert_eq!(fx.staging(&a.id).len(), 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cut_whose_ending_times_out_once_still_ends_the_attempt() {
        let fx = fixture();
        fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
        fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
        fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
        let l = fx.layout.clone();
        let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
        fx.clock.advance(SIX_H + Duration::from_secs(1));
        for _ in 0..1000 {
            if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the ending never hit the held lock");
        drop(held);
        let s = fx.until_ended().await;
        assert!(s.failed["0.2.0"].starts_with("couldn't download 0.2.0"), "{:?}", s.failed);
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_off_cuts_a_hanging_fetch() {
        let fx = fixture();
        fx.fetch.hang(&fx.url("0.2.0", MANIFEST));
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.url("0.2.0", MANIFEST)).await;
        profile(&fx.root, "  auto: false\n");
        let s = fx.until_ended().await;
        assert!(s.failed.is_empty() && s.manual.is_empty());
        assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reused_release_marked_not_auto_is_manual_for_a_controller() {
        let fx = fixture();
        install(&fx.layout, &FakeDocker::new(), "0.2.0", NOT_AUTO);
        let info = ReleaseInfo { version: "0.2.0".into(), proto: crate::worker::proto::VERSION, min_updater: "0.1.0".into(), auto: false, rollback_to_previous: true };
        std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
        assert!(fx.fetch.asked.lock().unwrap().is_empty());
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    #[test]
    fn network_causes_are_transient() {
        for l in [NET, "Could not resolve host: x", "net/http: TLS handshake timeout", "toomanyrequests: rate", "dial tcp: i/o timeout",
                  "connect: Connection refused", "read: connection reset by peer", "received HTTP 503", "Err:1 http://x 502 Bad Gateway",
                  "connect: network is unreachable", "unexpected EOF"] {
            assert!(network(&[l.to_string()]), "{l}");
        }
        for l in ["E: Unable to locate package curl", "error 5023 in step", "COPY failed: file not found"] {
            assert!(!network(&[l.to_string()]), "{l}");
        }
    }
}
