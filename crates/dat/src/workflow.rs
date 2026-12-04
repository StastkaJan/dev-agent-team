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

const ISSUE: &[IssueState] = &[Detected, Triage, NeedsInfo, Planning, PlanReview, Chunks, CodeReview, Verify,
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
        (Track::Issue, Chunks) => &[CodeReview, Planning],
        (Track::Issue, CodeReview) => &[Verify, LocalReview, PrDraft, Planning],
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
}
