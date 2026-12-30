# Writable peers: one ticket, MRs in several repos

Status: design, 2026-11-11; workers added 2026-11-12. Piece 3 of [peer repos](2026-11-11-peer-repos-design.md) (piece 2 is
built on the same branch, PR #37). Reviewed adversarially against the code once. Details are
expected to move after a real atlas + report-worker ticket runs through it.

## 1. Why

"Scheduled reports" changes atlas (enqueues jobs) and report-worker (consumes them). Piece 2 runs
both stacks in one box, but only the primary gets commits and an MR; the worker's half is done
by hand. Piece 3 lets one run change several repos and open one MR in each.

## 2. Decisions

| # | Decision | Rejected |
|---|---|---|
| D1 | Peers start read-only; **the plan decides** which become writable: a chunk names its repo, and a repo a chunk targets becomes writable once the user approves the plan. `--peer <repo>:rw` marks it at start (still shown at plan review). | Fixed per-peer flag up front; silently writable |
| D2 | MRs are **linked, otherwise independent**: each body lists its sibling MRs; the plan may give a **merge order** (text in the MRs and the tracker comment). | GitLab "blocked by" (Premium) |
| D3 | **A chunk targets one repo**; its jobs see that repo at `/work` with today's layout, guards and gates. | One multi-repo workspace; linked sub-runs |
| D4 | Writable repos share one branch name (`profile.branch(key)`). A run that continues an existing MR (`existing_pr`) can't have writable peers. | Mixed branch names |
| D5 | **The whole box runs on one machine, this one or a worker**: every repo of a run (primary, read-only and writable peers) lives on that machine; a run is never split. Covers piece 2's read-only peers too (§7). | Local-only; repos on different machines |
| D6 | **Publish is resumable per repo**: state is saved after each push and each MR; an MR is looked up by source branch before one is created. | All-or-nothing publish step |
| D7 | **A repo whose MR is merged is frozen**: no rebase, push, gate or chunk for it afterwards. | Re-plan everything |

## 3. Goals, non-goals

Goals:
- One run commits to, pushes and opens an MR in every writable repo, with links between them.
- Each chunk is built with today's guarantees (tests first, layout guards, gates) in its repo.
- Nothing becomes writable without the user seeing it at plan review.
- One local review, one CI wait, one tracker comment, one `pr_ready` inbox item per run.
- Single-repo runs and read-only peers behave as today; old run records load unchanged.

Non-goals: one run's repos on different machines; writable peers with light (single-agent) packages; with a primary that
continues an existing MR; chunks that edit two repos; runs without a primary; GitLab dependencies;
a `discard:` answer (dropping a writable repo's commits) — later if needed.

## 4. Run model

### 4.1 Per-repo state

```rust
#[serde(default)]
pub struct RepoState {
    pub worktree: Option<PathBuf>, pub source: Option<PathBuf>, pub branch: Option<String>,
    pub base_sha: Option<String>, pub baseline_ok: Option<bool>, pub chunk_base: Option<String>,
    pub synced_sha: Option<String>, pub pushed_sha: Option<String>, pub remote_tip: Option<String>,
    pub publishing: …,            // keeps today's skip_serializing_if
    pub pr: Option<Pr>, pub pr_body: Option<String>, pub pr_commented: bool, pub pr_seen: Vec<String>,
    pub ci_since: i64, pub ci_seen: bool, pub ci_fix: Option<(String, String)>,
    pub linked: bool,             // its MR body lists every sibling MR (§6.2)
    pub merged: bool,             // frozen (D7)
}
```

- `Ctx` keeps the primary's as `#[serde(flatten)] main: RepoState`. The serialized JSON stays
  equal **as a value** (key order changes; pinned by a `serde_json::Value` equality test on real
  records). Every reader of top-level ctx keys keeps working (`json_extract(ctx,'$.worktree')`,
  `crates/api/src/review.rs`, `IssueDetail.tsx`).
- A writable peer holds its state on the peer: `Peer.state: Option<RepoState>`; **writable ⇔
  `state.is_some()`**. No second list. `synced_sha`/`remote_tip` are used per repo on a worker
  (§7), as for the primary today.
- Helpers that mix run and repo state (`push_lease`, `rebased`, `adopt_interrupted_push`) take
  `(&RepoState, continues_existing_pr: bool)`. `untouched` and `has_work` consider writable peers.
- Per run as today: plan, brief, feedback, chunk position, inbox, note, host, peers, `peers_green`,
  `next_check`, `existing_pr` (primary only), `put_back` (a one-job note; cleared when the chunk's
  repo changes).

### 4.2 Read-only code must leave writable peers alone

Every piece-2 path that moves or deletes a peer worktree skips peers with `state`:
`refresh_peers` (no refresh, no dirty reset, no clearing `sha`), `ensure_peer_checkouts` (no
re-checkout), `stale_worktrees` removal. A `peers:` answer or a refiner re-pick that would drop a
writable peer is refused with a message. Agents' peer context points writable peers at their run
branch (`git -C /refs/<repo> show <branch>:<path>`), not at the frozen `sha`.

### 4.3 Who decides, and when a peer becomes writable

- The manager schema's chunk gains `repo` (optional, default the primary; valid: the primary and
  the run's peers). The manager prompt lists the repos with their role and says a chunk changes
  exactly one repo. An optional `merge_order: [repo, …]` with a one-line `merge_reason`.
- Plan review (every run with peers already pauses there) shows
  "MRs in: atlas, report-worker · running only: billing-api". Answering `readonly: <repo>` sends the
  plan back to the manager with that repo excluded. A plan targeting a repo not in the run is
  rejected back to the manager.
- **The switch happens on plan approval**, as its own resumable step before CHUNKS:
  1. take the box lock and stop the box's projects (as `refresh_peer` does);
  2. in the peer's worktree, create the run branch at the peer's current `sha`; `base_sha = sha`;
     the MR targets the peer's `ref` (its base branch unless `--peer repo@branch` named another).
     If the branch already exists in the peer's clone (an earlier run of the key): reuse it only
     if it equals `sha` or is an ancestor of it, else escalate naming the branch;
  3. set `state`, save ctx; run the peer's Setup gate and Tests baseline in the box.
- `--peer <repo>:rw` does the switch at the first plan approval too (it only pre-marks the repo).
- Refused: `:rw` or a writable chunk with a light package, or when the primary continues an
  existing MR (D4).

## 5. Chunks, agents and gates

### 5.1 Jobs

- A chunk's jobs get the chunk repo's worktree at `/work`; layout (`{src}`/`{tests}`), workspace
  rules, put-back and the box-shell guard use that repo's `layout` and worktree. Other repos stay
  read-only at `/refs/<repo>`.
- `dat-box` defaults to the chunk's repo: its compose project, and the path mapping `/work/<rel>`
  → `/peers/<repo>/<rel>` in the box (`agent_term.rs` mapping, boxshell). Box-shell marker and
  taint files are kept per worktree; `settle_worktree`, `stop_after_crash` and `forget` look at
  every writable worktree.
- Prompts get the run's repo list and which repo this chunk changes.

### 5.2 Gates

- Chunk gates (red check, green after implementing) run the chunk repo's `commands` in its
  checkout (`/work`, or `/peers/<repo>` in its compose project). `GateSpec` gains a target
  checkout (default the primary).
- Before code review and before the push: every writable repo's Green gate, each labelled with
  its repo; any red goes back to planning naming the repo. `gate` events carry `repo`.

### 5.3 Commits

Each chunk commits in its repo's worktree with today's rule (`commit_all`: everything not ignored),
the same as the primary today, whose services also write into `/work`. Locally, every repo commits
straight to its branch. On a worker, each repo's commits come back to the laptop as the primary's
do today (`fetch_back` with that repo into `refs/dat/run/<key>` of that repo's own clone; one git
dir per repo, so no ref clash), and the laptop pushes each repo.

### 5.4 Review inside the run

Self-review and verify get one diff per writable repo, labelled. Findings carry `repo`; finding
ids are prefixed with it; the `findings` row is written with the finding's repo; fix chunks target
the finding's repo.

## 6. Publish, MRs, CI, done

### 6.1 Before the push

- Every writable, not-merged repo is rebased onto its newest base (the MR target). A conflict or a
  red gate in any repo goes back to planning naming the repo; nothing is pushed until every repo is
  green. The conflict message points at the right worktree.
- LOCAL_REVIEW is one review for the run. The API (`crates/api/src/review.rs`) returns a list of
  per-repo diffs; the Code review tab shows a repo switcher (one entry and no switcher for a
  single-repo run). Approve covers every repo.

### 6.2 Push and MRs (resumable, D6)

For each writable, not-merged repo, primary first, each step saving ctx when it succeeds:
1. squash and push with that repo's lease (`publishing` per repo);
2. find an open MR for the branch (forge lookup by source branch); create one only if none
   exists; record `pr`.
Then, once every repo has `pr`: for each repo with `linked == false`, update its body with
**Related MRs** (every sibling's link), **Merge order** with its reason when the plan gave one, and
**Tested with** (read-only peers); set `linked`. `pr_writer` runs per repo with that repo's diff
and the run's context. `pr` events carry `repo`.

### 6.3 CI, ready, monitor, done

- CI_WAIT waits for every not-merged MR. Failures in several repos go back to planning in one
  round, naming each repo and MR; the inbox item and `note` list them. `ci_fix` per repo.
- PR_READY marks every MR ready. One tracker comment lists every MR (repo, link) and the merge
  order; one `pr_ready` inbox item with every link (the event carries a list; the app renders it).
- PR_MONITOR polls every not-merged MR. A merged MR sets `merged` (D7). Actionable comments on any
  open MR go back to planning naming the repo; the manager may not target a merged repo; later
  rebase, push and gates skip merged repos.
- DONE when every MR is merged or closed. Cleanup and forget remove every worktree and the local
  run branches dat created.

## 7. The whole box on a worker (D5)

A run with peers is placed like any run: `--on <worker>`, the profile default, or `dat move`. The
worker must be able to run every repo of the run (`check_remote_repo` and the worker's stale-image
check run per peer). This replaces piece 2's "peers run here only" refusals (start, placement,
`dat move`, the refiner's question, the worker's own checks).

What the laptop ships, per peer:
- **Code**: the peer's commit through the existing per-repo `sync_code`, into the worker's bare
  clone of that repo (`data/repos/remote/<repo>.git`), with the peer's `history_depth`.
- **Worktree**: a new operation creates or moves the peer's detached checkout at
  `data/worktrees/peers/<repo>/<key>` on the worker, idempotent and crash-safe like
  `prepare_worktree`; it takes the run's peer list and removes stale peer worktrees of the key.
  The worker's worktree rule (`own_worktree`) accepts that path when its leaf is the op's key.
- **`files:`**: a manifest per checkout; a peer's files are staged in their own dir
  (`data/worker/files-peers/<key>/<repo>`; the primary's staging replaces its whole dir) and mounted
  from copies like the primary's. The stale/orphan staging cleanup covers the peer dirs.
- **Host images**: a peer's host-built preload images use that peer's bare clone and commit.
- **Config**: the full repo config already travels with each peer (`PeerTarget.repo`); the worker
  validates each peer as it validates the primary (no `setup_host`, stack, images, files, worktree
  ownership). The laptop builds the peer's worktree path from the worker's primary worktree, not
  from its own root.

Refresh and health:
- A new worker operation `refresh_peer` (laptop side: sync the peer's commit, ship its files, then
  the op) runs the same in-box steps as locally: stop, sweep, check out from the worker's bare
  clone, build, up.
- The "is the peer clean" check becomes a git operation on the worker.
- The health check runs in the box already.

Agents read peer code at an exact commit through `/refs/<repo>`, a shallow copy on the worker: the
run's peer commits (and writable peers' branch heads) are added to what that sync fetches.

Writable peers on a worker: each repo's commits come back per repo (§5.3); `synced_sha`,
`remote_tip` and the push lease work per repo as for the primary today; publish (§6.2) pushes each
repo from the laptop.

Protocol: the worker protocol goes from 4 to 6 (5 is reserved for spec B). An old worker ignores unknown fields and would
check a peer out over the primary's worktree or overwrite its staged files, so it must not accept a
peered job; until a worker updates, `dat doctor` and placement show it as incompatible (as for
other version changes).

## 8. Edge cases

- A writable peer's MR target branch is gone at rebase: escalate, naming the repo.
- One MR closed unmerged while others are open: keep monitoring the rest; the DONE event records
  which were closed.
- The user wants a terminal in a writable peer's worktree (e.g. to resolve a conflict):
  `agent_term` allows writable peer worktrees (it refuses read-only ones today).

## 9. Implementation order (each step behaviour-neutral until the switch exists)

1. `RepoState` + flatten + `Peer.state`; Value-equality test on serialized records; all flow tests
   pass unchanged.
2. Piece-2 peer paths skip writable peers; dropping a writable peer refused.
3. Chunk `repo` in the schema and prompt, validated; a chunk targeting a peer is still rejected.
4. `GateSpec` target checkout; job `/work` = chunk repo; `dat-box` mapping and markers.
5. The switch on plan approval (§4.3), plan-review card, `readonly:`, `:rw`.
6. Per-repo self-review, findings, local review API and the tab's repo switcher.
7. Resumable publish (§6.2).
8. CI, ready, monitor across MRs, merged repos frozen, DONE.
9. Read-only peers on workers (§7): protocol 5, peer worktree op, per-peer code sync, files and
   images, `refresh_peer` op, `/refs` peer commits, refusals lifted. Independent of 2-8; may land
   right after step 1.
10. Writable peers on workers: per-repo fetch back and push from the laptop.

## 10. Testing

- Unit: Value-equal serialization; old records load; chunk `repo` validation; gate target checkout;
  MR body with Related MRs and merge order; tracker comment; plan-review card; branch reuse rule.
- Flow (fake executor, two repos): one chunk per repo; red gate in each repo; peer conflict at
  rebase; publish interrupted after the first MR, resumed without a duplicate MR; CI red in one MR;
  one MR merged then a comment on the other (the merged repo stays frozen); DONE only when every MR
  is closed; piece-2 refresh/re-pick paths leave a writable peer alone.
- Worker (in-process worker harness): a peered run on a worker syncs each peer, creates its
  worktree, refreshes it, runs a gate with the peer up; a writable peer's commits come back and are
  pushed; an old-protocol worker is refused; `worker-loopback-e2e.sh` gains a peered run.
- Sandbox e2e (Haiku): calcstack2 primary + calcpeer writable; two MRs linking each other; merge
  order in the tracker comment.
- Real run (after deploy): a small atlas + report-worker scheduled-reports ticket, locally and on
  `tower`; expect follow-ups.
