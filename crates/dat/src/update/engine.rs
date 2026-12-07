//! The update engine (spec §9.4 steps 1-3 and step 4's launch): `request` starts, supersedes, upgrades or cancels an
//! attempt under `state.lock`; one driver task per open attempt downloads the release, stages its images, drains the
//! daemon in the attempt's mode, launches the apply unit and watches it (decision 12).

use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context as _;
use tokio::sync::mpsc;

use super::attempt::{self, Begun, Ending, Request};
use super::drain::{Drain, DrainEvent};
use super::fetch::{fetch_manifest, fetch_release, Fetch, FetchError};
use super::install;
use super::layout::{Install, Layout};
use super::manifest::{Refused, ReleaseInfo};
use super::settings;
use super::stage;
use super::state::{self, Attempt, By, Mode, State, Step};
use super::sys::{Docker, Systemd, UPDATE_UNIT};
use super::version::Release;
use crate::worker::connector::{probe_daemon, DaemonSeen};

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
    pub health: Duration,
    pub poll: Duration,
    /// How often the apply unit is watched while an attempt is applying (decision 12).
    pub watch: Duration,
}

impl Default for UpdateTuning {
    fn default() -> UpdateTuning {
        UpdateTuning {
            retry_first: Duration::from_secs(30),
            retry_max: Duration::from_secs(30 * 60),
            give_up: Duration::from_secs(6 * 3600),
            health: Duration::from_secs(120),
            poll: Duration::from_secs(1),
            watch: Duration::from_secs(5),
        }
    }
}

/// The worker's updater: one per connector.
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
pub struct Running {
    driver: Mutex<Option<Driver>>,
    /// Decision 21: written only by the driver (and `redrain` before it runs); `request`, `fail`, `manual` and
    /// `abandon` `take()` it. Dropping the last handle ends the admin session, which lifts the drain.
    drain: Mutex<Option<Slot>>,
    /// The daemon's running count while the open attempt drains.
    waiting: Mutex<Option<u64>>,
    /// The draining attempt whose session the daemon ended (it restarted) and whose drain isn't set again yet: the
    /// connector admits no laptop meanwhile (spec §9.4 step 3).
    lost: Mutex<Option<String>>,
    /// Apply launches after the first, and the attempt they count for (decision 12).
    relaunches: Mutex<(String, u32)>,
    generation: AtomicU64,
    /// The last `update:` problem logged (decision 18: logged when it changes).
    problem: Mutex<Option<String>>,
    /// Paused between "drained and idle" and `advance(Applying)`.
    #[cfg(test)]
    granted: Option<Arc<Pause>>,
    /// Taken by the next drain session opened, which pauses once the daemon set it and before it is published.
    #[cfg(test)]
    opened: Mutex<Option<Arc<Pause>>>,
    /// Taken when a drain session is lost (the daemon restarted), which pauses before the drain is sent again.
    #[cfg(test)]
    lost_pause: Mutex<Option<Arc<Pause>>>,
    /// Paused inside state.lock, after the launch-failure checks passed and before the ending is written.
    #[cfg(test)]
    launch_failed: Option<Arc<Pause>>,
    /// The watch of the apply unit started.
    #[cfg(test)]
    watching: AtomicBool,
    /// The driver returns before running this step (Task 3's tests stop at `Draining`).
    #[cfg(test)]
    stop_before: Option<Step>,
    /// Shortens the state.lock wait (0: `LOCK_WAIT`).
    #[cfg(test)]
    lock_wait_ms: AtomicU64,
    /// Local errors the driver backed off from.
    #[cfg(test)]
    errors: AtomicU32,
    /// `abandon_if`'s state write fails.
    #[cfg(test)]
    pub(crate) fail_ending_write: AtomicBool,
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

/// What `session` came to.
enum Session {
    Open(bool, Arc<tokio::sync::Mutex<Drain>>),
    /// No daemon serves connector.sock.
    NoDaemon,
    /// The attempt isn't the open draining one any more: the session opened for it was closed.
    Gone,
}

/// The drain slot: attempt `id`'s admin session, in the mode it was opened with.
struct Slot {
    id: String,
    if_idle: bool,
    drain: Arc<tokio::sync::Mutex<Drain>>,
}

/// A test hook: `reached` is notified when the code gets there, which then waits for `go`.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Pause {
    pub(crate) reached: tokio::sync::Notify,
    pub(crate) go: tokio::sync::Notify,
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
pub enum Outcome {
    Started(Attempt),
    Upgraded(Attempt),
    Same(Attempt),
    Cancelled(Attempt),
    /// An owner's downgrade waits for its confirmation of `current` (`Begun::Confirm`); nothing changed.
    Confirm { warning: String, current: String },
}

/// How the engine ends an open attempt (spec §9.4 "Failed", "Superseded"; decision 16).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum End {
    Fail(String),
    Manual(String),
    /// `update.auto` is off: abandons the attempt only if, under state.lock, it is still a controller's and auto is
    /// still off (an owner who took it over meanwhile keeps it).
    AutoOff,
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
    fn auto_off_for(&self, id: &str) -> bool {
        !self.settings().auto
            && state::read(&self.layout).is_ok_and(|s| s.attempt.is_some_and(|a| a.id == id && a.by == By::Controller))
    }

    /// A draining attempt lost its drain (the daemon restarted) and it isn't set again yet: the admission barrier is
    /// closed meanwhile.
    pub fn drain_lost(&self) -> bool {
        self.running.lost.lock().unwrap().is_some()
    }

    /// Marks attempt `id`'s drain lost (`true`) or set again (`false`).
    fn note_lost(&self, id: &str, lost: bool) {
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
    fn lift(&self, id: &str) {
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
    fn stop_driver(&self, id: &str) {
        if let Some(d) = self.running.driver.lock().unwrap().take_if(|d| d.id == id) {
            d.cancel.stop();
            d.abort.abort();
        }
        self.lift(id);
    }

    /// An ended attempt's leftovers, under `state.lock`: its recorded staging tags (dropped before the ending's write
    /// too; again here, after its driver stopped, for a build it had in flight), its partial, and every release that
    /// is neither `current`, `previous` nor the open attempt's target (decision 25).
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

    /// The attempt's steps from its current one; through the drain and the apply's launch to the watch, or ends in fail/manual/abandon.
    async fn drive(self: Arc<Self>, id: String, generation: u64, cancel: Arc<Cancel>, mut upgrades: mpsc::UnboundedReceiver<()>) {
        self.steps(&id, &cancel, &mut upgrades).await;
        let mut slot = self.running.driver.lock().unwrap();
        if slot.as_ref().is_some_and(|d| d.generation == generation) {
            *slot = None;
        }
    }

    /// Runs the steps until the attempt leaves the driver's hands. A local error (state.lock held too long, an
    /// unreadable state.json, a docker query) never ends the driver: it is noted in `last_error` when possible and
    /// the step is retried after a backoff; each step's own check of the 6 h bound still fails the attempt.
    async fn steps(self: &Arc<Self>, id: &str, cancel: &Cancel, upgrades: &mut mpsc::UnboundedReceiver<()>) {
        let mut delay = self.tuning.retry_first;
        loop {
            match self.step(id, cancel, upgrades).await {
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
    async fn step(self: &Arc<Self>, id: &str, cancel: &Cancel, upgrades: &mut mpsc::UnboundedReceiver<()>) -> anyhow::Result<bool> {
        let Some(a) = state::read(&self.layout)?.attempt.filter(|a| a.id == id) else { return Ok(false) };
        #[cfg(test)]
        if self.running.stop_before == Some(a.step) {
            return Ok(false);
        }
        match a.step {
            Step::Fetching => self.fetch_step(id, cancel).await,
            Step::Building => self.build_step(id, cancel).await,
            Step::Draining => self.drain_step(id, upgrades).await,
            Step::Applying | Step::RollingBack => self.watch(id).await,
            Step::Unknown => Ok(false),
        }
    }

    /// Attempt `a`'s session from the drain slot, else a new one in the attempt's recorded mode, put in the slot.
    /// A new session is published under state.lock and the slot's mutex (where a supersede takes the slot), only while
    /// `a` is still the open attempt in `draining`, and never over another attempt's slot; otherwise it is dropped,
    /// which closes it and lifts its drain (`Gone`).
    async fn session(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<Session> {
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
    async fn drain_step(self: &Arc<Self>, id: &str, upgrades: &mut mpsc::UnboundedReceiver<()>) -> anyhow::Result<bool> {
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
    async fn wait_idle(self: &Arc<Self>, id: &str) -> bool {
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
            let now = match super::drain::running(&self.root).await {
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

    /// `f` on a blocking thread (a real `systemctl`, `systemd-run` or `journalctl`).
    async fn blocking<T: Send + 'static>(self: &Arc<Self>, f: impl FnOnce(&Updater) -> T + Send + 'static) -> anyhow::Result<T> {
        let me = self.clone();
        tokio::task::spawn_blocking(move || f(&me)).await.context("a blocking update call failed")
    }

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
    async fn launch(self: &Arc<Self>, id: &str) -> anyhow::Result<bool> {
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
    async fn watch(self: &Arc<Self>, id: &str) -> anyhow::Result<bool> {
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
    async fn relaunch(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<bool> {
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
    fn own_release(&self) -> Option<Release> {
        match &self.install {
            Install::Layout { version, .. } => Some(version.clone()),
            Install::Checkout { .. } => super::version::this(),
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

    /// Decision 12's ending, decided on what runs: `Failed` only when the link is `from` and the daemon answers
    /// `from` (after `live_from(from)` and `swap_current(from)`, which undo a killed apply's retag); else `Repair`
    /// at the release the link points at, stopping nothing.
    pub(crate) async fn give_up(self: &Arc<Self>, a: &Attempt) -> anyhow::Result<()> {
        let from = Release::parse(&a.from)?;
        let journal = self.blocking(|me| me.systemd.journal_tail(UPDATE_UNIT, 20)).await?;
        let why = format!("the apply unit kept ending: {}", journal.trim());
        let runs_from = self.layout.current().as_ref() == Some(&from)
            && matches!(probe_daemon(&self.root).await, DaemonSeen::Speaks(_, Some(r)) if r == from.as_str());
        let (id, to) = (a.id.clone(), a.to.clone());
        self.locked(move |me, s| {
            if !s.attempt.as_ref().is_some_and(|o| o.id == id && matches!(o.step, Step::Applying | Step::RollingBack)) {
                return Ok(());
            }
            let repair = |why: String| Ending::Repair { why, at: me.layout.current().or_else(|| Release::parse(&to).ok()).unwrap_or_else(|| from.clone()) };
            let how = if runs_from {
                match stage::live_from(&*me.docker, &from).and_then(|()| me.layout.swap_current(&from)) {
                    Ok(()) => Ending::Failed(why),
                    Err(e) => repair(format!("{why}; {from} couldn't be restored: {e:#}")),
                }
            } else {
                repair(why)
            };
            eprintln!("update: attempt {id}: giving up on the apply unit: {how:?}");
            if let Some(a) = s.attempt.as_ref() {
                stage::drop_tags(&*me.docker, &a.staged);
            }
            let Some(ended) = attempt::end_applying(s, &id, how) else { return Ok(()) };
            state::write(&me.layout, s)?;
            me.clean_up(&ended, s);
            Ok(())
        })
        .await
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

    /// For tests (the driver ends its own attempt with `end`): stops attempt `id`'s driver (cancel flag, abort, drain
    /// slot) and ends it with `how`; `false` when it wasn't open any more.
    #[cfg(test)]
    pub(crate) async fn finish(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        self.stop_driver(id);
        self.end(id, how).await
    }

    /// The driver's own ending (it must not abort itself; others call `finish`). Ends attempt `id` (when it is still open) and cleans up after it; `false` when it wasn't open any more.
    async fn end(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        let id = id.to_string();
        self.locked(move |me, s| me.end_locked(s, &id, &how)).await
    }

    /// `end`'s change, under state.lock.
    fn end_locked(&self, s: &mut State, id: &str, how: &End) -> anyhow::Result<bool> {
        if let Some(a) = s.attempt.as_ref().filter(|a| a.id == id) {
            if *how == End::AutoOff && (a.by != By::Controller || self.settings().auto) {
                return Ok(false);
            }
        }
        let staged = s.attempt.as_ref().filter(|a| a.id == id).map(|a| a.staged.clone());
        let ended = match how {
            End::Fail(why) => attempt::fail(s, id, why),
            End::Manual(why) => attempt::manual(s, id, why),
            End::AutoOff => attempt::abandon(s, id),
        };
        let Some(a) = ended else { return Ok(false) };
        // Before the write: a crash after it leaves no tag that nothing knows of.
        stage::drop_tags(&*self.docker, &staged.unwrap_or_default());
        state::write(&self.layout, s)?;
        self.lift(id);
        self.clean_up(&a, s);
        eprintln!("update: attempt {id} to {} ended: {how:?}", a.to);
        Ok(true)
    }

    /// R2d's hello with `update.auto` off (spec §9.4): ends controller attempt `id` without a mark, but only when,
    /// under state.lock (`try_lock`: a busy lock leaves it to the engine's next step), it is still that attempt, a
    /// controller's, at a step this build may change (not applying/rolling_back/unknown), `still` (the laptop is still
    /// a controller) holds and auto, read last, is still off. The ending is written before its driver is stopped:
    /// declined or failed, the attempt stays open and driven. It never starts or supersedes anything. `true`: it ended.
    pub async fn abandon_if(self: &Arc<Self>, id: &str, still: impl Fn() -> bool + Send + 'static) -> bool {
        let (me, id) = (self.clone(), id.to_string());
        let ended = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
            let Some(_held) = state::try_lock(&me.layout)? else { return Ok(false) };
            let mut s = state::read(&me.layout)?;
            let mine = s.attempt.as_ref().is_some_and(|a| a.id == id && a.by == By::Controller
                && matches!(a.step, Step::Fetching | Step::Building | Step::Draining));
            if !mine || !still() || me.settings().auto {
                return Ok(false);
            }
            let staged = s.attempt.as_ref().map(|a| a.staged.clone()).unwrap_or_default();
            let Some(a) = attempt::abandon(&mut s, &id) else { return Ok(false) };
            // Before the write, as every ending (a crash after it leaves no tag that nothing knows of); a build that
            // finds its staging tag gone builds it again.
            stage::drop_tags(&*me.docker, &staged);
            #[cfg(test)]
            if me.running.fail_ending_write.load(Ordering::SeqCst) {
                anyhow::bail!("the ending's write failed (test)");
            }
            state::write(&me.layout, &s)?;
            me.stop_driver(&id);
            me.clean_up(&a, &s);
            eprintln!("update: attempt {id} to {} ended: {:?}", a.to, End::AutoOff);
            Ok(true)
        })
        .await;
        match ended {
            Ok(Ok(ended)) => ended,
            Ok(Err(e)) => {
                eprintln!("update: abandoning attempt with automatic updates off failed: {e:#}");
                false
            }
            Err(_) => false,
        }
    }

    /// A step's ending: `false` (the driver is done), except for an `AutoOff` that found the attempt taken over by
    /// its owner: `true`, the step runs again.
    async fn end_step(self: &Arc<Self>, id: &str, how: End) -> anyhow::Result<bool> {
        let again = how == End::AutoOff;
        let ended = self.end(id, how).await?;
        Ok(again && !ended)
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
        (a.by == By::Controller && !self.settings().auto).then_some(End::AutoOff)
    }

    /// Decision 7: `fut` raced against a watcher of the bound (and of `update.auto` for a controller's attempt),
    /// which sets `cancel` before the future is dropped.
    async fn bounded<T>(&self, a: &Attempt, cancel: &AtomicBool, fut: impl Future<Output = T>) -> Result<T, Cut> {
        let watch = async {
            loop {
                let cut = if attempt::out_of_time(a, (self.now)(), self.tuning.give_up) {
                    Some(Cut::Time)
                } else if self.auto_off_for(&a.id) {
                    // The attempt's owner as state.json has it now: an owner who took it over keeps it.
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
        systemd: Arc<FakeSystemd>,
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
        let info = ReleaseInfo { version: r.into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true };
        std::fs::write(l.release(&v(r)).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        for c in stage::contexts(&Install::Layout { layout: l.clone(), version: v(r) }).unwrap() {
            d.put(&format!("{}:dat-{r}", c.image), &c.digest);
        }
    }

    fn fixture_with(previous: Option<&str>) -> Fx {
        build(previous, Running { stop_before: Some(Step::Draining), ..Default::default() }, UpdateTuning::fast())
    }

    fn build(previous: Option<&str>, running: Running, tuning: UpdateTuning) -> Fx {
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
        let systemd = Arc::new(FakeSystemd::new(d.path().join("units")));
        let up = Updater {
            root: root.clone(),
            layout: layout.clone(),
            install: Install::Layout { layout: layout.clone(), version: v("0.1.0") },
            docker: docker.clone(),
            systemd: systemd.clone(),
            fetch: fetch.clone(),
            keys: vec![key.public.clone()],
            tuning,
            now: clock.reader(),
            running,
        };
        Fx { _d: d, up: Arc::new(up), fetch, docker, systemd, clock, key, layout, root }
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
        Request { to: v(to), by, mode: Mode::Optional, allow_downgrade: false, confirmed_current: None }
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

        /// Ended, and the clean-up that follows the ending under state.lock done too: the lock is
        /// taken once before the state is read again.
        async fn until_ended(&self) -> State {
            self.until("ended", |s| s.attempt.is_none()).await;
            drop(state::lock(&self.layout, Duration::from_secs(10)).unwrap());
            self.state()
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
        assert_eq!(a.staged.len(), SETUP_IMAGES.len(), "{:?}", a.staged);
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
        assert_eq!(fx.staging(&a.id).len(), SETUP_IMAGES.len());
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

    /// Spec §12: a return to `previous` whose build fails (or is cut short) leaves `:dat-<previous>`, `:dat-<current>`
    /// and the live tags as they were; only its staging tags were built, and they go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_return_build_leaves_both_releases_tags_unchanged() {
        let fx = fixture_with(Some("0.0.9"));
        // `:dat-0.0.9` of dat/proxy doesn't carry its label any more: the return rebuilds that image.
        fx.docker.put("dat/proxy:dat-0.0.9", "stale");
        let tags = || {
            let t = fx.docker.tags.lock().unwrap();
            t.iter().filter(|(k, _)| !k.contains(":staging-")).map(|(k, v)| (k.clone(), v.0.clone())).collect::<Vec<_>>()
        };
        let before = tags();
        let line = "E: Package 'nope' has no installation candidate";
        fx.docker.fail_next("dat/proxy", &[line, line]);
        let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
        assert!(a.back);
        let s = fx.until_ended().await;
        assert!(s.failed["0.0.9"].contains(line), "{:?}", s.failed);
        assert_eq!(fx.builds(), vec![format!("dat/proxy:staging-{}", a.id); 2], "only the staging tag is built");
        assert_eq!(tags(), before, "no :dat- or live tag moved");
        assert!(fx.any_staging().is_empty());
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.1.0"), Some("0.0.9")));

        // Cut short: superseded by the owner's cancel while it builds.
        let fx = fixture_with(Some("0.0.9"));
        fx.docker.put("dat/proxy:dat-0.0.9", "stale");
        let before = {
            let t = fx.docker.tags.lock().unwrap();
            t.iter().map(|(k, v)| (k.clone(), v.0.clone())).collect::<Vec<_>>()
        };
        fx.docker.fail_next("dat/proxy", &[NET; 10000]);
        let a = fx.start(Request { allow_downgrade: true, ..req("0.0.9", By::Owner) }).await;
        fx.until("a build tried", |s| s.attempt.as_ref().is_some_and(|a| a.last_error.is_some())).await;
        assert!(matches!(fx.up.request(req("0.1.0", By::Owner)).await, Ok(Outcome::Cancelled(c)) if c.id == a.id));
        let after: Vec<_> = fx.docker.tags.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.0.clone())).collect();
        assert_eq!(after, before);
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
        assert_eq!(builds, ["dat/agent-base", "dat/agent-playwright", "dat/egress", "dat/mcp"].map(|i| format!("{i}:staging-{id}")));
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
        assert_eq!(fx.staging(&new.id).len(), SETUP_IMAGES.len());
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
        assert_eq!(fx.staging(&a.id).len(), SETUP_IMAGES.len());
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
    async fn an_owner_takeover_survives_auto_off_during_its_fetch() {
        let fx = fixture();
        let tgz = publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", POLICY);
        fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(40));
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.tarball_url("0.2.0")).await;
        assert!(matches!(fx.up.request(req("0.2.0", By::Owner)).await, Ok(Outcome::Same(o)) if o.id == a.id && o.by == By::Owner));
        profile(&fx.root, "  auto: false\n");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(fx.state().attempt.is_some_and(|o| o.id == a.id), "the owner's attempt stays");
        let got = fx.until_step(Step::Draining).await;
        assert_eq!((got.id.as_str(), got.by), (a.id.as_str(), By::Owner));
    }

    /// A retained `previous` newer than `current` (after an owner's downgrade) is no return: its policy applies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_newer_retained_previous_goes_through_its_policy() {
        let fx = fixture_with(Some("0.2.0"));
        let mut info = ReleaseInfo { version: "0.2.0".into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: false,
            rollback_to_previous: true };
        std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        let a = fx.start(req("0.2.0", By::Controller)).await;
        assert!(!a.back && a.step == Step::Fetching, "{a:?}");
        let s = fx.until_ended().await;
        assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
        assert!(fx.builds().is_empty() && fx.fetch.asked.lock().unwrap().is_empty());

        let fx = fixture_with(Some("0.2.0"));
        (info.auto, info.min_updater) = (true, "0.1.5".into());
        std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        fx.start(req("0.2.0", By::Owner)).await;
        let s = fx.until_ended().await;
        assert!(s.manual["0.2.0"].starts_with("install 0.2.0 by hand"), "{:?}", s.manual);
        assert!(fx.builds().is_empty());
    }

    /// Decision 22: an attempt at a step this build doesn't know is a later release's; no request changes it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_request_changes_an_attempt_at_a_later_releases_step() {
        use crate::worker::daemon::gate;
        let fx = fixture();
        let raw = json!({"root": fx.root, "current": "0.1.0", "attempt": {"id": "7-0000000a", "to": "0.2.0", "from": "0.1.0",
            "step": "verifying", "mode": "optional", "by": "controller", "started_at": T0}}).to_string();
        std::fs::write(fx.layout.state_json(), &raw).unwrap();
        let gated = || gate(&fx.layout.state_json(), &fx.root, Some("0.1.0"), 0);
        let before = gated();
        assert!(before.is_some(), "the gate is closed");
        let check = |what: &str, r: Result<Outcome, String>| {
            let e = r.expect_err(what);
            assert_eq!(e, "an update to 0.2.0 that a newer release started is in progress", "{what}");
            assert_eq!(std::fs::read_to_string(fx.layout.state_json()).unwrap(), raw, "{what}");
            assert_eq!(gated(), before, "{what}");
        };
        check("an owner's cancel", fx.up.request(req("0.1.0", By::Owner)).await);
        check("an owner's supersede", fx.up.request(req("0.3.0", By::Owner)).await);
        check("an owner's same target", fx.up.request(req("0.2.0", By::Owner)).await);
        profile(&fx.root, "  auto: false\n");
        check("a controller with auto off", fx.up.request(req("0.2.0", By::Controller)).await);
        assert!(fx.up.running.driver.lock().unwrap().is_none());
    }

    /// Decision 18: a source that isn't https (or loopback http) turns automatic updates off, and an owner's request is
    /// refused naming it rather than fetched from the default source; a cancellation still goes through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owner_request_with_a_bad_source_is_refused_naming_it() {
        let fx = fixture();
        let a = fx.start(req("0.2.0", By::Owner)).await;
        fx.up.stop_driver(&a.id);
        // Replaced in one rename: a step reading it mid-write would see an empty file (the default source).
        let profile = fx.root.join("config/local/worker/profile.yaml");
        std::fs::write(profile.with_extension("tmp"), "update:\n  source: http://mirror.lan/dat\n").unwrap();
        std::fs::rename(profile.with_extension("tmp"), &profile).unwrap();
        let e = fx.up.request(req("0.3.0", By::Owner)).await.unwrap_err();
        assert!(e.contains("update.source \"http://mirror.lan/dat\"") && e.contains("profile.yaml"), "{e}");
        assert_eq!(fx.state().attempt.unwrap().id, a.id, "nothing changed");
        assert!(matches!(fx.up.request(req("0.1.0", By::Owner)).await, Ok(Outcome::Cancelled(c)) if c.id == a.id));
        let asked = fx.fetch.asked.lock().unwrap().clone();
        assert!(asked.iter().all(|u| u.starts_with(SRC)), "never the default source: {asked:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reused_release_marked_not_auto_is_manual_for_a_controller() {
        let fx = fixture();
        install(&fx.layout, &FakeDocker::new(), "0.2.0", NOT_AUTO);
        let info = ReleaseInfo { version: "0.2.0".into(), proto: crate::worker::proto::VERSION, proto_min: None, min_updater: "0.1.0".into(), auto: false, rollback_to_previous: true };
        std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), serde_json::to_vec(&info).unwrap()).unwrap();
        fx.start(req("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert_eq!(s.manual["0.2.0"], "0.2.0 must be installed by its owner (auto: false)");
        assert!(fx.fetch.asked.lock().unwrap().is_empty());
        assert_eq!(fx.releases(), ["0.1.0"]);
    }

    // Step 3 and the apply unit's launch (Task 4): an in-process gated daemon on the fixture's root.

    use crate::update::sys::UPDATE_UNIT;
    use crate::worker::daemon::{socket_path, spawn_gated_with_release, Handle};
    use crate::worker::ops::Status;
    use crate::worker::proto::Msg;
    use crate::worker::testing::{fake_job, Client};
    use serde_json::json;

    /// The fixture without Task 3's stop: the driver runs on through the drain and the launch.
    fn live(running: Running) -> Fx {
        build(None, running, UpdateTuning::fast())
    }

    fn needed(to: &str, by: By) -> Request {
        Request { mode: Mode::Needed, ..req(to, by) }
    }

    /// A gated daemon serving the fixture's root whose hello names release 0.1.0 (decision 12 asks it).
    async fn daemon(fx: &Fx) -> Handle {
        spawn_gated_with_release(&fx.root, fx.layout.state_json(), "0.1.0").await.unwrap()
    }

    fn pause() -> Arc<Pause> {
        Arc::new(Pause::default())
    }

    impl Fx {
        async fn client(&self) -> Client {
            Client::hello(&socket_path(&self.root)).await
        }

        fn hold(&self, op: &str) -> PathBuf {
            self._d.path().join(format!("hold-{op}"))
        }

        /// Starts agent job `op`, which runs until `end_op(op)`.
        async fn start_held(&self, c: &mut Client, op: &str) {
            let mut job = fake_job(&[], 0);
            job.input["hold"] = json!(self.hold(op));
            c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
            assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
        }

        fn end_op(&self, op: &str) {
            std::fs::write(self.hold(op), b"").unwrap();
        }

        /// `run …` calls on the fake systemd.
        fn runs(&self) -> Vec<String> {
            self.systemd.calls.lock().unwrap().iter().filter(|c| c.starts_with("run ")).cloned().collect()
        }

        async fn until_runs(&self, n: usize) {
            for _ in 0..1000 {
                if self.runs().len() >= n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("never {n} runs: {:?}", self.runs());
        }

        /// The apply unit stays active once run, and each run records the daemon's running count.
        fn runs_stay_active(&self, d: &Handle) -> Arc<std::sync::Mutex<Vec<usize>>> {
            let seen = Arc::new(std::sync::Mutex::new(vec![]));
            let (s2, daemon) = (seen.clone(), d.daemon.clone());
            *self.systemd.on_run.lock().unwrap() = Some(Box::new(move |sd: &FakeSystemd, unit: &str| {
                s2.lock().unwrap().push(daemon.running_count());
                sd.active.lock().unwrap().insert(unit.to_string());
            }));
            seen
        }

        fn apply_argv(&self, id: &str) -> String {
            format!("run dat-worker-update {} --root {} worker update apply {id}",
                self.layout.home.join("releases/0.1.0/dev-agent-team/target/release/dat").display(), self.root.display())
        }

        async fn until_waiting_for(&self, n: u64) {
            self.until(&format!("waiting for {n}"), |s| s.attempt.as_ref().is_some_and(|a| a.step == Step::Draining && a.waiting_for == Some(n))).await;
        }

        async fn until_watching(&self) {
            for _ in 0..1000 {
                if self.up.running.watching.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the watch never started");
        }
    }

    async fn try_start(c: &mut Client, op: &str) -> String {
        c.send(&Msg::Start { id: op.into(), op: "git".into(), args: json!({"wt": "/x", "op": "head"}) }).await;
        match c.recv().await {
            Some(Msg::Started { status, .. }) => status,
            other => panic!("{other:?}"),
        }
    }

    /// A start is admitted within 2 s (the daemon lifts a drain once it reads its session's end).
    async fn until_admitted(c: &mut Client) {
        for n in 0..100 {
            let status = try_start(c, &format!("after{n}")).await;
            if !status.contains("updating:") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never admitted");
    }

    /// A start is refused `updating: <to>` within 2 s.
    async fn until_refused(c: &mut Client, to: &str) {
        for n in 0..100 {
            let status = try_start(c, &format!("refused{n}")).await;
            if status.contains(&format!("updating: {to}")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("never refused");
    }

    /// Op `op` ended `done`: never cancelled by the drain or the launch.
    async fn until_done(d: &Handle, op: &str) {
        for _ in 0..1000 {
            match d.daemon.ops.status(op).unwrap() {
                Some(Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
                other => return assert_eq!(other, Some(Status::Done), "{op}"),
            }
        }
        panic!("{op} never ended");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_needed_drain_waits_for_the_running_op_then_launches_apply() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        let at_run = fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        let a = fx.start(needed("0.2.0", By::Owner)).await;
        fx.until_waiting_for(1).await;
        assert_eq!(fx.up.waiting_for(), Some(1));
        assert_eq!(try_start(&mut c, "new1").await, "error: updating: 0.2.0, waiting for 1 job");
        assert_eq!(fx.state().attempt.unwrap().step, Step::Draining, "the op still runs");
        assert!(fx.runs().is_empty());
        fx.end_op("run1");
        until_done(&d, "run1").await;
        fx.until_runs(1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
        assert_eq!(fx.runs(), [fx.apply_argv(&a.id)]);
        assert_eq!(*at_run.lock().unwrap(), [0]);
        assert_eq!(fx.up.waiting_for(), None);
        assert!(try_start(&mut c, "new2").await.contains("updating: 0.2.0"), "the on-disk gate");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_optional_drain_waits_for_an_idle_moment_and_starts_keep_running_meanwhile() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        let at_run = fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(req("0.2.0", By::Owner)).await;
        fx.until_waiting_for(1).await;
        fx.start_held(&mut c, "run2").await;
        fx.end_op("run1");
        until_done(&d, "run1").await;
        fx.until_waiting_for(1).await;
        assert!(fx.runs().is_empty(), "run2 still runs");
        fx.end_op("run2");
        until_done(&d, "run2").await;
        fx.until_runs(1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
        assert_eq!(*at_run.lock().unwrap(), [0]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn now_upgrades_a_waiting_optional_drain_to_needed() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        let at_run = fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(req("0.2.0", By::Owner)).await;
        fx.until_waiting_for(1).await;
        fx.start_held(&mut c, "run2").await;
        assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(a)) if a.mode == Mode::Needed));
        until_refused(&mut c, "0.2.0").await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Draining);
        fx.end_op("run1");
        fx.end_op("run2");
        until_done(&d, "run1").await;
        until_done(&d, "run2").await;
        fx.until_runs(1).await;
        assert_eq!(*at_run.lock().unwrap(), [0]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_restart_during_the_drain_re_sends_it() {
        let granted = pause();
        let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
        let d = daemon(&fx).await;
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(needed("0.2.0", By::Owner)).await;
        fx.until_waiting_for(1).await;
        // A crash (spec §8 "daemon restarts"), not an update path: the restarted daemon fails run1 (WorkerRestarted).
        d.kill();
        let d = daemon(&fx).await;
        assert_eq!(d.daemon.ops.status("run1").unwrap(), Some(Status::Failed));
        granted.reached.notified().await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Draining, "the gate on disk is still open");
        let mut c = fx.client().await;
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the re-sent drain refuses");
        granted.go.notify_one();
        fx.until_runs(1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_systemd_run_fails_the_attempt_and_lifts_the_drain() {
        let fx = live(Running::default());
        let _d = daemon(&fx).await;
        fx.systemd.fail_run.store(true, Ordering::SeqCst);
        let mut c = fx.client().await;
        let a = fx.start(needed("0.2.0", By::Owner)).await;
        let s = fx.until_ended().await;
        assert!(s.failed["0.2.0"].starts_with("couldn't start the apply unit"), "{:?}", s.failed);
        assert_eq!(fx.runs(), [fx.apply_argv(&a.id)]);
        assert!(fx.any_staging().is_empty(), "{:?}", fx.any_staging());
        assert_eq!(fx.releases(), ["0.1.0"]);
        until_admitted(&mut c).await;
        assert!(fx.up.running.drain.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_launch_failure_and_a_delayed_apply_never_both_win() {
        // (a) The driver holds state.lock at the pause when the apply starts: the apply waits, then finds nothing open.
        let hook = pause();
        let fx = live(Running { launch_failed: Some(hook.clone()), ..Default::default() });
        let _d = daemon(&fx).await;
        fx.systemd.fail_run.store(true, Ordering::SeqCst);
        let mut c = fx.client().await;
        let a = fx.start(needed("0.2.0", By::Owner)).await;
        hook.reached.notified().await;
        let docker_calls = fx.docker.calls.lock().unwrap().len();
        let (l, id) = (fx.layout.clone(), a.id.clone());
        let apply = tokio::task::spawn_blocking(move || state::claim_apply(&l, &id, Duration::from_secs(10)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!apply.is_finished(), "the apply waits for state.lock");
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
        hook.go.notify_one();
        assert!(!apply.await.unwrap().unwrap(), "NotOpen");
        assert!(!fx.layout.apply_started(&a.id).exists());
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed["0.2.0"].starts_with("couldn't start the apply unit"), "{s:?}");
        assert_eq!(fx.systemd.calls.lock().unwrap().clone(), [fx.apply_argv(&a.id)], "one launch, nothing else");
        let after: Vec<String> = fx.docker.calls.lock().unwrap()[docker_calls..].to_vec();
        assert!(after.iter().all(|c| c.starts_with("untag ") && c.contains(":staging-")), "only the attempt's cleanup: {after:?}");
        until_admitted(&mut c).await;

        // (b) The apply takes the lock first and writes its marker: the driver ends nothing and watches.
        let fx = build(None, Running::default(), UpdateTuning { watch: Duration::from_secs(3600), ..UpdateTuning::fast() });
        let _d = daemon(&fx).await;
        fx.systemd.fail_run.store(true, Ordering::SeqCst);
        let claimed = Arc::new(std::sync::Mutex::new(None));
        let (l, cl) = (fx.layout.clone(), claimed.clone());
        *fx.systemd.on_run.lock().unwrap() = Some(Box::new(move |_: &FakeSystemd, _: &str| {
            let s = state::read(&l).unwrap();
            let id = s.attempt.unwrap().id;
            *cl.lock().unwrap() = Some(state::claim_apply(&l, &id, Duration::from_secs(10)).unwrap());
        }));
        let mut c = fx.client().await;
        let a = fx.start(needed("0.2.0", By::Owner)).await;
        fx.until_watching().await;
        assert_eq!(*claimed.lock().unwrap(), Some(true));
        assert!(fx.layout.apply_started(&a.id).exists());
        let s = fx.state();
        assert_eq!(s.attempt.unwrap().step, Step::Applying);
        assert!(s.failed.is_empty());
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the gate stays closed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_ambiguous_launch_is_left_to_the_watch() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        fx.systemd.fail_run.store(true, Ordering::SeqCst);
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        let mut c = fx.client().await;
        fx.start(needed("0.2.0", By::Owner)).await;
        fx.until_watching().await;
        tokio::time::sleep(Duration::from_millis(100)).await; // five watch periods
        assert_eq!(fx.runs().len(), 1, "an active unit is left alone");
        let s = fx.state();
        assert_eq!(s.attempt.unwrap().step, Step::Applying);
        assert!(s.failed.is_empty());
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"));
        // The unit ends with the attempt still open: the watch launches it again.
        fx.systemd.fail_run.store(false, Ordering::SeqCst);
        fx.runs_stay_active(&d);
        fx.systemd.active.lock().unwrap().remove(UPDATE_UNIT);
        fx.until_runs(2).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fx.runs().len(), 2);
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_apply_unit_that_dies_is_launched_again_then_the_attempt_ends() {
        let fx = live(Running::default());
        let _d = daemon(&fx).await;
        let kept = fx.kept();
        let mut c = fx.client().await;
        let a = fx.start(needed("0.2.0", By::Owner)).await;
        let s = fx.until_ended().await;
        assert_eq!(fx.runs(), vec![fx.apply_argv(&a.id); 4], "1 + 3 launches");
        assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
        assert!(s.repair.is_none());
        assert_eq!(s.current.as_deref(), Some("0.1.0"));
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
        assert_eq!(fx.kept(), kept, "the live tags are 0.1.0's");
        until_admitted(&mut c).await;
        assert!(fx.up.running.drain.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upgrade_after_the_grant_never_lifts_the_drain() {
        let granted = pause();
        let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
        let d = daemon(&fx).await;
        let at_run = fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start(req("0.2.0", By::Owner)).await;
        granted.reached.notified().await;
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "granted");
        assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
        assert!(try_start(&mut c, "new2").await.contains("updating: 0.2.0"), "the granted drain holds");
        granted.go.notify_one();
        fx.until_runs(1).await;
        assert_eq!(*at_run.lock().unwrap(), [0]);
        assert!(try_start(&mut c, "new3").await.contains("updating: 0.2.0"));
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn superseding_during_the_drain_lifts_it() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        fx.fetch.fail(&fx.url("0.2.1", MANIFEST), "connection refused");
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(needed("0.2.0", By::Controller)).await;
        fx.until_waiting_for(1).await;
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"));
        let new = fx.start(req("0.2.1", By::Owner)).await;
        until_admitted(&mut c).await;
        assert!(fx.up.running.drain.lock().unwrap().is_none());
        assert_eq!(fx.up.waiting_for(), None);
        assert_eq!(fx.state().attempt.unwrap().id, new.id);
        fx.end_op("run1");
        until_done(&d, "run1").await;
    }

    /// Spec §9.2/§9.4: `update.auto` off abandons a controller's attempt at its next step, the drain included, with
    /// no other hello; an owner's attempt is not touched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_off_abandons_a_controllers_drain_in_either_mode() {
        for mode in [Mode::Optional, Mode::Needed] {
            let fx = live(Running::default());
            let d = daemon(&fx).await;
            let mut c = fx.client().await;
            fx.start_held(&mut c, "run1").await;
            fx.start(Request { mode, ..req("0.2.0", By::Controller) }).await;
            fx.until_waiting_for(1).await;
            if mode == Mode::Needed {
                until_refused(&mut c, "0.2.0").await;
            }
            profile(&fx.root, "  auto: false\n");
            let s = fx.until_ended().await;
            assert!(s.failed.is_empty() && s.manual.is_empty(), "{mode:?}: {s:?}");
            until_admitted(&mut c).await;
            assert!(fx.up.running.drain.lock().unwrap().is_none(), "{mode:?}");
            fx.end_op("run1");
            until_done(&d, "run1").await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(fx.runs().is_empty(), "{mode:?}: no apply");
            assert!(fx.any_staging().is_empty(), "{mode:?}: {:?}", fx.any_staging());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_off_during_a_successful_build_never_applies() {
        let fx = live(Running::default());
        let _d = daemon(&fx).await;
        let root = fx.root.clone();
        *fx.docker.on_build.lock().unwrap() = Some(Box::new(move |_| profile(&root, "  auto: false\n")));
        fx.start(needed("0.2.0", By::Controller)).await;
        let s = fx.until_ended().await;
        assert!(s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(fx.runs().is_empty(), "no apply");
        let mut c = fx.client().await;
        assert!(!try_start(&mut c, "n1").await.contains("updating:"), "no drain left");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_with_auto_off_abandons_a_controllers_drain_instead_of_resending_it() {
        let fx = fixture();
        let _d = daemon(&fx).await;
        let mut s = fx.state();
        s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000011", Step::Draining, T0) });
        state::write(&fx.layout, &s).unwrap();
        profile(&fx.root, "  auto: false\n");
        fx.up.resume().await.unwrap();
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
        let mut c = fx.client().await;
        assert!(!try_start(&mut c, "n1").await.contains("updating:"));
        assert!(fx.up.running.driver.lock().unwrap().is_none() && fx.up.running.drain.lock().unwrap().is_none());
        // An owner's attempt is re-sent as before.
        let mut s = fx.state();
        s.attempt = Some(Attempt { mode: Mode::Needed, by: By::Owner, ..open("999-00000012", Step::Draining, T0) });
        state::write(&fx.layout, &s).unwrap();
        fx.up.resume().await.unwrap();
        assert!(try_start(&mut c, "n2").await.contains("updating: 0.2.0"));
        fx.up.stop_driver("999-00000012");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upgrade_reopens_a_waiting_optional_drain_once_without_an_error() {
        let fx = live(Running::default());
        let d = daemon(&fx).await;
        fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start_held(&mut c, "run1").await;
        fx.start(req("0.2.0", By::Owner)).await;
        fx.until_waiting_for(1).await;
        assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
        // A second message finds the session already needed: nothing more is reopened.
        fx.up.running.driver.lock().unwrap().as_ref().unwrap().upgrade.send(()).unwrap();
        until_refused(&mut c, "0.2.0").await;
        fx.until_waiting_for(1).await;
        assert_eq!(fx.up.running.errors.load(Ordering::SeqCst), 0);
        assert!(fx.state().attempt.unwrap().last_error.is_none());
        fx.end_op("run1");
        until_done(&d, "run1").await;
        fx.until_runs(1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_timeout_after_the_grant_keeps_the_drain_and_still_applies() {
        let granted = pause();
        let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
        let d = daemon(&fx).await;
        fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start(req("0.2.0", By::Owner)).await;
        granted.reached.notified().await;
        fx.up.running.lock_wait_ms.store(50, Ordering::SeqCst);
        let l = fx.layout.clone();
        let held = tokio::task::spawn_blocking(move || state::lock(&l, Duration::ZERO).unwrap()).await.unwrap();
        granted.go.notify_one();
        for _ in 0..1000 {
            if fx.up.running.errors.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fx.up.running.errors.load(Ordering::SeqCst) > 0, "the advance never hit the held lock");
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the granted drain holds meanwhile");
        drop(held);
        fx.until_runs(1).await;
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_admitted_after_a_restart_lost_the_drain_is_waited_for_before_the_launch() {
        let granted = pause();
        let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
        let d = daemon(&fx).await;
        fx.runs_stay_active(&d);
        fx.start(needed("0.2.0", By::Owner)).await;
        granted.reached.notified().await;
        // The daemon restarts after "done" and before `advance(Applying)`: its drain is gone and `draining` gates
        // nothing on disk, so a start is admitted.
        d.kill();
        let d = daemon(&fx).await;
        let at_run = fx.runs_stay_active(&d);
        let mut c = fx.client().await;
        fx.start_held(&mut c, "late1").await;
        granted.go.notify_one();
        fx.until_step(Step::Applying).await;
        assert!(try_start(&mut c, "new1").await.contains("updating: 0.2.0"), "the on-disk gate");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(fx.runs().is_empty(), "no launch while late1 runs");
        fx.end_op("late1");
        until_done(&d, "late1").await;
        fx.until_runs(1).await;
        assert_eq!(*at_run.lock().unwrap(), [0]);
    }

    /// A stub daemon on connector.sock: each drain session gets `ok waiting`, then the pushes the test sends;
    /// a `running` request gets 0. Returns the push sender and the count of drain sessions.
    fn stub_daemon(root: &Path) -> (tokio::sync::mpsc::UnboundedSender<Msg>, Arc<AtomicU32>) {
        use crate::worker::proto::{self, Line, LINE_MAX};
        let sock = crate::worker::daemon::connector_socket_path(root);
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Msg>();
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let drains = Arc::new(AtomicU32::new(0));
        let n = drains.clone();
        tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                let (rx, n) = (rx.clone(), n.clone());
                tokio::spawn(async move {
                    let (r, mut w) = s.into_split();
                    let mut r = tokio::io::BufReader::new(r);
                    let Ok(Line::Text(l)) = proto::read_line_capped(&mut r, LINE_MAX).await else { return };
                    let Ok(Msg::Admin(req)) = proto::decode(&l) else { return };
                    if req.get("running").is_some() {
                        let _ = proto::write_msg(&mut w, &Msg::Ok(json!({"running": 0}))).await;
                        return;
                    }
                    n.fetch_add(1, Ordering::SeqCst);
                    proto::write_msg(&mut w, &Msg::Ok(json!({"drain": "waiting"}))).await.unwrap();
                    let mut rx = rx.lock().await;
                    while let Some(m) = rx.recv().await {
                        if proto::write_msg(&mut w, &m).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (tx, drains)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upgrade_after_the_grant_while_the_count_is_still_read_keeps_the_session() {
        let fx = live(Running::default());
        fx.systemd.on_run.lock().unwrap().replace(Box::new(|sd: &FakeSystemd, u: &str| {
            sd.active.lock().unwrap().insert(u.to_string());
        }));
        let (push, drains) = stub_daemon(&fx.root);
        fx.start(req("0.2.0", By::Owner)).await;
        fx.until_step(Step::Draining).await;
        push.send(Msg::Drained(true)).unwrap();
        // Pushes arrive in order: once 5 is recorded, the grant was read, and the loop still waits for 0.
        push.send(Msg::Running(5)).unwrap();
        fx.until_waiting_for(5).await;
        assert!(matches!(fx.up.request(needed("0.2.0", By::Owner)).await, Ok(Outcome::Upgraded(_))));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(drains.load(Ordering::SeqCst), 1, "the granted session was kept");
        assert_eq!(fx.state().attempt.unwrap().step, Step::Draining);
        push.send(Msg::Running(0)).unwrap();
        fx.until_runs(1).await;
        assert_eq!(drains.load(Ordering::SeqCst), 1);
        assert_eq!(fx.state().attempt.unwrap().step, Step::Applying);
    }

    /// Decision 20, as the apply's own wait: no admin socket and daemon.lock free means no daemon, so nothing runs;
    /// daemon.lock held without an answer is waited for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_launch_waits_for_a_daemon_that_holds_its_lock_but_not_for_none() {
        let fx = fixture();
        let mut s = fx.state();
        s.attempt = Some(open("999-00000013", Step::Applying, T0));
        state::write(&fx.layout, &s).unwrap();
        let held = crate::worker::daemon::lock_root(&fx.root).unwrap().unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(300), fx.up.wait_idle("999-00000013")).await.is_err(), "daemon.lock is held");
        drop(held);
        let idle = tokio::time::timeout(Duration::from_secs(5), fx.up.wait_idle("999-00000013")).await;
        assert_eq!(idle.ok(), Some(true), "no daemon runs");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dying_apply_unit_after_the_swap_ends_in_repair_on_to_without_a_stop() {
        let fx = live(Running::default());
        // The apply swapped and restarted, then kept dying: the daemon answers 0.2.0, the link → 0.2.0.
        let _d = spawn_gated_with_release(&fx.root, fx.layout.state_json(), "0.2.0").await.unwrap();
        let l = fx.layout.clone();
        *fx.systemd.on_run.lock().unwrap() = Some(Box::new(move |_: &FakeSystemd, _: &str| l.swap_current(&v("0.2.0")).unwrap()));
        let mut c = fx.client().await;
        fx.start(needed("0.2.0", By::Owner)).await;
        let s = fx.until_ended().await;
        assert_eq!(fx.runs().len(), 4);
        assert!(s.failed["0.2.0"].starts_with("the apply unit kept ending"), "{:?}", s.failed);
        let r = s.repair.expect("repair");
        assert_eq!((r.version.as_str(), s.current.as_deref(), s.previous.as_deref()), ("0.2.0", Some("0.2.0"), Some("0.1.0")));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert!(!fx.systemd.calls.lock().unwrap().iter().any(|c| c.starts_with("systemctl")), "nothing stopped");
        assert!(try_start(&mut c, "new1").await.starts_with("error: repair:"), "gate case (c)");
        assert!(fx.up.running.drain.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn redrain_re_sends_a_recorded_drain_once() {
        let fx = fixture();
        let _d = daemon(&fx).await;
        fx.up.redrain().await.unwrap(); // nothing recorded: a no-op
        let mut c = fx.client().await;
        assert!(!try_start(&mut c, "n0").await.contains("updating:"));
        let mut s = fx.state();
        s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000010", Step::Draining, T0) });
        state::write(&fx.layout, &s).unwrap();
        fx.up.redrain().await.unwrap();
        assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.0"));
        fx.up.redrain().await.unwrap(); // already held by this updater: no second session
        assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == "999-00000010"));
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

    // Recovery at connector start (Task 6).

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_early_after_a_repair_on_to_keeps_the_link_and_starts_nothing() {
        let fx = fixture_with(None);
        install(&fx.layout, &fx.docker, "0.2.0", POLICY);
        // What `apply`'s repair on `to` left: state and link on 0.2.0, which is gated (case c).
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        let mut s = fx.state();
        (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
        s.repair = Some(state::Repair { version: "0.2.0".into(), why: "no health marker within 120 s".into() });
        state::write(&fx.layout, &s).unwrap();
        let links = Arc::new(Mutex::new(vec![]));
        let (l2, l) = (links.clone(), fx.layout.clone());
        *fx.systemd.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| l2.lock().unwrap().push((u.to_string(), l.current()))));
        for _ in 0..2 {
            fx.up.resume_early().await.unwrap();
            fx.up.resume().await.unwrap();
            assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        }
        assert!(fx.systemd.calls.lock().unwrap().is_empty(), "no unit started or stopped: {:?}", fx.systemd.calls.lock().unwrap());
        assert!(links.lock().unwrap().is_empty());
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"], "a repair runs no retention");
        assert!(fx.up.running.driver.lock().unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recovery_with_no_attempt_finishes_a_commits_cleanup() {
        // A commit to 0.2.0 crashed between its write and its cleanup: 0.0.9 (the old previous), its tags and the
        // attempt's markers are left; and an older attempt's markers from another crash.
        let fx = fixture_with(Some("0.0.9"));
        install(&fx.layout, &fx.docker, "0.2.0", POLICY);
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        let mut s = fx.state();
        (s.current, s.previous) = (Some("0.2.0".into()), Some("0.1.0".into()));
        state::write(&fx.layout, &s).unwrap();
        for m in [fx.layout.healthy("5-0000000a"), fx.layout.apply_started("5-0000000a"), fx.layout.healthy("4-0000000b")] {
            std::fs::write(m, b"").unwrap();
        }
        std::fs::create_dir_all(fx.layout.partial(&v("0.3.0"), "3-0000000c")).unwrap();
        fx.up.resume_early().await.unwrap();
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
        assert!(fx.docker.tags.lock().unwrap().keys().all(|t| !t.ends_with(":dat-0.0.9")));
        let left: Vec<_> = std::fs::read_dir(fx.layout.update_dir()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("healthy-") || n.starts_with("apply-started-")).collect();
        assert!(left.is_empty(), "{left:?}");
        fx.up.resume_early().await.unwrap(); // idempotent
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);

        // An open attempt's markers stay; others go, and no retention runs.
        let fx = fixture_with(Some("0.0.9"));
        let mut s = fx.state();
        s.attempt = Some(open("7-0000000d", Step::Applying, T0));
        state::write(&fx.layout, &s).unwrap();
        fx.systemd.active.lock().unwrap().insert(UPDATE_UNIT.into());
        for m in [fx.layout.healthy("7-0000000d"), fx.layout.apply_started("7-0000000d"), fx.layout.healthy("5-0000000a")] {
            std::fs::write(m, b"").unwrap();
        }
        fx.up.resume_early().await.unwrap();
        assert!(fx.layout.healthy("7-0000000d").exists() && fx.layout.apply_started("7-0000000d").exists());
        assert!(!fx.layout.healthy("5-0000000a").exists());
        assert_eq!(fx.releases(), ["0.0.9", "0.1.0"]);
        fx.up.stop_driver("7-0000000d");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_resumed_apply_whose_unit_is_gone_is_launched_at_once() {
        // An hour between watches: only resume_early's own launch can be seen.
        let fx = build(None, Running::default(), UpdateTuning { watch: Duration::from_secs(3600), ..UpdateTuning::fast() });
        let mut s = fx.state();
        s.attempt = Some(open("7-0000000d", Step::Applying, T0));
        state::write(&fx.layout, &s).unwrap();
        fx.up.resume_early().await.unwrap();
        assert_eq!(fx.runs(), [fx.apply_argv("7-0000000d")]);
        assert_eq!(fx.up.running.relaunches.lock().unwrap().clone(), ("7-0000000d".to_string(), 1), "it counts toward the 3");
        assert!(fx.up.running.driver.lock().unwrap().as_ref().is_some_and(|d| d.id == "7-0000000d"), "the watch follows");
        fx.up.stop_driver("7-0000000d");
    }

    /// Recovery's redrain publishes its session only while its attempt is still the open draining one, under the lock
    /// a supersede takes: a session opened for A, superseded by B meanwhile, is closed, and B's drain is granted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_redrain_superseded_while_it_opens_leaves_no_session() {
        let granted = pause();
        let fx = live(Running { granted: Some(granted.clone()), ..Default::default() });
        let _d = daemon(&fx).await;
        publish_release(&fx.fetch, SRC, &fx.key, "0.2.1", POLICY);
        let mut s = fx.state();
        s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000014", Step::Draining, T0) });
        state::write(&fx.layout, &s).unwrap();
        let opened = pause();
        *fx.up.running.opened.lock().unwrap() = Some(opened.clone());
        let up = fx.up.clone();
        let resumed = tokio::spawn(async move { up.resume().await });
        opened.reached.notified().await;
        let b = fx.start(req("0.2.1", By::Owner)).await;
        opened.go.notify_one();
        resumed.await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(10), granted.reached.notified()).await.expect("B's drain is granted");
        assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == b.id), "only B's session");
        let a = fx.state().attempt.unwrap();
        assert_eq!((a.id.as_str(), a.step), (b.id.as_str(), Step::Draining));
        let mut c = fx.client().await;
        assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.1"));
        fx.up.stop_driver(&b.id);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_retries_a_redrain_that_lost_to_another_session() {
        let fx = fixture();
        let _d = daemon(&fx).await;
        let mut s = fx.state();
        s.attempt = Some(Attempt { mode: Mode::Needed, ..open("999-00000010", Step::Draining, T0) });
        state::write(&fx.layout, &s).unwrap();
        // Another admin session holds a drain (what the driver's own session looks like to a racing redrain).
        let held = Drain::open(&fx.root, "0.2.0", false).await.unwrap().unwrap();
        let e = fx.up.resume().await.unwrap_err();
        assert!(format!("{e:#}").contains("already held"), "{e:#}");
        assert!(fx.up.running.driver.lock().unwrap().is_none(), "no driver until the drain is set");
        drop(held);
        fx.up.resume().await.unwrap();
        assert!(fx.up.running.drain.lock().unwrap().as_ref().is_some_and(|d| d.id == "999-00000010"));
        let mut c = fx.client().await;
        assert!(try_start(&mut c, "n1").await.contains("updating: 0.2.0"));
    }

    /// A controller attempt to 0.2.0 whose tarball trickles in: its driver is active, fetching, when this returns.
    async fn driven_fetch(fx: &Fx) -> Attempt {
        let tgz = publish_release(&fx.fetch, SRC, &fx.key, "0.2.0", POLICY);
        fx.fetch.trickle(&fx.tarball_url("0.2.0"), tgz, Duration::from_millis(40));
        let a = fx.start(req("0.2.0", By::Controller)).await;
        fx.until_asked(&fx.tarball_url("0.2.0")).await;
        a
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandon_declined_by_auto_turned_on_leaves_the_attempt_driven() {
        let fx = fixture();
        let a = driven_fetch(&fx).await;
        profile(&fx.root, "  auto: false\n");
        // The owner turns automatic updates back on while the hello's abandon makes its checks.
        let root = fx.root.clone();
        let still = move || {
            profile(&root, "  auto: true\n");
            true
        };
        assert!(!fx.up.abandon_if(&a.id, still).await, "declined");
        let got = fx.until_step(Step::Draining).await;
        assert_eq!(got.id, a.id, "the same attempt, still driven");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandon_whose_write_fails_leaves_the_attempt_driven() {
        let fx = fixture();
        let a = driven_fetch(&fx).await;
        profile(&fx.root, "  auto: false\n");
        fx.up.running.fail_ending_write.store(true, Ordering::SeqCst);
        assert!(!fx.up.abandon_if(&a.id, || true).await, "the ending wasn't written");
        fx.up.running.fail_ending_write.store(false, Ordering::SeqCst);
        profile(&fx.root, "  auto: true\n");
        assert_eq!(fx.state().attempt.map(|o| o.id), Some(a.id.clone()), "still open");
        let got = fx.until_step(Step::Draining).await;
        assert_eq!(got.id, a.id, "the same attempt, still driven");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandon_with_auto_off_ends_the_driven_attempt() {
        let fx = fixture();
        let a = driven_fetch(&fx).await;
        profile(&fx.root, "  auto: false\n");
        assert!(fx.up.abandon_if(&a.id, || true).await);
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed.is_empty() && s.manual.is_empty(), "{s:?}");
        assert!(!fx.layout.partial(&v("0.2.0"), &a.id).exists());
    }
}
