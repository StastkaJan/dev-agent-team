//! The run's decisions that need no I/O (ADR 0003 as amended by 0027 and 0034): which state
//! changes are allowed, which `prev` a run stores, which states wait. No tokio, rusqlite,
//! reqwest, std::fs, std::process or clock here (`tests::no_io`).
use dat_core::model::IssueState;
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
        (Track::Issue, Planning) => &[PlanReview, Chunks, LocalReview, PrDraft],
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
        (Track::Review, MyReview) => &[ReviewWatch, ReviewContext],
        (Track::Review, ReviewWatch) => &[ReviewContext, MyReview],
        (Track::Review, Done) => &[Detected],
        _ => &[],
    };
    next.contains(&to)
}

/// How long a lost connection is retried before a working state escalates.
pub const OFFLINE_RETRY_SECS: i64 = 1800;

/// What the state's handler observed (E4c), built from its result's error downcasts in `flow`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Next(IssueState),
    /// A lost connection (`net::is_offline`), with the error text.
    Offline(String),
    NoQuota,
    /// The run's machine is unavailable.
    HostWait { host: String, why: String },
    Failed(String),
}

/// What the outer step reads besides the outcome; no reload inside a decision.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub now: i64,
    pub offline_since: Option<i64>,
    /// The resume state of the run's host wait, if it has one.
    pub host_wait_resume: Option<IssueState>,
    /// The run already has an open card.
    pub card_open: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostWaitChange { Keep, Start { why: String }, Clear }

/// The outer step's decision; `flow` applies it (the card, the ctx fields, the write).
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub next: IssueState,
    pub prev: Option<IssueState>,
    /// `Some`: the run's note becomes this; `None`: the handler's note stays.
    pub note: Option<String>,
    pub offline_since: Option<i64>,
    pub host_wait: HostWaitChange,
    /// An escalation card for the state it escalated from, with this reason.
    pub card: Option<String>,
}

/// After a handler (E4c): the next state, the stored `prev`, the retry of a lost connection,
/// the quota and host waits, escalation.
pub fn after(track: Track, state: IssueState, prev: Option<IssueState>, outcome: Outcome, f: &Facts) -> Decision {
    let resume = |s| Some(resume_state(s, prev, track));
    let stay = |note: String, offline_since| Decision { next: state, prev, note: Some(note), offline_since,
        host_wait: HostWaitChange::Keep, card: None };
    let offline_since = match &outcome { Outcome::Offline(_) => Some(f.offline_since.unwrap_or(f.now)), _ => None };
    match outcome {
        Outcome::Offline(e) if f.now - offline_since.unwrap_or(f.now) < OFFLINE_RETRY_SECS || waits_only(state) =>
            stay(format!("connection lost, retrying: {e}"), offline_since),
        Outcome::Next(next) => Decision { next, prev: if next == state { prev } else { resume(state) }, note: None,
            offline_since: None, host_wait: HostWaitChange::Keep, card: None },
        Outcome::NoQuota => Decision { next: WaitingQuota, prev: resume(state), note: Some("waiting for quota".into()),
            offline_since: None, host_wait: HostWaitChange::Keep, card: None },
        Outcome::HostWait { host, why } => Decision { next: WaitingHost, prev: resume(state), note: Some(format!("waiting for {host}: {why}")),
            offline_since: None, host_wait: HostWaitChange::Start { why }, card: None },
        // Already escalated with its card out: a failing check (tracker offline) waits on that
        // card; re-escalating would make `retry` resume ESCALATED with no card left.
        Outcome::Failed(e) if state == Escalated && f.card_open => stay(e, None),
        Outcome::Offline(e) | Outcome::Failed(e) => {
            // A wait that fails for good ends: a retry resumes the state the run waited in.
            let (from, host_wait) = match f.host_wait_resume {
                Some(r) if state == WaitingHost => (r, HostWaitChange::Clear),
                _ => (state, HostWaitChange::Keep),
            };
            Decision { next: Escalated, prev: resume(from), note: Some(e.clone()), offline_since: None, host_wait, card: Some(e) }
        }
    }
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
        let d = after(t, Chunks, Some(Planning), Outcome::Next(CodeReview), &facts(10));
        assert_eq!((d.next, d.prev, d.card), (CodeReview, Some(Chunks), None));
        assert_eq!(after(t, Chunks, Some(Planning), Outcome::Next(Chunks), &facts(10)).prev, Some(Planning), "staying keeps prev");
        // A lost connection: retried for the window, then a working state escalates.
        let d = after(t, Chunks, None, Outcome::Offline("503".into()), &facts(10));
        assert_eq!((d.next, d.offline_since, d.note.as_deref()), (Chunks, Some(10), Some("connection lost, retrying: 503")));
        let late = Facts { now: 10 + OFFLINE_RETRY_SECS, offline_since: Some(10), ..Default::default() };
        let d = after(t, Chunks, Some(Planning), Outcome::Offline("503".into()), &late);
        assert_eq!((d.next, d.prev, d.card.as_deref(), d.offline_since), (Escalated, Some(Chunks), Some("503"), None));
        assert_eq!(after(t, CiWait, None, Outcome::Offline("503".into()), &late).next, CiWait, "a waiting state keeps waiting");
        let d = after(t, Chunks, None, Outcome::NoQuota, &facts(1));
        assert_eq!((d.next, d.prev), (WaitingQuota, Some(Chunks)));
        let d = after(t, WaitingQuota, Some(Chunks), Outcome::NoQuota, &facts(1));
        assert_eq!(d.prev, Some(Chunks), "never a waiting state as prev");
        let d = after(t, Planning, None, Outcome::HostWait { host: "desk".into(), why: "down".into() }, &facts(1));
        assert_eq!((d.next, d.host_wait, d.note.as_deref()), (WaitingHost, HostWaitChange::Start { why: "down".into() }, Some("waiting for desk: down")));
        // A host wait that fails for good escalates from the state it waited in.
        let f = Facts { host_wait_resume: Some(Chunks), ..facts(1) };
        let d = after(t, WaitingHost, Some(Chunks), Outcome::Failed("gone".into()), &f);
        assert_eq!((d.next, d.prev, d.host_wait), (Escalated, Some(Chunks), HostWaitChange::Clear));
        // Escalated with its card out: an error waits on that card.
        let f = Facts { card_open: true, ..facts(1) };
        let d = after(t, Escalated, Some(Chunks), Outcome::Failed("tracker down".into()), &f);
        assert_eq!((d.next, d.prev, d.card), (Escalated, Some(Chunks), None));
        // Escalated without a card: a new one; retry still resumes the work.
        let d = after(t, Escalated, Some(Chunks), Outcome::Failed("x".into()), &facts(1));
        assert_eq!((d.next, d.prev, d.card.as_deref()), (Escalated, Some(Chunks), Some("x")));
        assert_eq!(after(Track::Review, WaitingQuota, None, Outcome::Failed("x".into()), &facts(1)).prev, Some(ReviewContext));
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
        let outcomes = [Outcome::NoQuota, Outcome::Failed("x".into()), Outcome::HostWait { host: "h".into(), why: "w".into() }];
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

}
