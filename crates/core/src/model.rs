//! Types shared by the orchestrator and the desktop app.

use serde::{Deserialize, Serialize};

/// Issue lifecycle, see docs/ARCHITECTURE.md §3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum IssueState {
    Detected,
    Triage,
    NeedsInfo,
    Planning,
    PlanReview,
    Chunks,
    /// The browser check on the local build, after gates and before code review (ADR 0030).
    UatLocal,
    CodeReview,
    Verify,
    /// Branch is done locally; I review it in the app before anything is pushed.
    LocalReview,
    PrDraft,
    CiWait,
    Uat,
    PrReady,
    PrMonitor,
    Done,
    Escalated,
    WaitingQuota,
    /// The run's machine can't be reached or takes no new runs (run host spec §3.5).
    WaitingHost,
    // Review track (§3.5): someone else's PR I have to review.
    ReviewContext,
    ReviewLoop,
    MyReview,
    ReviewWatch,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    /// Unix seconds.
    pub ts: i64,
    pub team_id: Option<String>,
    pub job_id: Option<String>,
    pub kind: String,
    pub data: serde_json::Value,
}

/// Why a suspended run waits (ADR 0004): out of quota, its machine away, escalated to me, or a
/// user check (plan review, local review, questions) open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspensionKind { Quota, Host, Escalation, Check }

/// A suspended run's one record of why it waits and where it resumes (ADR 0004). The waiting
/// states stay as stored values (ADR 0034); this sits in the run's ctx beside them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Suspension {
    pub kind: SuspensionKind,
    pub reason: String,
    /// Where the run goes when the wait ends: the quota or machine is back, `retry`, or a check
    /// approved.
    pub resume: IssueState,
    /// Unix seconds; 0 for a run suspended before this record existed.
    pub since: i64,
    /// The run's open card, if the wait has one yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
}

impl IssueState {
    /// The suspension a run in this state has; `None` for a working or finished state.
    pub fn suspension_kind(self) -> Option<SuspensionKind> {
        use IssueState::*;
        match self {
            WaitingQuota => Some(SuspensionKind::Quota),
            WaitingHost => Some(SuspensionKind::Host),
            Escalated => Some(SuspensionKind::Escalation),
            NeedsInfo | PlanReview | LocalReview => Some(SuspensionKind::Check),
            Detected | Triage | Planning | Chunks | UatLocal | CodeReview | Verify | PrDraft | CiWait | Uat | PrReady
            | PrMonitor | Done | ReviewContext | ReviewLoop | MyReview | ReviewWatch => None,
        }
    }
}

impl Suspension {
    /// Where a run in `state` resumes. A wait resumes its stored `prev` (never a waiting state),
    /// else the track's first working state; a check resumes where its approval leads.
    pub fn resume_of(state: IssueState, prev: Option<IssueState>, review: bool) -> IssueState {
        use IssueState::*;
        match state {
            NeedsInfo => Triage,
            PlanReview => Chunks,
            LocalReview => PrDraft,
            _ => prev.unwrap_or(if review { ReviewContext } else { Triage }),
        }
    }

    /// The reason a check or wait shows when nothing more specific was said.
    pub fn default_reason(state: IssueState) -> &'static str {
        use IssueState::*;
        match state {
            NeedsInfo => "questions for the requester",
            PlanReview => "plan review",
            LocalReview => "code review before the PR",
            WaitingQuota => "waiting for quota",
            WaitingHost => "waiting for the run's machine",
            _ => "needs you",
        }
    }

    /// The run's suspension: the stored one, or for a row written before it existed, derived
    /// from `prev_state`, the note, the card and the host wait's reason in `ctx`.
    pub fn of(state: IssueState, prev: Option<IssueState>, ctx: &serde_json::Value) -> Option<Suspension> {
        let kind = state.suspension_kind()?;
        if let Some(s) = ctx.get("suspension").and_then(|s| serde_json::from_value::<Suspension>(s.clone()).ok()) {
            if s.kind == kind { return Some(s); }
        }
        let text = |p: &str| ctx.pointer(p).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
        let reason = match kind {
            SuspensionKind::Host => text("/host_wait/why"),
            SuspensionKind::Check => None,
            SuspensionKind::Quota | SuspensionKind::Escalation => text("/note"),
        }.unwrap_or_else(|| Self::default_reason(state).into());
        // An old host wait kept its resume state in `host_wait`.
        let prev = ctx.pointer("/host_wait/resume_state").and_then(|v| serde_json::from_value(v.clone()).ok())
            .filter(|_| kind == SuspensionKind::Host).or(prev);
        let review = ctx.get("review").is_some_and(|r| r.is_object());
        Some(Suspension { kind, reason, resume: Self::resume_of(state, prev, review), since: 0, card: text("/inbox") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Rows written before the suspension record still load as suspended, with the resume they
    /// stored the old way.
    #[test]
    fn a_suspension_is_derived_for_old_rows() {
        use IssueState::*;
        let s = Suspension::of(WaitingQuota, Some(Chunks), &json!({"note": "waiting for quota"})).unwrap();
        assert_eq!((s.kind, s.resume, s.reason.as_str(), s.since), (SuspensionKind::Quota, Chunks, "waiting for quota", 0));
        let s = Suspension::of(Escalated, None, &json!({"note": "tests red", "inbox": "K-1-escalation-5", "review": {}})).unwrap();
        assert_eq!((s.resume, s.reason.as_str(), s.card.as_deref()), (ReviewContext, "tests red", Some("K-1-escalation-5")));
        let s = Suspension::of(WaitingHost, Some(Planning), &json!({"host_wait": {"resume_state": "CHUNKS", "why": "draining"}})).unwrap();
        assert_eq!((s.kind, s.resume, s.reason.as_str()), (SuspensionKind::Host, Chunks, "draining"));
        let s = Suspension::of(LocalReview, Some(CodeReview), &json!({})).unwrap();
        assert_eq!((s.kind, s.resume), (SuspensionKind::Check, PrDraft));
        assert_eq!(Suspension::of(Chunks, Some(Planning), &json!({})), None);
        // A stored record wins; one left from another kind of wait doesn't.
        let stored = json!({"suspension": {"kind": "quota", "reason": "r", "resume": "PLANNING", "since": 7}});
        assert_eq!(Suspension::of(WaitingQuota, Some(Chunks), &stored).unwrap().resume, Planning);
        assert_eq!(Suspension::of(Escalated, Some(Chunks), &stored).unwrap().resume, Chunks);
    }
}
