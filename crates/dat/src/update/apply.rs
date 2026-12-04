//! `dat worker update apply <attempt>` (relay spec §9.4 steps 4-6 and "Crash recovery"; R2c decisions 13, 14, 19,
//! 20, 22, 26, 28): the transient `dat-worker-update` unit, run from the old release's binary, retags, swaps
//! `current`, restarts both units, waits for the new connector's health marker, then commits, rolls back or
//! ends in `repair`. Every step is idempotent, so a re-run after a crash finishes the same attempt.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context as _;

use crate::executor::BoxFut;

use super::attempt::{self, Ending};
use super::engine::UpdateTuning;
use super::install;
use super::layout::Layout;
use super::stage;
use super::state::{self, Attempt, State, Step};
use super::sys::{Docker, RealDocker, RealSystemd, Systemd, CONNECTOR_UNIT, DAEMON_UNIT};
use super::version::Release;

/// A probe of what runs (a seam: `apply_cli` asks the daemon, tests answer from a fake).
pub type Probe<T> = dyn Fn() -> BoxFut<'static, T> + Send + Sync;

pub struct ApplyEnv<'a> {
    pub root: &'a Path,
    pub layout: &'a Layout,
    pub docker: &'a dyn Docker,
    pub systemd: &'a dyn Systemd,
    pub tuning: UpdateTuning,
    /// The daemon's running count (`{"admin":{"running":{}}}`): `Ok(None)` when no daemon runs at all (daemon.lock
    /// free); an `Err` when it can't tell (decision 20 then waits, as for a busy daemon).
    pub running: &'a Probe<Option<u64>>,
    /// The release the daemon's `hello` names; `Ok(None)` when nothing answers with one.
    pub daemon_release: &'a Probe<Option<String>>,
    /// Where each `apply <id>: <step>` line goes (stderr, the unit's journal).
    pub log: &'a (dyn Fn(&str) + Send + Sync),
}

#[derive(Debug, PartialEq)]
pub enum Applied {
    Committed,
    Failed(String),
    RolledBack(String),
    Repair(String),
    NotOpen,
}

/// How long a step waits for `state.lock`.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// Decision 14: `failed[v]`'s cap.
const WHY_MAX: usize = 4096;

/// Idempotent: a re-run after a crash at any point finishes the same attempt (spec §9.4 "Crash recovery"). Every
/// failure of a step ends the attempt (decision 22); an `Err` means `state.json` itself couldn't be read, locked or
/// written, so nothing could be recorded (the connector's watch relaunches the unit, decision 12).
pub async fn apply(env: &ApplyEnv<'_>, id: &str) -> anyhow::Result<Applied> {
    (env.log)(&format!("apply {id}: startup fence (root {})", env.root.display()));
    // Step 0 (decision 26): under state.lock, `apply-started-<id>` exists only if the attempt is open.
    if !state::claim_apply(env.layout, id, LOCK_WAIT)? {
        (env.log)(&format!("apply {id}: attempt {id} isn't applying or rolling back; nothing to do"));
        return Ok(Applied::NotOpen);
    }
    let s = state::read(env.layout)?;
    let Some(a) = open(&s, id).cloned() else { return Ok(Applied::NotOpen) };
    let run = Run { to: Release::parse(&a.to)?, from: Release::parse(&a.from)?, env, a };
    if run.a.step == Step::RollingBack {
        // Step 1: a rollback a crash cut short; its `why` was written when it began.
        let why = s.failed.get(&run.a.to).cloned().unwrap_or_else(|| format!("{} failed its health check", run.a.to));
        return run.rollback(why).await;
    }
    run.forward().await
}

/// Attempt `id` while it is open in `applying` or `rolling_back`.
fn open<'s>(s: &'s State, id: &str) -> Option<&'s Attempt> {
    s.attempt.as_ref().filter(|a| a.id == id && matches!(a.step, Step::Applying | Step::RollingBack))
}

/// `d` as the journal says it: "120 s", or "300 ms" below a second (tests).
fn span(d: Duration) -> String {
    if d.subsec_millis() == 0 { format!("{} s", d.as_secs()) } else { format!("{} ms", d.as_millis()) }
}

fn cap(mut s: String) -> String {
    if s.len() > WHY_MAX {
        let mut n = WHY_MAX;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
    s
}

struct Run<'e, 'a> {
    env: &'e ApplyEnv<'a>,
    a: Attempt,
    to: Release,
    from: Release,
}

impl Run<'_, '_> {
    fn say(&self, what: impl std::fmt::Display) {
        (self.env.log)(&format!("apply {}: {what}", self.a.id));
    }

    /// `f` on the state under `state.lock`.
    fn locked<T>(&self, f: impl FnOnce(&mut State) -> anyhow::Result<T>) -> anyhow::Result<T> {
        let _held = state::lock(self.env.layout, LOCK_WAIT)?;
        let mut s = state::read(self.env.layout)?;
        f(&mut s)
    }

    /// `daemon_release`, asked up to 3 times (`poll` apart) while it errors: `None` when it never answered.
    async fn known_release(&self) -> Option<Option<String>> {
        for n in 0..3 {
            if n > 0 {
                tokio::time::sleep(self.env.tuning.poll).await;
            }
            match (self.env.daemon_release)().await {
                Ok(r) => return Some(r),
                Err(e) => self.say(format_args!("asking the daemon which release it runs: {e:#}")),
            }
        }
        None
    }

    /// `systemctl restart <unit>`, or `start` when it is stopped; an error is logged (the rollback goes on).
    fn start_unit(&self, unit: &str) {
        let verb = if self.env.systemd.is_active(unit) { "restart" } else { "start" };
        self.say(format_args!("{verb} {unit}"));
        if let Err(e) = self.env.systemd.systemctl(&[verb, unit]) {
            self.say(format_args!("{verb} {unit} failed: {e:#}"));
        }
    }

    async fn daemon_release(&self) -> Option<String> {
        match (self.env.daemon_release)().await {
            Ok(r) => r,
            Err(e) => {
                self.say(format_args!("asking the daemon which release it runs: {e:#}"));
                None
            }
        }
    }

    /// Decision 20: until the daemon runs no op (no daemon at all counts as none). Never kills, never times out; the
    /// gate on disk refuses every new start meanwhile, so the count only falls.
    async fn wait_idle(&self, before: &str) {
        self.say(format_args!("wait idle before {before}"));
        let mut last = String::new();
        loop {
            let now = match (self.env.running)().await {
                Ok(None | Some(0)) => return,
                Ok(Some(n)) => format!("waiting for {n} running job(s) before {before}"),
                Err(e) => format!("can't tell whether jobs run ({e:#}); waiting before {before}"),
            };
            if now != last {
                self.say(&now);
                last = now;
            }
            tokio::time::sleep(self.env.tuning.poll).await;
        }
    }

    /// Steps 2-6.
    async fn forward(&self) -> anyhow::Result<Applied> {
        let (l, d) = (self.env.layout, self.env.docker);
        self.wait_idle("the retag").await;
        // Step 3. The swap follows a complete retag, so a link already on `to` means a re-run whose promote is done
        // (and whose staging tags a cut-short commit may have dropped).
        self.say(format_args!("retag the images as {}", self.to));
        let retag = (|| {
            if l.current().as_ref() != Some(&self.to) {
                stage::promote(d, &self.a.staged, Some(&self.to))?;
            }
            stage::live_from(d, &self.to)
        })();
        if let Err(e) = retag {
            return self.retreat(format!("couldn't retag the images as {}: {e:#}", self.to)).await;
        }
        self.say(format_args!("swap current to {}", self.to));
        if let Err(e) = l.swap_current(&self.to) {
            return self.retreat(format!("couldn't point current at {}: {e:#}", self.to)).await;
        }
        // Step 4. A marker a killed earlier run of this apply saw never counts.
        match std::fs::remove_file(l.healthy(&self.a.id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return self.unhealthy(self.why(&format!("couldn't remove an earlier health marker: {e}"))).await;
            }
            _ => {}
        }
        for unit in [DAEMON_UNIT, CONNECTOR_UNIT] {
            self.say(format_args!("restart {unit}"));
            if let Err(e) = self.env.systemd.systemctl(&["restart", unit]) {
                return self.unhealthy(self.why(&format!("restarting {unit} failed: {e:#}"))).await;
            }
        }
        // Step 5.
        self.say(format_args!("wait up to {} for the health marker", span(self.env.tuning.health)));
        let until = Instant::now() + self.env.tuning.health;
        while !l.healthy(&self.a.id).exists() {
            if Instant::now() >= until {
                return self.unhealthy(self.why(&format!("no health marker within {}", span(self.env.tuning.health)))).await;
            }
            tokio::time::sleep(self.env.tuning.poll).await;
        }
        // Step 6: the daemon restarted, so no drain needs lifting.
        self.say("commit: the health marker is there");
        Ok(match self.end(Ending::Committed)? {
            true => Applied::Committed,
            false => Applied::NotOpen,
        })
    }

    /// Decision 14: `head`, then the last 20 lines of each unit's journal, capped at 4 KiB.
    fn why(&self, head: &str) -> String {
        let mut why = head.to_string();
        for unit in [DAEMON_UNIT, CONNECTOR_UNIT] {
            let tail = self.env.systemd.journal_tail(unit, 20);
            if !tail.trim().is_empty() {
                why.push_str(&format!("\n{unit}:\n{}", tail.trim_end()));
            }
        }
        cap(why)
    }

    /// A step-3 error (decision 22): before the swap, `from`'s live tags back and `Failed` (nothing restarted);
    /// after it (a re-run whose link is already on `to`), as an unhealthy release.
    async fn retreat(&self, why: String) -> anyhow::Result<Applied> {
        if self.env.layout.current().as_ref() == Some(&self.to) {
            return self.unhealthy(cap(why)).await;
        }
        self.say(format_args!("{why}; back to {}'s images", self.from));
        if let Err(e) = stage::live_from(self.env.docker, &self.from) {
            return self.repair(cap(format!("{why}; {}'s images couldn't be restored: {e:#}", self.from))).await;
        }
        let why = cap(why);
        Ok(match self.end(Ending::Failed(why.clone()))? {
            true => Applied::Failed(why),
            false => Applied::NotOpen,
        })
    }

    /// No marker (decision 19): a rollback when `to`'s release.json allows it, else repair.
    async fn unhealthy(&self, why: String) -> anyhow::Result<Applied> {
        match self.env.layout.release_info(&self.to) {
            Some(i) if i.rollback_to_previous => self.rollback(why).await,
            Some(_) => self.repair(why).await,
            None => self.repair(cap(format!("{why}; {}'s release.json can't be read, so it can't be rolled back", self.to))).await,
        }
    }

    /// Step 7 (decisions 19, 28).
    async fn rollback(&self, why: String) -> anyhow::Result<Applied> {
        let (l, from) = (self.env.layout, &self.from);
        let id = self.a.id.clone();
        // Before any tag or unit moves: `rolling_back` and `failed[to]`, so the gate keeps refusing `to`'s daemon.
        let entered = self.locked(|s| match open(s, &id).map(|a| a.step) {
            Some(Step::Applying) => {
                attempt::advance(s, &id, Step::RollingBack)?;
                s.failed.insert(self.a.to.clone(), why.clone());
                state::write(l, s)?;
                Ok(true)
            }
            Some(_) => Ok(true),
            None => Ok(false),
        })?;
        if !entered {
            return Ok(Applied::NotOpen);
        }
        self.say(format_args!("roll back to {from}: {}", why.lines().next().unwrap_or_default()));
        let mut on_from = self.daemon_release().await == Some(from.as_str());
        if let Err(e) = stage::live_from(self.env.docker, from) {
            return self.repair(cap(format!("{why}; rolling back to {from} failed: {e:#}"))).await;
        }
        if let Err(e) = l.swap_current(from) {
            return self.repair(cap(format!("{why}; the live tags were moved back to {from}'s images, but current couldn't be \
                pointed at {from}: {e:#}"))).await;
        }
        if !on_from {
            // The gate admits a `from` daemon in `rolling_back` (decision 1(b)): one that came up meanwhile (a crashing
            // `to` daemon restarted onto the swapped link) may run jobs, so it is asked again right before the restart,
            // and an answer that can't be read is never taken for "not `from`".
            loop {
                self.wait_idle("the rollback's restarts").await;
                match self.known_release().await {
                    Some(r) => {
                        on_from = r == Some(from.as_str());
                        break;
                    }
                    None => self.say("can't tell which release the daemon runs; waiting before the rollback's restarts"),
                }
            }
        }
        if on_from {
            // Its restart already happened (or never took effect): never restart a daemon that may run jobs.
            self.say(format_args!("the daemon already runs {from}: retagged and swapped back, no daemon restart"));
        } else {
            self.start_unit(DAEMON_UNIT);
        }
        // A connector restart kills no job, and `to`'s connector must not stay up on a `from` link.
        self.start_unit(CONNECTOR_UNIT);
        if !on_from {
            let until = Instant::now() + self.env.tuning.health;
            loop {
                if self.daemon_release().await == Some(from.as_str()) {
                    self.say(format_args!("{from} answers"));
                    break;
                }
                if Instant::now() >= until {
                    self.say(format_args!("{from} didn't answer within {}; ending the rollback anyway", span(self.env.tuning.health)));
                    break;
                }
                tokio::time::sleep(self.env.tuning.poll).await;
            }
        }
        self.say("rolled back: end the attempt");
        Ok(match self.end(Ending::RolledBack(why.clone()))? {
            true => Applied::RolledBack(why),
            false => Applied::NotOpen,
        })
    }

    /// Step 8: one write ends the attempt with `failed[to]` and `repair` at the release the link points at (gate case
    /// (c) closes with it); then, only when the daemon answers `to`, decision 20's wait and its stop. The stop is
    /// fenced: install.lock is held from before the Repair write through the stop, so the owner's `setup --local`
    /// (which takes it first) can't repair the worker in between; and the state is read again right before the stop.
    /// When `setup --local` holds install.lock already, the Repair is written and nothing is stopped.
    async fn repair(&self, why: String) -> anyhow::Result<Applied> {
        let l = self.env.layout;
        let at = l.current().unwrap_or_else(|| self.to.clone());
        let install = state::try_install_lock(l).unwrap_or_else(|e| {
            self.say(format_args!("taking install.lock: {e:#}"));
            None
        });
        self.say(format_args!("repair on {at}: {}", why.lines().next().unwrap_or_default()));
        if !self.end(Ending::Repair { why: why.clone(), at: at.clone() })? {
            return Ok(Applied::NotOpen);
        }
        let Some(_install) = install else {
            self.say(format_args!("install.lock is held (`dat worker setup --local` runs): {DAEMON_UNIT} is not stopped"));
            return Ok(Applied::Repair(why));
        };
        if self.daemon_release().await == Some(self.to.as_str()) {
            self.wait_idle(&format!("stopping {DAEMON_UNIT}")).await;
            let at = at.as_str();
            let still = self.locked(|s| Ok(s.repair.as_ref().is_some_and(|r| r.version == at) && s.current.as_deref() == Some(at.as_str())));
            match still {
                Ok(true) => {
                    self.say(format_args!("stop {DAEMON_UNIT}"));
                    if let Err(e) = self.env.systemd.systemctl(&["stop", DAEMON_UNIT]) {
                        self.say(format_args!("stop {DAEMON_UNIT} failed: {e:#}"));
                    }
                }
                Ok(false) => self.say(format_args!("the repair on {at} changed meanwhile: {DAEMON_UNIT} is not stopped")),
                Err(e) => self.say(format_args!("reading the state before the stop: {e:#}; {DAEMON_UNIT} is not stopped")),
            }
        }
        Ok(Applied::Repair(why))
    }

    /// Ends the attempt under `state.lock` (`false`: it isn't open any more). Its staging tags go first, so a crash
    /// after the write leaves none that nothing knows of; `follow_state` follows the write; then, still under the
    /// lock, retention (decision 13; none for a repair, whose worker waits for its owner). After the lock is released,
    /// the markers. All idempotent; a crash's leftovers go at a later retention.
    fn end(&self, how: Ending) -> anyhow::Result<bool> {
        let (l, d, id) = (self.env.layout, self.env.docker, &self.a.id);
        let repair = matches!(how, Ending::Repair { .. });
        let ended = self.locked(|s| {
            let Some(a) = open(s, id) else { return Ok(false) };
            stage::drop_tags(d, &a.staged.clone());
            attempt::end_applying(s, id, how);
            state::write(l, s)?;
            if let Err(e) = l.follow_state(s) {
                self.say(format_args!("pointing current at {:?}: {e:#}", s.current));
            }
            if !repair {
                self.retain(s);
            }
            Ok(true)
        })?;
        if !ended {
            return Ok(false);
        }
        for marker in [l.healthy(id), l.apply_started(id)] {
            let _ = std::fs::remove_file(marker);
        }
        Ok(true)
    }

    /// Under `state.lock`, on the state just written: retention of `current`, `previous` and any open attempt's target
    /// and partial (a request served right after the ending's write must keep them); skipped while `setup --local`
    /// holds install.lock (as recovery's `leftovers` is).
    fn retain(&self, s: &State) {
        let (l, d) = (self.env.layout, self.env.docker);
        match state::try_install_lock(l) {
            Ok(Some(_install)) => {
                self.say("retention of current and previous");
                let open = s.attempt.as_ref().and_then(|a| Release::parse(&a.to).ok().map(|to| (to, a.id.clone())));
                let keep: Vec<Release> = [&s.current, &s.previous].into_iter().flatten().filter_map(|v| Release::parse(v).ok())
                    .chain(open.as_ref().map(|(to, _)| to.clone()))
                    .collect();
                let in_flight = open.map(|(to, id)| l.partial(&to, &id));
                if let Err(e) = install::retain(l, d, &keep.iter().collect::<Vec<_>>(), in_flight.as_deref()) {
                    self.say(format_args!("retention: {e:#}"));
                }
            }
            Ok(None) => self.say("retention skipped: `dat worker setup --local` holds install.lock"),
            Err(e) => self.say(format_args!("retention skipped: {e:#}")),
        }
    }
}

/// The production `daemon_release` seam: the release the daemon's `hello` names. `Ok(None)` only when no daemon
/// runs at all (nothing on daemon.sock and daemon.lock free, as `running` tests it); an answer that can't be read, or
/// one with no release, is an `Err`, never taken for "not `from`" (a rollback never restarts on it).
pub(crate) fn real_daemon_release(root: std::path::PathBuf) -> impl Fn() -> BoxFut<'static, Option<String>> + Send + Sync {
    use crate::worker::connector::DaemonSeen;
    move || {
        let r = root.clone();
        Box::pin(async move {
            match crate::worker::connector::probe_daemon(&r).await {
                DaemonSeen::Speaks(_, Some(release)) => Ok(Some(release)),
                DaemonSeen::Speaks(v, None) => anyhow::bail!("the daemon (protocol {v}) names no release"),
                DaemonSeen::Unclear => anyhow::bail!("the daemon didn't answer its hello"),
                DaemonSeen::Absent => match crate::worker::daemon::lock_root(&r)? {
                    Some(_free) => Ok(None),
                    None => anyhow::bail!("data/worker/daemon.lock is held but daemon.sock doesn't answer"),
                },
            }
        })
    }
}

/// `dat worker update apply <id>` (decision 11's unit): the real seams, the layout of this binary (decision 3).
pub async fn apply_cli(root: &Path, id: &str) -> anyhow::Result<Applied> {
    let layout = Layout::for_process()?;
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).context("HOME is not set: the user units live under it")?;
    let docker = RealDocker { docker: "docker".into() };
    let systemd = RealSystemd { home: home.into() };
    let r = root.to_path_buf();
    let running = move || -> BoxFut<'static, Option<u64>> {
        let r = r.clone();
        Box::pin(async move {
            if let Some(n) = super::drain::running(&r).await? {
                return Ok(Some(n));
            }
            // No admin socket: nothing runs only when no daemon holds daemon.lock (decision 20). Testing it takes the
            // lock for a moment; a daemon starting in that instant exits 0, and `Restart=on-failure` doesn't bring it
            // back. That's harmless: a starting daemon has no jobs, and every `wait_idle` is followed by a restart or
            // start of the daemon (which brings one up again) or by its stop.
            match crate::worker::daemon::lock_root(&r)? {
                Some(_free) => Ok(None),
                None => anyhow::bail!("data/worker/daemon.lock is held but connector.sock doesn't answer"),
            }
        })
    };
    let daemon_release = real_daemon_release(root.to_path_buf());
    let env = ApplyEnv {
        root, layout: &layout, docker: &docker, systemd: &systemd, tuning: UpdateTuning::default(),
        running: &running, daemon_release: &daemon_release, log: &|l| eprintln!("{l}"),
    };
    apply(&env, id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::json;

    use crate::update::engine::{Running, Updater};
    use crate::update::layout::Install;
    use crate::update::stage;
    use crate::update::state::{self, Attempt, By, Mode, State, Step};
    use crate::update::sys::{CONNECTOR_UNIT, DAEMON_UNIT};
    use crate::update::testing::{FakeDocker, FakeFetch, FakeSystemd};
    use crate::update::version::Release;
    use crate::worker::daemon::{gate, socket_path, spawn_gated_with_release, Handle};
    use crate::worker::ops::Status;
    use crate::worker::proto::{Msg, REPAIR, UPDATING};
    use crate::worker::status::SETUP_IMAGES;
    use crate::worker::testing::{fake_job, Client};

    const ID: &str = "1-0a0b0c0d";

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    type Hook = Box<dyn Fn(&str) + Send + Sync>;
    type Slot = Arc<Mutex<Option<Hook>>>;

    /// What runs, as the fake units make it: a restarted daemon answers with the release `current` points at.
    #[derive(Default)]
    struct World {
        /// The release the daemon's hello names (`None`: nothing answers).
        daemon: Mutex<Option<String>>,
        /// The new connector writes `healthy-<id>` once the daemon answers the attempt's `to`.
        healthy: AtomicBool,
        /// A daemon restarted onto this release never answers.
        silent: Mutex<Option<String>>,
        /// Probes that answer nothing after each daemon restart, and what runs at each of them.
        slow: AtomicU32,
        pending: AtomicU32,
        on_wait: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    struct Fx {
        d: tempfile::TempDir,
        layout: Layout,
        root: PathBuf,
        docker: Arc<FakeDocker>,
        systemd: Arc<FakeSystemd>,
        world: Arc<World>,
        on_restart: Slot,
        on_stop: Slot,
        /// Runs at each log line.
        on_log: Slot,
        logs: Arc<Mutex<Vec<String>>>,
        to: String,
        from: String,
    }

    fn release_json(l: &Layout, ver: &str, rollback: bool) {
        let dir = l.release(&v(ver));
        std::fs::create_dir_all(&dir).unwrap();
        let info = json!({"version": ver, "proto": crate::worker::proto::VERSION, "min_updater": "0.1.0", "auto": true, "rollback_to_previous": rollback});
        std::fs::write(dir.join("release.json"), info.to_string()).unwrap();
    }

    /// Releases `previous` (if any) and `from` (current) installed with their `:dat-<v>` tags, the live tags on
    /// `from`, and attempt `ID` from `from` to `to` in `applying`. A forward `to` is unpacked and staged
    /// (`<image>:staging-ID`); a `to` equal to `previous` is a return (`back`, nothing staged).
    fn fixture(previous: Option<&str>, from: &str, to: &str) -> Fx {
        let d = tempfile::tempdir().unwrap();
        let (home, root) = (d.path().join("home"), d.path().join("root"));
        std::fs::create_dir_all(&root).unwrap();
        let layout = Layout { home };
        let docker = Arc::new(FakeDocker::new());
        for r in previous.into_iter().chain([from]) {
            release_json(&layout, r, true);
            for i in SETUP_IMAGES {
                docker.put(&format!("{i}:dat-{r}"), r);
            }
        }
        for i in SETUP_IMAGES {
            docker.tag(&format!("{i}:dat-{from}"), i).unwrap();
        }
        let back = previous == Some(to);
        let mut staged = vec![];
        if !back {
            release_json(&layout, to, true);
            for i in SETUP_IMAGES {
                let t = format!("{i}:staging-{ID}");
                docker.put(&t, to);
                staged.push(t);
            }
        }
        layout.swap_current(&v(from)).unwrap();
        let s = State {
            root: Some(root.clone()), current: Some(from.into()), previous: previous.map(Into::into),
            attempt: Some(Attempt { id: ID.into(), to: to.into(), from: from.into(), step: Step::Applying, mode: Mode::Needed, by: By::Owner,
                started_at: 1, staged, back, waiting_for: None, last_error: None }),
            ..Default::default()
        };
        state::write(&layout, &s).unwrap();
        let world = Arc::new(World::default());
        *world.daemon.lock().unwrap() = Some(from.into());
        world.healthy.store(true, Ordering::SeqCst);
        let systemd = Arc::new(FakeSystemd::new(d.path().join("units")));
        let (on_restart, on_stop): (Slot, Slot) = (Arc::default(), Arc::default());
        {
            let (w, l, hook, to) = (world.clone(), layout.clone(), on_restart.clone(), to.to_string());
            *systemd.on_restart.lock().unwrap() = Some(Box::new(move |unit: &str| {
                if let Some(h) = hook.lock().unwrap().as_ref() {
                    h(unit);
                }
                if unit == DAEMON_UNIT {
                    let at = l.current().map(|r| r.to_string());
                    let silent = at.is_some() && *w.silent.lock().unwrap() == at;
                    *w.daemon.lock().unwrap() = if silent { None } else { at };
                    w.pending.store(w.slow.load(Ordering::SeqCst), Ordering::SeqCst);
                }
                let open = state::read(&l).unwrap().attempt.is_some_and(|a| a.id == ID && a.step == Step::Applying);
                if unit == CONNECTOR_UNIT && w.healthy.load(Ordering::SeqCst) && open && w.daemon.lock().unwrap().as_deref() == Some(to.as_str()) {
                    std::fs::write(l.healthy(ID), b"").unwrap();
                }
            }));
        }
        {
            let (w, hook) = (world.clone(), on_stop.clone());
            *systemd.on_stop.lock().unwrap() = Some(Box::new(move |unit: &str| {
                if let Some(h) = hook.lock().unwrap().as_ref() {
                    h(unit);
                }
                if unit == DAEMON_UNIT {
                    *w.daemon.lock().unwrap() = None;
                }
            }));
        }
        Fx { d, layout, root, docker, systemd, world, on_restart, on_stop, on_log: Arc::default(), logs: Arc::default(), to: to.into(), from: from.into() }
    }

    /// The usual case: 0.1.0 → 0.2.0, no previous.
    fn forward() -> Fx {
        fixture(None, "0.1.0", "0.2.0")
    }

    fn tuning() -> UpdateTuning {
        UpdateTuning { health: Duration::from_millis(300), ..UpdateTuning::fast() }
    }

    fn idle() -> BoxFut<'static, Option<u64>> {
        Box::pin(async { Ok(Some(0)) })
    }

    /// `drain::running` on the fixture's root: an in-process daemon's live count.
    fn admin_running(root: PathBuf) -> impl Fn() -> BoxFut<'static, Option<u64>> + Send + Sync {
        move || {
            let r = root.clone();
            Box::pin(async move { crate::update::drain::running(&r).await })
        }
    }

    /// `probe_daemon` on the fixture's root: the release an in-process daemon's hello names.
    fn hello_release(root: PathBuf) -> impl Fn() -> BoxFut<'static, Option<String>> + Send + Sync {
        move || {
            let r = root.clone();
            Box::pin(async move {
                Ok(match crate::worker::connector::probe_daemon(&r).await {
                    crate::worker::connector::DaemonSeen::Speaks(_, rel) => rel,
                    _ => None,
                })
            })
        }
    }

    /// What two runs reaching the same end share (tag ids differ between fixtures, so each tag is named by the
    /// `:dat-<v>` tag whose image it points at).
    #[derive(Debug, PartialEq)]
    struct End {
        state: State,
        link: Option<Release>,
        tags: BTreeMap<String, String>,
        releases: Vec<String>,
    }

    impl Fx {
        fn state(&self) -> State {
            state::read(&self.layout).unwrap()
        }

        fn release_probe(&self) -> impl Fn() -> BoxFut<'static, Option<String>> + Send + Sync {
            let w = self.world.clone();
            move || {
                let w = w.clone();
                Box::pin(async move {
                    if w.pending.load(Ordering::SeqCst) > 0 {
                        w.pending.fetch_sub(1, Ordering::SeqCst);
                        if let Some(f) = w.on_wait.lock().unwrap().as_ref() {
                            f();
                        }
                        return Ok(None);
                    }
                    Ok(w.daemon.lock().unwrap().clone())
                })
            }
        }

        async fn apply(&self) -> Applied {
            self.apply_with(&idle, &self.release_probe()).await
        }

        async fn apply_with(&self, running: &Probe<Option<u64>>, release: &Probe<Option<String>>) -> Applied {
            let (logs, hook) = (self.logs.clone(), self.on_log.clone());
            let log = move |l: &str| {
                logs.lock().unwrap().push(l.to_string());
                if let Some(h) = hook.lock().unwrap().as_ref() {
                    h(l);
                }
            };
            let env = ApplyEnv { root: &self.root, layout: &self.layout, docker: &*self.docker, systemd: &*self.systemd, tuning: tuning(),
                running, daemon_release: release, log: &log };
            apply(&env, ID).await.unwrap()
        }

        fn calls(&self) -> Vec<String> {
            self.systemd.calls.lock().unwrap().clone()
        }

        fn id(&self, tag: &str) -> Option<String> {
            self.docker.id(tag).unwrap()
        }

        /// Every live tag points where release `r`'s `:dat-<r>` tags do, and those are all there.
        fn live_is(&self, r: &str) {
            let live: Vec<_> = SETUP_IMAGES.iter().map(|i| self.id(i)).collect();
            let kept: Vec<_> = SETUP_IMAGES.iter().map(|i| self.id(&format!("{i}:dat-{r}"))).collect();
            assert!(kept.iter().all(Option::is_some), ":dat-{r} tags all there: {kept:?}");
            assert_eq!(live, kept, "live tags on {r}");
        }

        fn tag_names(&self) -> Vec<String> {
            self.docker.tags.lock().unwrap().keys().cloned().collect()
        }

        fn staging(&self) -> Vec<String> {
            self.tag_names().into_iter().filter(|t| t.contains(":staging-")).collect()
        }

        fn releases(&self) -> Vec<String> {
            let mut n: Vec<_> = std::fs::read_dir(self.layout.releases()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
            n.sort();
            n
        }

        fn end(&self) -> End {
            let tags = self.docker.tags.lock().unwrap().clone();
            let name = |id: &str| tags.iter().find(|(t, (i, _))| i == id && t.contains(":dat-"))
                .map_or("?".to_string(), |(t, _)| t.rsplit_once(':').unwrap().1.to_string());
            End {
                state: State { root: None, ..self.state() },
                link: self.layout.current(),
                tags: tags.iter().map(|(t, (id, _))| (t.clone(), name(id))).collect(),
                releases: self.releases(),
            }
        }

        fn set(&self, f: impl FnOnce(&mut State)) {
            let mut s = self.state();
            f(&mut s);
            state::write(&self.layout, &s).unwrap();
        }

        fn logged(&self, what: &str) -> bool {
            self.logs.lock().unwrap().iter().any(|l| l.contains(what))
        }

        /// What a killed apply did in step 3 (before its swap).
        fn retagged(&self) {
            let staged = self.state().attempt.unwrap().staged;
            stage::promote(&*self.docker, &staged, Some(&v(&self.to))).unwrap();
            stage::live_from(&*self.docker, &v(&self.to)).unwrap();
        }

        fn hold(&self, op: &str) -> PathBuf {
            self.d.path().join(format!("hold-{op}"))
        }

        /// Starts agent job `op` on the in-process daemon; it runs until `end_op(op)`.
        async fn start_held(&self, op: &str) {
            let mut c = Client::hello(&socket_path(&self.root)).await;
            let mut job = fake_job(&[], 0);
            job.input["hold"] = json!(self.hold(op));
            c.send(&Msg::Start { id: op.into(), op: "agent_job".into(), args: serde_json::to_value(job).unwrap() }).await;
            assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "{op} admitted");
        }

        fn end_op(&self, op: &str) {
            std::fs::write(self.hold(op), b"").unwrap();
        }

        async fn daemon(&self, release: &str) -> Handle {
            spawn_gated_with_release(&self.root, self.layout.state_json(), release).await.unwrap()
        }

        fn updater(&self) -> Arc<Updater> {
            Arc::new(Updater {
                root: self.root.clone(),
                layout: self.layout.clone(),
                install: Install::Layout { layout: self.layout.clone(), version: v(&self.from) },
                docker: self.docker.clone(),
                systemd: self.systemd.clone(),
                fetch: Arc::new(FakeFetch::new()),
                keys: vec![],
                tuning: tuning(),
                now: Arc::new(|| 1),
                running: Running::default(),
            })
        }
    }

    async fn until_done(d: &Handle, op: &str) {
        for _ in 0..1000 {
            match d.daemon.ops.status(op).unwrap() {
                Some(Status::Running) => tokio::time::sleep(Duration::from_millis(10)).await,
                other => return assert_eq!(other, Some(Status::Done), "{op}"),
            }
        }
        panic!("{op} never ended");
    }

    const RESTARTS: [&str; 2] = ["systemctl restart dat-worker.service", "systemctl restart dat-worker-connector.service"];

    #[tokio::test]
    async fn a_healthy_apply_commits_and_keeps_current_and_previous_only() {
        let fx = fixture(Some("0.0.9"), "0.1.0", "0.2.0");
        let new_box = fx.id("dat/box:staging-1-0a0b0c0d");
        assert_eq!(fx.apply().await, Applied::Committed);
        let s = fx.state();
        assert!(s.attempt.is_none());
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
        assert!(fx.tag_names().iter().all(|t| !t.contains(":dat-0.0.9")), "{:?}", fx.tag_names());
        assert!(fx.staging().is_empty(), "{:?}", fx.staging());
        assert_eq!(fx.id("dat/box"), new_box);
        fx.live_is("0.2.0");
        assert!(SETUP_IMAGES.iter().all(|i| fx.id(&format!("{i}:dat-0.1.0")).is_some()), "the new previous keeps its tags");
        assert_eq!(fx.calls(), RESTARTS);
        assert!(!fx.layout.healthy(ID).exists() && !fx.layout.apply_started(ID).exists(), "markers removed");
        for step in ["startup fence", "wait idle", "retag", "swap", "restart dat-worker.service", "commit"] {
            assert!(fx.logged(&format!("apply {ID}: {step}")), "{step}: {:?}", fx.logs.lock().unwrap());
        }
        assert_eq!(fx.apply().await, Applied::NotOpen, "a finished re-run");
        assert!(!fx.layout.apply_started(ID).exists(), "NotOpen creates nothing");
    }

    #[tokio::test]
    async fn no_marker_rolls_back_by_retagging_only() {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        fx.world.slow.store(3, Ordering::SeqCst);
        // At each restart and at each probe that finds no daemon yet: the step, and whether `to` is refused.
        let seen = Arc::new(Mutex::new(vec![]));
        let (s2, l, root) = (seen.clone(), fx.layout.clone(), fx.root.clone());
        let check = Arc::new(move |when: String| {
            let st = state::read(&l).unwrap();
            let refused = gate(&l.state_json(), &root, Some("0.2.0"), 0).is_some_and(|r| r.starts_with(UPDATING));
            s2.lock().unwrap().push((when, st.attempt.map(|a| a.step), refused));
        });
        let c3 = check.clone();
        *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| check(format!("restart {u}"))));
        *fx.world.on_wait.lock().unwrap() = Some(Box::new(move || c3("probe".into())));
        let r = fx.apply().await;
        let Applied::RolledBack(why) = r else { panic!("{r:?}") };
        assert!(why.starts_with("no health marker within"), "{why}");
        let s = fx.state();
        assert!(s.attempt.is_none());
        assert!(s.failed["0.2.0"].starts_with("no health marker within"), "{:?}", s.failed);
        assert_eq!(s.current.as_deref(), Some("0.1.0"));
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
        fx.live_is("0.1.0");
        assert!(fx.docker.calls.lock().unwrap().iter().all(|c| !c.starts_with("build")), "nothing rebuilt");
        assert_eq!(fx.calls(), [RESTARTS, RESTARTS].concat());
        let seen = seen.lock().unwrap();
        // The second pair of restarts and every probe until 0.1.0 answered: still open in `rolling_back`, `to` refused.
        let rollback: Vec<_> = seen.iter().skip(2).collect();
        assert_eq!(rollback.iter().filter(|(w, _, _)| w.starts_with("restart")).count(), 2, "{seen:?}");
        assert!(rollback.iter().filter(|(w, _, _)| w == "probe").count() >= 3, "{seen:?}");
        assert!(rollback.iter().all(|(_, step, refused)| *step == Some(Step::RollingBack) && *refused), "{seen:?}");
        assert!(fx.releases() == ["0.1.0"] && fx.staging().is_empty(), "{:?} {:?}", fx.releases(), fx.staging());
    }

    #[tokio::test]
    async fn repair_closes_the_gate_before_the_stop() {
        let fx = forward();
        release_json(&fx.layout, "0.2.0", false);
        fx.world.healthy.store(false, Ordering::SeqCst);
        let seen = Arc::new(Mutex::new(vec![]));
        let (s2, l, root) = (seen.clone(), fx.layout.clone(), fx.root.clone());
        *fx.on_stop.lock().unwrap() = Some(Box::new(move |u: &str| {
            s2.lock().unwrap().push((u.to_string(), gate(&l.state_json(), &root, Some("0.2.0"), 0)));
        }));
        assert!(matches!(fx.apply().await, Applied::Repair(_)));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].0, DAEMON_UNIT);
        assert!(seen[0].1.as_deref().is_some_and(|r| r.starts_with(REPAIR)), "{seen:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn apply_waits_for_running_ops_before_any_restart() {
        let fx = forward();
        fx.set(|s| s.attempt.as_mut().unwrap().step = Step::Draining);
        let d = fx.daemon("0.1.0").await;
        fx.start_held("j1").await;
        fx.set(|s| s.attempt.as_mut().unwrap().step = Step::Applying);
        // D23: what ran at each restart.
        let (daemon, at_restart) = (d.daemon.clone(), Arc::new(Mutex::new(vec![])));
        let a2 = at_restart.clone();
        *fx.on_restart.lock().unwrap() = Some(Box::new(move |_u: &str| a2.lock().unwrap().push(daemon.running_count())));
        // Each answer of the running count that says j1 still runs.
        let (busy, inner) = (Arc::new(tokio::sync::Notify::new()), admin_running(fx.root.clone()));
        let b2 = busy.clone();
        let running = move || -> BoxFut<'static, Option<u64>> {
            let (fut, b) = (inner(), b2.clone());
            Box::pin(async move {
                let n = fut.await?;
                if n.is_some_and(|n| n > 0) {
                    b.notify_one();
                }
                Ok(n)
            })
        };
        let release = fx.release_probe();
        let wait = async {
            // Two polls (`poll` apart) saw j1 running, and nothing was restarted meanwhile.
            busy.notified().await;
            busy.notified().await;
            assert!(fx.calls().is_empty(), "no systemctl call while j1 runs: {:?}", fx.calls());
            assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running));
            assert!(fx.logged("waiting for 1"), "{:?}", fx.logs.lock().unwrap());
            fx.end_op("j1");
        };
        let (r, ()) = tokio::join!(fx.apply_with(&running, &release), wait);
        assert_eq!(r, Applied::Committed);
        assert_eq!(fx.calls(), RESTARTS);
        assert_eq!(*at_restart.lock().unwrap(), [0, 0], "nothing ran at either restart");
        until_done(&d, "j1").await;
        d.kill();
    }

    #[tokio::test]
    async fn every_error_ends_the_attempt() {
        // A staged tag missing: the promote fails before the swap.
        let fx = forward();
        fx.docker.untag("dat/egress:staging-1-0a0b0c0d").unwrap();
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::Failed(why) if why.contains("dat/egress")), "{r:?}");
        fx.live_is("0.1.0");
        assert!(fx.calls().is_empty(), "no restart: {:?}", fx.calls());
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed.contains_key("0.2.0") && s.repair.is_none(), "{s:?}");
        assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
        assert!(fx.staging().is_empty(), "{:?}", fx.staging());

        // A restart that fails: an unhealthy release, rolled back.
        let fx = forward();
        fx.systemd.fail.lock().unwrap().insert("restart dat-worker-connector.service".into());
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::RolledBack(why) if why.contains("dat-worker-connector.service")), "{r:?}");
        assert!(fx.state().attempt.is_none());
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
        fx.live_is("0.1.0");

        // An unreadable release.json of `to`: repair.
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        std::fs::write(fx.layout.release(&v("0.2.0")).join("release.json"), "{broken").unwrap();
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::Repair(why) if why.contains("release.json")), "{r:?}");
        let s = fx.state();
        assert!(s.attempt.is_none() && s.repair.as_ref().is_some_and(|r| r.version == "0.2.0"), "{s:?}");
    }

    #[tokio::test]
    async fn a_failed_return_to_previous_keeps_previous() {
        let fx = fixture(Some("0.1.0"), "0.2.0", "0.1.0");
        fx.world.healthy.store(false, Ordering::SeqCst);
        assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        fx.live_is("0.2.0");
        assert_eq!(fx.releases(), ["0.1.0", "0.2.0"]);
        assert!(SETUP_IMAGES.iter().all(|i| fx.id(&format!("{i}:dat-0.1.0")).is_some()), "{:?}", fx.tag_names());
        assert!(s.failed.contains_key("0.1.0"));
    }

    #[tokio::test]
    async fn a_marker_from_another_attempt_never_counts() {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        std::fs::create_dir_all(fx.layout.update_dir()).unwrap();
        std::fs::write(fx.layout.healthy("old"), b"").unwrap();
        // One that this attempt's killed earlier run left is removed before the restart: it doesn't count either.
        std::fs::write(fx.layout.healthy(ID), b"").unwrap();
        assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
    }

    #[tokio::test]
    async fn rollback_to_previous_false_ends_in_repair() {
        let fx = forward();
        release_json(&fx.layout, "0.2.0", false);
        fx.world.healthy.store(false, Ordering::SeqCst);
        let r = fx.apply().await;
        let Applied::Repair(why) = r else { panic!("{r:?}") };
        let s = fx.state();
        assert!(s.attempt.is_none());
        assert_eq!(s.repair.as_ref().map(|r| (r.version.as_str(), r.why.as_str())), Some(("0.2.0", why.as_str())));
        assert_eq!(s.failed.get("0.2.0"), Some(&why));
        assert_eq!(s.current.as_deref(), Some("0.2.0"));
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        assert_eq!(fx.calls(), [RESTARTS.as_slice(), &["systemctl stop dat-worker.service"]].concat());
        assert_eq!(*fx.world.daemon.lock().unwrap(), None, "the daemon stays stopped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_killed_retag_is_undone_by_every_ending_onto_from() {
        // Killed after step 3's retag, before the swap, three times; then the connector gives up (decision 12).
        let fx = forward();
        for _ in 0..3 {
            assert!(state::claim_apply(&fx.layout, ID, Duration::from_secs(1)).unwrap());
            fx.retagged();
        }
        fx.live_is("0.2.0");
        let d = fx.daemon("0.1.0").await;
        fx.updater().give_up(&fx.state().attempt.unwrap()).await.unwrap();
        let s = fx.state();
        assert!(s.attempt.is_none() && s.failed["0.2.0"].starts_with("the apply unit kept ending") && s.repair.is_none(), "{s:?}");
        assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
        fx.live_is("0.1.0");
        assert!(fx.calls().is_empty(), "{:?}", fx.calls());
        d.kill();

        // Step 4 fails after the swap while the daemon still answers `from`: step 7 retags and swaps back, no restart.
        let fx = forward();
        fx.systemd.fail.lock().unwrap().insert("restart dat-worker.service".into());
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::RolledBack(_)), "{r:?}");
        assert_eq!(fx.calls(), ["systemctl restart dat-worker.service", "systemctl start dat-worker-connector.service"],
            "the failed restart, then only the connector");
        assert!(fx.logged("already runs 0.1.0"), "{:?}", fx.logs.lock().unwrap());
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
        // Retention removed `:dat-0.2.0`, never an image a live tag uses.
        fx.live_is("0.1.0");
        assert!(fx.tag_names().iter().all(|t| !t.contains(":dat-0.2.0") && !t.contains(":staging-")), "{:?}", fx.tag_names());
    }

    #[tokio::test]
    async fn repair_keeps_current_on_to_across_restarts() {
        let fx = forward();
        release_json(&fx.layout, "0.2.0", false);
        fx.world.healthy.store(false, Ordering::SeqCst);
        let links = Arc::new(Mutex::new(vec![]));
        let (l2, l) = (links.clone(), fx.layout.clone());
        *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| l2.lock().unwrap().push((u.to_string(), l.current()))));
        assert!(matches!(fx.apply().await, Applied::Repair(_)));
        let s = fx.state();
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        // A reboot: `follow_state` from the file leaves the link on `to`. (A connector restart's `resume_early` is
        // Task 6's to test.)
        fx.layout.follow_state(&fx.state()).unwrap();
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
        let links = links.lock().unwrap();
        assert!(!links.is_empty() && links.iter().all(|(_, at)| *at == Some(v("0.2.0"))), "no unit started on 0.1.0: {links:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repair_before_the_swap_keeps_from() {
        // apply: the retag fails, and so does the return to `from`'s images.
        let fx = forward();
        fx.docker.untag("dat/egress:staging-1-0a0b0c0d").unwrap();
        fx.docker.untag("dat/egress:dat-0.1.0").unwrap();
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::Repair(why) if why.contains("manual repair")), "{r:?}");
        let s = fx.state();
        assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
        assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.1.0"));
        assert!(fx.calls().is_empty(), "the daemon answers 0.1.0: nothing stopped: {:?}", fx.calls());

        // The connector's give-up (decision 12) whose `live_from(from)` fails.
        let fx = forward();
        fx.docker.untag("dat/egress:dat-0.1.0").unwrap();
        let d = fx.daemon("0.1.0").await;
        fx.updater().give_up(&fx.state().attempt.unwrap()).await.unwrap();
        let s = fx.state();
        assert_eq!((s.current.as_deref(), fx.layout.current()), (Some("0.1.0"), Some(v("0.1.0"))));
        assert_eq!(s.repair.map(|r| r.version).as_deref(), Some("0.1.0"));
        d.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rollback_re_run_never_restarts_a_daemon_on_from() {
        let fx = forward();
        fx.retagged();
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        fx.set(|s| {
            s.attempt.as_mut().unwrap().step = Step::RollingBack;
            s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
        });
        // The `from` daemon (gate case (b) admits it) took a job after the rollback's restart.
        let d = fx.daemon("0.1.0").await;
        fx.start_held("j1").await;
        let (running, release) = (admin_running(fx.root.clone()), hello_release(fx.root.clone()));
        let r = fx.apply_with(&running, &release).await;
        assert_eq!(r, Applied::RolledBack("no health marker within 120 s".into()));
        assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "only the connector, never the daemon");
        assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running), "j1 runs on");
        assert_eq!(fx.layout.current(), Some(v("0.1.0")));
        fx.live_is("0.1.0");
        assert!(fx.state().attempt.is_none());
        fx.end_op("j1");
        until_done(&d, "j1").await;
        d.kill();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_from_daemon_that_came_up_after_the_swap_is_never_restarted() {
        let fx = forward();
        fx.retagged();
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        fx.set(|s| {
            s.attempt.as_mut().unwrap().step = Step::RollingBack;
            s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
        });
        // The rollback's first probe sees the `to` daemon. Then a crashing `to` daemon is restarted onto the swapped
        // link as `from` and admits a job after the idle wait answered 0; the probes before the restart error twice.
        let d = fx.daemon("0.1.0").await;
        fx.start_held("j1").await;
        let (n, real) = (Arc::new(AtomicU32::new(0)), hello_release(fx.root.clone()));
        let n2 = n.clone();
        let release = move || -> BoxFut<'static, Option<String>> {
            match n2.fetch_add(1, Ordering::SeqCst) {
                0 => Box::pin(async { Ok(Some("0.2.0".to_string())) }),
                1 | 2 => Box::pin(async { anyhow::bail!("the daemon's socket reset") }),
                _ => real(),
            }
        };
        let r = fx.apply_with(&idle, &release).await;
        assert_eq!(r, Applied::RolledBack("no health marker within 120 s".into()));
        assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "no daemon restart");
        assert_eq!(d.daemon.ops.status("j1").unwrap(), Some(Status::Running), "j1 runs on");
        assert!(n.load(Ordering::SeqCst) >= 4, "asked again after the errors");
        assert!(fx.state().attempt.is_none());
        fx.end_op("j1");
        until_done(&d, "j1").await;
        d.kill();
    }

    /// The production seam over a daemon.sock that accepts and never answers `hello`: unclear, never "not `from`".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unclear_daemon_is_never_restarted_by_the_rollback() {
        let fx = forward();
        fx.retagged();
        fx.layout.swap_current(&v("0.2.0")).unwrap();
        fx.set(|s| {
            s.attempt.as_mut().unwrap().step = Step::RollingBack;
            s.failed.insert("0.2.0".into(), "no health marker within 120 s".into());
        });
        let sock = socket_path(&fx.root);
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // Holds daemon.lock, as a daemon that runs does.
        let held = crate::worker::daemon::lock_root(&fx.root).unwrap().unwrap();
        let silent = tokio::spawn(async move {
            loop {
                let (s, _) = listener.accept().await.unwrap();
                drop(s);
            }
        });
        let release = real_daemon_release(fx.root.clone());
        let daemon_calls = |fx: &Fx| fx.calls().into_iter().filter(|c| c.ends_with(DAEMON_UNIT)).collect::<Vec<_>>();
        let apply = fx.apply_with(&idle, &release);
        tokio::pin!(apply);
        assert!(tokio::time::timeout(Duration::from_millis(500), &mut apply).await.is_err(), "it waits while the daemon is unclear");
        assert!(daemon_calls(&fx).is_empty(), "no daemon restart while unclear: {:?}", fx.calls());
        // The daemon is gone (no socket, daemon.lock free): proven absent, so it is started.
        silent.abort();
        std::fs::remove_file(&sock).unwrap();
        drop(held);
        assert_eq!(apply.await, Applied::RolledBack("no health marker within 120 s".into()));
        assert_eq!(daemon_calls(&fx), ["systemctl start dat-worker.service"]);
    }

    /// The Repair's stop is fenced by install.lock: a `setup --local` that repairs the worker meanwhile is never
    /// undone by the old apply's stop, and one that holds install.lock at the Repair skips the stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repair_never_stops_a_worker_its_owner_repaired_meanwhile() {
        let fx = forward();
        release_json(&fx.layout, "0.2.0", false);
        fx.world.healthy.store(false, Ordering::SeqCst);
        // At each stop: does state.json still say repair?
        let stops = Arc::new(Mutex::new(vec![]));
        let (s2, l) = (stops.clone(), fx.layout.clone());
        *fx.on_stop.lock().unwrap() = Some(Box::new(move |u: &str| s2.lock().unwrap().push((u.to_string(), state::read(&l).unwrap().repair.is_some()))));
        // The Repair's idle wait can't tell for a while (a transient admin-probe error).
        let (paused, asked) = (Arc::new(AtomicBool::new(true)), Arc::new(tokio::sync::Notify::new()));
        let (p2, a2, l) = (paused.clone(), asked.clone(), fx.layout.clone());
        let running = move || -> BoxFut<'static, Option<u64>> {
            let in_repair = state::read(&l).unwrap().repair.is_some();
            let (p, a) = (p2.clone(), a2.clone());
            Box::pin(async move {
                if in_repair && p.load(Ordering::SeqCst) {
                    a.notify_one();
                    anyhow::bail!("the admin socket reset");
                }
                Ok(Some(0))
            })
        };
        // The owner's `setup --local` meanwhile: install.lock, then the repair cleared and the worker restarted on 0.2.0.
        let (l, p3, a3) = (fx.layout.clone(), paused.clone(), asked.clone());
        let setup = tokio::spawn(async move {
            a3.notified().await;
            let mut repaired = false;
            for _ in 0..15 {
                if let Some(_install) = state::try_install_lock(&l).unwrap() {
                    let _held = state::lock(&l, Duration::from_secs(5)).unwrap();
                    let mut s = state::read(&l).unwrap();
                    s.repair = None;
                    state::write(&l, &s).unwrap();
                    repaired = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            p3.store(false, Ordering::SeqCst);
            repaired
        });
        let release = fx.release_probe();
        assert!(matches!(fx.apply_with(&running, &release).await, Applied::Repair(_)));
        let repaired = setup.await.unwrap();
        let stops = stops.lock().unwrap().clone();
        assert!(stops.iter().all(|(_, repair)| *repair), "a stop after the owner's repair: {stops:?}");
        assert!(!repaired, "setup --local waits for the finalizer's install.lock");
        assert_eq!(stops.len(), 1, "{stops:?}");

        // install.lock held at the Repair (setup --local runs): the Repair is written, nothing is stopped.
        let fx = forward();
        release_json(&fx.layout, "0.2.0", false);
        fx.world.healthy.store(false, Ordering::SeqCst);
        let _install = state::try_install_lock(&fx.layout).unwrap().unwrap();
        assert!(matches!(fx.apply().await, Applied::Repair(_)));
        assert!(fx.state().repair.is_some());
        assert_eq!(fx.calls(), RESTARTS, "no stop");
        assert!(fx.logged("install.lock"), "{:?}", fx.logs.lock().unwrap());
    }

    /// The commit's retention runs under state.lock with fresh state: a request that starts right after the commit
    /// never loses its partial or its verified release.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_commits_retention_never_removes_the_next_attempts_release() {
        let fx = forward();
        let next = Arc::new(Mutex::new(None));
        let (l, n2) = (fx.layout.clone(), next.clone());
        *fx.on_log.lock().unwrap() = Some(Box::new(move |line: &str| {
            if !line.contains("retention") || n2.lock().unwrap().is_some() {
                return;
            }
            // A new owner request (attempt B to 0.3.0), as soon as state.lock is free.
            let l = l.clone();
            *n2.lock().unwrap() = Some(std::thread::spawn(move || {
                let _held = state::lock(&l, Duration::from_secs(10)).unwrap();
                let mut s = state::read(&l).unwrap();
                s.attempt = Some(Attempt { id: "2-0b0b0c0d".into(), to: "0.3.0".into(), from: "0.2.0".into(), step: Step::Fetching,
                    mode: Mode::Optional, by: By::Owner, started_at: 2, staged: vec![], back: false, waiting_for: None, last_error: None });
                state::write(&l, &s).unwrap();
                std::fs::create_dir_all(l.partial(&v("0.3.0"), "2-0b0b0c0d")).unwrap();
                release_json(&l, "0.3.0", true);
            }));
            std::thread::sleep(Duration::from_millis(200));
        }));
        assert_eq!(fx.apply().await, Applied::Committed);
        next.lock().unwrap().take().expect("retention ran").join().unwrap();
        assert!(fx.layout.partial(&v("0.3.0"), "2-0b0b0c0d").is_dir(), "B's partial survives");
        assert!(fx.layout.release(&v("0.3.0")).join("release.json").is_file(), "B's release survives");
        assert_eq!(fx.state().attempt.unwrap().id, "2-0b0b0c0d");
    }

    #[tokio::test]
    async fn a_rollback_whose_from_never_answers_still_ends() {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        *fx.world.silent.lock().unwrap() = Some("0.1.0".into());
        let started = std::time::Instant::now();
        assert!(matches!(fx.apply().await, Applied::RolledBack(_)));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(fx.state().attempt.is_none());
        assert!(fx.logged("0.1.0 didn't answer"), "{:?}", fx.logs.lock().unwrap());
        assert_eq!(fx.calls(), [RESTARTS, RESTARTS].concat(), "one rollback restart, no relaunch loop");
    }

    #[tokio::test]
    async fn a_re_run_after_a_crash_at_each_step_finishes_the_same_attempt() {
        let committed = {
            let fx = forward();
            assert_eq!(fx.apply().await, Applied::Committed);
            fx.end()
        };
        let (rolled, why) = {
            let fx = forward();
            fx.world.healthy.store(false, Ordering::SeqCst);
            let r = fx.apply().await;
            let Applied::RolledBack(why) = r else { panic!("{r:?}") };
            (fx.end(), why)
        };
        type Crash = Box<dyn Fn(&Fx)>;
        let to = || v("0.2.0");
        let commits: Vec<(&str, Crash)> = vec![
            ("after the retag", Box::new(|fx: &Fx| fx.retagged())),
            ("after the swap", Box::new(move |fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&to()).unwrap();
            })),
            ("after the first restart", Box::new(move |fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&to()).unwrap();
                *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
            })),
            ("after the marker, before the commit", Box::new(move |fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&to()).unwrap();
                *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
                std::fs::write(fx.layout.healthy(ID), b"").unwrap();
                let l = fx.layout.clone();
                // The old marker is gone before the restart: only a fresh one counts.
                *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| assert!(!l.healthy(ID).exists(), "a stale marker at {u}")));
            })),
            ("after the commit dropped the staging tags, before its write", Box::new(move |fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&to()).unwrap();
                *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
                stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
            })),
            ("after the commit's write", Box::new(move |fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&to()).unwrap();
                // Staging tags go before the write (nothing would know them after it).
                stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
                fx.set(|s| {
                    crate::update::attempt::end_applying(s, ID, crate::update::attempt::Ending::Committed).unwrap();
                });
            })),
        ];
        for (at, crash) in commits {
            let fx = forward();
            crash(&fx);
            let r = fx.apply().await;
            let want = if at == "after the commit's write" { Applied::NotOpen } else { Applied::Committed };
            assert_eq!(r, want, "{at}");
            assert_eq!(fx.end(), committed, "{at}");
            assert_eq!(fx.apply().await, Applied::NotOpen, "{at}");
        }
        let rollbacks: Vec<(&str, Crash)> = vec![
            ("after rolling_back was written", Box::new(|fx: &Fx| {
                fx.retagged();
                fx.layout.swap_current(&v("0.2.0")).unwrap();
                *fx.world.daemon.lock().unwrap() = Some("0.2.0".into());
            })),
            ("after the rollback's restarts, before its final write", Box::new(|fx: &Fx| {
                fx.retagged();
                stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
            })),
            ("between the rollback's daemon and connector restarts", Box::new(|fx: &Fx| {
                fx.retagged();
                stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
            })),
            ("after the rollback dropped the staging tags, before its final write", Box::new(|fx: &Fx| {
                fx.retagged();
                stage::live_from(&*fx.docker, &v("0.1.0")).unwrap();
                stage::drop_tags(&*fx.docker, &fx.state().attempt.unwrap().staged);
            })),
        ];
        for (at, crash) in rollbacks {
            let fx = forward();
            fx.world.healthy.store(false, Ordering::SeqCst);
            crash(&fx);
            fx.set(|s| {
                s.attempt.as_mut().unwrap().step = Step::RollingBack;
                s.failed.insert("0.2.0".into(), why.clone());
            });
            assert_eq!(fx.apply().await, Applied::RolledBack(why.clone()), "{at}");
            assert_eq!(fx.end(), rolled, "{at}");
            assert_eq!(fx.apply().await, Applied::NotOpen, "{at}");
            if !at.starts_with("after rolling_back was written") {
                // The daemon answers `from`: never restarted; the connector is (it may still be `to`'s).
                assert_eq!(fx.calls(), ["systemctl start dat-worker-connector.service"], "{at}");
            }
        }
    }

    #[tokio::test]
    async fn retained_images_missing_is_a_repair_not_a_hang() {
        let fx = forward();
        fx.world.healthy.store(false, Ordering::SeqCst);
        // Another Unix user's commit removed every `:dat-0.1.0` meanwhile (spec §5.4).
        let (l, d) = (fx.layout.clone(), fx.docker.clone());
        *fx.on_restart.lock().unwrap() = Some(Box::new(move |u: &str| {
            if u == DAEMON_UNIT && l.current() == Some(v("0.2.0")) {
                for i in SETUP_IMAGES {
                    d.untag(&format!("{i}:dat-0.1.0")).unwrap();
                }
            }
        }));
        let r = fx.apply().await;
        assert!(matches!(&r, Applied::Repair(why) if why.contains("manual repair")), "{r:?}");
        let s = fx.state();
        assert!(s.attempt.is_none() && s.repair.as_ref().is_some_and(|r| r.version == "0.2.0"), "{s:?}");
        assert_eq!(fx.layout.current(), Some(v("0.2.0")));
    }
}
