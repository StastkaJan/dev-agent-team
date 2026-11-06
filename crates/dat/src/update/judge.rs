//! The connector's hello judge (spec §4.2 step 4, §8, §9.4; plan R2d decisions 2, 3, 7, 8, 10, 13): a snapshot
//! taken without state.lock, `decide`, then the action with `Updater::try_request`, never waiting on a lock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Map;

use super::attempt::Request;
use super::compat::{self, Side};
use super::decide::{self, Action, Answer, Reply, UpdateInfo, View};
use super::engine::{Outcome, Updater};
use super::layout::{Install, Layout};
use super::settings;
use super::state::{self, Attempt, By, State, Step};
use super::sys::Docker;
use super::version::Release;
use crate::worker::link::{Hello, Refuse, Welcome};
use crate::worker::proto;

/// How long a live tag's label is trusted (decision 7); the cache is also cleared at every attempt step.
const LABELS_FOR: Duration = Duration::from_secs(10);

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

/// `state.previous` and its side, when it is installed whole.
type PreviousSide = (Option<String>, Option<(Release, Side)>);

/// What the label cache is valid for: `current` and the open attempt's id and step.
type Epoch = (Option<String>, Option<(String, Step)>);

#[derive(Default)]
struct Labels {
    epoch: Option<Epoch>,
    since: Option<Instant>,
    labels: BTreeMap<String, Option<String>>,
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
    labels: Mutex<Labels>,
    docker_said: Said,
    state_said: Said,
}

impl Judge {
    /// Computes this release's side (blocking file reads) and logs the images it can't judge (decision 2).
    pub fn new(root: PathBuf, install: Install, layout: Layout, docker: Arc<dyn Docker>, updater: Option<Arc<Updater>>) -> Judge {
        let side = Side::of(&install, proto::VERSION);
        let unjudged: Vec<&str> = crate::worker::status::SETUP_IMAGES.iter().copied().filter(|i| !side.contexts.contains_key(*i)).collect();
        if !unjudged.is_empty() {
            log(&format!("the hello doesn't judge {}: no build context for them under {}", unjudged.join(", "), install.asset_root().display()));
        }
        Judge { install, layout, docker, updater, root, side, previous: Mutex::default(), labels: Mutex::default(),
            docker_said: Said::default(), state_said: Said::default() }
    }

    /// The judge of `up`'s install.
    pub fn of(up: &Arc<Updater>) -> Judge {
        Judge::new(up.root.clone(), up.install.clone(), up.layout.clone(), up.docker.clone(), Some(up.clone()))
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
    /// `recovering`: R2c's admission barrier is closed.
    pub async fn on_hello(self: &Arc<Self>, hello: &Hello, recovering: bool) -> Option<Result<Welcome, Refuse>> {
        let (me, h) = (self.clone(), hello.clone());
        let (answer, s) = match tokio::task::spawn_blocking(move || me.judge(&h, recovering)).await {
            Ok(judged) => judged?,
            Err(e) => {
                log(&format!("judging a hello failed: {e}"));
                return None;
            }
        };
        if let Some(r) = answer.asked {
            self.ask(r).await;
        }
        match self.act(answer.reply, answer.action, &s).await {
            Reply::Welcome(info) => Some(Ok(Welcome {
                worker: crate::worker::connector::cli::code_name(&crate::worker::hostname()),
                release: self.own().map(|v| v.as_str()),
                proto: self.side.proto,
                update: info.and_then(|i| serde_json::to_value(i).ok()),
            })),
            Reply::Refuse { kind, detail, extra } => Some(Err(Refuse { kind, detail, extra })),
            Reply::Close => None,
        }
    }

    /// The snapshot and the decision, on a blocking thread. `None`: state.json can't be read (logged once).
    fn judge(&self, hello: &Hello, recovering: bool) -> Option<(Answer, State)> {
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
        let view = View {
            worker_arch: std::env::consts::ARCH,
            own: self.own(),
            updater: self.updater.is_some(),
            side: &self.side,
            previous: self.previous_side(s.previous.as_deref()),
            current_info,
            state: &s,
            installing: state::installing(&self.layout),
            recovering,
            settings: &settings,
            waiting_for: self.updater.as_ref().and_then(|u| u.waiting_for()),
        };
        let answer = decide::decide(hello, &view, &mut |judged| self.live(judged, &epoch));
        Some((answer, s))
    }

    /// The retained previous release's side (its release.json's proto, its asset root's contexts), recomputed when
    /// `state.previous` changes. `None` when it isn't installed whole.
    fn previous_side(&self, previous: Option<&str>) -> Option<(Release, Side)> {
        let mut cached = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, side)) = cached.as_ref().filter(|(at, _)| at.as_deref() == previous) {
            return side.clone();
        }
        let side = previous.and_then(|p| Release::parse(p).ok()).and_then(|v| {
            let info = self.layout.release_info(&v)?;
            let install = Install::Layout { layout: self.layout.clone(), version: v.clone() };
            install.asset_root().is_dir().then(|| (v, Side::of(&install, info.proto)))
        });
        *cached = Some((previous.map(String::from), side.clone()));
        side
    }

    /// `compat::live_mismatch` over the label cache (decision 7); a Docker error is logged when it changes.
    fn live(&self, judged: &[String], epoch: &Epoch) -> anyhow::Result<Vec<String>> {
        let mut c = self.labels.lock().unwrap_or_else(|e| e.into_inner());
        if c.epoch.as_ref() != Some(epoch) || c.since.is_none_or(|t| t.elapsed() >= LABELS_FOR) {
            *c = Labels { epoch: Some(epoch.clone()), since: Some(Instant::now()), labels: BTreeMap::new() };
        }
        let mut label = |tag: &str| -> anyhow::Result<Option<String>> {
            if let Some(l) = c.labels.get(tag) {
                return Ok(l.clone());
            }
            let l = self.docker.label(tag)?;
            c.labels.insert(tag.to_string(), l.clone());
            Ok(l)
        };
        let out = compat::live_mismatch(&mut label, &self.side, judged);
        self.docker_said.note(out.as_ref().err().map(|e| format!("can't read the live images' labels (laptops are welcomed meanwhile): {e:#}")));
        out
    }

    /// Decision 8: `asked = r`, best effort (skipped when state.lock is busy).
    async fn ask(&self, r: String) {
        if self.updater.is_none() {
            return;
        }
        let l = self.layout.clone();
        let wrote = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let Some(_held) = state::try_lock(&l)? else { return Ok(()) };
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

    /// The decision's action, and the answer it comes to: a compatible laptop always keeps its welcome (decision 3);
    /// an incompatible one is told what happened (decision 10).
    async fn act(&self, reply: Reply, action: Action, s: &State) -> Reply {
        let Some(up) = &self.updater else { return reply };
        match action {
            Action::None => reply,
            Action::Abandon(id) => {
                // `begin` abandons a controller's attempt while `update.auto` is off, under the lock (an owner who took
                // it over meanwhile keeps it); a busy lock leaves it to the engine's next step.
                if let Some((a, to)) = s.attempt.as_ref().filter(|a| a.id == id).and_then(|a| Some((a, Release::parse(&a.to).ok()?))) {
                    let req = Request { to, by: By::Controller, mode: a.mode, allow_downgrade: false, confirmed_current: None };
                    let _ = up.try_request(req).await;
                }
                reply
            }
            Action::Start(req) => {
                let to = req.to.as_str();
                let done = up.try_request(req).await;
                let open = match &done {
                    Ok(Some(Outcome::Started(a) | Outcome::Upgraded(a) | Outcome::Same(a))) => Some(a.clone()),
                    _ => None,
                };
                match reply {
                    Reply::Welcome(info) => Reply::Welcome(open.map(|a| self.info(&a, up)).or(info)),
                    _ => match (open, done) {
                        (Some(a), _) => decide::updating(&a, up.waiting_for()),
                        // Skipped: state.lock is busy (an owner's `setup --local`, or a step being written).
                        (None, Ok(None)) => Reply::Refuse { kind: "updating".into(), detail: "the update state is busy".into(), extra: Map::new() },
                        (None, Ok(Some(_))) => self.refused(&to, "the update request changed nothing", up),
                        (None, Err(why)) => self.refused(&to, &why, up),
                    },
                }
            }
        }
    }

    /// Decision 10: `begin` refused the action under the lock (a race with the owner or another hello): `updating`
    /// for the attempt now open, else `update_failed` with the refusal.
    fn refused(&self, to: &str, why: &str, up: &Updater) -> Reply {
        if let Some(a) = state::read(&self.layout).ok().and_then(|s| s.attempt) {
            return decide::updating(&a, up.waiting_for());
        }
        let mut extra = Map::new();
        extra.insert("version".into(), to.into());
        extra.insert("why".into(), why.into());
        Reply::Refuse { kind: "update_failed".into(), detail: format!("the update to {to} was refused: {why}"), extra }
    }

    /// `welcome.update` for attempt `a` (decision 9).
    fn info(&self, a: &Attempt, up: &Updater) -> UpdateInfo {
        UpdateInfo {
            state: a.step,
            to: a.to.clone(),
            mode: a.mode,
            waiting_for: if a.step == Step::Draining { up.waiting_for().or(a.waiting_for) } else { None },
            retrying: a.last_error.is_some(),
        }
    }
}
