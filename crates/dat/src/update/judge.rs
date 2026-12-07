//! The connector's hello judge (spec §4.2 step 4, §8, §9.4; plan R2d decisions 2, 3, 7, 8, 10, 13): a snapshot
//! taken without state.lock, `decide`, then the action with `Updater::try_request`, never waiting on a lock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Map;

use super::attempt;
use super::compat::{self, Side};
use super::decide::{self, Action, Answer, Reply, View};
use super::engine::{Outcome, Updater};
use super::layout::{Install, Layout};
use super::manifest::ReleaseInfo;
use super::settings;
use super::state::{self, State, Step};
use super::sys::Docker;
use super::version::Release;
use crate::worker::link::{Hello, Refuse, Welcome};
use crate::worker::proto;

/// How long a live tag's label is trusted (decision 7); the cache is also cleared at every attempt step.
const LABELS_FOR: Duration = Duration::from_secs(10);
/// How long a hello waits for the live tags' labels (well under the laptop's 10 s `HELLO_LIMIT`); a `docker image
/// inspect` still running then is killed, and the hello is answered as with an unreadable Docker.
const LIVE_BUDGET: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(2) };
/// How long an incompatible laptop's hello waits for its action (well under the laptop's 10 s `HELLO_LIMIT`): a
/// supersede drops staging tags and runs retention under state.lock, which can take a while.
const ACTION_WAIT: Duration = if cfg!(test) { Duration::from_millis(500) } else { Duration::from_secs(3) };

fn log(line: &str) {
    eprintln!("dat worker connector: {line}");
}

/// A problem logged once, until it changes or goes away.
#[derive(Default)]
struct Said(Mutex<Option<String>>);

impl Said {
    fn note(&self, now: Option<String>) {
        let mut said = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *said != now {
            if let Some(line) = &now {
                log(line);
            }
            *said = now;
        }
    }
}

/// Whether the laptop whose hello is judged is still a controller (its key in the connector's current allowed set),
/// asked under state.lock right before anything its hello causes is written.
pub type Fence = Arc<dyn Fn() -> bool + Send + Sync>;

/// `state.previous`, and its side and release.json when it is installed whole.
type PreviousSide = (Option<String>, Option<(Release, Side, ReleaseInfo)>);

/// What the label cache is valid for: `current` and the open attempt's id and step.
type Epoch = (Option<String>, Option<(String, Step)>);

#[derive(Default)]
struct Labels {
    epoch: Option<Epoch>,
    since: Option<Instant>,
    labels: BTreeMap<String, Option<String>>,
    /// A read is in flight (one at a time: concurrent hellos wait for it instead of starting their own).
    reading: bool,
    /// Reads finished so far, and the last one's error.
    round: u64,
    error: Option<String>,
}

/// The label cache and its readers' wake-up.
type Cache = Arc<(Mutex<Labels>, Condvar)>;

/// What the read in flight came to, stored (when the cache is still the one for `epoch` and `since`) and every
/// waiting hello woken when it is dropped: at the read's end, or when it panicked.
struct Landing {
    cache: Cache,
    epoch: Epoch,
    since: Option<Instant>,
    read: Vec<(String, Option<String>)>,
    error: Option<String>,
}

impl Drop for Landing {
    fn drop(&mut self) {
        let (lock, woken) = &*self.cache;
        let mut c = lock.lock().unwrap_or_else(|e| e.into_inner());
        if c.epoch.as_ref() == Some(&self.epoch) && c.since == self.since {
            c.labels.extend(std::mem::take(&mut self.read));
        }
        (c.reading, c.error) = (false, self.error.take());
        c.round += 1;
        woken.notify_all();
    }
}

/// One per connector run (decision 13): a layout install's has its updater; a checkout's has none and only judges.
pub struct Judge {
    pub install: Install,
    pub layout: Layout,
    pub docker: Arc<dyn Docker>,
    /// `Some` only for a layout install (decision 13).
    pub updater: Option<Arc<Updater>>,
    /// The worker root (`update:` in its profile).
    root: PathBuf,
    /// This release's side, computed once: the asset root doesn't change while the connector runs.
    side: Side,
    /// The retained previous release's side, for the `state.previous` it was computed for.
    previous: Mutex<Option<PreviousSide>>,
    labels: Cache,
    docker_said: Said,
    state_said: Said,
    /// Added to the clock (tests: the label cache's expiry).
    #[cfg(test)]
    skew: Mutex<Duration>,
}

impl Judge {
    /// Computes this release's side (blocking file reads) and logs the images it can't judge (decision 2).
    pub fn new(root: PathBuf, install: Install, layout: Layout, docker: Arc<dyn Docker>, updater: Option<Arc<Updater>>) -> Judge {
        let side = Side::of(&install, proto::SUPPORTED);
        let unjudged: Vec<&str> = crate::worker::status::SETUP_IMAGES.iter().copied().filter(|i| !side.contexts.contains_key(*i)).collect();
        if !unjudged.is_empty() {
            log(&format!("the hello doesn't judge {}: no build context for them under {}", unjudged.join(", "), install.asset_root().display()));
        }
        Judge { install, layout, docker, updater, root, side, previous: Mutex::default(), labels: Cache::default(),
            docker_said: Said::default(), state_said: Said::default(), #[cfg(test)] skew: Mutex::default() }
    }

    /// The judge of `up`'s install.
    pub fn of(up: &Arc<Updater>) -> Judge {
        Judge::new(up.root.clone(), up.install.clone(), up.layout.clone(), up.docker.clone(), Some(up.clone()))
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        return Instant::now() + *self.skew.lock().unwrap();
        #[cfg(not(test))]
        Instant::now()
    }

    /// This connector's release (`None`: a checkout).
    fn own(&self) -> Option<Release> {
        match &self.install {
            Install::Layout { version, .. } => Some(version.clone()),
            Install::Checkout { .. } => None,
        }
    }

    /// Snapshot (state.json, settings, installing, the barrier, the sides, `waiting_for`), `decide`, then the action
    /// with `try_request` / the abandon / a best-effort `asked` (decision 8), and decision 10 for an incompatible
    /// laptop only. Never blocks on a lock. `None`: `Reply::Close` (the connector closes the link without a welcome).
    /// `recovering`: R2c's admission barrier is closed. `still`: the laptop is still a controller; when it no longer
    /// is, nothing of its hello is written or started.
    pub async fn on_hello(self: &Arc<Self>, hello: &Hello, recovering: bool, still: Fence) -> Option<Result<Welcome, Refuse>> {
        let (me, h) = (self.clone(), hello.clone());
        let answer = match tokio::task::spawn_blocking(move || me.judge(&h, recovering)).await {
            Ok(judged) => judged?,
            Err(e) => {
                log(&format!("judging a hello failed: {e}"));
                return None;
            }
        };
        if let Some(r) = answer.asked {
            self.ask(r, still.clone()).await;
        }
        match self.act(answer.reply, answer.action, still).await {
            Reply::Welcome(info) => Some(Ok(Welcome {
                worker: crate::worker::connector::cli::code_name(&crate::worker::hostname()),
                release: self.own().map(|v| v.as_str()),
                // The version this laptop and worker agreed; a welcome means their ranges overlap.
                proto: self.side.proto.agree(hello.range()).unwrap_or(self.side.proto.max),
                update: info.and_then(|i| serde_json::to_value(i).ok()),
                // The connector's `Ctx::answer` fills it in.
                relay_token: None,
            })),
            Reply::Refuse { kind, detail, extra } => Some(Err(Refuse { kind, detail, extra })),
            Reply::Close => None,
        }
    }

    /// The snapshot and the decision, on a blocking thread. `None`: state.json can't be read (logged once).
    fn judge(&self, hello: &Hello, recovering: bool) -> Option<Answer> {
        // A checkout's connector serves no layout: the attempt and repair in a home's state.json aren't its own.
        let s = match &self.updater {
            Some(_) => match state::read(&self.layout) {
                Ok(s) => s,
                Err(e) => {
                    self.state_said.note(Some(format!("no welcome while update/state.json can't be read: {e:#}")));
                    return None;
                }
            },
            None => State::default(),
        };
        self.state_said.note(None);
        let settings = match &self.updater {
            Some(up) => up.settings(),
            None => settings::read(&self.root),
        };
        let current_info = s.current.as_deref().and_then(|c| Release::parse(c).ok()).and_then(|c| self.layout.release_info(&c));
        let epoch: Epoch = (s.current.clone(), s.attempt.as_ref().map(|a| (a.id.clone(), a.step)));
        let previous = self.previous_side(s.previous.as_deref());
        let view = View {
            worker_arch: std::env::consts::ARCH,
            own: self.own(),
            updater: self.updater.is_some(),
            side: &self.side,
            previous: previous.as_ref().map(|(v, side, _)| (v.clone(), side.clone())),
            previous_info: previous.map(|(_, _, info)| info),
            current_info,
            state: &s,
            installing: state::installing(&self.layout),
            recovering,
            settings: &settings,
            waiting_for: self.updater.as_ref().and_then(|u| u.waiting_for()),
        };
        let answer = decide::decide(hello, &view, &mut |judged| self.live(judged, &epoch));
        Some(answer)
    }

    /// The retained previous release's side (its release.json's proto, its asset root's contexts) and release.json,
    /// recomputed when `state.previous` changes. `None` when it isn't installed whole.
    fn previous_side(&self, previous: Option<&str>) -> Option<(Release, Side, ReleaseInfo)> {
        let mut cached = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, side)) = cached.as_ref().filter(|(at, _)| at.as_deref() == previous) {
            return side.clone();
        }
        let side = previous.and_then(|p| Release::parse(p).ok()).and_then(|v| {
            let info = self.layout.release_info(&v)?;
            let install = Install::Layout { layout: self.layout.clone(), version: v.clone() };
            install.asset_root().is_dir().then(|| (v, Side::of(&install, info.proto_range()), info))
        });
        *cached = Some((previous.map(String::from), side.clone()));
        side
    }

    /// `compat::live_mismatch` over the label cache (decision 7), within `LIVE_BUDGET`: the labels it lacks come from
    /// the one read in flight (started here when none is), never from a read of its own. A Docker error or a read
    /// still running at the budget is `Err` (the hello is welcomed), logged when it changes.
    fn live(&self, judged: &[String], epoch: &Epoch) -> anyhow::Result<Vec<String>> {
        let deadline = Instant::now() + LIVE_BUDGET;
        let (lock, woken) = &*self.labels;
        let mut c = lock.lock().unwrap_or_else(|e| e.into_inner());
        // The round whose end this hello waited for.
        let mut waited: Option<u64> = None;
        let out = loop {
            let now = self.now();
            if c.epoch.as_ref() != Some(epoch) || c.since.is_none_or(|t| now.saturating_duration_since(t) >= LABELS_FOR) {
                (c.epoch, c.since) = (Some(epoch.clone()), Some(now));
                c.labels.clear();
            }
            let missing: Vec<String> = judged.iter().filter(|t| self.side.contexts.contains_key(*t) && !c.labels.contains_key(*t)).cloned().collect();
            if missing.is_empty() {
                let known = &c.labels;
                break compat::live_mismatch(&mut |t| Ok(known.get(t).cloned().flatten()), &self.side, judged);
            }
            if let Some(e) = c.error.as_ref().filter(|_| waited.is_some_and(|r| c.round > r)) {
                break Err(anyhow::anyhow!("{e}"));
            }
            if !c.reading {
                if let Err(e) = self.read_labels(missing, epoch.clone(), c.since) {
                    break Err(e);
                }
                c.reading = true;
            }
            waited = Some(c.round);
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Err(anyhow::anyhow!("docker image inspect didn't answer within {} ms", LIVE_BUDGET.as_millis()));
            }
            c = woken.wait_timeout(c, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        drop(c);
        self.docker_said.note(out.as_ref().err().map(|e| format!("can't read the live images' labels (laptops are welcomed meanwhile): {e:#}")));
        out
    }

    /// The one read in flight: `tags`' labels, each `docker image inspect` killed at `LIVE_BUDGET` from now, stored
    /// when the cache is still the one for `epoch` and `since`; every waiting hello is woken.
    fn read_labels(&self, tags: Vec<String>, epoch: Epoch, since: Option<Instant>) -> anyhow::Result<()> {
        let (docker, cache) = (self.docker.clone(), self.labels.clone());
        let read = move || {
            // Published when the read ends, a panic included: the slot is never left taken.
            let mut landing = Landing { cache, epoch, since, read: vec![], error: Some("the label read stopped unexpectedly".into()) };
            let until = Instant::now() + LIVE_BUDGET;
            let mut error = None;
            for tag in tags {
                match docker.label_within(&tag, until.saturating_duration_since(Instant::now())) {
                    Ok(l) => landing.read.push((tag, l)),
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                        break;
                    }
                }
            }
            landing.error = error;
        };
        std::thread::Builder::new().name("dat-hello-labels".into()).spawn(read).map(drop).map_err(|e| anyhow::anyhow!("can't start the label read: {e}"))
    }

    /// Decision 8: `asked = r`, best effort (skipped when state.lock is busy, or the laptop was revoked).
    async fn ask(&self, r: String, still: Fence) {
        if self.updater.is_none() {
            return;
        }
        let l = self.layout.clone();
        let wrote = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let Some(_held) = state::try_lock(&l)? else { return Ok(()) };
            if !still() {
                return Ok(());
            }
            let mut s = state::read(&l)?;
            if s.asked.as_deref() != Some(r.as_str()) && s.current.as_deref() != Some(r.as_str()) {
                s.asked = Some(r);
                state::write(&l, &s)?;
            }
            Ok(())
        })
        .await;
        if let Ok(Err(e)) = wrote {
            log(&format!("recording the release a laptop asked for: {e:#}"));
        }
    }

    /// The decision's action, run as a task of its own (it holds state.lock while it drops tags and retains), and
    /// the answer it comes to: a compatible laptop keeps its welcome at once, `welcome.update` from the snapshot
    /// (decision 3); an incompatible one waits up to `ACTION_WAIT` and is told what happened (decision 10), or, when
    /// the action was skipped (a busy lock) or is still running, decide's own answer (`updating {to, …}`).
    async fn act(&self, reply: Reply, action: Action, still: Fence) -> Reply {
        let Some(up) = self.updater.clone() else { return reply };
        let (req, wait) = match action {
            Action::None => return reply,
            // Only that attempt, only while it is still a controller's and auto still off (`abandon_if`); a busy lock
            // leaves it to the engine's next step. Nothing waits for it.
            Action::Abandon(id) => {
                tokio::spawn(async move { up.abandon_if(&id, move || still()).await });
                return reply;
            }
            // Only an incompatible laptop's answer depends on what its start came to.
            Action::Start(req) => (req, matches!(reply, Reply::Refuse { .. })),
        };
        let to = req.to.as_str();
        let task = tokio::spawn({
            let up = up.clone();
            async move { up.try_request(req, move || still()).await }
        });
        if !wait {
            return reply;
        }
        let done = match tokio::time::timeout(ACTION_WAIT, task).await {
            Ok(Ok(done)) => done,
            // Still running (it completes on its own), or its task failed.
            Ok(Err(_)) | Err(_) => Ok(None),
        };
        match done {
            Ok(Some(Outcome::Started(a) | Outcome::Upgraded(a) | Outcome::Same(a))) => decide::updating(&a, up.waiting_for()),
            // Skipped: state.lock is busy (an owner's `setup --local`, or a step being written), or the action is slow.
            Ok(None) => reply,
            Ok(Some(_)) => self.refused(&to, "the update request changed nothing", up.settings().auto, up.waiting_for()),
            Err(why) => self.refused(&to, &why, up.settings().auto, up.waiting_for()),
        }
    }

    /// Decision 10: `begin` refused the action under the lock (a race with the owner or another hello): `updating`
    /// for the attempt now open, `auto_update_off` when `update.auto` is off now, `manual_update` for a release left to its owner (a manual mark, or a return whose
    /// release.json forbids it), else `update_failed` with the refusal.
    fn refused(&self, to: &str, why: &str, auto: bool, waiting_for: Option<u64>) -> Reply {
        let s = state::read(&self.layout).ok();
        if let Some(a) = s.as_ref().and_then(|s| s.attempt.as_ref()) {
            return decide::updating(a, waiting_for);
        }
        // `update.auto` turned off since the snapshot: what the next hello will be told.
        if !auto {
            return Reply::Refuse { kind: "auto_update_off".into(), detail: format!("the update to {to} was refused: {why}"), extra: Map::new() };
        }
        let mut extra = Map::new();
        extra.insert("version".into(), to.into());
        let own = self.own();
        let back_forbidden = || Release::parse(to).ok().filter(|r| own.as_ref().is_some_and(|o| r < o))
            .and_then(|r| self.layout.release_info(&r))
            .is_some_and(|info| attempt::back_policy(&info, own.as_ref()).is_err());
        if s.as_ref().is_some_and(|s| s.manual.contains_key(to)) || back_forbidden() {
            return Reply::Refuse { kind: "manual_update".into(), detail: format!("{to} needs a manual install: {why}"), extra };
        }
        extra.insert("why".into(), why.into());
        Reply::Refuse { kind: "update_failed".into(), detail: format!("the update to {to} was refused: {why}"), extra }
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::testing::{tree, FakeDocker};

    /// A checkout's judge over `tree`'s asset root, its live tags labelled as that root's contexts.
    fn judge() -> (tempfile::TempDir, Arc<FakeDocker>, Judge) {
        let d = tempfile::tempdir().unwrap();
        let install = Install::Checkout { asset_root: d.path().join("checkout") };
        tree(&install.asset_root());
        let docker = Arc::new(FakeDocker::new());
        let j = Judge::new(d.path().into(), install, Layout { home: d.path().join("home") }, docker.clone(), None);
        for (image, digest) in &j.side.contexts {
            docker.put(image, digest);
        }
        (d, docker, j)
    }

    fn epoch(step: Option<Step>) -> Epoch {
        (Some("0.2.0".into()), step.map(|s| ("1000-0a0b0c0d".to_string(), s)))
    }

    #[test]
    fn live_labels_are_cached_for_ten_seconds() {
        let (_d, docker, j) = judge();
        let box_ = ["dat/box".to_string()];
        assert!(j.live(&box_, &epoch(None)).unwrap().is_empty());
        docker.put("dat/box", "relabelled");
        assert!(j.live(&box_, &epoch(None)).unwrap().is_empty(), "read 0 s ago: cached");
        *j.skew.lock().unwrap() = Duration::from_secs(9);
        assert!(j.live(&box_, &epoch(None)).unwrap().is_empty(), "9 s: still cached");
        *j.skew.lock().unwrap() = Duration::from_secs(10);
        assert_eq!(j.live(&box_, &epoch(None)).unwrap(), box_, "10 s: read again");
    }

    #[test]
    fn an_attempt_step_clears_the_label_cache() {
        let (_d, docker, j) = judge();
        let box_ = ["dat/box".to_string()];
        assert!(j.live(&box_, &epoch(Some(Step::Building))).unwrap().is_empty());
        docker.put("dat/box", "retagged");
        assert!(j.live(&box_, &epoch(Some(Step::Building))).unwrap().is_empty(), "same step: cached");
        assert_eq!(j.live(&box_, &epoch(Some(Step::Draining))).unwrap(), box_, "another step: read again");
    }

    #[test]
    fn a_refusal_names_auto_off_when_auto_is_off() {
        let (_d, _docker, j) = judge();
        let r = j.refused("0.3.0", "automatic updates are off", false, None);
        let Reply::Refuse { kind, .. } = &r else { panic!("{r:?}") };
        assert_eq!(kind, "auto_update_off", "{r:?}");
        let r = j.refused("0.3.0", "the build broke", true, None);
        let Reply::Refuse { kind, extra, .. } = &r else { panic!("{r:?}") };
        assert_eq!((kind.as_str(), extra["version"].as_str()), ("update_failed", Some("0.3.0")), "{r:?}");
    }

    #[test]
    fn a_label_read_that_panics_frees_the_slot() {
        let (_d, docker, j) = judge();
        let box_ = ["dat/box".to_string()];
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let f = first.clone();
        *docker.on_label.lock().unwrap() = Some(Arc::new(move |_: &str| {
            if f.swap(false, std::sync::atomic::Ordering::SeqCst) {
                panic!("a label read that panics (test)");
            }
        }));
        let t = Instant::now();
        assert!(j.live(&box_, &epoch(None)).is_err(), "the panicked read is an error");
        assert!(t.elapsed() < LIVE_BUDGET, "answered when the read ended, not at the budget: {:?}", t.elapsed());
        assert!(j.live(&box_, &epoch(None)).unwrap().is_empty(), "the next hello reads again");
    }
}
