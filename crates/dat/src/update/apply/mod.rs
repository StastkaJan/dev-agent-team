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
mod tests;
