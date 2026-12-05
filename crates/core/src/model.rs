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
