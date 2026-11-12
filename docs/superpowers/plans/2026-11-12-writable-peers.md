# Writable peers (piece 3): one ticket, MRs in several repos — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** One run can commit to, push and open an MR in several repos (the primary and the peers its plan targets), with linked MRs, one review, one CI wait and one tracker comment, and the whole box (primary plus all peers) can run on a worker.

**Architecture:** The primary's per-repo fields move out of `Ctx` into `RepoState` (`#[serde(flatten)] main`), and a writable peer carries its own `RepoState` on `Peer.state` (writable ⇔ `state.is_some()`). Code that today reads `ctx.worktree`/`ctx.pr`/… is changed to take a `RepoState` (or a repo name) and to loop over `Ctx::repos()` (primary first, then writable peers) where the spec says "every repo". The box layer already handles several checkouts (piece 2); gates and jobs gain a target repo. Worker support adds one wire version and peer ops that mirror the primary's.

**Tech Stack:** Rust 2021 (crate `dat`, binary only; crate `api`), tokio, serde/serde_json; React/TS app (`app/src`); Node `images/agent-base/dat-box`; bash e2e scripts.

**Spec:** `docs/superpowers/specs/2026-11-11-writable-peers-design.md` (source of truth; read the sections your task names). Piece 2 spec/plan for background: `docs/superpowers/specs/2026-11-11-peer-repos-design.md`, `docs/superpowers/plans/2026-11-11-peer-repos.md`.

| Spec section | Task |
|---|---|
| §4.1 run model, §9.1 | 1 |
| §4.2 read-only paths leave writable alone, §9.2 | 2 |
| §7 read-only peers on workers, §9.9 | 3, 4, 5, 6 |
| §4.3 chunk `repo`, `merge_order`, §9.3 | 7 |
| §5.2 `GateSpec` target, gate events `repo` | 8 |
| §5.1 jobs, `dat-box`, markers, §5.3 commits, §8 terminal | 9 |
| §4.3 the switch, card, `readonly:`, `:rw`, §9.5 | 10 |
| §5.2 every repo's Green gate, §6.1 rebase per repo, §8 target gone | 11 |
| §5.4 per-repo self-review and findings | 12 |
| §6.1 local review API + repo switcher | 13 |
| §6.2 resumable publish, linked bodies | 14 |
| §6.3 CI, ready, tracker comment, inbox | 15 |
| §6.3 monitor, merged frozen, DONE, cleanup | 16 |
| §5.3/§7 writable peers on workers, §9.10 | 17 |
| §10 sandbox e2e, docs, PR text | 18 |

## Decisions not in the spec (or where the spec and the code disagree)

| # | Decision | Why |
|---|---|---|
| P1 | The wire version goes **4 → 6**, not 5: row 5 is reserved for spec B (`worker/proto.rs` `REGISTRY`, relay spec §10.4 table at `docs/superpowers/specs/2026-11-03-worker-relay-design.md:~1396`). Task 3 adds row `(6, Implemented) // peer repos: peer worktrees, refresh_peer, peer files`, sets `VERSION = 6`, and adds the row to the relay spec table. | The registry test forbids reusing a reserved row. |
| P2 | Which repo a job works in is a new per-run field `Ctx.chunk_repo: Option<String>` (`skip_serializing_if = "Option::is_none"`): set by `chunk()` at its first step from the chunk's `repo`, cleared when CHUNKS ends and on entering PLANNING. `None` = the primary. `put_back`/`put_back_paths` are cleared when it changes. | `agent_job` doesn't know the state; deriving from `plan.chunks[chunk_idx]` is wrong for the manager and after CHUNKS. |
| P3 | There are no "fix chunks" in the code: self-review blockers, CI failures and MR comments go to the manager as `feedback` text. So "fix chunks target the finding's repo" (§5.4) = every feedback line names its repo (`[<repo>] file:line: …`) and the manager targets that repo. | Same effect without a new mechanism. |
| P4 | Today no Green gate runs before CODE_REVIEW. "Before code review: every writable repo's Green gate" (§5.2) is added **only for runs with writable peers**, at the end of CHUNKS. Single-repo runs keep going straight to CODE_REVIEW. Before the push, `rebase()`'s existing Green gate runs per writable repo. | Single-repo runs behave as today (§3). |
| P5 | The `findings` table is written today by `defer_nits` (chunk reviewers) and the review track, not by self-review. Task 12 sets their `repo` column to the chunk repo (`defer_nits`) and keeps self-review findings in `ctx.self_review` with a `repo` field. Finding ids get a `<repo>:` prefix only in runs with writable peers (`self-1` stays `self-1` otherwise). | Spec text "the findings row is written with the finding's repo" applies where rows are written; ids stay stable for single-repo runs and the app. |
| P6 | Forge lookup by source branch is a new `Vcs::open_pr_for(repo, name, branch) -> Result<Option<Pr>>`. It is called before `create_pr` **only in runs with writable peers** (every repo, primary included). Single-repo runs keep today's single `create_pr`. | Behaviour-neutral for single-repo runs and their mock-HTTP tests. |
| P7 | DONE: when a run with writable peers reaches DONE it writes event `done {merged: [repo], closed: [repo]}`. Single-repo runs write no new event. | Spec §8 "the DONE event records which were closed"; no DONE event exists today. |
| P8 | Cleanup deletes the **writable peers'** local run branches (in each peer's clone, after its worktree is removed), only from `finish_cleanups` for a DONE run. The primary's branch is left as today. | Spec §6.3 "the local run branches dat created"; dat creates peer branches at the switch; the primary's handling is out of scope. |
| P9 | `--peer <repo>:rw` is stored as `Peer.rw: bool` (`skip_serializing_if = "std::ops::Not::not"`), a pre-mark only; `state` is still set at the switch. | Spec §4.3: `:rw` only pre-marks. |
| P10 | Value-equality is pinned by hand-written fixture records (`crates/dat/tests/fixtures/ctx/*.json`: a local single-repo run with every moved field set, a worker run, a piece-2 peered run, a review-track run) plus a one-off, uncommitted check over a **copy** of the owner's live DB (Task 1 step 6). | No real records are committed (they hold ticket text). |
| P11 | The `dat-box` path mapping (§5.1) is: `dat-box` sends its `cwd` (`process.cwd()`); the gateway maps `/work` or `/work/<rel>` to `<checkout mount>/<rel>` for `docker exec -w`, and refuses a cwd outside `/work`. With no `cwd` (old image), `-w` is the checkout mount as today. | `dat-box` has no cwd today; peers' compose files sit at `/peers/<repo>`. |
| P12 | In a run with writable peers, the light (single-agent) package and `existing_pr` are refused **when the plan is checked** (`check_plan_repos`, back to the manager / shown on the plan card) and at start for `:rw`; `make_writable` keeps the same check only as a guard. | Spec §4.3 "Refused"; `readonly:` is only answerable at PLAN_REVIEW. |
| P13 | Until every writable-peer step exists, a plan chunk targeting a peer is rejected unless `App.writable_peers` (a `bool`, default `false`) is set; tests from Task 9 on set it. Task 16 deletes the field (always on). A run on a worker refuses the switch until Task 17. | Intermediate commits must never push only half of a multi-repo run (review #10). |
| P14 | A writable repo with no commits of its own at publish (head == `base_sha`) gets no push and no MR, and is left out of Related MRs; the primary included. A `:rw` peer the plan never targets is still switched (spec §4.3) and then skipped this way. | GitHub refuses an MR with no commits; the spec's `:rw` rule stays. |
| P15 | The wire row 6 is added **Reserved** in Task 3 and becomes Implemented with `VERSION = 6` in Task 17, the last task that changes the wire (Tasks 4, 5, 8, 9, 17 add fields). Spec B moves to 7 (noted in the relay spec table). | A worker built from an intermediate commit must not claim 6 and drop later fields. |
| P16 | `readonly: <repo>` at PLAN_REVIEW sets `Peer.readonly: bool` (skip if false); refused for a peer that already has `state` (would drop commits — spec non-goal `discard:`). | `rw = false` is the default and can't mean "by request". |

## Global Constraints

- **Wire:** `VERSION` stays 4 until Task 17 (P15). Every new field on a wire struct is `#[serde(default, skip_serializing_if = …)]`.
- **Spec values, verbatim:** peer worktree `data/worktrees/peers/<repo>/<key>`; worker peer staging `data/worker/files-peers/<key>/<repo>`; worker bare clone `data/repos/remote/<repo>.git`; plan card line `MRs in: <repo>, <repo> · running only: <repo>, …`; answer `readonly: <repo>`; start flag `--peer <repo>:rw` (also `<repo>@<branch>:rw`); MR body sections `Related MRs`, `Merge order`, `Tested with`; writable peers' agent read path `git -C /refs/<repo> show <branch>:<path>`; all writable repos share branch `profile.branch(key)`.
- **Single-repo runs and read-only peers behave as today; old run records load unchanged.** Any test you change must keep asserting today's literal for the single-repo case. New fields are `skip_serializing_if` their empty value.
- **Cargo:** default `target/`, never `CARGO_TARGET_DIR` under `/tmp` (11 GB per-user quota). `cargo build -p dat` before `cargo test -p dat --bin dat` (flow tests need the binary). If `~/.cargo` isn't writable, prefix `CARGO_HOME=/tmp/ch`.
- **Known flaky under parallel load** (rerun alone before suspecting your change): `review::tests::manual_review_posts_once_and_rejects_invalid_or_stale_comments`, `worker::connector::tests::a_slow_supersede_answers_an_incompatible_laptop_in_time`, `worker::paired::tests::a_job_survives_a_relay_restart_without_duplicate_lines`, `stack::tests::docker_host_addresses_come_from_the_daemon`.
- **Clippy:** before your task `cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > <scratch>/clippy-base.txt`; after, same into `clippy-now.txt`; `diff` shows no added lines. Same for `-p api` when you touch it. App changes: `cd app && npx tsc --noEmit`.
- **Real-box tests** only with `DAT_BOX_TESTS=1` and only where a task says so. Tests running agent setup scripts use a temp `HOME`.
- **Never** stop, restart or signal the owner's `dat serve` (main checkout `/home/mrceperka/Projects/shelly/dev-agent-team`); never `pkill -x dat`, never `pkill -f`; don't edit the main checkout; don't `docker rm` `dat-proxy` or other roots' boxes.
- **Commits:** one or more per task on `feat/peer-repos`; do not push (the controller pushes). Write the message with the Write tool to a scratch file, then `git commit -F <file>` as its own Bash call. Conventional subject (`feat(flow): …`, `refactor(flow): …`, `feat(worker): …`). Message ends with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Unused items** needed by a later task may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- Helpers named in an Interfaces block are the contract: use these names and signatures; anything else is yours to choose.

## Review Focus

1. **A crash between two repos' publish steps** (one MR made, the next not; or a push done but not saved): a retry must not open a duplicate MR or lose the lease. Tested in Task 14 (`publish_resumes_after_the_first_mr_without_a_duplicate`, `a_crash_after_a_peer_push_adopts_it`).
2. **A writable peer silently reset by piece-2 code** (refresh, a re-pick, `peers:` answer, stale cleanup, `forget` on a re-triage): its commits must never be lost. Tested in Task 2, Task 10 (`readonly_is_refused_for_a_peer_with_commits`) and Task 16 (`forget_keeps_writable_peer_branches_until_done`).
3. **Old records and the app** (records written before this change; `IssueDetail.tsx`, `crates/api/src/review.rs`, SQL `json_extract(ctx,'$.worktree')`): keys must stay top-level. Tested in Task 1 (fixtures) and Task 13 (API keeps the single-repo fields).
4. **A merged repo touched again** (a later comment, rebase, gate, push or plan chunk for it): frozen. Tested in Task 16 (`a_merged_repo_stays_frozen_when_another_mr_gets_a_comment`) and Task 7 (plan targeting a merged repo rejected).
5. **An old worker getting a peered job**: must be refused before any peer op is sent. Tested in Task 17 (`an_old_worker_is_refused_a_peered_run`).

---

### Task 1: `RepoState`, flatten, `Peer.state` (behaviour-neutral)

Spec §4.1, §9.1. Moves the per-repo fields; nothing behaves differently.

**Files:**
- Modify: `crates/dat/src/flow.rs` (`Ctx` :113-211, `push_lease` :3505, `rebased` :3487, `adopt_interrupted_push` :3497, `untouched` :1883, `has_work` :482, every `ctx.<moved field>`; tests module), `crates/dat/src/review.rs`, `crates/dat/src/review_snapshot.rs` (test literals :97, :103), `crates/dat/src/peers.rs` (`Peer` :8; literals in tests), `crates/dat/src/db.rs` only if it touches moved fields.
- Create: `crates/dat/tests/fixtures/ctx/local.json`, `worker.json`, `peered.json`, `review.json`.

**Interfaces (produces; used by every later task):**
```rust
// crates/dat/src/flow.rs
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]   // `Pr` (vcs.rs:11) gains `PartialEq, Eq` too: `Peer` derives `Eq`
#[serde(default)]
pub struct RepoState {
    pub worktree: Option<PathBuf>, pub source: Option<PathBuf>, pub branch: Option<String>,
    pub base_sha: Option<String>, pub baseline_ok: Option<bool>, pub chunk_base: Option<String>,
    pub synced_sha: Option<String>, pub pushed_sha: Option<String>, pub remote_tip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")] pub publishing: Option<String>,
    pub pr: Option<Pr>, pub pr_body: Option<String>, pub pr_commented: bool, pub pr_seen: Vec<String>,
    pub ci_since: i64, pub ci_seen: bool, pub ci_fix: Option<(String, String)>,
    #[serde(skip_serializing_if = "std::ops::Not::not")] pub linked: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")] pub merged: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")] pub closed: bool,   // MR closed unmerged; frozen like `merged` (§8)
}
// Ctx: the moved fields are replaced by `#[serde(flatten)] pub main: RepoState`.
impl Ctx {
    /// Primary first (its name is `ctx.repo`), then each writable peer in `peers` order.
    pub fn repos(&self) -> Vec<(&str, &RepoState)>;
    pub fn repo_state(&self, name: &str) -> Option<&RepoState>;
    pub fn repo_state_mut(&mut self, name: &str) -> Option<&mut RepoState>;
    pub fn has_writable_peers(&self) -> bool;
    /// `repos()` without frozen ones (`merged || closed`, D7). Every "each writable repo" loop uses it.
    pub fn active_repos(&self) -> Vec<(&str, &RepoState)>;
}
fn push_lease(r: &RepoState, continues_existing_pr: bool) -> Option<String>;
fn rebased(r: &mut RepoState, onto: &str, continues_existing_pr: bool);
fn adopt_interrupted_push(r: &mut RepoState, remote_now: Option<&str>);
// crates/dat/src/peers.rs
pub struct Peer { pub repo: String, pub r#ref: String, pub sha: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub rw: bool,          // P9, set by Task 10
    #[serde(default, skip_serializing_if = "std::ops::Not::not")] pub readonly: bool,    // P16, set by Task 10
    #[serde(default, skip_serializing_if = "Option::is_none")] pub state: Option<crate::flow::RepoState> }
// Peer derives Default; tests use `..Default::default()` for the new fields.
```
`RepoState` field order: keep the order above. `Ctx::repos()` returns owned-name-free borrows; when the primary has no `ctx.repo` yet, use `""`.

- [ ] **Step 1: Write fixtures and the failing test.** Write the four fixtures as today's serialized `Ctx` (generate each by building a `Ctx` on the current code with every moved field set to a non-default value, `serde_json::to_value`, and pasting it; for `worker.json` set `worker`, `host`, `synced_sha`, `remote_tip`, `publishing`; `peered.json` has two `peers`). Add to flow.rs tests:
```rust
#[test]
fn old_records_round_trip_value_equal() {
    for f in ["local", "worker", "peered", "review"] {
        let text = std::fs::read_to_string(format!("{}/tests/fixtures/ctx/{f}.json", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let old: Value = serde_json::from_str(&text).unwrap();
        let ctx: Ctx = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(&ctx).unwrap(), old, "{f}");
    }
}
#[test]
fn a_writable_peer_holds_its_own_state() {
    let mut ctx = Ctx { repo: Some("aym".into()), ..Default::default() };
    ctx.main.branch = Some("feat/A-1".into());
    ctx.peers = vec![Peer { repo: "pr".into(), ..Default::default() },
                     Peer { repo: "web".into(), state: Some(RepoState { branch: Some("feat/A-1".into()), ..Default::default() }), ..Default::default() }];
    assert_eq!(ctx.repos().iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["aym", "web"]);
    assert!(ctx.has_writable_peers());
    let v = serde_json::to_value(&ctx).unwrap();
    assert_eq!(v["branch"], "feat/A-1");
    assert!(v["peers"][0].get("state").is_none() && v["peers"][0].get("rw").is_none());
    assert_eq!(v["peers"][1]["state"]["branch"], "feat/A-1");
}
```
Also add `ctx_and_repo_state_keys_do_not_overlap`: build a `Ctx` with every `Option`/collection field set non-empty, serialize it, and assert the key count equals (number of Ctx's own serialized fields, listed in the test) + (number of `RepoState` keys) — a later Ctx field named like a `RepoState` field would shadow it and break the count. Also add, in `peers.rs` tests, an assertion that a piece-2 `Peer` JSON `{"repo","ref","sha"}` loads with `rw == false`, `state == None` and re-serializes equal.
- [ ] **Step 2:** Run `cargo build -p dat && cargo test -p dat --bin dat old_records_round_trip_value_equal a_writable_peer_holds` — expect compile failure (`main`, `RepoState` missing).
- [ ] **Step 3: Move the fields.** Replace every `ctx.<field>` / `next.<field>` / `saved.<field>` etc. for the 17 moved fields with `.main.<field>`; in `Ctx { .. }` literals use `main: RepoState { .. }`. Change the three lease helpers to the signatures above (callers pass `&ctx.main, ctx.existing_pr.is_some()`); `untouched` and `has_work` also return "touched"/"has work" when any writable peer has a `worktree` (no writable peers exist yet, so tests are unchanged).
- [ ] **Step 4:** Run the two tests plus `cargo test -p dat --bin dat` (whole suite) — all pass with no test assertion changed except construction syntax.
- [ ] **Step 5: Check readers of top-level keys** still match: `grep -n "json_extract(ctx\|json_remove(ctx" crates/dat/src`, `crates/api/src/review.rs:38-104`, `app/src/IssueDetail.tsx:95-107` — no change needed; `cargo test -p api` passes.
- [ ] **Step 6: One-off live check (not committed).** Do the first half **before Step 3** (on today's code): `cp /home/mrceperka/Projects/shelly/dev-agent-team/data/dat.db <scratch>/live.db` (copy only; find the file with `ls .../data/*.db` if named differently). Add a temporary `#[ignore]` test `live_records` that, for every `issues` row of `DAT_LIVE_DB`, writes `to_value(from_str::<Ctx>(ctx))` to `<scratch>/live-before/<key>.json` (normalised through today's type: container `#[serde(default)]` fills old missing keys, so raw text isn't comparable). After Step 3, change the test to compare the same normalisation through the new type with each saved file; run `DAT_LIVE_DB=… cargo test -p dat --bin dat -- --ignored live_records`; report the count and any mismatch; delete the test, the copy and the dumps before committing.
- [ ] **Step 7:** Clippy diff clean; commit `refactor(flow): per-repo RepoState, flattened into Ctx`.

### Task 2: Read-only peer code leaves writable peers alone

Spec §4.2, §9.2.

**Files:** `crates/dat/src/flow.rs` (`set_peers` :1650, `answer_peers` :1627, `refiner_peers` :1789, `ensure_peer_checkouts` :1699, `refresh_peers` :1743, `add_peer_context` :3541), `crates/dat/src/peers.rs` (`stale_worktrees` :180, `from_refiner` :120), `crates/dat/src/executor.rs` (`forget` :717 unchanged — see note).

**Interfaces:** Consumes `Peer.state`, `Ctx::has_writable_peers` (Task 1). Produces `peers::is_writable(p: &Peer) -> bool` (`p.state.is_some()`).

Behaviour:
- `refresh_peers` and `ensure_peer_checkouts` skip peers with `state` (no refresh, no dirty reset, no `sha` clearing, no re-checkout).
- `ensure_peer_checkouts`' stale removal passes every current peer (writable included) as `keep` (already true) — add a test that a writable peer's worktree survives it.
- `set_peers` refuses a `want` that drops or changes the `ref` of a writable peer: `bail!("{repo} has commits for this run (writable); it can't be dropped. Answer `readonly: {repo}` before the plan is approved, or stop the run")`. `refiner_peers` (re-pick at triage) reports the same as a `peers_dropped` refusal and keeps the writable peer.
- `set_peers` with a changed set also resets `state.baseline_ok = None` for every writable peer (their baseline reruns with the new box).
- `add_peer_context`: for a writable peer `read` is ``format!("git -C /refs/{repo} show {branch}:<path>")`` (its `state.branch`), not the `sha`.
- `forget` keeps removing every peer worktree of the key (forget is the end of the run's local state); Task 16 adds branch deletion.

- [ ] **Step 1: Tests** (flow.rs tests, using `peered_app()` :4479 / `peered_ctx()` :4495; make the peer writable by setting `state: Some(RepoState { worktree: Some(peers::worktree(root,"pr",key)), branch: Some("feat/P-1".into()), ..Default::default() })` after its checkout):
  - `refresh_skips_a_writable_peer` — move the peer's branch head and dirty its worktree; `refresh_peers` records no `refresh_peer` in `refreshes(rec)` and the dirty file stays.
  - `a_peers_answer_cannot_drop_a_writable_peer` — `waiting_for_me` with answer `peers: none` at PLAN_REVIEW fails with the message above; `ctx.peers` unchanged.
  - `a_refiner_repick_keeps_a_writable_peer` — `refiner_peers` with `[]` keeps it and logs `peers_dropped`.
  - `agents_read_a_writable_peer_at_its_branch` — `add_peer_context` gives `git -C /refs/pr show feat/P-1:<path>`.
  - `a_changed_peer_set_reruns_writable_baselines` — adding a read-only peer via `set_peers` clears the writable peer's `baseline_ok`.
- [ ] **Step 2:** Run them; they fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run them and the whole `peers`/flow peer tests (`cargo test -p dat --bin dat peer`) — pass.
- [ ] **Step 5:** Clippy; commit `feat(flow): piece-2 peer paths leave writable peers alone`.

### Task 3: Wire 6, peer worktrees on a worker

Spec §7 ("Worktree", "Config", "Protocol"), P1. First of four worker tasks; after it a peered gate can run on a worker given its peers' code is there (Task 4 ships the code).

**Files:** `crates/dat/src/worker/proto.rs` (:15, `REGISTRY` :387), `docs/superpowers/specs/2026-11-03-worker-relay-design.md` (table ~:1396), `crates/dat/src/worker/daemon.rs` (`run_op` :1630, `own_worktree` :1425, `check_gate` :1815, `forget` :1710), `crates/dat/src/executor.rs` (`Executor` trait :225, `PEERS_HERE_ONLY` :85, `LocalExecutor::target` :562), `crates/dat/src/worker/remote.rs` (:1783, :1841), `crates/dat/src/flow.rs` (`gate_spec` :2394), `crates/dat/src/peers.rs` (`worktree` :175).

**Interfaces (produces):**
```rust
// executor.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerWorktreeSpec { pub key: String, pub peers: Vec<PeerCheckout> }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerCheckout { pub repo: String, pub sha: String, #[serde(default, skip_serializing_if = "Option::is_none")] pub branch: Option<String> } // branch: Task 17
// trait Executor:
fn prepare_peer_worktrees<'a>(&'a self, spec: &'a PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>>;  // repo → worktree on that machine
```
- Local impl: for each peer, `git::prepare_detached(common_dir(<bare or source>), peers::worktree(root, repo, key), sha)`; removes `peers::stale_worktrees(root, key, &names)`; returns paths. Worker (`owned_only`) uses `bare_repo(repo)` (`data/repos/remote/<repo>.git`); the laptop uses the repo's source.
- Remote impl: op `"prepare_peer_worktrees"` via `simple`. Daemon: `check_key`, each `repo` passes `peers::name_ok`, each `sha` `commit_id`, `claim(key)`, then the local impl.
- `own_worktree` accepts `data/worktrees/peers/<repo>/<key>` (parent's parent is `data/worktrees/peers`, `name_ok(repo)`, leaf == key) — test both accept and refuse (`peers/../x`, a symlink, a wrong key).
- `GateSpec.peers[i].wt` is derived from the primary's worktree on the run's machine (spec §7 "from the worker's primary worktree, not from its own root"): add `peers::worktree_beside(primary_wt: &Path, repo: &str, key: &str) -> PathBuf` = `primary_wt.parent()/peers/<repo>/<key>` and use it in `gate_spec` for every run (locally identical to `peers::worktree(root, …)`; pin with a test). No new ctx field.
- `check_gate` validates each `PeerTarget` like the primary (no `setup_host`, `check_stack`, preload images) and its `wt` passes `own_worktree` with the gate's key. A peer whose stack has `files:` patterns is refused on a worker with `"peer {repo}: files: on a worker need protocol 6 file shipping"`; Task 4 replaces this with real shipping.
- Remove the `PEERS_HERE_ONLY` refusals in `LocalExecutor::target` (:562), `check_gate` (:1817), `remote.rs` :1783/:1841. Keep the constant and the trait default of `refresh_peer` (Task 5 implements it remotely).
- Wire (P15): `VERSION` stays 4; add registry row `(6, Row::Reserved) // peer repos (PR #37)`; relay spec table row `| 6 | reserved | peer repos (PR #37) | prepare_peer_worktrees, refresh_peer, peer files, GateSpec.target, SyncSpec.extra, dat-box cwd |` and change row 5's note to say spec B takes the next free row after 6. Fix spec §7 of the writable-peers spec: "from 4 to 6 (5 is reserved for spec B)".

- [ ] **Step 1: Tests:** `own_worktree_accepts_a_peer_worktree_of_its_key` (daemon.rs tests); `a_worker_prepares_peer_worktrees_and_moves_them` (remote.rs tests against a real daemon, pattern of remote.rs:2762: sync two repos, prepare with sha A, then sha B — same path, HEAD == B; a dropped peer's worktree is removed); `a_peered_gate_runs_on_a_worker` (daemon check_gate accepts peers whose worktrees exist; refuses one whose `wt` is outside `data/worktrees/peers`); `the_protocol_registry_is_unique_and_matches_version` passes.
- [ ] **Step 2:** Run — fail.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run those tests, `cargo test -p dat --bin dat worker::`, and every test asserting `PEERS_HERE_ONLY` (`grep -rn PEERS_HERE_ONLY\|"peers run only" crates/dat/src`): update the ones whose refusal is gone to assert the new behaviour; the flow-level refusals (start, placement, move, refiner) stay until Task 5.
- [ ] **Step 5:** Clippy; commit `feat(worker): protocol 6, peer worktrees on a worker`.

### Task 4: Peer code, files and images reach the worker

Spec §7 ("Code", "`files:`", "Host images"), plus per-peer `check_remote_repo` and stale-image check.

**Files:** `crates/dat/src/flow.rs` (`start_point` :2729, `check_remote_repo` :560, `images_ready` :2139, `gate_spec` :2394), `crates/dat/src/worker/stale.rs` (`needed` :101), `crates/dat/src/executor.rs` (`GateSpec.files` :99, `ShippedFile`), `crates/dat/src/worker/remote.rs` (`ship_files` :1514, `gate` :1839, `agent_job` :1787), `crates/dat/src/worker/files.rs` (`stage` :165, `staged_dir` :92, sweep/remove), `crates/dat/src/worker/daemon.rs` (`box_files` :2125, `drop_staged` :1454, `drop_stale_staged` :1460, `drop_orphaned_files` :1484, `check_gate`), `crates/dat/src/stack.rs` (`box_files` :1784, `ensure` :1920-1929, `preload` :2166-2205, `Shipped` :887).

**Interfaces:**
- Consumes: `prepare_peer_worktrees` (Task 3).
- Produces:
```rust
// stack.rs:920 — PeerTarget gains the files shipped for it:
pub struct PeerTarget { pub repo_name: String, pub repo: Repo, pub wt: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub files: Vec<ShippedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub sha: Option<String> }  // the peer's commit, for host-built images
// files.rs
pub fn staged_peer_dir(root: &Path, key: &str, repo: &str) -> PathBuf;   // data/worker/files-peers/<key>/<repo>
pub fn stage_peer(root: &Path, key: &str, repo: &str, files: &[ShippedFile], data: …) -> Result<()>; // same as `stage`, replaces only that repo's dir
// box_files op args gain `repo: Option<String>` (None = primary, today's behaviour)
// flow.rs
async fn sync_peers(&self, key: &str, ctx: &Ctx, exec: &dyn Executor) -> Result<()>; // each peer's `sha` via the existing per-repo `sync_code`, depth = that peer's `stack.history_depth` or DEFAULT_HISTORY_DEPTH
```
- `check_remote_repo` runs for every peer; `images_ready` uses `stale::needed` for the primary and every peer (union).
- Worker `stack::box_files`/`ensure`: a peer's files come from `staged_peer_dir` (verified like the primary's `verify_staged`), mounted from copies like the primary's (`mount_files`) at `/peers/<repo>/<rel>`. `check_gate`: a peer's stack `files` patterns present ⇔ its manifest was shipped (lift Task 3's temporary refusal).
- Cleanup: `drop_staged`, `drop_stale_staged`, `drop_orphaned_files` also cover `data/worker/files-peers/<key>` (whole key dir).
- `preload` for a peer on a worker: base = `PeerTarget.sha`, bare = `bare_repo(peer repo)` (needs `Shipped` per checkout: add `peer_bares: BTreeMap<String, PathBuf>` to `Shipped` or look it up via `LocalExecutor::bare_repo`).

- [ ] **Step 1: Tests:** `peer_files_stage_in_their_own_dir` (files.rs: staging peer `b` doesn't touch primary's or peer `c`'s dir); `stale_peer_staging_is_swept` (daemon); `a_peered_run_checks_every_repo_for_the_worker` (flow: `check_remote_repo` refuses a peer with `setup_host`, message names the peer); `images_ready_counts_peer_images`; `a_peer_host_image_builds_from_its_own_bare_clone` (stack/images with fake docker, pattern `laptop_with_images` worker/testing.rs:648); `remote.rs` real-daemon test: sync two repos' code + ship a peer's `.env`, gate sees `/peers/<repo>/.env` contents via the box files dir (fake docker OK).
- [ ] **Step 2–4:** fail, implement, pass; plus `cargo test -p dat --bin dat worker:: stack::`.
- [ ] **Step 5:** Clippy; commit `feat(worker): peer code, files and images on a worker`.

### Task 5: `refresh_peer` on a worker; lift the "peers here only" refusals

Spec §7 ("Refresh and health", `/refs`, "replaces piece 2's refusals").

**Files:** `crates/dat/src/worker/remote.rs`, `crates/dat/src/worker/daemon.rs` (`run_op`), `crates/dat/src/stack.rs` (`refresh_peer` :1392-1424: check out from the worker's bare clone when `owned_only`/`Shipped`), `crates/dat/src/executor.rs` (`GitOp` :130), `crates/dat/src/flow.rs` (`ensure_peer_checkouts` :1699-1731, `refresh_peers` :1743-1770, `sync_refs` :2756, `resolve_host` :2058, `keep_peers_here` :1679, `check_move` :2326), `crates/dat/src/peers.rs` (`check_host` :166, `from_refiner` :154), `crates/dat/src/main.rs` (:1181, :1536), `crates/dat/src/worker/daemon.rs` (`check_ref_branches` :845).

**Interfaces:**
- Consumes: `prepare_peer_worktrees`, `sync_peers`, `PeerTarget.files/sha` (Tasks 3-4).
- Produces: `RemoteExecutor::refresh_peer` (op `"refresh_peer"`, args `{spec, repo, sha}`; laptop first runs `sync_peers` for that peer and ships its files); `GitOp::IsClean` → `GitOut::Bool` (or the existing out type's equivalent) used by `refresh_peers` through the executor instead of local `git::is_clean`.
- `ensure_peer_checkouts`: on a worker → `sync_peers`, then for a peer whose worktree may already exist on the worker (it had a `sha` before, or `prepare_peer_worktrees`' answer lists it as existing) route the move through the remote `refresh_peer` (stops the box first, as the local `symlink_metadata` check at :1722 does today); only brand-new peers go through `prepare_peer_worktrees`. Locally unchanged. Remove its `ensure!(… Local …)` (:1705).
- `/refs`: `sync_refs(&self, key: &str, ctx: &Ctx, exec: &dyn Executor)` (new `ctx` parameter; update every caller, flow.rs:919-923) adds each peer's `sha` (and, from Task 10 on, writable peers' branch heads) to that repo's wants. `check_ref_branches` (daemon.rs:845-857) accepts wants = branch tips ∪ `extra` (today it demands equality) where the sync spec gains `#[serde(default)] extra: Vec<String>` (each a `commit_id`), stored under `refs/dat-peer/<sha>` so `git -C /refs/<repo> show <sha>:<path>` works on the shallow copy.
- Remove: `peers::check_host`'s refusal (delete the fn and its call in main.rs:1536), main.rs:1181 message, `from_refiner`'s worker question (:154-157), `resolve_host`'s forcing to Local (:2058-2059), `keep_peers_here` bails (delete it if empty), `check_move`'s refusal (:2326). A peered run is placed like any run.

- [ ] **Step 1: Tests:** `a_worker_refreshes_a_peer_from_its_bare_clone` (stack/daemon, fake docker records `compose -p <repo> stop`, checkout moved to sha B); `refresh_peers_asks_the_worker_if_the_peer_is_clean` (flow with `Recording`: a `git IsClean` op recorded for a worker run); `peers_go_to_a_worker_like_any_run` (flow: `--on w` + `--peer pr` resolves to worker w; refiner pick on a worker run asks nothing; `dat move` to a worker allowed); `refs_sync_includes_peer_commits` (remote.rs real daemon: `git -C <refs copy> show <peer sha>:f` works). Update piece-2 tests that asserted the refusals (`peers.rs:275-282, :312`, `flow.rs:4265, 4277, 4384-4397, 4424`, `executor.rs:987-999`, `remote.rs:2638-2653`, `daemon.rs:2929`) to the new behaviour.
- [ ] **Step 2–4:** fail, implement, pass; `cargo test -p dat --bin dat` whole suite.
- [ ] **Step 5:** Clippy; commit `feat(worker): peers refresh on a worker; peered runs go anywhere`.

### Task 6: A peered run end to end on a worker

Spec §10 "Worker". Proves Tasks 3-5 together.

**Files:** `crates/dat/src/flow.rs` tests (`WorkerRun` :5974), `scripts/worker-loopback-e2e.sh`.

- [ ] **Step 1:** Add `WorkerRun::with_peer(&self, repo: &str)` (a second git repo with a compose `stack:` and a `files:` entry, using `profile::test_bundle`) and test `a_peered_run_on_a_worker_syncs_checks_out_refreshes_and_gates`: start with `--peer`, step to the first chunk; assert the worker's `data/repos/remote/<peer>.git` has the peer sha, `data/worktrees/peers/<peer>/<key>` exists at that sha, a moved peer branch triggers `refresh_peer` on the worker, and a Tests gate ran with the peer in `GateSpec.peers` (fake docker log, or `ScriptedExecutor` records).
- [ ] **Step 2:** Run it; fix what fails (in the code of Tasks 3-5, not by weakening the test).
- [ ] **Step 3:** `scripts/worker-loopback-e2e.sh`: add a peered run (second repo `calcpeer` or an existing sample) after the existing run, asserting the peer worktree on the worker and a green gate event with `peers`. Run the script per its header (it uses a loopback worker; no real worker needed). If it needs Sysbox and `docker info` lacks `sysbox-runc`, say so in the report.
- [ ] **Step 4:** Clippy; commit `test(worker): a peered run on a worker, in process and loopback`.

### Task 7: Chunk `repo` and `merge_order` in the plan

Spec §4.3 bullets 1-2 (schema, prompt, rejection), §9.3. A chunk targeting a peer is still rejected at the end of this task (Task 10 lifts it).

**Files:** `schemas/manager.json`, `prompts/manager.md`, `crates/dat/src/flow.rs` (`planning` :1962-1989, `issue_json` :1221 or the manager input).

**Interfaces (produces):**
```rust
/// The chunk's repo: `chunk["repo"]`, else the primary (`ctx.repo`).
pub(crate) fn chunk_repo_of(ctx: &Ctx, chunk: &Value) -> String;
/// Every chunk's repo is the primary or one of the run's peers, and not a merged repo;
/// `merge_order`, if present, lists only repos the plan targets, each once.
/// Err text: "chunk {id} targets {repo}, which is not in this run (repos: {list})" /
/// "chunk {id} targets {repo}, whose MR is merged" / "merge_order: …".
pub(crate) fn check_plan_repos(ctx: &Ctx, plan: &Value) -> Result<()>;
/// Repos the plan changes, primary first then in `peers` order.
pub(crate) fn plan_repos(ctx: &Ctx, plan: &Value) -> Vec<String>;
```
- Schema: chunk property `"repo": {"type":"string"}` (optional); payload properties `"merge_order": {"type":"array","items":{"type":"string"}}`, `"merge_reason": {"type":"string"}` (optional).
- Manager input gains `repos: [{repo, role: "primary"|"peer (read-only)"|"peer (writable)", ref}]` only when the run has peers. `prompts/manager.md` gains a short "Repositories" paragraph: chunks change exactly one repo (`repo`, default the primary); a peer's code is read at `/refs/<repo>`; give `merge_order` (+ one-line `merge_reason`) only when the MRs must merge in an order; never target a repo marked merged.
- In `planning`: `check_plan_repos`; on error, push feedback `"Plan rejected: {err}"` and ask the manager again (same mechanism as an empty-chunks plan — read what :1979 does and follow it; if it bails, add one re-ask round using `feedback`, then bail). Additionally reject any chunk whose repo is a peer: `"chunk {id} targets peer {repo}; peers are read-only in this version"` (P13: from Task 9 on only when `!App.writable_peers`; Task 16 removes it).

- [ ] **Step 1: Tests:** unit `chunk_repos_are_checked` (primary default; unknown repo; merged repo — build a peer with `state.merged = true`; bad `merge_order`); flow `a_plan_targeting_an_unknown_repo_goes_back_to_the_manager` (fake manager output via `Recording`/`FakeExecutor` `input.output`, see how existing planning tests feed manager output); `the_manager_sees_the_runs_repos` (input has `repos` only with peers; single-repo input unchanged — assert `input.get("repos").is_none()`).
- [ ] **Step 2–4:** fail, implement, pass.
- [ ] **Step 5:** Clippy; commit `feat(flow): chunks name their repo; plans are checked against the run's repos`.

### Task 8: Gates run in a target checkout; gate events carry `repo`

Spec §5.2 (first bullet), §9.4 (first half).

**Files:** `crates/dat/src/executor.rs` (`GateSpec` :89), `crates/dat/src/stack.rs` (`Target` :898, `exec` :1311, `exec_timeout`, `shell_checkout` :1484), `crates/dat/src/gates.rs` (`setup`/`tests`/`green` :176-209, `run` :164, `marker` :112), `crates/dat/src/flow.rs` (`gate_spec` :2394, `run_gate` :2422, `gate_event` :2436, `event_gate` :2440), worker `check_gate`.

**Interfaces (produces):**
```rust
// GateSpec and stack::Target gain:
#[serde(default, skip_serializing_if = "Option::is_none")] pub target: Option<String>, // repo name; None = primary
impl Target {
    pub fn target_checkout(&self) -> Result<stack::Checkout>;   // shell_checkout(self, self.target.as_deref())
    pub fn job_wt(&self) -> PathBuf;                             // the target checkout's worktree (== wt when target is None)
}
// flow.rs
fn gate_spec_for(&self, key: &str, ctx: &Ctx, repo: &str) -> Result<GateSpec>;     // gate_spec + target (None when repo is the primary)
async fn run_gate_in(&self, key: &str, ctx: &mut Ctx, repo: &str, kind: GateKind) -> Result<Vec<GateResult>>;
// run_gate(key, ctx, kind) == run_gate_in(key, ctx, primary, kind)
```
- Gates read `commands` and the worktree from the target checkout's repo (`Checkout.stack`/its `Repo` — add `repo_cfg: Repo` to `Checkout` if the commands aren't reachable from it) and run in its mount and compose project (`exec_args` with that checkout). `gates::marker` uses the target worktree, so setup stamps are per repo.
- A non-stack primary with `target: None` is today's path (`run_cmd`), unchanged. A peer target always has a compose stack.
- `gate` events: add `"repo": <repo>` only when the run has writable peers (single-repo events unchanged — pin with a test).
- Worker `check_gate`: `target` must name the primary or one of `spec.peers`.
- Every consumer of "the job's worktree" switches from `spec.wt`/`target.wt` to `job_wt()`: box-shell lock, shell/taint markers, guard take/restore and `discard_work` (`boxshell/mod.rs:~292-314, 413, 443, 511`), `LocalExecutor::gate`'s `settle_worktree` (executor.rs:755), the daemon's `check_shell` (`job.worktree == shell.gate.job_wt()`, daemon.rs:1852). `wt` stays the primary's (box identity, mounts).

- [ ] **Step 1: Tests:** `job_wt_is_the_target_checkouts_worktree` (and `check_shell` accepts a job whose worktree is the peer's when `target` is that peer); `a_gate_targets_a_peer_checkout` (stack.rs: `exec_args` built for the peer's `/peers/<repo>` and `-p <repo>`, its `commands.tests`; real-box variant gated by `DAT_BOX_TESTS`); `the_setup_stamp_is_per_repo`; `gate_events_name_the_repo_only_with_writable_peers` (flow).
- [ ] **Step 2–4:** fail, implement, pass (`cargo test -p dat --bin dat gates:: stack:: gate`).
- [ ] **Step 5:** Clippy; commit `feat(stack): gates run in a target checkout`.

### Task 9: A chunk's jobs work in the chunk's repo

Spec §5.1, §5.3, §8 (terminal), P2, P11.

**Files:** `crates/dat/src/flow.rs` (`Ctx` new field `chunk_repo`; `agent_job` :869-1178; `chunk` :2838; `chunks` :2018; `planning` :1962; `box_shell` :2366; `readonly_base` :2458; `put_back_*` :2477-2491; `sweep_box` :2508; `discard_work` :2531; `checkpoint` :2700; `settle_remote` :2658; `stop_crashed_shells` :3305; `layout_json` :3517; `tests_file` :3511; `implement`/`green_fix`/`review_loop` :2903-2956), `crates/dat/src/boxshell/mod.rs` (`Request` :133, `ShellCall` :118, `Gateway::start` :275, `start_with` :292), `images/agent-base/dat-box`, `crates/dat/src/stack.rs` (`shell` :1499), `crates/dat/src/agent_term.rs` (`dat_worktree_of` :105, test :513), `crates/dat/src/executor.rs` (`forget` :717 markers).

**Interfaces:**
- Consumes: `RepoState`, `Ctx::repo_state(_mut)` (Task 1); `chunk_repo_of` (Task 7); `gate_spec_for`, `run_gate_in` (Task 8).
- Produces:
```rust
pub struct Ctx { …, #[serde(default, skip_serializing_if = "Option::is_none")] pub chunk_repo: Option<String>, … }
/// The repo jobs and chunk gates work in now: `ctx.chunk_repo`, else the primary.
pub(crate) fn work_repo(ctx: &Ctx) -> String;
/// That repo's config, worktree and state. Errs if the repo has no `RepoState` (read-only).
fn work(&self, ctx: &Ctx) -> Result<(String, profile::Repo, PathBuf)>;
```
- `chunk()` step `""`: `ctx.chunk_repo = Some(chunk_repo_of(ctx, chunk))` (or `None` when it's the primary); if it changed, clear `put_back`/`put_back_paths`; `chunk_base` is the chunk repo's `RepoState.chunk_base`. `chunks()` clears `chunk_repo` when it returns `CodeReview`; `planning` clears it.
- Everything listed under Files that uses `ctx.worktree`/`self.repo(ctx)` for the job's worktree uses `work(ctx)` instead: the job's `JobSpec.worktree`, layout, workspace, put-back, `readonly_base`, `box_shell` (its `ShellSpec.gate` = `gate_spec_for(work_repo)`, its guard baseline = that worktree), sweep, discard, checkpoint (`commit_all` in the chunk repo's worktree), chunk gates (`run_gate_in(work_repo)`), `review_loop` diffs against the chunk repo's `chunk_base`.
- Box shell: `stack::shell(t, repo, …)` with `repo: None` uses `t.target_checkout()`; `dat-box` sends `cwd: process.cwd()`; gateway maps per P11 (`/work` → mount, `/work/<rel>` → `<mount>/<rel>`; anything else refused: `"dat-box: run it under /work"`); old requests without `cwd` keep `-w <mount>`.
- `settle_worktree`, `stop_crashed_shells`, `forget` (markers) loop over every writable worktree (primary + `peers[*].state.worktree`).
- `agent_term`: `dat_worktree_of` accepts `data/worktrees/peers/<repo>/<key>` when the run `key`'s ctx has that peer with `state` (read the ctx from the DB the way `agent_term` gets run info today; if it has no DB access, add a `writable_peer(root, repo, key) -> bool` check via `db::open` read-only). Read-only peer worktrees stay refused (keep test :513).
- Prompts: every job input gains `repo: <work repo>` and (with peers) `repos` (same shape as Task 7) — only when the run has peers. In a peer chunk, `add_peer_context` also lists the primary and every other writable repo with a `read` command at its run branch (`git -C /refs/<repo> show <branch>:<path>`; on a worker Task 17 switches it to `synced_sha`), so the job can read the primary's in-progress changes.
- The worker daemon's own crash scan (`stop_crashed_shells`, daemon.rs:~652) also scans `data/worktrees/peers/*/<key>.box-shell`.
- `App.writable_peers: bool` (P13): `check_plan_repos` keeps rejecting peer chunks unless it is set; tests in this task set it.

- [ ] **Step 1: Tests:** `a_peer_chunk_runs_its_jobs_in_the_peer_worktree` (flow with `Recording`/`FakeExecutor`: set a writable peer by hand as in Task 2, a plan with one chunk `repo: pr`; temporarily bypass Task 7's peer rejection by calling `chunk()` directly; assert the recorded `JobSpec.worktree` is the peer's, the Tests gate's `target` is `pr`, the checkpoint commit lands on the peer's branch); `put_back_is_cleared_when_the_chunk_repo_changes`; `dat_box_maps_work_paths_into_the_checkout` (boxshell unit: `/work/src` with a peer target → `-w /peers/pr/src`; `/etc` refused; no cwd → mount); `a_terminal_opens_in_a_writable_peer_worktree` (agent_term); `crashed_shells_are_stopped_in_every_writable_worktree` (laptop and daemon); `a_peer_chunks_guard_touches_only_the_peer_worktree` (put-back/discard after a peer job leaves the primary worktree untouched); `a_peer_chunk_can_read_the_primarys_branch`.
- [ ] **Step 2–4:** fail, implement, pass; whole `cargo test -p dat --bin dat`.
- [ ] **Step 5:** `images/agent-base/dat-box` changed: note in the report that `dat/agent-base` must be rebuilt (don't rebuild the owner's image). Clippy; commit `feat(flow): chunk jobs and gates work in the chunk's repo`.

### Task 10: The switch on plan approval

Spec §4.3 (bullets 2-5), §9.5, P9, P12.

**Files:** `crates/dat/src/flow.rs` (`waiting_for_me` :1574-1601, `plan_review_card` :1996, `chunks` :2018, `ensure_worktree` :1893 baseline :1946-1957, `answer_peers`), `crates/dat/src/peers.rs` (`PeerArg` :17, `parse_arg` :22, `parse_answer` :38, `describe` :225), `crates/dat/src/main.rs` (`--peer` parsing), `crates/dat/src/stack.rs` (`refresh_peer` :1392 — reuse its lock/stop sequence), `crates/dat/src/git.rs`, `app/src/App.tsx` (plan card :211-252), `app/src/StartDialog*` or wherever piece 2's start dialog takes peers (grep `peer` in `app/src`).

**Interfaces:**
- Consumes: Tasks 1, 7, 8, 9.
- Produces:
```rust
// peers.rs
pub struct PeerArg { pub repo: String, pub r#ref: Option<String>, pub rw: bool }   // "repo[@branch][:rw]": strip a trailing ":rw" before the '@' split; `from_args` carries `rw` into `Peer.rw`
pub fn parse_readonly(a: &str) -> Option<Result<String>>;                         // "readonly: <repo>"
pub fn plan_line(primary: &str, writable: &[String], peers: &[Peer]) -> String;  // "MRs in: aym, pr · running only: web" (omit " · running only: …" when none)
// git.rs
/// Creates `branch` at `sha` in the worktree, or reuses an existing branch that equals `sha` or is an
/// ancestor of it. Err "branch {branch} already exists in {repo} at {tip}, not on this run's base {sha}".
pub fn start_run_branch(wt: &Path, branch: &str, sha: &str) -> Result<()>;
// flow.rs
/// For each repo `plan_repos` names (plus `rw` peers) that has no `state`: lock the box and stop
/// that peer's project, `start_run_branch`, set `state {worktree, source, branch, base_sha: sha}`,
/// save, then that repo's Setup gate and Tests baseline (`state.baseline_ok`). Idempotent.
async fn make_writable(&self, key: &str, ctx: &mut Ctx) -> Result<()>;
```
- `waiting_for_me` at PLAN_REVIEW: `readonly: <repo>` (P16) → refused with `set_peers`' message if the peer has `state`; else `Peer.readonly = true`, `Peer.rw = false`, feedback `"Requester: {repo} stays read-only; don't change it"` → Planning. The manager input's `role` shows `peer (read-only, by request)`; `check_plan_repos` rejects a chunk for a `readonly` peer. `approve` → Chunks as today.
- `make_writable` on a worker run (P13): refused (`"writable peers on a worker arrive in a later version"`) until Task 17.
- Remote branch (review #16): at the switch read `git::remote_branch_tip(peer source, branch)`; if it exists and is an ancestor of (or equal to) `sha`, set `state.remote_tip` to it (the lease); else escalate `"branch {branch} already exists on {repo}'s remote at {tip}, not on this run's base"`.
- `chunks()` first calls `make_writable` (so the switch is its own resumable step before the first chunk; a crash mid-switch reruns it). Baseline red in a peer → feedback naming the repo → Planning (same as the primary's baseline handling; read :1946-1957).
- The switch's in-box step: if the box is running, take the key lock and `compose -p <repo> stop` as `stack::refresh_peer` does, then (after branch creation) bring it up again — expose `stack::stop_peer(t, repo)` / reuse `refresh_peer` with the same sha if that does exactly stop → checkout(same sha, now on a branch — **branch, not detached**) → up. Pick the smaller change; document which in the report.
- The MR target of a writable peer is `peer.ref` if non-empty, else the repo's `base_branch()`; store it as `Peer.r#ref` (already resolved at checkout, piece-2 D6).
- Refusals (P12): `check_plan_repos` rejects a peer chunk when `is_light(ctx)` or `existing_pr` is set (text below, sent back to the manager and shown on the plan card if the manager insists). `make_writable` repeats the check as a guard: with `is_light(ctx)` → `bail!("writable peers need a team package; answer `readonly: {repo}`")`; with `existing_pr` → `bail!("this run continues an existing MR, so {repo} can't get one; answer `readonly: {repo}`")`. `--peer x:rw` with `--no-peers` or a light package is refused at start.
- Task 7's "peers are read-only in this version" rejection stays, now conditional on `!self.writable_peers` (P13); Task 10's tests set `writable_peers`.
- Plan card: `plan_review_card` adds `"repos": plan_line(…)` and `how` mentions `readonly: <repo>` when the plan targets a peer. App plan card renders `b.repos` as one line above the plan and `b.how` as the hint (both optional; absent for single-repo runs).
- `add_peer_context`/`sync_refs`: writable peers' branch heads are included (Task 2/5 hooks).

- [ ] **Step 1: Tests:** `parse_rw_and_readonly` (peers.rs: `a@b:rw`, `a:rw`, `a@b`, `readonly: a`); `plan_line_lists_writable_and_running_only`; git `start_run_branch_reuses_only_an_ancestor` (new, existing equal, existing ancestor, existing diverged → error text); flow `approving_a_plan_with_a_peer_chunk_makes_it_writable` (`peered_app`: plan with chunks for `aym` and `pr`; approve; step CHUNKS once; `pr` has `state` with `branch == profile.branch(key)`, `base_sha == old sha`, a `pr` baseline gate event; the peer's worktree HEAD is on the branch); `a_switch_interrupted_after_the_branch_resumes`; `readonly_answer_replans_without_the_repo`; `readonly_is_refused_for_a_peer_with_commits`; `a_remote_branch_from_an_earlier_run_is_adopted_as_the_lease`; `rw_premark_switches_at_first_approval`; `a_light_package_cannot_make_a_peer_writable`; `an_existing_pr_run_cannot_make_a_peer_writable`.
- [ ] **Step 2–4:** fail, implement, pass; `cd app && npx tsc --noEmit`.
- [ ] **Step 5:** Clippy; commit `feat(flow): plan approval makes targeted peers writable`.

### Task 11: Every writable repo green before review and push; rebase per repo

Spec §5.2 (second bullet), §6.1 (first bullet), §8 (target gone), P4.

**Files:** `crates/dat/src/flow.rs` (`chunks` :2018-2027, `rebase` :2995-3030, `start_point` :2729, `rebased`), `crates/dat/src/git.rs` (`fresh_start` :648, `origin_lacks_branch` :671).

**Interfaces:**
- Consumes: `Ctx::repos`, `run_gate_in`, `rebased(&mut RepoState, onto, bool)`.
- Produces:
```rust
/// Green gate in every writable, not-merged repo; on a red one, feedback
/// "[{repo}] {gate} failed:\n{output}" (one entry per red repo) and `Some(Planning)`.
// loops over `ctx.active_repos()`
async fn green_everywhere(&self, key: &str, ctx: &mut Ctx, why: &str) -> Result<Option<IssueState>>;
/// Today's rebase, per writable not-merged repo (primary first), each onto its MR target.
async fn rebase(&self, key: &str, ctx: &mut Ctx) -> Result<Option<IssueState>>;
```
- `chunks()`: when the run has writable peers, call `green_everywhere(…, "Before code review")` before returning `CodeReview`.
- `rebase`: per repo: target = primary → today's (`existing_pr` branch or base); peer → its `ref`. A peer target that is gone (`git::origin_lacks_branch`) → `bail!("{repo}: its MR target {target} no longer exists; …")` (escalates). A conflict → the existing message with the repo and its worktree: `"{repo}: {target} moved and conflicts with this run's changes in: {files}. Resolve in {worktree} (branch {branch}), then `retry`."` (single-repo text unchanged — pin it). After all repos: `refresh_peers` (read-only) then `green_everywhere("After rebasing onto the newest base")` — for a single-repo run this must produce today's feedback text exactly (`"After rebasing onto the newest {target}, {gate} failed:\n…"`); keep that branch.

- [ ] **Step 1: Tests:** `a_red_peer_gate_before_review_replans_naming_it`; `a_peer_conflict_at_rebase_names_the_repo_and_worktree`; `a_gone_peer_target_escalates`; `single_repo_rebase_text_is_unchanged` (existing tests keep passing is enough if they pin the text; add one if none does).
- [ ] **Step 2–4:** fail, implement, pass.
- [ ] **Step 5:** Clippy; commit `feat(flow): green and rebased in every writable repo`.

### Task 12: Per-repo self-review and findings

Spec §5.4, P3, P5.

**Files:** `crates/dat/src/review.rs` (`self_review` :262-374, `after_self_review` :360, ids, `SelfReview`), `crates/dat/src/flow.rs` (`defer_nits` :2941, `review_feedback` :391).

**Interfaces:**
- Consumes: `Ctx::repos`, `work_repo`.
- Produces: findings JSON gains `"repo": <repo>` (always present in runs with writable peers; absent otherwise); ids `"{repo}:self-{n}"` in runs with writable peers; feedback lines `"- [{repo}] {file}:{line}: {comment}"` in runs with writable peers (today's `"- {file}:{line}: {comment}"` otherwise).
- `self_review`: build one labelled diff per writable not-merged repo (`"=== {repo} ===\n{diff}"` joined; `changed_files` prefixed `"{repo}/"` in multi-repo runs) — reviewers and verifier see all repos at once (one review for the run). A candidate's `repo` is the prefix of its `file`; strip it into `repo`.
- Each repo's diff uses `--src-prefix=a/<repo>/ --dst-prefix=b/<repo>/` in multi-repo runs (add a prefix parameter to the diff helper / `GitOp`), so anchors and `file` paths are unique; the prefix is stripped into `repo`.
- `SelfReview.head` in multi-repo runs is every active repo's head (`"<repo>=<sha>"` joined by `,`), so a round that only changes a peer re-runs the review; "empty" is tested on the combined diff.
- `defer_nits` writes the `findings` row with `repo = work_repo(ctx)`.

- [ ] **Step 1: Tests:** `self_review_sees_every_writable_repo_labelled` (`ScriptedExecutor` `SCRIPTED_FINDINGS` marker, worker/testing.rs:236, or `FakeExecutor` outputs); `a_peer_blocker_replans_naming_the_repo`; `deferred_nits_record_the_chunk_repo`; `single_repo_finding_ids_are_unchanged`; `a_round_that_changes_only_a_peer_is_reviewed_again`.
- [ ] **Step 2–4:** fail, implement, pass.
- [ ] **Step 5:** Clippy; commit `feat(review): self-review covers every writable repo`.

### Task 13: Local review API per repo, Code review tab repo switcher

Spec §6.1 (LOCAL_REVIEW bullet).

**Files:** `crates/api/src/review.rs` (`Review` :8, `Host::review` :35, `diff_of` :73, `since` :103, `branch_diff` :111), `crates/api/src/db.rs` (`submit_review` :355), `app/src/ReviewView.tsx`, `crates/dat/src/flow.rs` (`review_feedback` :391 — comments carry `repo`).

**Interfaces (produces):**
```rust
// api review.rs — top-level fields stay the primary's (single-repo clients unchanged)
#[derive(Serialize)] pub struct RepoReview { pub repo: String, pub diff: String, pub base: String, pub branch: Option<String>, pub pr_url: Option<String>, pub since: Option<String> }
pub struct Review { …existing…, #[serde(skip_serializing_if = "Vec::is_empty")] pub peers: Vec<RepoReview>, pub repo: Option<String> /* primary's name */ }
```
- `peers` = each writable not-merged peer, its diff built from its `state` exactly as the primary's is from the top-level fields (local: `branch_diff(state.worktree, since)`; worker: `pinned(since, state.synced_sha)` from `state.source`). Factor `diff_of` to take the repo-state JSON object so both use one function. Task 17 makes the worker fields real.
- Submitted comments may carry `repo`; `review_feedback` prefixes `[{repo}]` when present.
- `ReviewView.tsx`: when `review.peers?.length`, a repo switcher (simple tabs/select: primary name + each peer) choosing which diff `parseDiff` shows; comments made on a peer's diff carry `repo`; drafts with `repo` show on that repo's diff. Approve covers every repo (one submit).

- [ ] **Step 1: Tests:** api `review_lists_writable_peer_diffs` (temp git repos + a ctx JSON with a writable peer; `cargo test -p api`); `a_single_repo_review_has_no_peers_key` (serialized JSON has no `peers`); flow `review_comments_name_their_repo`.
- [ ] **Step 2–4:** fail, implement, pass; `cd app && npx tsc --noEmit`. Visual check optional via the `dat-ui-screenshot` skill (report if skipped).
- [ ] **Step 5:** Clippy (`-p api` too); commit `feat(api,app): code review shows every writable repo`.

### Task 14: Resumable publish, one MR per repo, linked

Spec §6.2, P6.

**Files:** `crates/dat/src/flow.rs` (`pr_draft` :3032-3084, `publish` :2788, `intend_push` :2826, `with_tested_with` :41), `crates/dat/src/vcs.rs`, `crates/dat/src/hosted_vcs.rs` (`create_pr` :169, mock helpers ~:616-690), `crates/dat/src/peers.rs` (`tested_with` :212), `app/src/IssueDetail.tsx` (`pr` event :221).

**Interfaces:**
- Consumes: Tasks 1, 7 (`plan_repos`, `merge_order`), 11 (`rebase`).
- Produces:
```rust
// vcs.rs
pub async fn open_pr_for(&self, repo: &Repo, name: &str, branch: &str) -> Result<Option<Pr>>;
// create_pr gains `target: &str` (the MR's target branch): primary passes `repo.base_branch()?` (today's value), a peer its `Peer.r#ref`.
// GitHub `base`, GitLab `target_branch`, Bitbucket destination, Local record `dest`.
// GitHub: GET /repos/{o}/{r}/pulls?state=open&head={owner}:{branch}; GitLab: GET /projects/{id}/merge_requests?state=opened&source_branch={branch};
// Bitbucket: GET {API}/{ws}/{repo}/pullrequests?state=OPEN&q=source.branch.name="{branch}"; Local: scan data/local/prs/<name>/*.json for branch + state OPEN.
// flow.rs
async fn publish_repo(&self, key: &str, ctx: &mut Ctx, repo: &str) -> Result<()>;  // squash + push with that repo's lease and `publishing`; saves ctx
async fn mr_for(&self, key: &str, ctx: &mut Ctx, repo: &str, body: &str, draft: bool) -> Result<()>; // open_pr_for → else create_pr; record `pr`; event "pr" {url, draft, repo}; saves
fn linked_body(body: &str, me: &str, repos: &[(String, Pr)], merge: Option<(&[String], &str)>, tested: &str) -> String;
```
- `pr_draft` for a run **without** writable peers: unchanged code path (pin: existing tests and `the_pr_body_and_comment_name_the_peers_tested_with`).
- With writable peers: `rebase` (Task 11); then (P14) skip any repo whose head equals its `base_sha` (no push, no MR, not in Related MRs); then for each writable not-merged repo, primary first: if `pushed_sha` doesn't equal its branch head → `pr_writer` for that repo (input as today but `diff`/`diff_stat` of that repo's worktree, plus `repo` and `repos`) → `publish_repo` → `mr_for` (skip if `pr` is set: then `update_pr` with the new body as today). `publish_repo` also resets that repo's `ci_since = now`, `ci_seen = false` (as `pr_draft` does for the primary today, flow.rs:3077-3079). Each step saves ctx before the next. Whenever a repo's body is rewritten (a later round's `pr_writer`), it is passed through `linked_body` again before `update_pr` (never posted unlinked once every active repo has `pr`). Then for each repo with `!linked`: `update_pr(linked_body(…))`, set `linked`, save. `pr` events carry `repo` only in multi-repo runs.
- `linked_body`: appends, after the pr_writer body:
  ```
  ### Related MRs

  - <repo>: <url>            (every sibling, not itself)

  ### Merge order

  1. <repo>
  2. <repo>

  <merge_reason>
  ```
  (Merge order only when the plan gave `merge_order`), then the existing `Tested with` section listing read-only peers. A repo's body stored in its `pr_body` is the final linked text.
- App: the `pr` event line shows `PR (<repo>) <link>` when `repo` is present.

- [ ] **Step 1: Tests:** `open_pr_for` per forge (hosted_vcs mock server for GitHub and GitLab, Local file scan); flow (local VCS, `peered_app`-style two writable repos): `publish_opens_one_linked_mr_per_repo` (bodies contain `### Related MRs` with the sibling's URL, merge order and reason); `publish_resumes_after_the_first_mr_without_a_duplicate` (fail the second repo's push once via `Recording` injection, then step again: still exactly one MR file for the primary); `a_peer_mr_targets_its_ref` (peer `pr@release`: its local MR record's `dest` is `release`); `a_repo_without_commits_gets_no_mr`; `a_later_round_keeps_the_links` (second publish round: bodies still carry Related MRs); `a_crash_after_a_peer_push_adopts_it` (set the peer's `publishing` = its pushed sha, remote holds it → `remote_tip` adopted); `linked_body_is_exact` (unit, literal text).
- [ ] **Step 2–4:** fail, implement, pass.
- [ ] **Step 5:** Clippy; commit `feat(flow): resumable publish, one linked MR per repo`.

### Task 15: CI across MRs, ready, one tracker comment, one inbox item

Spec §6.3 bullets 1-2.

**Files:** `crates/dat/src/flow.rs` (`ci_wait` :3086, `ci_failure` :3137, `pr_ready` :3166-3189, `inbox_add` :796), `profiles/default/templates/jira_comment.md` (unchanged; the multi-repo text is built in code), `app/src/App.tsx` (:225-287 inbox card), `crates/api/src/watch.rs` (:55).

**Interfaces:**
- Consumes: `RepoState.ci_*`, `pr`, `merged`.
- Produces: `pr_ready` inbox body gains `"prs": [{"repo","url"}]` (multi-repo runs only; `url` stays the primary's for old clients); tracker comment text for multi-repo runs:
  ```
  MRs ready for review:
  - <repo>: <url>
  …
  Merge order: <repo> → <repo> (<merge_reason>)     (only with merge_order)
  <summary>
  ```
  followed by `with_tested_with` as today.
- `ci_wait` with writable peers: check every not-merged repo's head (its `pushed_sha`); all `Success` (or the no-CI waiver per repo) → `Uat`; any `Failed` → `ci_failure` per failed repo in the same step, feedback per repo `"[{repo}] CI failed on {url}. …"` (one Planning round), `ci_fix` per repo; the `ci_failure` inbox card / `note` list each waiting repo. Single-repo path unchanged.
- `pr_ready`: `update_pr(draft=false)` for every not-merged repo; one tracker comment (`main.pr_commented` guards it); one `pr_ready` item.
- App: the `pr_ready` card renders `b.prs` as a list of links when present.

- [ ] **Step 1: Tests:** `ci_waits_for_every_mr` (make Local `ci()` answer per repo — if `Vcs::Local::ci` always returns Success, add a test hook: a `data/local/prs/<repo>/ci.json` `{commit: status}` read by Local `ci`, defaulting to Success); `ci_red_in_one_mr_replans_naming_it`; `a_republished_peer_waits_for_its_new_ci` (stale `ci_since` doesn't waive it); `pr_ready_marks_every_mr_and_comments_once` (tracker comment text literal, a retry doesn't post twice, one `pr_ready` inbox item with `prs`).
- [ ] **Step 2–4:** fail, implement, pass; `npx tsc --noEmit`.
- [ ] **Step 5:** Clippy; commit `feat(flow): CI, ready and the tracker comment cover every MR`.

### Task 16: Monitor every MR; merged repos frozen; DONE; cleanup

Spec §6.3 bullets 3-4, §8 (one MR closed), D7, P7, P8.

**Files:** `crates/dat/src/flow.rs` (`pr_monitor` :3191, `write_state` :350, `finish_cleanups` :694, `checkout_cleanup` :656), `crates/dat/src/executor.rs` (`forget` :717), `crates/dat/src/git.rs`.

**Interfaces:**
- Consumes: Tasks 1, 7 (`check_plan_repos` rejects merged repos), 11, 14.
- Produces: event `done {merged: [repo], closed: [repo]}` (multi-repo only); `git::delete_branch(source: &Path, branch: &str) -> Result<()>` (`branch -D`, ok if missing).
- `pr_monitor` with writable peers: for each not-merged repo, `pr_state`: `MERGED` → `merged = true` (save, event `pr_merged {repo}`); `DECLINED`/`SUPERSEDED` → `closed = true` (save, event `pr_closed {repo}`). New comments on any open MR (per-repo `pr_seen`) → feedback `"[{repo}] New comments on the MR …"` → Planning. All repos merged or closed → event `done` → Done.
- Frozen: Tasks 11-15 already loop over `Ctx::active_repos()`; check each of those loops does, and `check_plan_repos` (Task 7) rejects a chunk for a `closed` repo too.
- Cleanup (P8): `finish_cleanups` loads the run's ctx (it has only the `Cleanup` row today, flow.rs:661) and, for a DONE run, after `forget`: for each writable peer whose branch head equals its `pushed_sha`/`remote_tip` or whose MR is merged/closed, `git::delete_branch(peer source, state.branch)`; a branch with unpushed work (e.g. DONE by `stop`) is kept and logged (`peer_branch_kept {repo, branch}`). Worker runs: the worker's `forget` removes its worktrees; branch deletion is laptop-side only.
- Delete `App.writable_peers` (P13): writable peers are on for local runs.

- [ ] **Step 1: Tests:** `a_merged_repo_stays_frozen_when_another_mr_gets_a_comment` (merge the peer's local PR JSON, comment on the primary's; replan; next plan targeting the peer is rejected; rebase/publish don't touch the peer); `done_waits_for_every_mr_and_records_closed_ones`; `forget_keeps_writable_peer_branches_until_done` (a non-DONE `finish_cleanups`/direct `forget` keeps the peer's branch; DONE cleanup deletes a pushed one and keeps an unpushed one).
- [ ] **Step 2–4:** fail, implement, pass.
- [ ] **Step 5:** Clippy; commit `feat(flow): monitor every MR; merged repos stay frozen`.

### Task 17: Writable peers on a worker

Spec §5.3 (worker sentence), §7 (last paragraph), §9.10.

**Files:** `crates/dat/src/flow.rs` (`fetch_back` :2706, `checkpoint` :2700, `publish`/`publish_repo`, `make_writable`), `crates/dat/src/executor.rs` (`FetchSpec` :210, `PeerCheckout.branch`), `crates/dat/src/worker/remote.rs` (`fetch_once` :1559), `crates/dat/src/worker/daemon.rs` (`upload_pack` :2096, `prepare_peer_worktrees`).

**Interfaces:**
- Consumes: Tasks 3-5 (peer worktrees on a worker), 10 (`make_writable`), 14 (`publish_repo`).
- Produces: `fetch_back(key, ctx, exec, repo: &str)` (per repo; `FetchSpec{repo, key, branch, source}` with that repo's `RepoState`; writes that repo's `synced_sha`, `source`); `prepare_peer_worktrees` with `branch: Some(b)` creates/keeps branch `b` in the worker's bare clone of that repo and checks it out (not detached), reusing per `start_run_branch`'s rule.
- `checkpoint` fetches back the repo it committed in. `publish_repo` on a worker pushes `refs/dat/run/<key>` of **that repo's** clone with that repo's lease (`synced_sha` must contain its `base_sha`, as today for the primary).
- `make_writable` on a worker: `prepare_peer_worktrees` with the branch; `synced_sha = base_sha`; lift Task 10's worker refusal.
- Agents' `read` path for writable repos on a worker: `git -C /refs/<repo> show <synced_sha>:<path>`, and `sync_refs` adds each writable repo's `synced_sha` to `extra` (the laptop's clone holds it under `refs/dat/run/<key>`).
- Wire (P15): `VERSION = 6`; registry row 6 → `Implemented`; fix `proto.rs:~473` `assert_eq!(VERSION, 4)` and the `VERSION` doc comment (add "6: peer worktrees, `refresh_peer`, peer files, `GateSpec.target`, `SyncSpec.extra`, dat-box cwd"); relay spec table row 6 → implemented.

- [ ] **Step 1: Tests:** `an_old_worker_is_refused_a_peered_run` (hello with version 4 → `VersionMismatch` text names 6); `a_worker_job_reads_a_writable_peer_at_its_synced_sha`; `a_writable_peer_on_a_worker_fetches_back_and_pushes` (extend Task 6's `WorkerRun::with_peer`: plan with a peer chunk, approve, run the chunk with `ScriptedExecutor` writing a file, assert the laptop's peer clone has `refs/dat/run/<key>` at the worker's commit and `publish_repo` pushes it to the peer's local-VCS remote).
- [ ] **Step 2–4:** fail, implement, pass; whole `cargo test -p dat --bin dat`.
- [ ] **Step 5:** Clippy; commit `feat(worker): writable peers on a worker`.

### Task 18: Sandbox e2e, docs, PR description

Spec §10 (sandbox), §7 protocol note.

**Files:** `.claude/skills/dat-sandbox-e2e/SKILL.md` ("Peer repos" section), sandbox fixtures the skill uses (calcstack2/calcpeer — find them via the skill), `.claude/skills/dat-stack-setup/SKILL.md` (writable peers, workers), `docs/reference/` pages that describe peers or the flow (use the `dat-docs-reference` skill's validation), PR #37 description.

- [ ] **Step 1:** Extend the skill's "Peer repos" section with a writable-peer scenario: calcstack2 primary + calcpeer, a ticket whose plan needs both; expected: plan card `MRs in: calcstack2, calcpeer`, two local MRs whose bodies link each other, merge order in the tracker comment.
- [ ] **Step 2:** Run it per the skill (profile e2e, Haiku). Report the run key, the two MR files and the tracker comment text. If the sandbox can't run here (no Sysbox, no quota), say so and why.
- [ ] **Step 3:** Update the docs pages; validate per `dat-docs-reference`.
- [ ] **Step 4:** Commit `docs: writable peers and peers on workers`. The controller updates the PR description (worker protocol 4 → 6: paired workers show "incompatible" until updated).

---

## Self-review notes

- Spec §4.1 "`untouched` and `has_work` consider writable peers" → Task 1. "`put_back` cleared when the chunk's repo changes" → Task 9. "`peers_green`, `next_check` per run" → unchanged.
- §4.2 all items → Task 2; "agents' peer context points writable peers at their run branch" → Task 2.
- §4.3 → Tasks 7, 10. §5.1-5.4 → Tasks 8, 9, 11, 12. §6 → Tasks 11, 13-16. §7 → Tasks 3-6, 17. §8 → Tasks 11 (target gone), 16 (one closed), 9 (terminal). §10 unit/flow/worker/sandbox → spread as listed; "real run after deploy" is the owner's.
