//! The hello decision (spec §8, §9.2, §9.4's "Hello answer" column; plan R2d decisions 3-6, 8, 9, 14): pure, over
//! a snapshot. The caller applies the action under state.lock, where `attempt::begin`/`abandon` re-check every rule.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::attempt::Request;
use super::compat::{self, Fit, Side};
use super::manifest::ReleaseInfo;
use super::settings::UpdateSettings;
use super::state::{Attempt, By, Mode, State, Step};
use super::version::Release;
use crate::worker::link::Hello;

/// What the hello is judged against: a snapshot, taken without holding state.lock.
pub struct View<'a> {
    pub worker_arch: &'a str,
    /// This connector's release (None: a checkout or dev build).
    pub own: Option<Release>,
    pub updater: bool,
    pub side: &'a Side,
    /// The retained previous release: its version, its side (from its asset root and release.json).
    pub previous: Option<(Release, Side)>,
    /// The retained previous release's release.json (its own `auto` and `min_updater` bind a return to it).
    pub previous_info: Option<ReleaseInfo>,
    /// The current release's release.json (`rollback_to_previous`).
    pub current_info: Option<ReleaseInfo>,
    pub state: &'a State,
    pub installing: bool,
    /// R2c's admission barrier is still closed (decision 3, step 2b).
    pub recovering: bool,
    pub settings: &'a UpdateSettings,
    pub waiting_for: Option<u64>,
}

/// `Close`: no answer; the connector closes the link (the laptop sees `NoWelcome`).
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Welcome(Option<UpdateInfo>),
    Refuse { kind: String, detail: String, extra: Map<String, Value> },
    Close,
}

/// `welcome.update` (decision 9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub state: Step,
    pub to: String,
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retrying: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Start(Request),
    /// The open controller attempt's id, `update.auto` being off (spec §9.4 superseding).
    Abandon(String),
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub reply: Reply,
    pub action: Action,
    /// Decision 8: the release to record as `asked`, when it changes.
    pub asked: Option<String>,
}

/// Decisions 3-6. `live` is called only for a compatible laptop (it reads Docker).
pub fn decide(hello: &Hello, v: &View, live: &mut dyn FnMut(&[String]) -> anyhow::Result<Vec<String>>) -> Answer {
    let asked = asked(hello, v.state);
    let (reply, action) = judge(hello, v, live);
    Answer { reply, action, asked }
}

/// Decision 8: a release other than `current`, and not the one already stored.
fn asked(hello: &Hello, s: &State) -> Option<String> {
    let r = hello.release.as_deref().filter(|r| Release::parse(r).is_ok())?;
    (s.current.as_deref() != Some(r) && s.asked.as_deref() != Some(r)).then(|| r.to_string())
}

fn judge(hello: &Hello, v: &View, live: &mut dyn FnMut(&[String]) -> anyhow::Result<Vec<String>>) -> (Reply, Action) {
    let open = v.state.attempt.as_ref();
    // (1) The apply unit's steps: nothing else is decided, nothing abandoned.
    if let Some(a) = open.filter(|a| matches!(a.step, Step::Applying | Step::RollingBack)) {
        return (updating(a, v.waiting_for), Action::None);
    }
    // (2) Repair: the daemon is stopped or gated, for every hello.
    if let Some(r) = &v.state.repair {
        return (refuse("update_failed", format!("{} needs a manual repair", r.version), [("version", r.version.as_str().into()), ("why", "manual repair".into())]), Action::None);
    }
    // (2b) The admission barrier is still closed. Neither answer abandons anything: the engine abandons an auto-off
    // controller's attempt at its next step.
    if v.recovering {
        return (open.map_or(Reply::Close, |a| updating(a, v.waiting_for)), Action::None);
    }
    // Auto off abandons a controller's attempt in fetching/building/draining; the rest sees no attempt.
    let (open, abandon) = match open {
        Some(a) if !v.settings.auto && a.by == By::Controller && matches!(a.step, Step::Fetching | Step::Building | Step::Draining) =>
            (None, Action::Abandon(a.id.clone())),
        other => (other, Action::None),
    };
    let ctx = Ctx { hello, v, open };
    let (reply, action) = match compat::fit(hello, v.side, v.worker_arch) {
        Fit::Compatible { judged } => ctx.compatible(&judged, live),
        Fit::Incompatible { why } => ctx.incompatible(&why),
    };
    (reply, if action == Action::None { abandon } else { action })
}

struct Ctx<'h, 'v, 'a> {
    hello: &'h Hello,
    v: &'v View<'a>,
    /// The open attempt, unless this hello abandons it.
    open: Option<&'v Attempt>,
}

impl Ctx<'_, '_, '_> {
    /// The laptop's release, when it names a valid one.
    fn laptop(&self) -> Option<Release> {
        self.hello.release.as_deref().and_then(|r| Release::parse(r).ok())
    }

    fn start(to: &Release, mode: Mode) -> Action {
        Action::Start(Request { to: to.clone(), by: By::Controller, mode, allow_downgrade: false, confirmed_current: None })
    }

    /// (3): `images_missing` when a judged live tag lost its label, else `welcome`, whatever the action.
    fn compatible(&self, judged: &[String], live: &mut dyn FnMut(&[String]) -> anyhow::Result<Vec<String>>) -> (Reply, Action) {
        // While its owner installs, the live tags may be half retagged (`setup --local`): they aren't read.
        if !self.v.installing {
            match live(judged) {
                Ok(missing) if !missing.is_empty() =>
                    return (refuse("images_missing", format!("live images without this release's label: {}", missing.join(", ")), []), Action::None),
                // Docker unreadable: not this laptop's fault; its jobs report the error themselves.
                Ok(_) | Err(_) => {}
            }
        }
        let info = self.open.map(|a| UpdateInfo {
            state: a.step,
            to: a.to.clone(),
            mode: a.mode,
            waiting_for: if a.step == Step::Draining { self.v.waiting_for.or(a.waiting_for) } else { None },
            retrying: a.last_error.is_some(),
        });
        (Reply::Welcome(info), self.optional_start())
    }

    /// An optional controller start, only when eligible (decision 3, step 3).
    fn optional_start(&self) -> Action {
        let (v, s) = (self.v, self.v.state);
        let Some(l) = self.laptop() else { return Action::None };
        let newer = v.own.as_ref().is_some_and(|own| l > *own);
        let key = l.as_str();
        let blocked = match self.open {
            None => false,
            // Same target: nothing to change; another controller target is superseded; an owner's or a later
            // release's attempt is never touched by a hello.
            Some(a) => a.to == key || a.by == By::Owner || a.step == Step::Unknown,
        };
        if !newer || !v.updater || !v.settings.auto || s.failed.contains_key(&key) || s.manual.contains_key(&key) || v.installing || blocked {
            return Action::None;
        }
        Self::start(&l, Mode::Optional)
    }

    /// (4): the owner installing, then no release, no updater, then forward / back / same release.
    fn incompatible(&self, why: &str) -> (Reply, Action) {
        let v = self.v;
        if v.installing {
            return (refuse("updating", "its owner is installing dat".into(), []), Action::None);
        }
        let Some(l) = self.laptop() else {
            return (refuse("no_release", format!("a development build: {why}"), []), Action::None);
        };
        let own = match (&v.own, v.updater) {
            (Some(own), true) => own,
            _ => return (refuse("no_updater", format!("no self-update here: {why}"), []), Action::None),
        };
        match l.cmp(own) {
            std::cmp::Ordering::Greater => self.forward(&l, why),
            std::cmp::Ordering::Less => self.back(&l, own, why),
            std::cmp::Ordering::Equal => (refuse("no_release", "same release, other image contexts".into(), []), Action::None),
        }
    }

    /// An open attempt the laptop must wait for, or the one to `l` made needed; `None` when it can be superseded.
    fn wait_for_open(&self, l: &Release) -> Option<(Reply, Action)> {
        let a = self.open?;
        let reply = updating(a, self.v.waiting_for);
        if a.to == l.as_str() && a.step != Step::Unknown {
            Some((reply, Self::start(l, Mode::Needed)))
        } else if a.by == By::Owner || a.step == Step::Unknown {
            Some((reply, Action::None))
        } else {
            None
        }
    }

    /// `update.auto` is off: an open owner attempt (the owner may be installing this laptop's release) or one at a
    /// later release's step (nothing here touches it) is waited for, else `auto_update_off`. Nothing is started.
    fn auto_off(&self, why: &str) -> (Reply, Action) {
        match self.open.filter(|a| a.by == By::Owner || a.step == Step::Unknown) {
            Some(a) => (updating(a, self.v.waiting_for), Action::None),
            None => (refuse("auto_update_off", format!("{why}; automatic updates are off"), []), Action::None),
        }
    }

    /// Decision 4.
    fn forward(&self, l: &Release, why: &str) -> (Reply, Action) {
        let s = self.v.state;
        let key = l.as_str();
        if !self.v.settings.auto {
            return self.auto_off(why);
        }
        if let Some(f) = s.failed.get(&key) {
            return (refuse("update_failed", format!("{key} failed here: {f}"), [("version", key.as_str().into()), ("why", f.as_str().into())]), Action::None);
        }
        if s.manual.contains_key(&key) {
            return (refuse("manual_update", format!("{key} needs a manual install"), [("version", key.as_str().into())]), Action::None);
        }
        if let Some(answer) = self.wait_for_open(l) {
            return answer;
        }
        (updating_to(&key, Step::Fetching, None, false), Self::start(l, Mode::Needed))
    }

    /// Decision 5: back to the retained `previous` only when all three conditions hold.
    fn back(&self, l: &Release, own: &Release, why: &str) -> (Reply, Action) {
        let v = self.v;
        if !v.settings.auto {
            return self.auto_off(why);
        }
        let key = l.as_str();
        // Its release.json too: a return is judged by it (below).
        let fits = v.previous_info.is_some() && v.previous.as_ref().is_some_and(|(p, side)| p == l
            && matches!(compat::fit(self.hello, side, v.worker_arch), Fit::Compatible { .. }));
        let allowed = v.current_info.as_ref().is_some_and(|i| i.rollback_to_previous);
        // `attempt::begin` refuses a controller's request for a failed or manual release, a return included.
        let marked = v.state.failed.contains_key(&key) || v.state.manual.contains_key(&key);
        if !fits || !allowed || marked {
            let own = own.as_str();
            return (refuse("laptop_older", format!("{why}; this worker is on {own}"), [("version", own.as_str().into())]), Action::None);
        }
        if let Some(answer) = self.wait_for_open(l) {
            return answer;
        }
        // The return skips the download step and its policy check: previous's own release.json decides here (and in
        // `attempt::begin`, under the lock), as a forward release's does.
        if let Some(Err(why)) = v.previous_info.as_ref().map(|info| super::attempt::back_policy(info, Some(own))) {
            return (refuse("manual_update", why, [("version", key.as_str().into())]), Action::None);
        }
        (updating_to(&key, Step::Building, None, false), Self::start(l, Mode::Needed))
    }
}

/// The `updating` refusal for an open attempt, as §8 words it: `{to, fetching|building: true}` or `{to, waiting_for: N}`.
pub fn updating(a: &Attempt, waiting_for: Option<u64>) -> Reply {
    let n = if a.step == Step::Draining { waiting_for.or(a.waiting_for) } else { None };
    updating_to(&a.to, a.step, n, a.last_error.is_some())
}

fn updating_to(to: &str, step: Step, waiting_for: Option<u64>, retrying: bool) -> Reply {
    let mut extra = Map::new();
    extra.insert("to".into(), to.into());
    let what = match step {
        Step::Fetching => {
            extra.insert("fetching".into(), true.into());
            "downloading"
        }
        Step::Building => {
            extra.insert("building".into(), true.into());
            "building images"
        }
        Step::Draining => {
            if let Some(n) = waiting_for {
                extra.insert("waiting_for".into(), n.into());
            }
            "draining"
        }
        Step::Applying => "applying",
        Step::RollingBack => "rolling back",
        Step::Unknown => "at a step a newer release knows",
    };
    if retrying {
        extra.insert("retrying".into(), true.into());
    }
    let retry = if retrying { ", retrying" } else { "" };
    Reply::Refuse { kind: "updating".into(), detail: format!("updating to {to} ({what}{retry})"), extra }
}

fn refuse<const N: usize>(kind: &str, detail: String, extra: [(&str, Value); N]) -> Reply {
    Reply::Refuse { kind: kind.into(), detail, extra: extra.into_iter().map(|(k, v)| (k.to_string(), v)).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::attempt::Request;
    use crate::update::compat::Side;
    use crate::update::manifest::ReleaseInfo;
    use crate::update::settings::UpdateSettings;
    use crate::update::state::{Attempt, By, Mode, Repair, State, Step};
    use crate::update::version::Release;
    use crate::worker::link::Hello;
    use serde_json::json;

    const ARCH: &str = "x86_64";

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    fn side(base: &str, proto: u32) -> Side {
        Side { proto: crate::worker::proto::Range::exact(proto), contexts: [("dat/agent-base", base), ("dat/box", "bbbb")].map(|(i, d)| (i.to_string(), d.to_string())).into() }
    }
    fn side_02() -> Side {
        side("a02", 3)
    }
    fn side_01() -> Side {
        side("a01", 3)
    }
    /// A newer laptop's contexts: incompatible with 0.2.0.
    fn side_03() -> Side {
        side("a03", 3)
    }

    /// Everything a `View` borrows or holds: worker on 0.2.0, previous 0.1.0, proto 4, auto on, no attempt.
    struct Fx {
        own: Option<Release>,
        updater: bool,
        side: Side,
        previous: Option<(Release, Side)>,
        previous_info: Option<ReleaseInfo>,
        current_info: Option<ReleaseInfo>,
        state: State,
        installing: bool,
        recovering: bool,
        settings: UpdateSettings,
        waiting_for: Option<u64>,
    }

    fn fx() -> Fx {
        Fx {
            own: Some(v("0.2.0")),
            updater: true,
            side: side_02(),
            previous: Some((v("0.1.0"), side_01())),
            previous_info: Some(ReleaseInfo { version: "0.1.0".into(), proto: 4, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true }),
            current_info: Some(ReleaseInfo { version: "0.2.0".into(), proto: 4, proto_min: None, min_updater: "0.1.0".into(), auto: true, rollback_to_previous: true }),
            state: State { current: Some("0.2.0".into()), previous: Some("0.1.0".into()), ..Default::default() },
            installing: false,
            recovering: false,
            settings: UpdateSettings { auto: true, source: "https://x".into(), problem: None },
            waiting_for: None,
        }
    }

    impl Fx {
        fn view(&self) -> View<'_> {
            View {
                worker_arch: ARCH,
                own: self.own.clone(),
                updater: self.updater,
                side: &self.side,
                previous: self.previous.clone(),
                previous_info: self.previous_info.clone(),
                current_info: self.current_info.clone(),
                state: &self.state,
                installing: self.installing,
                recovering: self.recovering,
                settings: &self.settings,
                waiting_for: self.waiting_for,
            }
        }
        fn auto_off(mut self) -> Fx {
            self.settings.auto = false;
            self
        }
        fn with(mut self, a: Attempt) -> Fx {
            self.state.attempt = Some(a);
            self
        }
    }

    fn hello(release: Option<&str>, side: &Side) -> Hello {
        Hello { proto: side.proto.max, protocol: Some(side.proto), release: release.map(String::from), images: side.contexts.clone(), arch: Some(ARCH.into()), caps: vec![] }
    }

    fn attempt(to: &str, step: Step, by: By, mode: Mode) -> Attempt {
        Attempt { id: format!("att-{to}"), to: to.into(), from: "0.2.0".into(), step, mode, by, started_at: 1, staged: vec![],
            back: false, waiting_for: None, last_error: None }
    }

    /// `decide` with live labels all matching.
    fn run(f: &Fx, h: &Hello) -> Answer {
        decide(h, &f.view(), &mut |_| Ok(vec![]))
    }

    fn start(to: &str, mode: Mode) -> Action {
        Action::Start(Request { to: v(to), by: By::Controller, mode, allow_downgrade: false, confirmed_current: None })
    }

    fn kind(r: &Reply) -> &str {
        match r {
            Reply::Refuse { kind, .. } => kind,
            other => panic!("not a refusal: {other:?}"),
        }
    }

    fn extra(r: &Reply) -> serde_json::Value {
        match r {
            Reply::Refuse { extra, .. } => serde_json::Value::Object(extra.clone()),
            other => panic!("not a refusal: {other:?}"),
        }
    }

    /// The laptop's text for this refusal (`worker::refusal`).
    fn text(r: &Reply) -> String {
        let Reply::Refuse { kind, detail, extra } = r else { panic!("not a refusal: {r:?}") };
        crate::worker::refusal("desk-pc", &crate::worker::link::Refuse { kind: kind.clone(), detail: detail.clone(), extra: extra.clone() }).to_string()
    }

    #[test]
    fn a_compatible_laptop_on_the_same_release_is_welcomed() {
        let a = run(&fx(), &hello(Some("0.2.0"), &side_02()));
        assert_eq!(a, Answer { reply: Reply::Welcome(None), action: Action::None, asked: None });
    }

    #[test]
    fn a_compatible_newer_laptop_starts_an_optional_update_and_works_meanwhile() {
        let a = run(&fx(), &hello(Some("0.3.0"), &side_02()));
        assert_eq!(a, Answer { reply: Reply::Welcome(None), action: start("0.3.0", Mode::Optional), asked: Some("0.3.0".into()) });
        let mut f = fx();
        f.state.asked = Some("0.3.0".into());
        assert_eq!(run(&f, &hello(Some("0.3.0"), &side_02())).asked, None, "asked again: nothing to write");
    }

    #[test]
    fn an_incompatible_newer_laptop_starts_a_needed_update_and_waits() {
        let a = run(&fx(), &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "updating");
        assert_eq!(extra(&a.reply), json!({"to": "0.3.0", "fetching": true}));
        assert_eq!(a.action, start("0.3.0", Mode::Needed));
        assert_eq!(a.asked.as_deref(), Some("0.3.0"));
        assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.3.0 (downloading)");
    }

    #[test]
    fn an_attempt_to_the_laptops_release_is_upgraded_not_restarted() {
        let f = fx().with(attempt("0.3.0", Step::Building, By::Controller, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(extra(&a.reply), json!({"to": "0.3.0", "building": true}));
        assert_eq!(a.action, start("0.3.0", Mode::Needed), "begin turns it into Upgraded");
        assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.3.0 (building images)");
    }

    #[test]
    fn a_needed_attempt_while_draining_names_the_jobs() {
        let mut f = fx().with(attempt("0.3.0", Step::Draining, By::Controller, Mode::Needed));
        f.waiting_for = Some(1);
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(extra(&a.reply), json!({"to": "0.3.0", "waiting_for": 1}));
        assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.3.0, waiting for 1 job");
    }

    #[test]
    fn an_owners_attempt_to_another_version_makes_the_laptop_wait() {
        let f = fx().with(attempt("0.2.5", Step::Fetching, By::Owner, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(extra(&a.reply), json!({"to": "0.2.5", "fetching": true}));
        assert_eq!(a.action, Action::None);
    }

    #[test]
    fn applying_answers_updating_before_the_label_check() {
        for step in [Step::Applying, Step::RollingBack] {
            let f = fx().with(attempt("0.3.0", step, By::Controller, Mode::Needed));
            for h in [hello(Some("0.2.0"), &side_02()), hello(Some("0.3.0"), &side_03())] {
                let mut called = false;
                let a = decide(&h, &f.view(), &mut |_| {
                    called = true;
                    Ok(vec!["dat/box".into()])
                });
                assert_eq!(extra(&a.reply), json!({"to": "0.3.0"}), "{step:?}");
                assert_eq!(a.action, Action::None);
                assert!(!called, "live labels are never read while applying");
                assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.3.0");
            }
        }
    }

    #[test]
    fn repair_answers_update_failed_manual_repair_to_everyone() {
        let mut f = fx();
        f.state.repair = Some(Repair { version: "0.2.0".into(), why: "health check failed".into() });
        for h in [hello(Some("0.2.0"), &side_02()), hello(Some("0.3.0"), &side_03())] {
            let a = run(&f, &h);
            assert_eq!(kind(&a.reply), "update_failed");
            assert_eq!(extra(&a.reply), json!({"version": "0.2.0", "why": "manual repair"}));
            assert_eq!(a.action, Action::None);
            assert!(text(&a.reply).starts_with("desk-pc needs a manual repair after updating to 0.2.0;"), "{}", text(&a.reply));
        }
    }

    #[test]
    fn pruned_live_images_are_images_missing_never_out_of_date() {
        let f = fx();
        let mut asked_for = vec![];
        let a = decide(&hello(Some("0.2.0"), &side_02()), &f.view(), &mut |judged| {
            asked_for = judged.to_vec();
            Ok(vec!["dat/box".into()])
        });
        assert_eq!(asked_for, ["dat/agent-base", "dat/box"]);
        assert_eq!(kind(&a.reply), "images_missing");
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("desk-pc's images don't match its dat release"));
    }

    #[test]
    fn auto_off_refuses_an_incompatible_laptop_and_abandons_a_controllers_attempt() {
        let a = run(&fx().auto_off(), &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "auto_update_off");
        assert_eq!(a.action, Action::None);
        assert_eq!(text(&a.reply), "desk-pc's owner must run `dat worker update`");

        let f = fx().auto_off().with(attempt("0.2.5", Step::Fetching, By::Controller, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "auto_update_off");
        assert_eq!(a.action, Action::Abandon("att-0.2.5".into()));
        let a = run(&f, &hello(Some("0.2.0"), &side_02()));
        assert_eq!(a.reply, Reply::Welcome(None), "the abandoned attempt isn't reported");
        assert_eq!(a.action, Action::Abandon("att-0.2.5".into()));

        let f = fx().auto_off().with(attempt("0.2.5", Step::Fetching, By::Owner, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "updating", "the owner's attempt is waited for");
        assert_eq!(a.action, Action::None, "an owner's attempt stays");
    }

    #[test]
    fn a_failed_version_is_update_failed_with_its_why() {
        let mut f = fx();
        f.state.failed.insert("0.3.0".into(), "health check timed out".into());
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(extra(&a.reply), json!({"version": "0.3.0", "why": "health check timed out"}));
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("desk-pc couldn't update to 0.3.0: health check timed out;"));
    }

    #[test]
    fn a_manual_release_is_manual_update() {
        let mut f = fx();
        f.state.manual.insert("0.3.0".into(), "0.3.0 says auto: false".into());
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "manual_update");
        assert_eq!(extra(&a.reply), json!({"version": "0.3.0"}));
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("desk-pc's owner must install 0.3.0 by hand there"));
    }

    #[test]
    fn a_dev_build_laptop_is_no_release_and_a_checkout_worker_no_updater() {
        let a = run(&fx(), &hello(None, &side_03()));
        assert_eq!(kind(&a.reply), "no_release");
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("this laptop runs a development build"));
        assert_eq!(run(&fx(), &hello(None, &side_02())).reply, Reply::Welcome(None), "a compatible dev build is served");

        let mut f = fx();
        (f.updater, f.own) = (false, None);
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "no_updater");
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("desk-pc runs dat from a checkout without self-update"));
        let a = run(&f, &hello(Some("0.3.0"), &side_02()));
        assert_eq!((a.reply, a.action), (Reply::Welcome(None), Action::None), "a checkout worker never starts an attempt");
    }

    /// Going back's three conditions, with `prev` as the retained previous's side (the laptop at 0.1.0 runs it).
    fn going_back(prev: Side) {
        let mut f = fx();
        f.previous = Some((v("0.1.0"), prev.clone()));
        let a = run(&f, &hello(Some("0.1.0"), &prev));
        assert_eq!(a.action, start("0.1.0", Mode::Needed));
        assert_eq!(extra(&a.reply), json!({"to": "0.1.0", "building": true}));
        assert_eq!(a.asked.as_deref(), Some("0.1.0"));
        assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.1.0 (building images)");

        let mut no_rollback = fx();
        no_rollback.previous = f.previous.clone();
        no_rollback.current_info.as_mut().unwrap().rollback_to_previous = false;
        let a = run(&no_rollback, &hello(Some("0.1.0"), &prev));
        assert_eq!(kind(&a.reply), "laptop_older");
        assert_eq!(extra(&a.reply), json!({"version": "0.2.0"}));
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("update dat on this laptop to 0.2.0"), "{}", text(&a.reply));

        let mut no_info = fx();
        (no_info.previous, no_info.current_info) = (f.previous.clone(), None);
        assert_eq!(kind(&run(&no_info, &hello(Some("0.1.0"), &prev)).reply), "laptop_older", "no release.json: no rollback");

        let mut off = fx().auto_off();
        off.previous = f.previous.clone();
        let a = run(&off, &hello(Some("0.1.0"), &prev));
        assert_eq!(kind(&a.reply), "auto_update_off");
        assert_eq!(a.action, Action::None);

        let a = run(&f, &hello(Some("0.0.5"), &prev));
        assert_eq!(kind(&a.reply), "laptop_older", "not the retained previous");
        assert_eq!(a.action, Action::None);

        let a = run(&f, &hello(Some("0.1.0"), &side("a00", prev.proto.max)));
        assert_eq!(kind(&a.reply), "laptop_older", "the previous doesn't fit this laptop either");
    }

    #[test]
    fn going_back_needs_all_three_conditions() {
        going_back(side("a01", 2));
    }

    #[test]
    fn going_back_with_only_an_agent_base_change_is_the_same() {
        going_back(side_01());
    }

    #[test]
    fn the_owner_installing_answers_updating_without_a_version() {
        let mut f = fx();
        f.installing = true;
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(kind(&a.reply), "updating");
        assert_eq!(extra(&a.reply), json!({}));
        assert_eq!(a.action, Action::None);
        assert_eq!(text(&a.reply), "desk-pc is being updated by its owner (installing dat there)");
    }

    #[test]
    fn the_same_release_with_other_contexts_is_no_release() {
        let a = run(&fx(), &hello(Some("0.2.0"), &side_03()));
        let Reply::Refuse { kind, detail, .. } = &a.reply else { panic!("{a:?}") };
        assert_eq!((kind.as_str(), detail.as_str()), ("no_release", "same release, other image contexts"));
        assert_eq!(a.action, Action::None);
        assert_eq!(a.asked, None);
    }

    #[test]
    fn a_compatible_laptop_keeps_its_welcome_when_the_update_is_ineligible() {
        let h = hello(Some("0.3.0"), &side_02());
        let mut failed = fx();
        failed.state.failed.insert("0.3.0".into(), "x".into());
        let mut manual = fx();
        manual.state.manual.insert("0.3.0".into(), "x".into());
        let mut installing = fx();
        installing.installing = true;
        for f in [failed, manual, installing, fx().auto_off()] {
            let a = run(&f, &h);
            assert_eq!((a.reply, a.action), (Reply::Welcome(None), Action::None));
        }
        let owner = fx().with(attempt("0.2.5", Step::Building, By::Owner, Mode::Optional));
        let a = run(&owner, &h);
        assert_eq!(a.reply, Reply::Welcome(Some(UpdateInfo { state: Step::Building, to: "0.2.5".into(), mode: Mode::Optional, waiting_for: None, retrying: false })));
        assert_eq!(a.action, Action::None);
    }

    #[test]
    fn a_compatible_newer_laptop_supersedes_a_controllers_attempt_to_another_version() {
        let f = fx().with(attempt("0.2.5", Step::Fetching, By::Controller, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_02()));
        assert!(matches!(a.reply, Reply::Welcome(Some(_))));
        assert_eq!(a.action, start("0.3.0", Mode::Optional));
    }

    #[test]
    fn auto_off_never_abandons_an_applying_attempt() {
        for step in [Step::Applying, Step::RollingBack] {
            let f = fx().auto_off().with(attempt("0.3.0", step, By::Controller, Mode::Needed));
            for h in [hello(Some("0.2.0"), &side_02()), hello(Some("0.3.0"), &side_03())] {
                let a = run(&f, &h);
                assert_eq!(extra(&a.reply), json!({"to": "0.3.0"}));
                assert_eq!(a.action, Action::None, "{step:?}");
            }
        }
    }

    #[test]
    fn an_attempt_at_an_unknown_step_is_left_alone() {
        for f in [fx(), fx().auto_off()] {
            let f = f.with(attempt("0.4.0", Step::Unknown, By::Controller, Mode::Optional));
            let a = run(&f, &hello(Some("0.3.0"), &side_03()));
            assert_eq!(a.action, Action::None);
            if f.settings.auto {
                assert_eq!(extra(&a.reply), json!({"to": "0.4.0"}));
            }
            assert_eq!(run(&f, &hello(Some("0.3.0"), &side_02())).action, Action::None);
        }
    }

    #[test]
    fn recovering_answers_updating_only_for_an_attempt() {
        let mut f = fx().with(attempt("0.3.0", Step::Fetching, By::Controller, Mode::Optional));
        f.recovering = true;
        for h in [hello(Some("0.2.0"), &side_02()), hello(Some("0.3.0"), &side_03())] {
            let a = run(&f, &h);
            assert_eq!(extra(&a.reply), json!({"to": "0.3.0", "fetching": true}));
            assert_eq!(a.action, Action::None);
        }
        f.state.attempt = None;
        assert_eq!(run(&f, &hello(Some("0.2.0"), &side_02())).reply, Reply::Close);
        assert_eq!(run(&f, &hello(Some("0.3.0"), &side_03())).action, Action::None);
        f.state.repair = Some(Repair { version: "0.2.0".into(), why: "x".into() });
        assert_eq!(kind(&run(&f, &hello(Some("0.2.0"), &side_02())).reply), "update_failed");
    }

    #[test]
    fn an_older_compatible_laptop_is_welcomed_and_starts_nothing() {
        // 0.1.0 is the retained previous and going back is allowed, yet a compatible laptop never moves the worker.
        let a = run(&fx(), &hello(Some("0.1.0"), &side_02()));
        assert_eq!((a.reply, a.action), (Reply::Welcome(None), Action::None));
    }

    #[test]
    fn while_its_owner_installs_a_compatible_laptop_is_welcomed_without_reading_live_labels() {
        let mut f = fx();
        f.installing = true;
        let mut called = false;
        let a = decide(&hello(Some("0.2.0"), &side_02()), &f.view(), &mut |_| {
            called = true;
            Ok(vec!["dat/box".into()])
        });
        assert_eq!((a.reply, a.action), (Reply::Welcome(None), Action::None));
        assert!(!called, "half-retagged images aren't judged");
    }

    #[test]
    fn repair_and_recovering_never_abandon() {
        let mut repair = fx().auto_off().with(attempt("0.2.5", Step::Fetching, By::Controller, Mode::Optional));
        repair.state.repair = Some(Repair { version: "0.2.0".into(), why: "x".into() });
        assert_eq!(run(&repair, &hello(Some("0.2.0"), &side_02())).action, Action::None);
        let mut recovering = fx().auto_off().with(attempt("0.2.5", Step::Fetching, By::Controller, Mode::Optional));
        recovering.recovering = true;
        let a = run(&recovering, &hello(Some("0.2.0"), &side_02()));
        assert_eq!(a.action, Action::None, "the engine abandons it at its next step");
        assert_eq!(extra(&a.reply), json!({"to": "0.2.5", "fetching": true}));
    }

    #[test]
    fn retrying_is_named() {
        let mut a0 = attempt("0.3.0", Step::Fetching, By::Controller, Mode::Needed);
        a0.last_error = Some("connection refused".into());
        let f = fx().with(a0.clone());
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!(extra(&a.reply), json!({"to": "0.3.0", "fetching": true, "retrying": true}));
        assert_eq!(text(&a.reply), "desk-pc is updating dat to 0.3.0 (retrying download)");
        let a = run(&f, &hello(Some("0.2.0"), &side_02()));
        assert_eq!(a.reply, Reply::Welcome(Some(UpdateInfo { state: Step::Fetching, to: "0.3.0".into(), mode: Mode::Needed, waiting_for: None, retrying: true })));
        a0.step = Step::Building;
        assert_eq!(text(&updating(&a0, None)), "desk-pc is updating dat to 0.3.0 (retrying image build)");
    }

    #[test]
    fn welcome_update_has_fixed_spellings() {
        let u = UpdateInfo { state: Step::Draining, to: "0.3.0".into(), mode: Mode::Needed, waiting_for: Some(2), retrying: false };
        assert_eq!(serde_json::to_value(&u).unwrap(), json!({"state": "draining", "to": "0.3.0", "mode": "needed", "waiting_for": 2}));
        let u = UpdateInfo { state: Step::Fetching, waiting_for: None, retrying: true, ..u };
        assert_eq!(serde_json::to_value(&u).unwrap(), json!({"state": "fetching", "to": "0.3.0", "mode": "needed", "retrying": true}));
    }

    #[test]
    fn a_return_follows_the_previous_releases_own_policy() {
        // 0.1.0 is retained, fits the laptop, and 0.2.0 allows going back; nothing marks 0.1.0 manual.
        let mut not_auto = fx();
        not_auto.previous_info.as_mut().unwrap().auto = false;
        let a = run(&not_auto, &hello(Some("0.1.0"), &side_01()));
        assert_eq!((kind(&a.reply), extra(&a.reply)), ("manual_update", json!({"version": "0.1.0"})), "{:?}", a.reply);
        assert_eq!(a.action, Action::None);
        assert!(text(&a.reply).starts_with("desk-pc's owner must install 0.1.0 by hand there"), "{}", text(&a.reply));

        let mut newer_updater = fx();
        newer_updater.previous_info.as_mut().unwrap().min_updater = "0.3.0".into();
        let a = run(&newer_updater, &hello(Some("0.1.0"), &side_01()));
        assert_eq!((kind(&a.reply), extra(&a.reply)), ("manual_update", json!({"version": "0.1.0"})), "{:?}", a.reply);
        assert_eq!(a.action, Action::None);

        let mut no_info = fx();
        no_info.previous_info = None;
        assert_eq!(kind(&run(&no_info, &hello(Some("0.1.0"), &side_01())).reply), "laptop_older", "no release.json: no return");
    }

    #[test]
    fn with_auto_off_an_owners_open_attempt_is_waited_for() {
        // The owner installs the laptop's release by hand: the laptop waits, it isn't told to ask the owner.
        let f = fx().auto_off().with(attempt("0.3.0", Step::Building, By::Owner, Mode::Optional));
        let a = run(&f, &hello(Some("0.3.0"), &side_03()));
        assert_eq!((kind(&a.reply), extra(&a.reply)), ("updating", json!({"to": "0.3.0", "building": true})), "{:?}", a.reply);
        assert_eq!(a.action, Action::None);
        // Any open owner attempt, a return included.
        let f = fx().auto_off().with(attempt("0.2.5", Step::Fetching, By::Owner, Mode::Optional));
        for h in [hello(Some("0.3.0"), &side_03()), hello(Some("0.1.0"), &side_01())] {
            let a = run(&f, &h);
            assert_eq!((kind(&a.reply), extra(&a.reply)), ("updating", json!({"to": "0.2.5", "fetching": true})), "{:?}", a.reply);
            assert_eq!(a.action, Action::None);
        }
        // No owner attempt: auto off is the answer.
        assert_eq!(kind(&run(&fx().auto_off(), &hello(Some("0.3.0"), &side_03())).reply), "auto_update_off");
    }

    #[test]
    fn with_auto_off_a_later_releases_attempt_is_waited_for() {
        // A controller attempt at a step this build doesn't know isn't abandoned: it is waited for, as elsewhere.
        let f = fx().auto_off().with(attempt("0.2.5", Step::Unknown, By::Controller, Mode::Needed));
        for h in [hello(Some("0.3.0"), &side_03()), hello(Some("0.1.0"), &side_01())] {
            let a = run(&f, &h);
            assert_eq!((kind(&a.reply), extra(&a.reply)), ("updating", json!({"to": "0.2.5"})), "{:?}", a.reply);
            assert_eq!(a.action, Action::None);
        }
    }
}
