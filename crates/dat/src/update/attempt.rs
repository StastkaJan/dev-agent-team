//! The attempt rules (spec §9.4 states and superseding, §9.2).

use std::time::Duration;

use super::layout::Layout;
use super::manifest::ReleaseInfo;
use super::settings::UpdateSettings;
use super::state::{Attempt, By, Mode, Repair, State, Step};
use super::version::Release;

#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub to: Release,
    pub by: By,
    pub mode: Mode,
    pub allow_downgrade: bool,
    /// The `current` whose "doesn't allow going back" warning the owner confirmed (a downgrade from a release whose
    /// `rollback_to_previous` is false needs it to name the `current` this request finds under state.lock).
    pub confirmed_current: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Begun {
    /// A new attempt (and the one it superseded, whose staging tags the caller drops).
    Started { attempt: Attempt, superseded: Option<Attempt> },
    /// Same target: the attempt's mode became needed.
    Upgraded(Attempt),
    /// Same target, nothing changed (an owner request still takes the attempt over: `by = Owner`).
    Same(Attempt),
    /// An owner's `--to <current>` cancelled the open attempt (decision 24); none started.
    Cancelled(Attempt),
    /// Automatic updates are off: the controller's open attempt was abandoned (the caller drops its staging tags
    /// and reports "automatic updates are off").
    Abandoned(Attempt),
    /// An owner's downgrade from a `current` that doesn't allow going back, not confirmed for that `current`: nothing
    /// changed; the owner is asked, and the request sent again with `confirmed_current`.
    Confirm { warning: String, current: String },
}

fn applying(a: &Attempt) -> bool {
    matches!(a.step, Step::Applying | Step::RollingBack)
}

/// Nothing here changes an attempt in `applying`/`rolling_back` (the apply unit's) or at a step this build doesn't
/// know (a later release's, decision 22): removing or rewriting it would open the gate under that release's feet.
fn untouchable(a: &Attempt) -> bool {
    applying(a) || a.step == Step::Unknown
}

/// `min_updater` against the updater's release (the text `Manifest::installable_by` gives).
pub(super) fn installable(min_updater: &str, updater: Option<&Release>) -> Result<(), String> {
    let Some(updater) = updater else { return Err("this dat is a development build, which installs no release".into()) };
    match Release::parse(min_updater) {
        Ok(min) if min <= *updater => Ok(()),
        _ => Err(format!("needs an updater of {min_updater} or newer; this worker's is {updater}")),
    }
}

/// Spec §9.2 "Never automatically" for a controller's return to the retained previous release, by that release's own
/// release.json: `auto: false`, or a `min_updater` newer than `updater`, leaves it to the owner (the download step,
/// which checks this for every other release, is skipped by a return). `Err` is the refusal text.
pub fn back_policy(info: &ReleaseInfo, updater: Option<&Release>) -> Result<(), String> {
    if !info.auto {
        return Err(format!("{} must be installed by its owner (auto: false)", info.version));
    }
    installable(&info.min_updater, updater)
        .map_err(|why| format!("install {} by hand: `dat worker setup --local` from its tarball ({why})", info.version))
}

/// Spec §9.4 "Superseding" and §9.2 "Never automatically", under state.lock. `Err` is the refusal text for the
/// requester; on `Err` nothing in `s` changed (an auto-off request that abandons an attempt is `Abandoned`). `id` makes the new attempt's id (decision 5).
pub fn begin(s: &mut State, l: &Layout, settings: &UpdateSettings, updater: Option<&Release>, req: &Request, now: i64,
    id: impl FnOnce() -> String) -> Result<Begun, String> {
    let to = req.to.as_str();
    if let Some(r) = &s.repair {
        return Err(format!("{} needs a manual repair: run `dat worker setup --local` from a release tarball", r.version));
    }
    if let Some(a) = s.attempt.as_ref().filter(|a| applying(a)) {
        return Err(format!("an update to {} is being applied; try again in a minute", a.to));
    }
    if let Some(a) = s.attempt.as_ref().filter(|a| a.step == Step::Unknown) {
        return Err(format!("an update to {} that a newer release started is in progress", a.to));
    }
    if req.by == By::Controller && !settings.auto {
        // Spec §9.4: turning `update.auto` off abandons a controller-started attempt (an owner's stays).
        return match s.attempt.take_if(|a| a.by == By::Controller) {
            Some(a) => Ok(Begun::Abandoned(a)),
            None => Err("automatic updates are off".into()),
        };
    }
    let current = s.current.as_deref().and_then(|c| Release::parse(c).ok());
    let previous = s.previous.as_deref().and_then(|c| Release::parse(c).ok());
    // A return to an older `previous` skips the download; a `previous` newer than `current` (left by an owner's
    // downgrade) is an upgrade, which goes through the download step's reuse and its policy checks (decision 25).
    let back = previous.as_ref() == Some(&req.to) && current.as_ref().is_some_and(|c| req.to < *c)
        && l.release(&req.to).join("release.json").is_file();
    if s.current.as_deref() == Some(to.as_str()) {
        return match s.attempt.take() {
            Some(a) if req.by == By::Owner => Ok(Begun::Cancelled(a)),
            other => {
                s.attempt = other;
                Err(format!("already on {to}"))
            }
        };
    }
    if let Some(a) = &mut s.attempt {
        if a.to == to {
            if req.by == By::Owner {
                a.by = By::Owner;
            }
            if req.mode == Mode::Needed && a.mode == Mode::Optional {
                a.mode = Mode::Needed;
                return Ok(Begun::Upgraded(a.clone()));
            }
            return Ok(Begun::Same(a.clone()));
        }
        if req.by == By::Controller && a.by == By::Owner {
            return Err(format!("an update to {} that its owner started is in progress", a.to));
        }
    }
    match req.by {
        By::Controller => {
            if let Some(why) = s.failed.get(&to) {
                return Err(format!("{to} failed here: {why}"));
            }
            if let Some(why) = s.manual.get(&to) {
                return Err(why.clone());
            }
            if let Some(cur) = current.as_ref().filter(|c| req.to < **c) {
                if previous.as_ref() != Some(&req.to) {
                    return Err("a downgrade other than to the previous release is the owner's".into());
                }
                if !l.release_info(cur).is_some_and(|i| i.rollback_to_previous) {
                    return Err(format!("{cur} can't be rolled back automatically"));
                }
            }
            if back {
                let info = l.release_info(&req.to).ok_or_else(|| format!("{to}'s release.json can't be read"))?;
                back_policy(&info, updater)?;
            }
        }
        By::Owner => {
            if let Some(cur) = current.as_ref().filter(|c| req.to < **c) {
                if !req.allow_downgrade {
                    return Err(format!("{to} is older than {cur}: add --allow-downgrade"));
                }
                let cur_s = cur.as_str();
                if l.release_info(cur).is_some_and(|i| !i.rollback_to_previous) && req.confirmed_current.as_deref() != Some(cur_s.as_str()) {
                    return Ok(Begun::Confirm { warning: format!("{cur} doesn't allow going back: {to} can't read what {cur} wrote"), current: cur_s });
                }
            }
            s.failed.remove(&to);
            s.manual.remove(&to);
        }
    }
    let attempt = Attempt {
        id: id(),
        to,
        from: s.current.clone().unwrap_or_default(),
        step: if back { Step::Building } else { Step::Fetching },
        mode: req.mode,
        by: req.by,
        started_at: now,
        staged: vec![],
        back,
        waiting_for: None,
        last_error: None,
    };
    let superseded = s.attempt.replace(attempt.clone());
    Ok(Begun::Started { attempt, superseded })
}

/// Takes the attempt `id` out of `s` unless it is missing, in `applying`/`rolling_back`, or at an unknown step.
fn take_open(s: &mut State, id: &str) -> Option<Attempt> {
    match &s.attempt {
        Some(a) if a.id == id && !untouchable(a) => s.attempt.take(),
        _ => None,
    }
}

/// Ends the attempt `id` with `failed[to] = why` (spec §9.4 "Failed"); returns it.
pub fn fail(s: &mut State, id: &str, why: &str) -> Option<Attempt> {
    let a = take_open(s, id)?;
    s.failed.insert(a.to.clone(), why.to_string());
    Some(a)
}

/// Ends the attempt `id` with `manual[to] = why` (decision 16); returns it.
pub fn manual(s: &mut State, id: &str, why: &str) -> Option<Attempt> {
    let a = take_open(s, id)?;
    s.manual.insert(a.to.clone(), why.to_string());
    Some(a)
}

/// Ends the attempt `id` without a mark (superseded, or `update.auto` turned off). Refuses (`None`, nothing
/// changed) an attempt in `applying` or `rolling_back`: nothing ends those but the apply unit.
pub fn abandon(s: &mut State, id: &str) -> Option<Attempt> {
    take_open(s, id)
}

#[derive(Debug)]
pub enum Ending {
    Committed,
    Failed(String),
    RolledBack(String),
    /// `at` is the release the `current` link points at (the caller reads `Layout::current()`).
    Repair { why: String, at: Release },
}

/// Decision 26: the only way to end an attempt in `applying`/`rolling_back`. Writes `current`/`previous` and
/// clears `failed[to]` (Committed), `failed[to]` (Failed, RolledBack), or `failed[to]` and `repair` (Repair), all in the one change
/// that ends the attempt. Repair records `at`, the release the link points at, as `current` (and `previous = from`
/// only when `at` is `to`), so recovery's `follow_state` keeps the link where the apply left it. `None` (nothing
/// changed) when `id` isn't the attempt, or it isn't in `applying`/`rolling_back`.
pub fn end_applying(s: &mut State, id: &str, how: Ending) -> Option<Attempt> {
    if !s.attempt.as_ref().is_some_and(|a| a.id == id && applying(a)) {
        return None;
    }
    let a = s.attempt.take()?;
    match how {
        Ending::Committed => {
            s.previous = Some(a.from.clone());
            s.current = Some(a.to.clone());
            s.failed.remove(&a.to);
        }
        Ending::Failed(why) | Ending::RolledBack(why) => {
            s.failed.insert(a.to.clone(), why);
        }
        Ending::Repair { why, at } => {
            let at = at.as_str();
            s.failed.insert(a.to.clone(), why.clone());
            if at == a.to {
                s.previous = Some(a.from.clone());
            }
            s.current = Some(at.clone());
            s.repair = Some(Repair { version: at, why });
        }
    }
    Some(a)
}

/// Moves attempt `id` to `step`; an error when it isn't the open attempt any more, or is at a step this build
/// doesn't know.
pub fn advance(s: &mut State, id: &str, step: Step) -> anyhow::Result<()> {
    match &mut s.attempt {
        Some(a) if a.id == id && a.step == Step::Unknown => anyhow::bail!("attempt {id} is at a step a newer release knows"),
        Some(a) if a.id == id => {
            a.step = step;
            Ok(())
        }
        _ => anyhow::bail!("attempt {id} is not the open attempt any more"),
    }
}

/// `started_at + give_up` has passed.
pub fn out_of_time(a: &Attempt, now: i64, give_up: Duration) -> bool {
    now >= a.started_at.saturating_add(i64::try_from(give_up.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn v(s: &str) -> Release {
        Release::parse(s).unwrap()
    }

    /// The updater the requests run under: this release, newer than every fixture's.
    fn updater() -> Option<&'static Release> {
        static U: std::sync::OnceLock<Release> = std::sync::OnceLock::new();
        Some(U.get_or_init(|| v("0.9.0")))
    }

    fn auto_on() -> UpdateSettings {
        UpdateSettings { auto: true, source: "https://x".into(), problem: None }
    }

    /// A temp layout and a state at `current`/`previous`; the caller keeps the TempDir alive.
    fn fixture(current: &str, previous: Option<&str>) -> (Layout, State, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let l = Layout { home: d.path().to_path_buf() };
        let s = State { current: Some(current.into()), previous: previous.map(Into::into), ..Default::default() };
        (l, s, d)
    }

    fn release_json(l: &Layout, ver: &str, rollback: bool) {
        let dir = l.release(&v(ver));
        std::fs::create_dir_all(&dir).unwrap();
        let info = format!(r#"{{"version":"{ver}","proto":1,"min_updater":"0.1.0","auto":true,"rollback_to_previous":{rollback}}}"#);
        std::fs::write(dir.join("release.json"), info).unwrap();
    }

    fn attempt(id: &str) -> Attempt {
        Attempt { id: id.into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Fetching, mode: Mode::Optional, by: By::Controller,
            started_at: 0, staged: vec![], back: false, waiting_for: None, last_error: None }
    }

    fn req(to: &str, by: By, mode: Mode) -> Request {
        Request { to: v(to), by, mode, allow_downgrade: false, confirmed_current: None }
    }

    fn go(s: &mut State, l: &Layout, r: &Request, now: i64, id: &str) -> Result<Begun, String> {
        begin(s, l, &auto_on(), updater(), r, now, || id.to_string())
    }

    #[test]
    fn an_owners_attempt_is_superseded_only_by_the_owner() {
        let (l, mut s, _d) = fixture("0.1.0", Some("0.0.9"));
        let owner = req("0.2.0", By::Owner, Mode::Optional);
        let Ok(Begun::Started { attempt: a, superseded: None }) = begin(&mut s, &l, &auto_on(), updater(), &owner, 10, || "1-0000000a".into()) else { panic!() };
        assert_eq!((a.step, a.by, a.from.as_str()), (Step::Fetching, By::Owner, "0.1.0"));
        let laptop = req("0.3.0", By::Controller, Mode::Needed);
        assert!(begin(&mut s, &l, &auto_on(), updater(), &laptop, 11, || "2-0000000b".into()).unwrap_err().contains("its owner started"));
        let again = Request { to: v("0.3.0"), ..owner.clone() };
        let Ok(Begun::Started { superseded: Some(old), .. }) = begin(&mut s, &l, &auto_on(), updater(), &again, 12, || "3-0000000c".into()) else { panic!() };
        assert_eq!(old.id, "1-0000000a");
        assert_eq!(s.attempt.as_ref().unwrap().id, "3-0000000c");
    }

    #[test]
    fn a_controllers_attempt_is_superseded_by_a_hello_or_the_owner_and_upgraded_by_need() {
        let (l, mut s, _d) = fixture("0.1.0", None);
        let opt = req("0.2.0", By::Controller, Mode::Optional);
        begin(&mut s, &l, &auto_on(), updater(), &opt, 1, || "1-0000000a".into()).unwrap();
        assert!(matches!(begin(&mut s, &l, &auto_on(), updater(), &Request { mode: Mode::Needed, ..opt.clone() }, 2, || "4-0000000d".into()), Ok(Begun::Upgraded(a)) if a.mode == Mode::Needed));
        assert_eq!(s.attempt.as_ref().unwrap().mode, Mode::Needed);
        // Same target, nothing new: Same.
        assert!(matches!(go(&mut s, &l, &opt, 2, "4-0000000d"), Ok(Begun::Same(a)) if a.mode == Mode::Needed && a.by == By::Controller));
        assert!(matches!(begin(&mut s, &l, &auto_on(), updater(), &Request { to: v("0.2.1"), ..opt.clone() }, 3, || "2-0000000b".into()), Ok(Begun::Started { superseded: Some(_), .. })));
        // The owner supersedes a controller's attempt too.
        assert!(matches!(go(&mut s, &l, &req("0.2.2", By::Owner, Mode::Optional), 4, "5-0000000e"), Ok(Begun::Started { superseded: Some(_), .. })));
    }

    #[test]
    fn an_owner_asking_for_the_same_target_takes_the_attempt_over() {
        let (l, mut s, _d) = fixture("0.1.0", None);
        go(&mut s, &l, &req("0.2.0", By::Controller, Mode::Optional), 1, "1-0000000a").unwrap();
        let Ok(Begun::Same(a)) = go(&mut s, &l, &req("0.2.0", By::Owner, Mode::Optional), 2, "2-0000000b") else { panic!() };
        assert_eq!((a.by, a.id.as_str()), (By::Owner, "1-0000000a"));
        assert_eq!(s.attempt.as_ref().unwrap().by, By::Owner);
        // A controller's need then upgrades the mode but doesn't give the attempt back.
        assert!(matches!(go(&mut s, &l, &req("0.2.0", By::Controller, Mode::Needed), 3, "3-0000000c"), Ok(Begun::Upgraded(a)) if a.by == By::Owner));
    }

    #[test]
    fn nothing_supersedes_applying_and_repair_refuses_everything() {
        let (l, mut s, _d) = fixture("0.1.0", None);
        s.repair = Some(Repair { version: "0.2.0".into(), why: "x".into() });
        let e = go(&mut s, &l, &req("0.3.0", By::Owner, Mode::Needed), 1, "1-0000000a").unwrap_err();
        assert_eq!(e, "0.2.0 needs a manual repair: run `dat worker setup --local` from a release tarball");
        s.repair = None;
        for step in [Step::Applying, Step::RollingBack] {
            s.attempt = Some(Attempt { step, ..attempt("1-0000000a") });
            let before = s.clone();
            let e = go(&mut s, &l, &req("0.3.0", By::Owner, Mode::Needed), 2, "2-0000000b").unwrap_err();
            assert_eq!(e, "an update to 0.2.0 is being applied; try again in a minute");
            assert!(abandon(&mut s, "1-0000000a").is_none());
            assert!(fail(&mut s, "1-0000000a", "why").is_none());
            assert!(manual(&mut s, "1-0000000a", "why").is_none());
            assert_eq!(s, before);
        }
        s.attempt = Some(Attempt { step: Step::Draining, ..attempt("1-0000000a") });
        assert!(abandon(&mut s, "9-0000000f").is_none());
        assert!(abandon(&mut s, "1-0000000a").is_some() && s.attempt.is_none());
        assert!(s.failed.is_empty() && s.manual.is_empty());
    }

    #[test]
    fn nothing_changes_an_attempt_at_a_later_releases_step() {
        let (l, mut s, _d) = fixture("0.1.0", Some("0.0.9"));
        s.attempt = Some(Attempt { step: Step::Unknown, ..attempt("1-0000000a") });
        let before = s.clone();
        let off = UpdateSettings { auto: false, ..auto_on() };
        let newer = "an update to 0.2.0 that a newer release started is in progress";
        for (settings, r) in [(auto_on(), req("0.1.0", By::Owner, Mode::Optional)), (auto_on(), req("0.3.0", By::Owner, Mode::Optional)),
                              (auto_on(), req("0.2.0", By::Owner, Mode::Needed)), (off, req("0.2.0", By::Controller, Mode::Optional))] {
            assert_eq!(begin(&mut s, &l, &settings, updater(), &r, 2, || "2-0000000b".into()).unwrap_err(), newer, "{r:?}");
            assert_eq!(s, before);
        }
        assert!(abandon(&mut s, "1-0000000a").is_none());
        assert!(fail(&mut s, "1-0000000a", "why").is_none());
        assert!(manual(&mut s, "1-0000000a", "why").is_none());
        assert!(advance(&mut s, "1-0000000a", Step::Draining).is_err());
        assert!(end_applying(&mut s, "1-0000000a", Ending::Committed).is_none());
        assert_eq!(s, before);
    }

    #[test]
    fn auto_off_abandons_a_controllers_attempt_and_refuses_before_anything_else() {
        let (l, mut s, _d) = fixture("0.1.0", None);
        let off = UpdateSettings { auto: false, ..auto_on() };
        let hello = req("0.2.0", By::Controller, Mode::Needed);
        go(&mut s, &l, &Request { mode: Mode::Optional, ..hello.clone() }, 1, "1-0000000a").unwrap();
        let Ok(Begun::Abandoned(gone)) = begin(&mut s, &l, &off, updater(), &hello, 2, || "2-0000000b".into()) else { panic!() };
        assert_eq!(gone.id, "1-0000000a");
        assert!(s.attempt.is_none());
        // Nothing open: a plain refusal.
        assert_eq!(begin(&mut s, &l, &off, updater(), &hello, 2, || "2-0000000b".into()).unwrap_err(), "automatic updates are off");
        // An owner's attempt stays, and the owner is not bound by auto.
        go(&mut s, &l, &req("0.2.0", By::Owner, Mode::Optional), 3, "3-0000000c").unwrap();
        let before = s.clone();
        assert_eq!(begin(&mut s, &l, &off, updater(), &hello, 4, || "4-0000000d".into()).unwrap_err(), "automatic updates are off");
        assert_eq!(s, before, "an owner's attempt stays and Err changes nothing");
        assert!(matches!(begin(&mut s, &l, &off, updater(), &req("0.2.1", By::Owner, Mode::Optional), 5, || "5-0000000e".into()), Ok(Begun::Started { .. })));
    }

    #[test]
    fn the_owner_asking_for_current_cancels_the_open_attempt() {
        let (l, mut s, _d) = fixture("0.1.0", Some("0.0.9"));
        assert!(go(&mut s, &l, &req("0.1.0", By::Owner, Mode::Optional), 1, "1-0000000a").unwrap_err().contains("already on 0.1.0"));
        go(&mut s, &l, &req("0.2.0", By::Controller, Mode::Optional), 1, "1-0000000a").unwrap();
        assert!(go(&mut s, &l, &req("0.1.0", By::Controller, Mode::Optional), 2, "2-0000000b").unwrap_err().contains("already on 0.1.0"));
        assert!(s.attempt.is_some());
        let Ok(Begun::Cancelled(a)) = go(&mut s, &l, &req("0.1.0", By::Owner, Mode::Optional), 3, "3-0000000c") else { panic!() };
        assert_eq!(a.id, "1-0000000a");
        assert!(s.attempt.is_none());
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.1.0"), Some("0.0.9")));
    }

    #[test]
    fn a_controller_return_needs_rollback_allowed_and_auto_on_under_the_lock() {
        let (l, mut s, _d) = fixture("0.2.0", Some("0.1.0"));
        let back = req("0.1.0", By::Controller, Mode::Needed);
        // No release.json for the current release: not allowed.
        assert!(go(&mut s, &l, &back, 1, "1-0000000a").unwrap_err().contains("0.2.0 can't be rolled back automatically"));
        release_json(&l, "0.2.0", false);
        assert!(go(&mut s, &l, &back, 1, "1-0000000a").unwrap_err().contains("can't be rolled back"));
        release_json(&l, "0.2.0", true);
        let off = UpdateSettings { auto: false, ..auto_on() };
        assert_eq!(begin(&mut s, &l, &off, updater(), &back, 1, || "1-0000000a".into()).unwrap_err(), "automatic updates are off");
        assert!(s.attempt.is_none());
        let Ok(Begun::Started { attempt: a, .. }) = go(&mut s, &l, &back, 1, "1-0000000a") else { panic!() };
        assert_eq!(a.to, "0.1.0");
    }

    #[test]
    fn a_failed_version_is_not_retried_automatically_but_the_owner_clears_it() {
        let (l, mut s, _d) = fixture("0.1.0", None);
        s.failed.insert("0.2.0".into(), "build broke".into());
        s.manual.insert("0.3.0".into(), "install by hand".into());
        let e = go(&mut s, &l, &req("0.2.0", By::Controller, Mode::Needed), 1, "1-0000000a").unwrap_err();
        assert_eq!(e, "0.2.0 failed here: build broke");
        assert_eq!(go(&mut s, &l, &req("0.3.0", By::Controller, Mode::Needed), 1, "1-0000000a").unwrap_err(), "install by hand");
        assert!(s.attempt.is_none());
        // A refused owner request clears nothing.
        let (l2, mut s2, _d2) = fixture("0.5.0", None);
        s2.failed.insert("0.2.0".into(), "x".into());
        assert!(go(&mut s2, &l2, &req("0.2.0", By::Owner, Mode::Optional), 1, "1-0000000a").is_err());
        assert!(s2.failed.contains_key("0.2.0"));
        assert!(matches!(go(&mut s, &l, &req("0.2.0", By::Owner, Mode::Optional), 1, "1-0000000a"), Ok(Begun::Started { .. })));
        assert!(!s.failed.contains_key("0.2.0") && s.manual.contains_key("0.3.0"));
        assert!(matches!(go(&mut s, &l, &req("0.3.0", By::Owner, Mode::Optional), 2, "2-0000000b"), Ok(Begun::Started { .. })));
        assert!(s.manual.is_empty());
    }

    #[test]
    fn downgrades_need_the_owner_and_the_flag_and_previous_skips_the_download() {
        let (l, mut s, _d) = fixture("0.3.0", Some("0.2.0"));
        // A controller may only return to previous; 0.1.0 is not that.
        assert!(go(&mut s, &l, &req("0.1.0", By::Controller, Mode::Needed), 1, "1-0000000a").unwrap_err().contains("the owner's"));
        // The owner needs the flag.
        let e = go(&mut s, &l, &req("0.1.0", By::Owner, Mode::Optional), 1, "1-0000000a").unwrap_err();
        assert_eq!(e, "0.1.0 is older than 0.3.0: add --allow-downgrade");
        let flag = Request { allow_downgrade: true, ..req("0.1.0", By::Owner, Mode::Optional) };
        let Ok(Begun::Started { attempt: a, .. }) = go(&mut s, &l, &flag, 5, "2-0000000b") else { panic!() };
        assert_eq!((a.step, a.back, a.started_at), (Step::Fetching, false, 5));
        s.attempt = None;
        // previous with its release retained: Building and back.
        let owner_back = Request { allow_downgrade: true, ..req("0.2.0", By::Owner, Mode::Optional) };
        let Ok(Begun::Started { attempt: a, .. }) = go(&mut s, &l, &owner_back, 6, "3-0000000c") else { panic!() };
        assert_eq!((a.step, a.back), (Step::Fetching, false), "release dir missing: download");
        s.attempt = None;
        release_json(&l, "0.2.0", true);
        let Ok(Begun::Started { attempt: a, .. }) = go(&mut s, &l, &owner_back, 7, "4-0000000d") else { panic!() };
        assert_eq!((a.step, a.back, a.to.as_str(), a.from.as_str()), (Step::Building, true, "0.2.0", "0.3.0"));
    }

    #[test]
    fn a_downgrade_from_a_release_that_forbids_it_is_confirmed_for_that_current() {
        let (l, mut s, _d) = fixture("0.3.0", Some("0.2.0"));
        release_json(&l, "0.3.0", false);
        let down = Request { allow_downgrade: true, ..req("0.1.0", By::Owner, Mode::Optional) };
        let warning = "0.3.0 doesn't allow going back: 0.1.0 can't read what 0.3.0 wrote".to_string();
        let before = s.clone();
        assert_eq!(go(&mut s, &l, &down, 1, "1-0000000a"), Ok(Begun::Confirm { warning: warning.clone(), current: "0.3.0".into() }));
        assert_eq!(s, before);
        // Confirmed for another `current` (a commit came in between): asked again.
        let stale = Request { confirmed_current: Some("0.2.5".into()), ..down.clone() };
        assert_eq!(go(&mut s, &l, &stale, 1, "1-0000000a"), Ok(Begun::Confirm { warning, current: "0.3.0".into() }));
        let ok = Request { confirmed_current: Some("0.3.0".into()), ..down };
        assert!(matches!(go(&mut s, &l, &ok, 1, "1-0000000a"), Ok(Begun::Started { .. })));
        // A current that allows going back asks nothing.
        let (l, mut s, _d) = fixture("0.3.0", None);
        release_json(&l, "0.3.0", true);
        assert!(matches!(go(&mut s, &l, &Request { allow_downgrade: true, ..req("0.1.0", By::Owner, Mode::Optional) }, 1, "1-0000000a"),
            Ok(Begun::Started { .. })));
    }

    #[test]
    fn endings_write_the_state_in_one_step() {
        let open = |to: &str, from: &str, step| Attempt { to: to.into(), from: from.into(), step, ..attempt("1-0000000a") };
        let id = "1-0000000a";
        let mk = |step| State { current: Some("0.1.0".into()), previous: Some("0.0.9".into()), attempt: Some(open("0.2.0", "0.1.0", step)), ..Default::default() };

        let mut s = mk(Step::Applying);
        assert!(end_applying(&mut s, "9-0000000f", Ending::Committed).is_none() && s.attempt.is_some());
        end_applying(&mut s, id, Ending::Committed).unwrap();
        assert_eq!((s.current.as_deref(), s.previous.as_deref(), s.attempt.is_none()), (Some("0.2.0"), Some("0.1.0"), true));

        for how in [Ending::Failed("boom".into()), Ending::RolledBack("boom".into())] {
            let mut s = mk(Step::RollingBack);
            end_applying(&mut s, id, how).unwrap();
            assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.1.0"), Some("0.0.9")));
            assert_eq!(s.failed.get("0.2.0").map(String::as_str), Some("boom"));
            assert!(s.attempt.is_none() && s.repair.is_none());
        }

        let mut s = mk(Step::Applying);
        end_applying(&mut s, id, Ending::Repair { why: "no way back".into(), at: v("0.2.0") }).unwrap();
        assert_eq!(s.repair, Some(Repair { version: "0.2.0".into(), why: "no way back".into() }));
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.2.0"), Some("0.1.0")));
        assert!(s.failed.contains_key("0.2.0") && s.attempt.is_none());

        // The link still at `from`: current stays, previous unchanged, repair names `from`.
        let mut s = mk(Step::RollingBack);
        end_applying(&mut s, id, Ending::Repair { why: "swap failed".into(), at: v("0.1.0") }).unwrap();
        assert_eq!(s.repair, Some(Repair { version: "0.1.0".into(), why: "swap failed".into() }));
        assert_eq!((s.current.as_deref(), s.previous.as_deref()), (Some("0.1.0"), Some("0.0.9")));
        assert!(s.failed.contains_key("0.2.0") && s.attempt.is_none());

        // fail and manual end an open (non-applying) attempt with a mark.
        let mut s = mk(Step::Building);
        assert_eq!(fail(&mut s, id, "bad").unwrap().id, id);
        assert_eq!(s.failed["0.2.0"], "bad");
        let mut s = mk(Step::Fetching);
        manual(&mut s, id, "by hand").unwrap();
        assert_eq!(s.manual["0.2.0"], "by hand");
        assert!(s.attempt.is_none() && s.failed.is_empty());
        // end_applying refuses an attempt that isn't applying.
        let mut s = mk(Step::Draining);
        assert!(end_applying(&mut s, id, Ending::Committed).is_none() && s.attempt.is_some());
    }

    #[test]
    fn advance_moves_only_the_open_attempt() {
        let mut s = State { attempt: Some(attempt("1-0000000a")), ..Default::default() };
        advance(&mut s, "1-0000000a", Step::Building).unwrap();
        assert_eq!(s.attempt.as_ref().unwrap().step, Step::Building);
        assert!(advance(&mut s, "2-0000000b", Step::Draining).is_err());
        s.attempt = None;
        assert!(advance(&mut s, "1-0000000a", Step::Draining).is_err());
    }

    #[test]
    fn the_six_hour_bound_counts_from_started_at() {
        let a = Attempt { started_at: 1_000, ..attempt("1-0000000a") };
        assert!(!out_of_time(&a, 1_000 + 6 * 3600 - 1, Duration::from_secs(6 * 3600)));
        assert!(out_of_time(&a, 1_000 + 6 * 3600, Duration::from_secs(6 * 3600)));
    }

    #[test]
    fn a_controller_return_follows_the_previous_releases_own_policy() {
        let back = req("0.1.0", By::Controller, Mode::Needed);
        let previous_json = |l: &Layout, auto: bool, min_updater: &str| {
            let info = format!(r#"{{"version":"0.1.0","proto":1,"min_updater":"{min_updater}","auto":{auto},"rollback_to_previous":true}}"#);
            std::fs::write(l.release(&v("0.1.0")).join("release.json"), info).unwrap();
        };
        for (auto, min_updater, why) in [(false, "0.1.0", "0.1.0 must be installed by its owner (auto: false)"),
                                         (true, "1.0.0", "needs an updater of 1.0.0 or newer; this worker's is 0.9.0")] {
            let (l, mut s, _d) = fixture("0.2.0", Some("0.1.0"));
            release_json(&l, "0.2.0", true);
            release_json(&l, "0.1.0", true);
            previous_json(&l, auto, min_updater);
            let before = s.clone();
            let e = go(&mut s, &l, &back, 1, "1-0000000a").unwrap_err();
            assert!(e.contains(why), "{e}");
            assert_eq!(s, before, "refused: nothing marked, nothing started");
            // The owner may still go back by hand.
            let owner = Request { by: By::Owner, allow_downgrade: true, ..back.clone() };
            assert!(matches!(go(&mut s, &l, &owner, 2, "2-0000000b"), Ok(Begun::Started { .. })));
        }
    }
}
