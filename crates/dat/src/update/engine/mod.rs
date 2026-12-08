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

mod request;
mod drive;
mod session;
mod launch;
mod resume;
mod download;
mod build;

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

#[cfg(test)]
mod tests;
