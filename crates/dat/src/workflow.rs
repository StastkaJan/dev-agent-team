//! The run's decisions that need no I/O (ADR 0003 as amended by 0027 and 0034): which state
//! changes are allowed, which `prev` a run stores, which states wait. No tokio, rusqlite,
//! reqwest, std::fs, std::process or clock here (`tests::no_io`).
use dat_core::model::{IssueState, Suspension, SuspensionKind};
use serde::{Deserialize, Serialize};
use IssueState::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track { Issue, Review }

/// States that never contact the run's worker (spec §3.5, §5.6's `settle_remote` table): they
/// wait for me, for CI or the tracker, or post from this machine.
pub fn worker_free(state: IssueState) -> bool {
    matches!(state, Detected | NeedsInfo | PlanReview | LocalReview | Escalated | WaitingQuota | WaitingHost | Done
        | CiWait | Uat | PrReady | PrMonitor | MyReview | ReviewWatch)
}

/// Worker-free states that only wait (for me, CI or the tracker) and post nothing: a lost
/// connection there keeps the run waiting, never escalates it.
pub fn waits_only(state: IssueState) -> bool {
    worker_free(state) && !matches!(state, MyReview | PrReady | Uat | Detected)
}

/// The track's first working state, where a run without a `prev` resumes.
pub fn start(track: Track) -> IssueState {
    match track { Track::Issue => Triage, Track::Review => ReviewContext }
}

/// The `prev` stored when a run leaves `s`. Never a waiting state: leaving one stores the state
/// it resumes (its own `prev`, or the track's first working state), so a `retry` or the quota
/// coming back never lands in ESCALATED without a card.
pub fn resume_state(s: IssueState, prev: Option<IssueState>, track: Track) -> IssueState {
    match s {
        WaitingQuota | WaitingHost | Escalated => prev.unwrap_or(start(track)),
        s => s,
    }
}

const ISSUE: &[IssueState] = &[Detected, Triage, NeedsInfo, Planning, PlanReview, Chunks, UatLocal, CodeReview, Verify,
    LocalReview, PrDraft, CiWait, Uat, PrReady, PrMonitor, Done, Escalated, WaitingQuota, WaitingHost];
const REVIEW: &[IssueState] = &[Detected, ReviewContext, ReviewLoop, MyReview, ReviewWatch, Done, Escalated, WaitingQuota, WaitingHost];

/// Every state change a run may make (E4b). Staying is always allowed. Any state may wait
/// (quota, host), escalate or stop; a waiting state resumes any state of its track.
pub fn allowed(track: Track, from: IssueState, to: IssueState) -> bool {
    let states = match track { Track::Issue => ISSUE, Track::Review => REVIEW };
    if !states.contains(&from) || !states.contains(&to) {
        return false;
    }
    if from == to || matches!(to, Escalated | WaitingQuota | WaitingHost | Done) || matches!(from, Escalated | WaitingQuota | WaitingHost) {
        return true;
    }
    let next: &[IssueState] = match (track, from) {
        (Track::Issue, Detected) => &[Triage],
        // Triage asks, or plans; an answer to its questions comes back here.
        (Track::Issue, Triage) => &[NeedsInfo, Planning],
        (Track::Issue, NeedsInfo) => &[Triage, Planning, PlanReview],
        // A light package's lead goes straight to the local review or the PR.
        // `standard` goes on to the local browser check or code review (ADR 0022).
        (Track::Issue, Planning) => &[PlanReview, Chunks, LocalReview, PrDraft, UatLocal, CodeReview],
        (Track::Issue, PlanReview) => &[Chunks, Planning, Triage],
        (Track::Issue, Chunks) => &[UatLocal, CodeReview, Planning],
        // The local browser check (ADR 0030): serious findings plan again, else code review.
        (Track::Issue, UatLocal) => &[CodeReview, Planning],
        (Track::Issue, CodeReview) => &[LocalReview, PrDraft, Planning],
        // VERIFY is never entered (dropped after E4c, parity.md); a row stored in it resumes as
        // `before_pr` would have sent it.
        (Track::Issue, Verify) => &[LocalReview, PrDraft, Planning],
        (Track::Issue, LocalReview) => &[PrDraft, Planning],
        (Track::Issue, PrDraft) => &[CiWait, Planning],
        (Track::Issue, CiWait) => &[Uat, Planning],
        (Track::Issue, Uat) => &[PrReady, Planning],
        (Track::Issue, PrReady) => &[PrMonitor, Planning],
        // CI_WAIT: a new push while monitored (seen once, a member consolidating MRs from chat).
        (Track::Issue, PrMonitor) => &[Planning, CiWait],
        // Changes requested on a finished run; a new ticket event starts it again.
        (Track::Issue, Done) => &[Planning, Detected],
        (Track::Review, Detected) => &[ReviewContext],
        (Track::Review, ReviewContext) => &[ReviewLoop, MyReview],
        (Track::Review, ReviewLoop) => &[MyReview],
        // A stale submission sends the pass back for the new head.
        // ReviewLoop: a browser check re-run while waiting on me found something to verify (ADR 0030).
        (Track::Review, MyReview) => &[ReviewWatch, ReviewContext, ReviewLoop],
        (Track::Review, ReviewWatch) => &[ReviewContext, MyReview],
        (Track::Review, Done) => &[Detected],
        _ => &[],
    };
    next.contains(&to)
}

/// The run's path (ADR 0022), lightest first: `quick` is one lead then gates then the PR,
/// `standard` adds code review, `full` is the team (scout, manager, plan check, chunks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Route { Quick, Standard, Full }

impl Route {
    pub const ALL: [Route; 3] = [Route::Quick, Route::Standard, Route::Full];

    pub fn as_str(self) -> &'static str {
        match self { Route::Quick => "quick", Route::Standard => "standard", Route::Full => "full" }
    }
}

impl std::fmt::Display for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { f.write_str(self.as_str()) }
}

impl std::str::FromStr for Route {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        Route::ALL.into_iter().find(|r| r.as_str() == s.trim()).ok_or_else(|| format!("unknown route `{s}` (quick, standard or full)"))
    }
}

/// `allowed` on the run's route: only Planning's exits differ. `quick` goes from the lead to the
/// PR, `standard` from the lead to code review, `full` through the plan check and chunks.
pub fn allowed_on(track: Track, route: Route, from: IssueState, to: IssueState) -> bool {
    let refused: &[IssueState] = match route {
        Route::Quick => &[PlanReview, Chunks, UatLocal, CodeReview],
        Route::Standard => &[PlanReview, Chunks, LocalReview, PrDraft],
        Route::Full => &[LocalReview, PrDraft, UatLocal, CodeReview],
    };
    allowed(track, from, to) && !(track == Track::Issue && from == Planning && refused.contains(&to))
}

/// The route triage stores: one already on the run (forced at start, or promoted) stays, else
/// the refiner's pick; the plan-check label forces `full`. A route outside `allowed` is refused,
/// never replaced. `None`: no pick, the package's path as before routes.
pub fn triage_route(current: Option<Route>, picked: Option<Route>, labelled: bool, allowed: &[Route]) -> Result<Option<Route>, String> {
    let route = if labelled { Some(Route::Full) } else { current.or(picked) };
    match route {
        Some(r) if !allowed.contains(&r) => Err(format!("route {r} is not allowed for this run (allowed: {})",
            allowed.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", "))),
        r => Ok(r),
    }
}

/// Why a run moves to a heavier route: facts code measured, or a member's pick.
#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    Diff { lines: usize, max: usize },
    MustRead { hunk: String },
    GatesExhausted { rounds: u32 },
    BlockingFinding,
    Member(Route),
}

impl std::fmt::Display for Trigger {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Trigger::Diff { lines, max } => write!(f, "the diff has {lines} changed lines, over the route's {max}"),
            Trigger::MustRead { hunk } => write!(f, "{hunk} is a must-read change"),
            Trigger::GatesExhausted { rounds } => write!(f, "gates still fail after {rounds} rounds"),
            Trigger::BlockingFinding => write!(f, "code review confirmed a blocking finding"),
            Trigger::Member(r) => write!(f, "the member asked for the {r} route"),
        }
    }
}

/// The trigger finished, green work shows on `route` with bound `max_diff_lines`: the diff size,
/// then on `quick` only a must-read hunk (`standard` would promote on nearly every lockfile).
pub fn work_trigger(route: Route, lines: usize, max_diff_lines: usize, must_read: Option<&str>) -> Option<Trigger> {
    if lines > max_diff_lines {
        return Some(Trigger::Diff { lines, max: max_diff_lines });
    }
    must_read.filter(|_| route == Route::Quick).map(|h| Trigger::MustRead { hunk: h.into() })
}

/// Changed lines of a unified diff (added plus removed, headers not counted).
pub fn changed_lines(diff: &str) -> usize {
    diff.lines().filter(|l| (l.starts_with('+') && !l.starts_with("+++")) || (l.starts_with('-') && !l.starts_with("---"))).count()
}

/// Where a promotion goes: the lightest allowed route heavier than `route`, or the member's pick
/// when it is that. `None`: nothing heavier is allowed (the run escalates). Never lighter.
pub fn promote(route: Route, allowed: &[Route], pick: Option<Route>) -> Option<Route> {
    allowed.iter().copied().filter(|r| *r > route && pick.is_none_or(|p| p == *r)).min()
}

/// How long a lost connection is retried before a working state escalates.
pub const OFFLINE_RETRY_SECS: i64 = 1800;

/// What the state's handler observed (E4c), built from its result's error downcasts in `flow`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Next(IssueState),
    /// A lost connection (`net::is_offline`), with the error text.
    Offline(String),
    /// No quota, or no login, of the provider the job needs; the text says which.
    NoQuota(String),
    /// The run's machine is unavailable.
    HostWait { host: String, why: String },
    Failed(String),
}

/// What the outer step reads besides the outcome; no reload inside a decision.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub now: i64,
    pub offline_since: Option<i64>,
    /// The run already has an open card.
    pub card_open: bool,
}

/// The outer step's decision; `flow` applies it (the card, the ctx fields, the write).
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub next: IssueState,
    pub prev: Option<IssueState>,
    /// `Some`: the run's note becomes this; `None`: the handler's note stays.
    pub note: Option<String>,
    pub offline_since: Option<i64>,
    /// A wait or escalation the run enters; an escalation gets its card for the state it left.
    pub suspend: Option<Suspension>,
}

/// After a handler (E4c): the next state, the stored `prev`, the retry of a lost connection,
/// the quota and host waits, escalation.
pub fn after(track: Track, state: IssueState, prev: Option<IssueState>, outcome: Outcome, f: &Facts) -> Decision {
    let resume = |s| Some(resume_state(s, prev, track));
    let stay = |note: String, offline_since| Decision { next: state, prev, note: Some(note), offline_since, suspend: None };
    // Entering a wait or an escalation: it resumes the state the run left (a waiting state's own
    // resume, so `retry` never lands in a wait).
    let suspend = |next, kind, reason: String, note: String| {
        let p = resume_state(state, prev, track);
        Decision { next, prev: Some(p), note: Some(note), offline_since: None,
            suspend: Some(Suspension { kind, reason, resume: p, since: f.now, card: None }) }
    };
    let offline_since = match &outcome { Outcome::Offline(_) => Some(f.offline_since.unwrap_or(f.now)), _ => None };
    match outcome {
        Outcome::Offline(e) if f.now - offline_since.unwrap_or(f.now) < OFFLINE_RETRY_SECS || waits_only(state) =>
            stay(format!("connection lost, retrying: {e}"), offline_since),
        Outcome::Next(next) => Decision { next, prev: if next == state { prev } else { resume(state) }, note: None,
            offline_since: None, suspend: None },
        Outcome::NoQuota(why) => suspend(WaitingQuota, SuspensionKind::Quota, why.clone(), why),
        Outcome::HostWait { host, why } => {
            let note = format!("waiting for {host}: {why}");
            suspend(WaitingHost, SuspensionKind::Host, why, note)
        }
        // Already escalated with its card out: a failing check (tracker offline) waits on that
        // card; re-escalating would make `retry` resume ESCALATED with no card left.
        Outcome::Failed(e) if state == Escalated && f.card_open => stay(e, None),
        // A wait that fails for good ends: a retry resumes the state the run waited in.
        Outcome::Offline(e) | Outcome::Failed(e) => suspend(Escalated, SuspensionKind::Escalation, e.clone(), e),
    }
}

/// The one place a written run's suspension is computed (ADR 0004): `None` outside a waiting
/// state; entering one starts it with `note` (or the state's default) as its reason; staying in
/// the same wait keeps its reason and start. Its resume follows `prev` and its card the run's.
pub fn settle(to: IssueState, prev: Option<IssueState>, track: Track, cur: Option<Suspension>, note: Option<&str>,
              card: Option<&str>, now: i64) -> Option<Suspension> {
    let kind = to.suspension_kind()?;
    let resume = Suspension::resume_of(to, prev, track == Track::Review);
    let (reason, since) = match cur {
        Some(s) if s.kind == kind && s.resume == resume => (s.reason, s.since),
        _ => (note.filter(|n| !n.is_empty() && kind != SuspensionKind::Check).unwrap_or(Suspension::default_reason(to)).into(), now),
    };
    Some(Suspension { kind, reason, resume, since, card: card.map(String::from) })
}

/// What a check's answer decides (E4c): the next state, and what the answer adds to the run.
#[derive(Debug, Clone, PartialEq)]
pub struct Answered {
    pub next: IssueState,
    /// Added to the run's `answers` (for the refiner).
    pub answer: Option<String>,
    /// Added to the run's `feedback` (for the planner).
    pub feedback: Option<String>,
}

/// The facts an answer's decision reads: the track, whether triage picked a repo, whether
/// nothing was built yet, and the stored `prev`.
#[derive(Debug, Clone, Copy)]
pub struct AnswerFacts { pub track: Track, pub repo_known: bool, pub untouched: bool, pub prev: Option<IssueState> }

/// The answer `a` (trimmed) to the card of waiting state `state`. `peers:` and read-only answers
/// are `flow`'s (they change the run's boxes) and come before this.
pub fn answer(state: IssueState, a: &str, f: AnswerFacts) -> Answered {
    let is = |w: &str| a.eq_ignore_ascii_case(w);
    let to = |next| Answered { next, answer: None, feedback: None };
    let review = f.track == Track::Review;
    match state {
        NeedsInfo => Answered { next: Triage, answer: Some(a.into()), feedback: None },
        PlanReview if is("approve") => to(Chunks),
        PlanReview => Answered { next: Planning, answer: None, feedback: Some(format!("Requester's plan review: {a}")) },
        LocalReview if is("approve") => to(PrDraft),
        LocalReview => Answered { next: Planning, answer: None, feedback: Some(format!("Requester's code review — changes requested: {a}")) },
        // Triage never finished, or nothing was built yet: re-triage (the refiner may now pick the
        // repo or an existing PR to continue); a direction is an answer.
        _ if !review && (!f.repo_known || state == Escalated && f.untouched) && !is("stop") =>
            Answered { next: Triage, answer: (!is("retry")).then(|| a.into()), feedback: None },
        _ if is("retry") => to(f.prev.unwrap_or(start(f.track))),
        _ if is("stop") => to(Done),
        // Reviews have no manager to direct: any other answer retries.
        _ if review => to(f.prev.unwrap_or(ReviewContext)),
        _ => Answered { next: Planning, answer: None, feedback: Some(format!("Requester's direction: {a}")) },
    }
}

/// The member's PR reviews taken before the handler (E4c): an approval answers LOCAL_REVIEW;
/// requested changes send a run that built something back to planning. `None`: the handler runs.
pub fn reviews_taken(state: IssueState, changes_requested: bool, approved: bool) -> Option<IssueState> {
    if state == LocalReview && approved && !changes_requested {
        return Some(PrDraft);
    }
    (changes_requested && matches!(state, LocalReview | CiWait | Uat | PrReady | PrMonitor | Escalated | Done)).then_some(Planning)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> IssueState {
        serde_json::from_value(serde_json::json!(s)).unwrap_or_else(|_| panic!("unknown state {s}"))
    }

    /// Every edge seen in the live DB is allowed on its track (the fixture doesn't say which track
    /// an edge was on: one of them must allow it).
    #[test]
    fn every_fixture_edge_is_allowed() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/edges.txt")).unwrap();
        let refused: Vec<&str> = text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).filter(|line| {
            let (a, b) = line.split_once(' ').unwrap();
            let (from, to) = (parse(a), parse(b));
            !(allowed(Track::Issue, from, to) || allowed(Track::Review, from, to))
        }).collect();
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[test]
    fn edges_outside_the_tracks_are_refused() {
        assert!(!allowed(Track::Review, Detected, Triage));
        assert!(!allowed(Track::Issue, Detected, ReviewContext));
        assert!(!allowed(Track::Issue, Triage, PrDraft));
        assert!(!allowed(Track::Issue, PrMonitor, Chunks));
        assert!(!allowed(Track::Issue, CodeReview, Verify), "VERIFY is never entered");
        assert!(allowed(Track::Issue, Verify, LocalReview), "a stored VERIFY row still resumes");
        assert!(allowed(Track::Issue, Chunks, WaitingQuota) && allowed(Track::Issue, WaitingQuota, Chunks));
    }

    #[test]
    fn a_stored_prev_is_never_a_waiting_state() {
        // A path error in WAITING_QUOTA (prev CHUNKS) escalates with prev CHUNKS: `retry` resumes the work.
        assert_eq!(resume_state(WaitingQuota, Some(Chunks), Track::Issue), Chunks);
        assert_eq!(resume_state(Escalated, Some(Chunks), Track::Issue), Chunks);
        assert_eq!(resume_state(WaitingHost, Some(ReviewLoop), Track::Review), ReviewLoop);
        assert_eq!(resume_state(WaitingQuota, None, Track::Issue), Triage);
        assert_eq!(resume_state(Escalated, None, Track::Review), ReviewContext);
        assert_eq!(resume_state(Chunks, Some(Planning), Track::Issue), Chunks);
    }

    /// `workflow` does no I/O: a source grep, so a new import shows up here.
    #[test]
    fn no_io() {
        let src = include_str!("workflow.rs");
        let code: String = src[..src.find("#[cfg(test)]").unwrap()].lines()
            .filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
        for banned in ["tokio", "rusqlite", "reqwest", "std::fs", "std::process", "db::now", "SystemTime"] {
            assert!(!code.contains(banned), "workflow uses {banned}");
        }
    }

    fn facts(now: i64) -> Facts { Facts { now, ..Default::default() } }

    #[test]
    fn the_outer_step_decides_waits_retries_and_escalations() {
        let t = Track::Issue;
        let card = |d: &Decision| d.suspend.as_ref().filter(|s| s.kind == SuspensionKind::Escalation).map(|s| s.reason.clone());
        let d = after(t, Chunks, Some(Planning), Outcome::Next(CodeReview), &facts(10));
        assert_eq!((d.next, d.prev, card(&d)), (CodeReview, Some(Chunks), None));
        assert_eq!(after(t, Chunks, Some(Planning), Outcome::Next(Chunks), &facts(10)).prev, Some(Planning), "staying keeps prev");
        // A lost connection: retried for the window, then a working state escalates.
        let d = after(t, Chunks, None, Outcome::Offline("503".into()), &facts(10));
        assert_eq!((d.next, d.offline_since, d.note.as_deref()), (Chunks, Some(10), Some("connection lost, retrying: 503")));
        let late = Facts { now: 10 + OFFLINE_RETRY_SECS, offline_since: Some(10), ..Default::default() };
        let d = after(t, Chunks, Some(Planning), Outcome::Offline("503".into()), &late);
        assert_eq!((d.next, d.prev, card(&d).as_deref(), d.offline_since), (Escalated, Some(Chunks), Some("503"), None));
        assert_eq!(after(t, CiWait, None, Outcome::Offline("503".into()), &late).next, CiWait, "a waiting state keeps waiting");
        let d = after(t, Chunks, None, Outcome::NoQuota("waiting for quota".into()), &facts(1));
        assert_eq!((d.next, d.prev), (WaitingQuota, Some(Chunks)));
        let d = after(t, WaitingQuota, Some(Chunks), Outcome::NoQuota("waiting for quota".into()), &facts(1));
        assert_eq!(d.prev, Some(Chunks), "never a waiting state as prev");
        let d = after(t, Planning, None, Outcome::HostWait { host: "desk".into(), why: "down".into() }, &facts(1));
        let s = d.suspend.clone().unwrap();
        assert_eq!((d.next, s.kind, s.reason.as_str(), s.resume, d.note.as_deref()),
            (WaitingHost, SuspensionKind::Host, "down", Planning, Some("waiting for desk: down")));
        // A host wait that fails for good escalates from the state it waited in.
        let d = after(t, WaitingHost, Some(Chunks), Outcome::Failed("gone".into()), &facts(1));
        assert_eq!((d.next, d.prev, d.suspend.map(|s| s.resume)), (Escalated, Some(Chunks), Some(Chunks)));
        // Escalated with its card out: an error waits on that card.
        let f = Facts { card_open: true, ..facts(1) };
        let d = after(t, Escalated, Some(Chunks), Outcome::Failed("tracker down".into()), &f);
        assert_eq!((d.next, d.prev, card(&d)), (Escalated, Some(Chunks), None));
        // Escalated without a card: a new one; retry still resumes the work.
        let d = after(t, Escalated, Some(Chunks), Outcome::Failed("x".into()), &facts(1));
        assert_eq!((d.next, d.prev, card(&d).as_deref()), (Escalated, Some(Chunks), Some("x")));
        assert_eq!(after(Track::Review, WaitingQuota, None, Outcome::Failed("x".into()), &facts(1)).prev, Some(ReviewContext));
    }

    /// ADR 0004's confirmation: each kind of suspension resumes into its stored state; staying
    /// keeps its reason and start; leaving drops it.
    #[test]
    fn each_suspension_resumes_its_stored_state() {
        let t = Track::Issue;
        let q = settle(WaitingQuota, Some(Chunks), t, None, Some("waiting for quota"), None, 5).unwrap();
        assert_eq!((q.kind, q.resume, q.since), (SuspensionKind::Quota, Chunks, 5));
        let h = settle(WaitingHost, Some(CodeReview), t, after(t, CodeReview, None,
            Outcome::HostWait { host: "desk".into(), why: "draining".into() }, &facts(3)).suspend, Some("waiting for desk: draining"), None, 9).unwrap();
        assert_eq!((h.kind, h.resume, h.reason.as_str(), h.since), (SuspensionKind::Host, CodeReview, "draining", 3));
        let e = settle(Escalated, None, Track::Review, None, Some("tests red"), Some("card-1"), 7).unwrap();
        assert_eq!((e.kind, e.resume, e.reason.as_str(), e.card.as_deref()), (SuspensionKind::Escalation, ReviewContext, "tests red", Some("card-1")));
        let c = settle(LocalReview, Some(CodeReview), t, None, Some("anything"), Some("card-2"), 7).unwrap();
        assert_eq!((c.kind, c.resume, c.reason.as_str()), (SuspensionKind::Check, PrDraft, "code review before the PR"));
        // Staying keeps reason and start; the card follows the run's.
        let again = settle(Escalated, None, Track::Review, Some(e), Some("tracker down"), None, 50).unwrap();
        assert_eq!((again.reason.as_str(), again.since, again.card), ("tests red", 7, None));
        assert_eq!(settle(Chunks, Some(Planning), t, Some(q), None, None, 6), None, "leaving drops it");
        // A wait's resume is what `retry` and the quota coming back resume.
        let f = AnswerFacts { track: t, repo_known: true, untouched: false, prev: Some(h.resume) };
        assert_eq!(answer(Escalated, "retry", f).next, CodeReview);
    }


    #[test]
    fn answers_decide_the_next_state() {
        let f = AnswerFacts { track: Track::Issue, repo_known: true, untouched: false, prev: Some(Chunks) };
        assert_eq!(answer(PlanReview, "Approve", f).next, Chunks);
        assert_eq!(answer(PlanReview, "smaller chunks", f).feedback.as_deref(), Some("Requester's plan review: smaller chunks"));
        assert_eq!(answer(LocalReview, "approve", f).next, PrDraft);
        assert_eq!(answer(NeedsInfo, "repo calc", f), Answered { next: Triage, answer: Some("repo calc".into()), feedback: None });
        assert_eq!(answer(Escalated, "retry", f).next, Chunks);
        assert_eq!(answer(Escalated, "stop", f).next, Done);
        assert_eq!(answer(Escalated, "use the cache", f).next, Planning);
        // Nothing built yet: a retry re-triages, a direction becomes an answer for the refiner.
        let fresh = AnswerFacts { untouched: true, ..f };
        assert_eq!(answer(Escalated, "retry", fresh), Answered { next: Triage, answer: None, feedback: None });
        assert_eq!(answer(Escalated, "it's in api", fresh).answer.as_deref(), Some("it's in api"));
        // A review run: a retry without prev starts its own track, never TRIAGE.
        let r = AnswerFacts { track: Track::Review, repo_known: true, untouched: true, prev: None };
        assert_eq!(answer(Escalated, "retry", r).next, ReviewContext);
        assert_eq!(answer(Escalated, "whatever", r).next, ReviewContext);
    }


    #[test]
    fn reviews_taken_before_the_handler() {
        assert_eq!(reviews_taken(LocalReview, false, true), Some(PrDraft));
        assert_eq!(reviews_taken(LocalReview, true, true), Some(Planning), "changes win");
        assert_eq!(reviews_taken(Done, true, false), Some(Planning));
        assert_eq!(reviews_taken(Chunks, true, false), None, "a run still building takes them later");
        assert_eq!(reviews_taken(PrMonitor, false, true), None);
    }


    /// The handlers' own edges, each with the handler that produces it: the walk test's witnesses
    /// for edges no pure decision here makes (E4b). A new table edge needs a line here.
    const HANDLER_EDGES: &[(Track, IssueState, IssueState, &str)] = &[
        (Track::Issue, Detected, Triage, "handle: Detected"),
        (Track::Issue, Triage, NeedsInfo, "triage"),
        (Track::Issue, Triage, Planning, "triage"),
        (Track::Issue, NeedsInfo, Planning, "answer_peers"),
        (Track::Issue, NeedsInfo, PlanReview, "answer_peers"),
        (Track::Issue, Planning, PlanReview, "planning"),
        (Track::Issue, Planning, Chunks, "planning"),
        (Track::Issue, Planning, LocalReview, "light_work -> before_pr"),
        (Track::Issue, Planning, PrDraft, "light_work -> before_pr"),
        (Track::Issue, Planning, UatLocal, "light_work -> after_gates (standard)"),
        (Track::Issue, Planning, CodeReview, "light_work -> after_gates (standard)"),
        (Track::Issue, PlanReview, Triage, "answer_peers"),
        (Track::Issue, Chunks, CodeReview, "chunks"),
        (Track::Issue, Chunks, Planning, "chunks / green_everywhere"),
        (Track::Issue, Chunks, UatLocal, "chunks -> after_gates"),
        (Track::Issue, UatLocal, CodeReview, "uat_local"),
        (Track::Issue, UatLocal, Planning, "uat_local"),
        (Track::Issue, CodeReview, LocalReview, "self_review -> before_pr"),
        (Track::Issue, CodeReview, PrDraft, "self_review -> before_pr"),
        (Track::Issue, CodeReview, Planning, "after_self_review"),
        (Track::Issue, Verify, LocalReview, "before_pr (a stored VERIFY row)"),
        (Track::Issue, Verify, PrDraft, "before_pr (a stored VERIFY row)"),
        (Track::Issue, Verify, Planning, "step: changes requested"),
        (Track::Issue, PrDraft, CiWait, "pr_draft / publish_all"),
        (Track::Issue, PrDraft, Planning, "rebase -> green_everywhere"),
        (Track::Issue, CiWait, Uat, "ci_wait_all"),
        (Track::Issue, CiWait, Planning, "ci_failure(s)"),
        (Track::Issue, Uat, PrReady, "issue_uat"),
        (Track::Issue, Uat, Planning, "issue_uat"),
        (Track::Issue, PrReady, PrMonitor, "pr_ready"),
        (Track::Issue, PrMonitor, Planning, "pr_monitor"),
        (Track::Issue, PrMonitor, CiWait, "a member's MR consolidation (live fixture)"),
        (Track::Issue, Done, Detected, "enqueue upsert"),
        (Track::Review, Detected, ReviewContext, "handle: Detected"),
        (Track::Review, ReviewContext, ReviewLoop, "review_context"),
        (Track::Review, ReviewContext, MyReview, "refuse_stale -> draft_ready"),
        (Track::Review, ReviewLoop, MyReview, "review_loop_rounds / light_review -> draft_ready"),
        (Track::Review, MyReview, ReviewWatch, "post_reviews -> pass_done"),
        (Track::Review, MyReview, ReviewContext, "refuse_stale"),
        (Track::Review, ReviewWatch, ReviewContext, "review_watch"),
        (Track::Review, ReviewWatch, MyReview, "review_watch -> post_reviews"),
        (Track::Review, Done, Detected, "enqueue upsert"),
    ];

    /// Edges a pure decision in this module makes for some input: the outer step (waits,
    /// escalation, resume), answers, and the reviews taken before the handler.
    fn decided(track: Track, from: IssueState, to: IssueState) -> bool {
        let f = Facts { now: 1, ..Default::default() };
        let outcomes = [Outcome::NoQuota("q".into()), Outcome::Failed("x".into()), Outcome::HostWait { host: "h".into(), why: "w".into() }];
        let by_outer = outcomes.into_iter().any(|o| after(track, from, None, o, &f).next == to);
        let answers = ["approve", "retry", "stop", "a direction", "more info"];
        let by_answer = [true, false].into_iter().any(|untouched| answers.iter().any(|a|
            answer(from, a, AnswerFacts { track, repo_known: true, untouched, prev: Some(to) }).next == to));
        let by_reviews = [(true, false), (false, true), (true, true)].into_iter().any(|(c, a)| reviews_taken(from, c, a) == Some(to));
        // A waiting state resumes the state its prev names (outer step, quota or host back).
        let resumes = matches!(from, WaitingQuota | WaitingHost) && to != from;
        by_outer || by_answer || by_reviews || resumes
    }

    /// E4b's walk test: every edge the table allows has a witness (a pure decision here, the live
    /// fixture, or a named handler), and every handler witness is allowed.
    #[test]
    fn every_table_edge_is_produced_by_something() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/edges.txt")).unwrap();
        let seen: Vec<(IssueState, IssueState)> = text.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty())
            .map(|l| { let (a, b) = l.split_once(' ').unwrap(); (parse(a), parse(b)) }).collect();
        let mut orphans = vec![];
        for (track, states) in [(Track::Issue, ISSUE), (Track::Review, REVIEW)] {
            for &from in states {
                for &to in states {
                    if from == to || !allowed(track, from, to) { continue; }
                    // A stop request ends any state (`step_cancellable` writes DONE).
                    let witnessed = to == Done || decided(track, from, to) || seen.contains(&(from, to))
                        || HANDLER_EDGES.iter().any(|(t, a, b, _)| *t == track && *a == from && *b == to);
                    if !witnessed { orphans.push(format!("{track:?} {from:?} -> {to:?}")); }
                }
            }
        }
        assert!(orphans.is_empty(), "table edges nothing produces: {orphans:#?}");
        for (t, a, b, h) in HANDLER_EDGES {
            assert!(allowed(*t, *a, *b), "{h}: {a:?} -> {b:?} not in the table");
        }
    }


    /// ADR 0022: every `(route, from)` pair walked. Each route only narrows the table, reaches the
    /// PR, and leaves Planning its own way; no route skips gates (they run inside the handlers).
    #[test]
    fn each_route_takes_its_own_exit_from_planning_and_reaches_the_pr() {
        for route in Route::ALL {
            for &from in ISSUE {
                for &to in ISSUE {
                    assert!(!allowed_on(Track::Issue, route, from, to) || allowed(Track::Issue, from, to), "{route}: {from:?} -> {to:?}");
                }
            }
            let mut seen = vec![Triage];
            let mut todo = vec![Triage];
            while let Some(s) = todo.pop() {
                for &to in ISSUE {
                    if !matches!(to, Escalated | WaitingQuota | WaitingHost | Done) && !seen.contains(&to) && allowed_on(Track::Issue, route, s, to) {
                        seen.push(to);
                        todo.push(to);
                    }
                }
            }
            assert!(seen.contains(&PrDraft) && seen.contains(&LocalReview), "{route}: {seen:?}");
        }
        let exits = |r| ISSUE.iter().copied().filter(|&to| to != Planning && allowed_on(Track::Issue, r, Planning, to)
            && !matches!(to, Escalated | WaitingQuota | WaitingHost | Done)).collect::<Vec<_>>();
        assert_eq!(exits(Route::Quick), [LocalReview, PrDraft]);
        assert_eq!(exits(Route::Standard), [UatLocal, CodeReview]);
        assert_eq!(exits(Route::Full), [PlanReview, Chunks], "the plan check exists only on full");
        // The other states don't depend on the route; staying (a promotion re-entering Planning) is allowed.
        assert!(Route::ALL.into_iter().all(|r| allowed_on(Track::Issue, r, CodeReview, Planning) && allowed_on(Track::Issue, r, Planning, Planning)));
        assert!(allowed_on(Track::Review, Route::Quick, ReviewContext, ReviewLoop));
    }

    #[test]
    fn the_refiners_route_is_parsed_and_checked_and_a_missing_one_falls_back() {
        assert_eq!("standard".parse::<Route>(), Ok(Route::Standard));
        assert!("medium".parse::<Route>().is_err());
        assert_eq!(serde_json::from_value::<Route>(serde_json::json!("quick")).unwrap(), Route::Quick);
        let all = &Route::ALL;
        assert_eq!(triage_route(None, Some(Route::Quick), false, all), Ok(Some(Route::Quick)));
        assert_eq!(triage_route(None, None, false, all), Ok(None), "no pick: the package's path");
        assert_eq!(triage_route(Some(Route::Standard), Some(Route::Quick), false, all), Ok(Some(Route::Standard)), "forced or promoted stays");
        assert_eq!(triage_route(None, Some(Route::Quick), true, all), Ok(Some(Route::Full)), "the plan-check label forces full");
        let e = triage_route(None, Some(Route::Quick), false, &[Route::Standard, Route::Full]).unwrap_err();
        assert_eq!(e, "route quick is not allowed for this run (allowed: standard, full)", "refused, not replaced");
        assert!(triage_route(None, None, true, &[Route::Quick]).is_err());
    }

    #[test]
    fn work_triggers_are_facts_and_must_read_counts_only_on_quick() {
        assert_eq!(work_trigger(Route::Quick, 41, 40, None), Some(Trigger::Diff { lines: 41, max: 40 }));
        assert_eq!(work_trigger(Route::Quick, 40, 40, None), None);
        assert_eq!(work_trigger(Route::Quick, 3, 40, Some("Cargo.lock:1")), Some(Trigger::MustRead { hunk: "Cargo.lock:1".into() }));
        assert_eq!(work_trigger(Route::Standard, 3, 300, Some("Cargo.lock:1")), None);
        assert_eq!(work_trigger(Route::Standard, 301, 300, None), Some(Trigger::Diff { lines: 301, max: 300 }));
        let diff = "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-old\n+new\n+more\n same\n";
        assert_eq!(changed_lines(diff), 3);
    }

    #[test]
    fn promotion_goes_one_step_heavier_and_never_lower() {
        let all = &Route::ALL;
        assert_eq!(promote(Route::Quick, all, None), Some(Route::Standard));
        assert_eq!(promote(Route::Standard, all, None), Some(Route::Full));
        assert_eq!(promote(Route::Full, all, None), None, "full is the heaviest: escalate");
        assert_eq!(promote(Route::Quick, &[Route::Quick, Route::Full], None), Some(Route::Full), "a forbidden route is skipped");
        assert_eq!(promote(Route::Quick, &[Route::Quick], None), None, "nothing heavier allowed: escalate");
        assert_eq!(promote(Route::Quick, all, Some(Route::Full)), Some(Route::Full), "a member may jump");
        assert_eq!(promote(Route::Full, all, Some(Route::Quick)), None, "never demoted");
        assert_eq!(promote(Route::Standard, all, Some(Route::Standard)), None);
        for from in Route::ALL {
            for pick in [None, Some(Route::Quick), Some(Route::Standard), Some(Route::Full)] {
                assert!(promote(from, all, pick).is_none_or(|to| to > from));
            }
        }
    }
}
