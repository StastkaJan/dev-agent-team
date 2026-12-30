use super::*;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Ctx {
    pub package: Option<crate::packages::Selection>,
    /// The run's route (ADR 0022), set by triage, `dat start --route` or a promotion. `None`:
    /// a run from before routes, or one whose package was chosen without a route: it keeps its
    /// package's path (`Ctx::route`) and is never promoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<Route>,
    /// Free-text guidance from whoever started the run; passed to every agent.
    pub instructions: Option<String>,
    pub lead_output: Option<Value>,
    pub issue: Option<Issue>,
    pub repo: Option<String>,
    pub acceptance: Vec<String>,
    pub fields: BTreeMap<String, String>,
    pub answers: Vec<String>,
    pub brief: Option<Value>,
    pub plan: Option<Value>,
    /// Chunks of earlier plans already built and committed in the worktree. A replan gets them
    /// so the manager plans only the remaining work (it restarts at `chunk_idx` 0).
    pub done_chunks: Vec<Value>,
    pub feedback: Vec<String>,
    pub chunk_idx: usize,
    pub chunk_step: String,
    /// The chunk's test changes as `test_reviewer` approved them (a digest of their diff): changed
    /// by the chunk's end, they are reviewed again (ADR 0021 invariant 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests_approved: Option<String>,
    /// The chunk lead's state for the current chunk (ADR 0021); reset when a chunk ends or a plan starts.
    #[serde(default, skip_serializing_if = "ChunkLead::is_empty")]
    pub chunk_lead: ChunkLead,
    /// Rounds the current chunk step's loops have used, by loop (`write_tests`, `implement`,
    /// `gates`, `review:<role>`): a restart goes on counting instead of starting over (ADR 0021
    /// invariant 7). Cleared when the step changes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub chunk_rounds: BTreeMap<String, usize>,
    /// The head the last all-green Green gate of a chunk ran on: a chunk ends only on a head both
    /// green and approved by `chunk_reviewer` (ADR 0021 invariant 1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub green_head: Option<String>,
    /// The repo the current chunk changes (P2): set by `chunk()`, cleared when CHUNKS ends and
    /// on entering PLANNING. `None`: the primary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_repo: Option<String>,
    /// Open PR the issue continues (from triage): id, url, branch, title, description, comments.
    /// Work starts from and pushes to its branch; its description is kept.
    pub existing_pr: Option<Value>,
    pub planning_rounds: u32,
    pub next_check: i64,
    pub inbox: Option<String>,
    pub sticky: Option<String>,
    /// The role whose job last waited for quota or a login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_role: Option<String>,
    pub note: Option<String>,
    /// Set for the review track (someone else's PR), §3.5.
    pub review: Option<crate::review::Review>,
    /// The AI review of the team's own branch, before I look at it.
    pub self_review: Option<crate::review::SelfReview>,
    /// The worker that owns this run; `None` is this machine (spec §3.2). Written only by
    /// `host::set_host`, from `host`.
    pub worker: Option<String>,
    /// The run's machine (spec §3.2); `None` until decided. Set only through `host::set_host`.
    pub host: Option<crate::host::Host>,
    /// What the starter asked for: an explicit machine, or the repo/profile default.
    pub host_choice: crate::host::HostChoice,
    /// Set while the run is in `WAITING_HOST` (spec §3.5).
    pub host_wait: Option<crate::host::HostWait>,
    /// Why a suspended run waits and where it resumes (ADR 0004); `write_state` keeps it in step
    /// with the state, `App::load` derives it for older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspension: Option<Suspension>,
    /// The machine a worktree is being made on: set before `prepare_worktree` is sent, cleared
    /// once its result is certain. Until then the run counts as having work there (spec §3.6).
    pub worktree_intent: Option<crate::host::Host>,
    /// The agent job running on the worker, so a restarted `dat serve` follows it again.
    pub remote_op: Option<RemoteOp>,
    /// The op a stop cancelled and its worker: kept after `remote_op` is cleared, so the app
    /// can show a cancel still waiting for that worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_op: Option<StoppedOp>,
    /// Per role, how many of its changes to its read-only paths its last job's put-back undid
    /// (glob layouts spec §5.2): its next job is told, so it learns rather than repeats.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub put_back: BTreeMap<String, usize>,
    /// Per role, the names of those files (redacted), when known (APP-102).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub put_back_paths: BTreeMap<String, Vec<String>>,
    /// The primary repo's per-repo state; a writable peer's is `Peer.state`.
    #[serde(flatten)]
    pub main: RepoState,
    /// When the step started failing for a lost connection (`OFFLINE_RETRY_SECS`).
    pub offline_since: Option<i64>,
    /// When the issue track's `UAT` started waiting for a testing URL (ADR 0030).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uat_since: Option<i64>,
    /// The local browser check's last result (`hash` of the build output it saw, `findings`,
    /// `not_run`): it runs again only when the build output changed (ADR 0030).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uat_local: Option<Value>,
    /// The branch's hunks with their risk tier when it entered `LOCAL_REVIEW` (ADR 0018): every
    /// `must-read` one must be opened before an approval counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<crate::tiers::Hunk>,
    /// Why tiers or structure signals are missing for part of the change, shown in the pack.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers_missing: Vec<String>,
    /// Fingerprints of the hunk parts a submitted review covered (ADR 0039 §4): later passes
    /// omit them while they stay unchanged.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub reviewed: std::collections::BTreeSet<String>,
    /// `tiers::VERSION` the stored tiers were computed with; older ones are recomputed.
    #[serde(default, skip_serializing_if = "crate::tiers::is_unset")]
    pub tiers_version: u32,
    /// Each primary-repo chunk's commits, recorded as it starts and ends: what the trace reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunk_spans: Vec<crate::trace::ChunkSpan>,
    /// ADR 0018's trace, built with the tiers; `None` when it couldn't be (said in `tiers_missing`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<crate::trace::Trace>,
    /// When `LOCAL_REVIEW` started waiting for me: ADR 0018's review-time measure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_review_since: Option<i64>,
    /// Other repos' stacks this run brings up in its box (peer repos spec §4).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<crate::peers::Peer>,
    /// Set by `--peer`/`--no-peers` or a `peers:` answer: the refiner no longer chooses them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peers_fixed: bool,
    /// Peer shas at the last all-green Green gate (spec §8, §9).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub peers_green: BTreeMap<String, String>,
    /// The peer set changed (`set_peers`): checkouts of dropped peers may still be on disk. A
    /// worker keeps them until `ensure_peer_checkouts` tells it which to keep.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub peers_stale: bool,
    /// Events (kind, data) about what this ctx records, written by the step's `save` in its
    /// transaction: a step retried before the save never logs them twice.
    #[serde(skip)]
    pub(crate) save_events: Vec<(&'static str, Value)>,
    /// Review submissions this step took, closed by the step's `save` in its transaction: a
    /// crash before the save leaves them to be taken again (E4c).
    #[serde(skip)]
    pub(crate) close_on_save: Vec<String>,
    /// Outbound writes this step decided, enqueued by the step's `save` in its transaction and
    /// carried out by the effect runner (ADR 0013).
    #[serde(skip)]
    pub(crate) effects: Vec<crate::effects::Queued>,
}

/// Everything a run keeps per repo it can push to: the primary's flattened into `Ctx` (so old
/// records load unchanged), a writable peer's in `Peer.state`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoState {
    pub worktree: Option<PathBuf>,
    /// This machine's checkout of the repository (a managed bare clone or the configured
    /// one), where its pinned refs live: `refs/dat/<key>/<gen>/*` (reviews), `refs/dat/run/<key>`.
    pub source: Option<PathBuf>,
    pub branch: Option<String>,
    pub base_sha: Option<String>,
    pub baseline_ok: Option<bool>,
    pub chunk_base: Option<String>,
    /// The last checkpoint fetched back from the worker into `refs/dat/run/<key>`.
    pub synced_sha: Option<String>,
    /// Head of what the last push put on the PR branch; later pushes add commits on top of it.
    pub pushed_sha: Option<String>,
    /// What the run expects its PR branch to hold on the remote, the push's lease: a continued
    /// PR's tip it started from or rebased onto, then its own last push. `None`: the branch must
    /// not exist yet. Never the tracking ref, which a background fetch moves (`push_lease`).
    pub remote_tip: Option<String>,
    /// The commit a push is sending, saved before it goes: a crash that loses the save after it
    /// still lets the retry recognise its own push (`adopt_interrupted_push`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publishing: Option<String>,
    pub pr: Option<Pr>,
    pub pr_body: Option<String>,
    /// Runs with writable peers: the title `pr_writer` gave this repo's MR, kept for a publish
    /// that resumes after it (the squash's message, the new MR's title).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_title: Option<String>,
    /// Tracker already has the "PR ready" comment (a retry must not post it twice).
    pub pr_commented: bool,
    /// PR comment ids already handled (or present when the PR became ready); new ones re-plan.
    pub pr_seen: Vec<String>,
    pub ci_since: i64,
    /// Once a status was reported for the published commit, missing statuses cannot waive CI.
    pub ci_seen: bool,
    /// Runs with writable peers: no CI reported in time, waived (logged once) until the next push.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ci_waived: bool,
    /// Commit and CI execution already sent for repair; the same failure waits for new evidence.
    pub ci_fix: Option<(String, String)>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub linked: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub merged: bool,
    /// MR closed unmerged; frozen like `merged` (spec §8).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub closed: bool,
}

impl Ctx {
    pub(crate) fn track(&self) -> Track {
        if self.review.is_some() { Track::Review } else { Track::Issue }
    }

    /// The route the run takes: its own, else its package's path before routes (the team
    /// engine, reserved for `team`, is `full`; a single-agent package's lead is `quick`).
    pub(crate) fn route(&self) -> Route {
        self.route.unwrap_or(match &self.package {
            Some(p) if p.id != "team" => Route::Quick,
            _ => Route::Full,
        })
    }

    /// Primary first (its name is `ctx.repo`), then each writable peer in `peers` order.
    pub fn repos(&self) -> Vec<(&str, &RepoState)> {
        let mut v = vec![(self.repo.as_deref().unwrap_or(""), &self.main)];
        v.extend(self.peers.iter().filter_map(|p| p.state.as_ref().map(|s| (p.repo.as_str(), s))));
        v
    }

    pub fn repo_state(&self, name: &str) -> Option<&RepoState> {
        self.repos().into_iter().find(|(n, _)| *n == name).map(|(_, s)| s)
    }

    pub fn repo_state_mut(&mut self, name: &str) -> Option<&mut RepoState> {
        if self.repo.as_deref().unwrap_or("") == name { return Some(&mut self.main); }
        self.peers.iter_mut().find(|p| p.repo == name).and_then(|p| p.state.as_mut())
    }

    pub fn has_writable_peers(&self) -> bool {
        self.peers.iter().any(|p| p.state.is_some())
    }

    /// `repos()` without frozen ones (`merged || closed`). Every "each writable repo" loop uses it.
    pub fn active_repos(&self) -> Vec<(&str, &RepoState)> {
        self.repos().into_iter().filter(|(_, s)| !(s.merged || s.closed)).collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoppedOp {
    pub op: String,
    pub worker: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteOp {
    pub op: String,
    pub job: String,
    pub role: String,
    pub credential: String,
    /// Set once a restarted `dat serve` followed the op to its end; the next call of `role`
    /// uses it instead of running the job again.
    pub outcome: Option<crate::runner::Outcome>,
    /// `input_digest` of the call's input: a settled outcome stands in only for the same call
    /// (a reviewer's later round has other input). `None` in ops saved before it existed.
    pub input: Option<String>,
    /// The `readonly_base` taken when the op started: a resumed op puts back to it.
    pub readonly_base: Option<String>,
    /// The worker the op runs on. A job before the run is placed (the refiner, on the profile
    /// default) is followed there, whatever the default is now. `None` in ops saved before it.
    pub worker: Option<String>,
    /// The worker grant (`mcp::WorkerGrant`) of a live-MCP job: restored before the op is
    /// followed after a restart, revoked with the op (run host spec §6.2). Never the key.
    pub mcp_grant: Option<String>,
}
