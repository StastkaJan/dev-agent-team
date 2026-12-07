# Roadmap

`main`'s code is refactored in place on the `refactor` branch, one change at a time
([ADR 0025](adr/0025-refactor-main-in-place.md), [ADR 0033](adr/0033-build-on-refactor-branch.md)).
Step order and the extraction's shape follow [ADR 0027](adr/0027-measured-fixes-first-extraction-on-fakes.md)
(accepted 2026-11-23; it amends [ADR 0026](adr/0026-step-order-connections-first.md)'s order). The design in these docs is the direction; this file is the
order. Every step is merged to `main` and ends in a pass/fail **exit check**.

Code references are to `main` at `5c0429b` (2026-11-23) by function name; line numbers move.

Rules for every step:
- The app stays usable daily: no second install, no fresh `state.db`, no behaviour change unless
  the step says so. Every feature of `main` is kept unless [parity.md](parity.md) lists it.
- Refactor commits and behaviour commits are separate. An extraction commit doesn't edit test
  assertions. Tests that call a handler directly are first moved to drive `step` / `step_until`
  and assert on the stored state, in a commit that is green on the old code; that commit is
  counted apart from any stop metric.
- Gates are deterministic: `cargo test` and the scripted-agent e2e (E1). Runs with real models
  (the sandbox skill, `worker-loopback-e2e.sh`, `worker-review-loopback-e2e.sh`) are watched,
  not gated; they pass on their `PASS:` line with `DAT_WORKER_E2E=1` /
  `DAT_WORKER_REVIEW_E2E=1` set, never on exit 0 (they exit 0 when skipped). Live run numbers
  are re-read with `eval_summary.py` after each step; a cause that grows is investigated before
  the next step.
- A step that rests on a proposed ADR starts by getting that ADR accepted with its scope cut to
  the step.

## Baseline
Recorded 2026-11-16 from the live `state.db`, runs of 2026-10-19 to 2026-11-14:

| Track | Runs | Without escalation | Escalations | Checks answered with changes | Cost median / total |
|---|---|---|---|---|---|
| issue | 11 | 1 | 50 | 7 | $3.31 / $192 |
| review | 37 | 27 | 15 | 0 | $1.07 / $132 |

Escalations by cause: connection 21 (10 issue + 11 review), agent gave up 15, wrong or missing
repo 8, package or config 7, red check 5, setup or push 3, other 6. These are the numbers to cite;
ADR 0025's "about 17 / 7 / 5" predate them.

Known gaps, closed by `eval_summary.py` in E1:
- A recount by `ctx.review` and `-pr` key gives 8 issue / 40 review runs and 47 / 18
  escalations. The track rule isn't written down; E1 fixes one.
- 76 `escalation` cards against 65 `ESCALATED` transitions: re-escalating from `ESCALATED` writes
  no `state` event (`write_state` logs only when `from != to`).
- The 30-minute offline retry landed inside the window (`7a65a17`, 2026-11-10); connection
  escalations are not split before and after it.
- `f03726e` (2026-11-16) moved every sonnet role to opus; later cost numbers are not comparable
  with the table.
- The cause classification was done by hand; its rules aren't recorded.

## Since the baseline
Read 2026-11-30 from the live `state.db`, runs created 2026-11-15 to 2026-11-30 (by hand, until
`eval_summary.py` exists; [ADR 0029](adr/0029-self-dev-loop-and-job-knowledge-from-files.md)):
- 11 review runs, **no issue run**; the DB holds 8 issue runs in total, the last created
  2026-11-12. The Done targets below can't be measured until issue runs happen again.
- 6 escalation cards: ran out of turns 3 (`verifier` 2, `gap_hunter` 1, all on opus after
  `f03726e`), `docker pull dat/agent-base failed` 2, a Bitbucket request-send error in `MY_REVIEW`
  1 (after `7a65a17`; that row now has `prev_state = ESCALATED`).
- Mean wait for the member's answer: `pr_review` 5.8 h (31 cards; 10.0 h over 77 in the baseline
  window), `pr_ready` 9.3 h and `local_review` 2.2 h in the baseline window.
- Nothing of E0 to E4 is on `main` (`5e7acca`).

## Progress on `refactor`
Built on the `refactor` branch since 2026-12-04 ([ADR 0033](adr/0033-build-on-refactor-branch.md)).
- **E0** done: `e8fd9fb` (refiner may return no repo), `a08a573` (a stored prev is never a waiting
  state), `19a24ae` (quota fallback per track), each with a test. Watched e2e: both loopbacks printed
  `PASS:` (the issue loopback on 2026-12-05, after Sysbox was installed and dat-proxy's allowlist
  path for linked roots and the e2e boxes' memory were fixed).
- **E1**: tests green (`30e5eb9`), `eval_summary.py` and its reference output in
  [docs/eval/](eval/) (`f1812fa`), edge fixture (`a5be37f`, 60 edges), `scripts/check`
  (`78d5eac`, `a112f6b`), scripted e2e for both tracks in `crates/dat/src/flow_e2e.rs` (`598e478`).
  `cargo test -p dat` green 20 times in a row locally on 2026-12-05 after three flaky-test fixes
  (`0947000`, rekey keepalive). `scripts/check` runs in CI on every push (green since
  `b28cac5`). One rare failure of
  `update::engine::…an_owner_request_with_a_bad_source…` (1 in 30 runs) is unexplained and now
  prints the URL it saw.
- **E2** done: `d057abb` (`net.rs`: 5xx/429/send/body errors, `bkt`/`acli` network stderr and
  `docker pull` retry; 401/403 escalate with "log in again"; 45 s Bitbucket timeout; waiting
  states never escalate on a lost connection). Entry check: after `7a65a17` there were 0 auth and
  13 transport connection escalations, so auth unification stays in Later. `30c40e1` adds the
  test for a lost connection past the retry window (waiting state waits, working state escalates).
- **E3**: `fea19c1` (`verifier` 20 → 40), `9a98de0` + `30c40e1` (run preflight: repo, package,
  checkout, local `dat/*` images; a worker's images stay with its probe). The image check's
  docker call is not under test, only its decision. Cause rows below.
- **E4 spike** (2026-12-04, by reading `review_loop` in `flow.rs` at `95a78fa`, no code branch):
  - *New persisted field: yes.* The loop runs inside one `CHUNKS` step and keeps its state in
    locals across up to 2 × (`MAX_DEBATE_ROUNDS` + 1) + 3 agent calls: the round, the reviewer's
    open findings, the authors' `responses`, and after the tiebreak its decision and
    `instruction`. As a `step(…, outcome) -> Decision` per agent result, each of those becomes a
    ctx field (next to `chunk_step`), or a crash mid-loop replays it differently than today.
  - *Outcome ↔ next state 1:1: yes, trivially.* Every outcome of the loop maps to "stay in
    `CHUNKS`" (approve, open findings, tiebreak for either side) or to an escalation (still
    blocking after the tiebreak). The decisions it makes are below the state level.
  - So by the rule above the shape is wrong for this code. **Decided 2026-12-05: option (c),
    [ADR 0034](adr/0034-e4-outer-step-and-table-only.md)** (E4b and E4c only; E4a dropped). Options for that ADR: (a) `workflow` decides only state-level edges and leaves
    in-state loops like this one in effectful handlers; (b) sub-steps become persisted ctx fields
    (as `chunk_step` already is) and the table covers them; (c) keep E4 to the outer step
    (E4c's `App::step` / `waiting_for_me` / guards) and the table at the writer (E4b), and skip
    moving handler loops.
- **E4b** (`21d1f88`, `e98b1da`): `workflow.rs` holds the table (`allowed(track, from, to)`),
  checked for every state write (`save`, `finish_review`; enqueue upserts are inserts, not state
  writes). Tests panic on an illegal edge and the whole suite passes with the check on; a
  release run records `illegal_transition` and escalates with a card. Every fixture edge is
  allowed (one, PR_MONITOR → CI_WAIT, came from a member's manual MR consolidation from chat).
  Walk test (`80cd839`): every table edge has a witness (pure decision, live fixture, stop, or a
  handler named in `HANDLER_EDGES`, hand-written from reading the handlers). `7e8d441`: nothing
  enters `VERIFY` (Later row met after E4c).
- **E4c** (`3d75544`, `5e27062`, `37f4382`, `44c5c09` and the `reviews_taken` commit): pure
  `workflow::after` (outcome → next, prev, retry, waits, escalation card), `workflow::answer` (a
  card's answer → next state, answers/feedback), `workflow::reviews_taken`; an escalation's card
  and its state in one transaction; taken review submissions close in the save's transaction.
  Not done: nothing in the compiler stops a new direct `save` call; today all 6 production call
  sites are in `flow.rs`'s step, stop and poll paths.

### Accepted ADRs built on `refactor` (2026-12-05)
- **0004**: one `Suspension {kind: quota|host|escalation|check, reason, resume, since, card}` in
  the run's ctx, settled by `write_state` on every write and derived on load for older rows (the
  stored states and `prev_state` stay, ADR 0034); `HostWait` keeps only its probe schedule; the
  API's issues/issue_detail carry it and Runs › Suspended shows `kind: reason`. Packages declare
  `checks` (`plan_approve`, `local_review`, `remote_review`) over the profile's `checks_floor`,
  refused below it at `package check`, install and run time. Not built: inbox items as data
  (cards still have kinds), state names aliases (no states removed).
- **0006** (connections): `connections::resolve`, one auth order per provider (Settings →
  Connections token, else the `gh`/`glab`/`acli`/`bkt` login, else an error naming both fixes),
  used by `tracker.rs`, `vcs.rs`, `hosted_vcs.rs`, `config::provider_token`/`git_auth` and
  `dat doctor`; `dat connections --json` (whoami, GitHub `x-oauth-scopes` and the `repo` check,
  10 min cache, `--fresh`); api/Tauri/remote `connections`; chips in the Runs strip and the list
  with "Test again" in Settings › Connections. Not built: named `connections:` in the profile
  (rows are derived from the tracker and repos), MCP rows (Settings shows MCP status already),
  GitLab/Jira scope checks, the `relogin` card, the pre-run check.
- **0006** (repo tokens, Settings secrets): a repo's own token (`token_secret`/`user_secret` in
  the personal repos.yaml, values as `REPO_<NAME>_TOKEN|EMAIL` in .env) goes first via
  `connections::resolve_for_repo` for the APIs, gate tokens and Git (`git-credential --repo`);
  Settings shows secrets masked (last 4 at most) and takes tokens only in a `<dialog>` with Test
  (`connection-test`, unsaved token); Subscriptions › Delete (`credential-remove`, never the last).
- **0008, 0014, 0016** (knowledge server, first slice): crate `knowledge` (MCP server with
  `search_assets`, `get_asset`, `search_code` over a git catalogue and `git grep` of the profile
  repos' default branches, filtered by the member token's repos); gateway audit lines carry
  `assets`; `knowledge.apply` executable assets verified (SSH-signed tag, `allowed_signers`,
  `revoked`) and put in the job input at start, else the job stops; `knowledge_assets_used`
  event; `dat knowledge sync|status|serve`. Not built: team-hosted server with VC access checks,
  facts tools, vector search, indexer on a compute unit, installing hooks/MCP configs into the
  agent CLI, gateway container reaching a host-run server, 10-min profile refresh.
- **0013** (effects outbox, first slice): `effects` table (run, kind, `idem_key` UNIQUE, json,
  state pending|done|failed, attempts, next_at, last_error); `ctx.effects` enqueued by `App::save`
  (and `save_escalation`) in the state transaction; the effect runner in `serve` (`effects.rs`)
  retries with jittered backoff (30 s doubling to 30 min) and after 8 attempts marks the row failed
  with an `effect_failed` card (`retry` re-arms it). One kind moved: `tracker_comment`, the
  PR-ready comment with the PR links (single and multi-repo), checked by a `(dat ref …)` marker line
  before writing. Not built: pushes and PR create/update (they keep `intend_push`'s lease and the
  lookup by branch), review posts (`Review.posted`), cleanup as an effect kind, tracker transitions
  (no `transition` in `tracker.rs` yet).
- **0022** (routes): `route` (+ reason) in the refiner's output, `ctx.route`, `allowed_on(track,
  route, from, to)` in `App::save`; quick = the lead's light path, standard = lead + the team's
  code review, full = the team engine; promotion on diff over `max_diff_lines`, a must-read hunk
  (quick), gate rounds, a blocking finding (standard) or a member's `route: <r>` answer, never
  lower; `dat start --route`, start dialog, Runs list and run header; profile `routes:` (forbid,
  per-route `max_diff_lines`/`rounds`). Not built: chat `start_run.route`, `plan_approve: always`
  ⇒ full-only in `package check`, quick's single `code_reviewer` pass, standard's one-role review.
- **0021** (chunk lead): `chunk_lead` role (sonnet, workspace `none`) at the chunk loop's give-up
  points, actions `retry`/`route`/`reclassify`/`request_replan`/`escalate` checked by
  `lead_allows` (invariants 2, 3), 3 calls per chunk; invariant 1 (green + approved on one head);
  action, stuck point and round counters in ctx (invariant 7; the ctx save stands in for ADR
  0013's unbuilt outbox); package field `chunk_lead` (on for `team`, against the ADR's "off until
  the eval set"). Not built: `bounds.chunk_lead_calls` (a constant), reclassify shown in the
  review pack UI (it is in the plan's chunk and a `chunk_reclassified` event), the eval set.
- **0031** (posted once): `b28cac5`, `ada5a4b`, `3840a89`; the verifier's `duplicate_of: p…`
  path has its test. GitHub thread resolve is refused with a hint (GraphQL only).
- **0032** item 3 (escape metrics): `6da260d` (`pushed`, `merged` events; `eval_summary.py`
  reverts, follow-up fixes, rework, size); the Jira issue type is stored on the run's issue.
  Items 2 (turn handoff) and 4 (base failing tests) wait for their evidence conditions.
- **0029**: turns used vs `max_turns` per role (`3bf73b0`). C, D, E wait for their conditions.
- **0030** (browser check): `e3f776d`, `d2bc354`, `3840a89`, then `a561966`, `efd56a1`, `4f2daa9`:
  typed `uat:` config, trusted testing URL (CI bot author, `uat.hosts`), review-track check (once
  per pass when CI is green), issue-track `UAT`, CI flag and not-run reason in MyReview. The `uat`
  role has no Bash: it drives a Playwright MCP (`images/agent-playwright/browser.mjs`) on a context
  code sets up (listed pages only, allowed hosts, blocked hosts, `serve_at` and `rewrite` from the
  build output, splice rules with `between`), and the browser itself records `debug_check` per load;
  `judge` trusts only that. `UAT_LOCAL` after green gates serves the `build` gate's output
  (`uat.local.output`, default `dist`) on the ticket's `## Sample URLs` (on `page_hosts`); an
  unchanged build isn't checked twice. Deviations: the browser MCP runs in the job's container
  (the gateway has no browser), not from the gateway; the review-track check still holds its
  round while it runs; `UAT_LOCAL` serves only the build gate's output (a different
  `uat.local.build` is "not run"). r2b2 profile: CI bot `Secondary Automation Officer`,
  `caroda-debug` skill, debug check, both tracks; `uat.hosts` empty until decided (the links point
  at each PR's publisher sites); local mode needs the debug code and showcase host.
- **Every proposed ADR accepted** (2026-12-05). Built: **0018** slice 1 (`f7a3ba2`): rule-based
  tiers at `LOCAL_REVIEW` (`tiers.rs`), the Must-read panel, approvals refused until every
  must-read hunk is opened, `local_review_answered` (review time). Not built: trace, mutation
  evidence, tool-verified `skip` beyond whitespace, the check floor. **0035** (`f7a3ba2`,
  `3a11a90`): structure signals in the tiers (Rust, TS/JS) and the `structure_reviewer` in
  `CODE_REVIEW` (shape required, 3 kept, outside the diff = nit, `rule_key structure/…`).
  **0018** slice 2: trace (criterion → tests → hunks by blaming the branch's hunks to each
  chunk's commits; a hunk no tested chunk wrote is must-read "not explained by any test"; runs
  without chunks say "trace: not available"), the Trace and Evidence panels (latest gate result
  per repo; logs, red → green, mutation, screenshots, sample requests shown as not available).
  Not built: the `tracer` role, coverage confirmation, per-criterion test mapping, mutation testing.
  Descriptive, no code: 0002, 0005, 0010, 0012. Waiting for the evidence their rows in "Later"
  name: 0004, 0006, 0007, 0008, 0009, 0013, 0014, 0015, 0016, 0021 (lead), 0022, 0023.
  **0021** invariant 4 (`230b6b1`): tests edited after approval are reviewed again. **0024**
  (`f6846e8`): its condition was met (a read of the 237 kept findings: stale docs in 11 sales-agent
  runs, duplicated logic in 6 sales-agent and 6 video-player runs, all from reviews of others'
  PRs); reviewers give `rule_key`, `CODE_REVIEW` findings are stored, 3 runs raise a
  `guardrail_proposal` (labelled when from others' PRs), `start run` enqueues a `GUARD-` run with
  ADR 0036's baseline in its ticket.
- **0036** code side: `dat baseline check|update <rule>` (`baseline.rs`: `path:fingerprint`
  entries counted per fingerprint, fails on a new occurrence or a file grown against `--base`);
  a GUARD- PR adding `checks/baseline/*.txt` or `eslint-suppressions.json` raises one
  `cleanup_proposal` per repo and rule, `create run` enqueues a CLEANUP- run (≤ 30 occurrences),
  whose shrinking PR raises the next card. Not built: the size test in code (the agent decides).
- **0009** native parts without the server: failure-loop guard (the same call or error failing 3
  times in a job's stream → `failure_loop` event, `job_finished.loops`, a redirect line in the
  lead's next feedback after out-of-turns; no model call), and repo facts as files (a `config`/`docs`
  `rule_key` kept in 3 runs → `fact_proposal` card; `keep` appends to
  `config/local/<profile>/facts/<repo>.md`; that and `profiles/<profile>/facts/<repo>.md` reach jobs
  as `repo_facts`, cut at 8 KB). Not built: the judge, tool pruning (no per-tool stats recorded),
  design-first (workflows.md gives only an outline).
- **0023**: its context corrected (no caching mirror on `main`; `setup_host` with the app's
  login). dat-proxy serves a read-only credentialed mirror on 3129; repo `registries:` (npm,
  composer) give gate containers mirror URLs, the token stays in the proxy. Not built: boxes,
  caching, scoped-npm and composer lockfile URLs, cargo/PyPI.
- **0028** waits for its condition (a repo needing a variable `files:` can't give).
- **0017**: the worker hello carries `protocol {min, max}` and `caps` (beside the old `version`, read
  as a one-version range); both sides agree on the highest common version (`proto::Range::agree`,
  `MIN_VERSION` 6), stored on the connection; no overlap is the existing "update dat on …" mismatch.
  The paired hello, the updater's fit and `release.json`/the manifest (`proto_min`) use ranges too.
  Nothing branches on the agreed version yet: one version (6) is supported.
- **0007** step 1 (worker jobs in tmux): with tmux on the worker, an agent job's `docker run` runs
  in session `dat-job-<job>` on the `dat` tmux server (`worker/tmux.rs`), its output in
  `data/jobs/<job>/session/`; a restarted daemon follows on a job whose session lives (seq goes on,
  login read back from the container to redact, cancel = kill session + `docker rm -f`); the op's
  meta and the `status` reply (`jobs.sessions`) name the session; `dat remote serve`'s Terminals list
  jobs read-only. No tmux: plain children, a warning and a worker check row. Not followed on: jobs
  with a box shell, glob guard, MCP, Codex or the browser check (failed as before). Gates stay
  direct. Not built: one daemon, one pairing (0007 step 2, after 0025's port).
- **Settings to the mockup** (docs/ui-mockups `#s-*`, ui.md › Settings): Workspace (Member and
  Team profile cards, instant-apply Features, Repos table with inline editing; Repositories tab
  folded in; Setup check, MCP, Update dat under Maintenance), Connections table with per-row token
  forms and Add connection, Subscriptions with meters and a 24 h quota chart, Packages with a
  compact state diagram, Machines rows with Details and Add machine, Remote cards. `dat settings`
  adds member, profile source, check floor, forbidden routes, repo overrides, remote and credential
  limits. Not built: member-token expiry, jobs in use per credential, package upgrade, Variables.
- **Plan review page** (workflows.md › Plan review): the plan laid out like the code review: the
  plan and each chunk as a numbered "file", line comments, the plan reviewer's suggestions as
  editable team comments (kept = accepted), the manager's questions in a panel, Ctrl+F search,
  comment navigation, sticky verdict, phone bottom sheet; sends the same `plan_answer` JSON.
- **MCP servers and images moved**: MCP servers (status, log in, add, tools) are a Chat header
  panel (McpServers.tsx), no longer a Settings card; the doctor's image, Docker version and agent
  network rows show under Settings › Machines › local, not in Workspace › Setup check.

## Done
The refactor is done when these hold over 20 consecutive real runs after the last step
(accepted 2026-11-23). There is no time budget: progress is judged by these targets, not by dates.
- Issue runs without escalation: at least 5 of 10 (baseline 1 of 11).
- Connection escalations: at most 1 per 20 runs (baseline 21 in 48).
- Modifiability (Q5): one named change after E4, e.g. a new waiting kind or a new outer-step
  rule, touches only `workflow` and its tests.
- Self-development (ADR 0029, accepted 2026-11-30): one change to dat asked for in chat lands
  through a PR and "Update dat" without an escalation; dat's own tickets supply the issue runs.

## E0. Three behaviour fixes
Each is its own commit with a unit test; none needs the harness.
- **Wrong repo** (8 escalations). The refiner must return a repo from the list ("best guess even
  when not ready", `prompts/refiner.md:23`; `packages/opus-light/triage.md` has no such text), so
  a ticket whose repo is missing from the profile starts in a wrong one. Let it return `""`:
  `schemas/refiner.json` already accepts it, triage drops unknown repos and asks "Which repo?".
  The question also says to add a missing repo to the profile.
- **Invisible escalation.** A stored `prev` is never `WAITING_QUOTA`, `WAITING_HOST` or
  `ESCALATED`; where `App::step` would store one, it stores that state's own `prev` (the last
  non-waiting state). Test: the path error in `WAITING_QUOTA` → `retry` → quota back must end in
  `WAITING_QUOTA`'s resume state, not `ESCALATED` without a card. The 4 live rows with prev
  `ESCALATED` are all `DONE` and stay.
- **Quota fallback per track.** `WAITING_QUOTA` with no `prev` resumes `TRIAGE`; on the review
  track it resumes `REVIEW_CONTEXT`, as `waiting_for_me` already does.
- **Exit:** the three tests green under `cargo test -p dat`, and the two watched e2e runs once by
  hand.

## E1. Harness
- **Tests green.** `cargo test -p dat` fails 5 to 6 tests locally, a different set per run:
  - `stack::…leftover_gates…` and `worker::daemon::…a_restarted_daemon…` fail where `/bin/sh` is
    `dash`: the fake docker logs with `echo`, which rewrites backslashes. Use `printf '%s\n'`.
  - `update::engine` tests read "ended" before the clean-up that follows it under the state lock.
    Wait on the lock in `until_ended`.
  - Seen once each, cause unknown: `review::…manual_review_posts_once…`, a `worker::connector`
    rekey test, a `boxshell` test. Each is fixed or `#[ignore]`d with its reason.
- **`scripts/check`**, in this order: `cargo test --workspace` (default members); then
  `cargo clippy -p dat --lib --bins` as a report, not a gate (14 warnings today; don't apply
  `clippy --fix` blindly, its `cmp_owned` fix in `hosted_vcs.rs` changes the GitLab approver
  comparison and its cast removals in `boxshell/guard.rs` break other targets). No rustfmt on
  existing crates. `.github/workflows/check.yml` runs it on pull requests and pushes to `main`;
  a test that needs Docker or Sysbox the runner lacks is gated by an env var and listed in the
  script.
- **Scripted-agent e2e** (`scripts/e2e-scripted.sh {issue|review}`, or a `cargo test` in
  `crates/dat/tests/`): `FakeExecutor` returns canned role outputs from a fixture directory, the
  local tracker and local VCS hold one ticket and one PR, check answers are scripted, the local
  PR is set `MERGED` by the test. It asserts the end state (`DONE` for the issue track,
  `REVIEW_WATCH` for the review track) and no `ESCALATED` event. Own `DAT_ROOT`, no network, no
  model.
- **Edge fixture.** Every `from → to` of the `state` events in the live DB (58 distinct today),
  exported to `crates/dat/tests/fixtures/edges.txt`. It is a lower bound: events skip self-edges,
  the enqueue upserts and writes by `finish_review`; none leaves `WAITING_HOST`. E4 adds those
  edges by hand from the code.
- **`scripts/eval_summary.py`**: read-only over `data/state.db` (`file:…?mode=ro`), a window as
  arguments. Defines run (an `issues` row), track (`ctx.review` set), escalation (a `state` event
  to `ESCALATED`, plus `escalation` cards opened while already escalated), cause (regexes over
  the card's `reason`, in the script), and cost per state and role. Splits connection escalations
  by 401/403, transport and CLI failure, and before/after `7a65a17`. Its output for
  2026-10-19..2026-11-14 is committed as the reference and replaces the baseline table.
- ADR 0029: `eval_summary.py` also counts "ran out of turns" per role and model, from
  the card's reason (the `out_of_turns` event is written for `lead` only), and turns used against
  `max_turns`.
- ADR 0032: `eval_summary.py` also prints escapes (revert or follow-up fix commit within 14 days of
  a merge; rework lines between the first pushed head and the merged head, from new `pushed`
  and `merged` events), task type and size per run, and the cause rule each card matched.
- **Exit:** `scripts/check` green in CI; `cargo test -p dat` green 20 times in a row locally; both
  scripted e2e cases green; the fixture and the reference output committed.

## E2. Lost connections
Entry: E1's split. If auth (401/403) is most of the connection escalations after `7a65a17`,
ADR 0027's revisit applies and auth unification ([ADR 0006](adr/0006-connections-cli-logins-no-oauth.md))
comes back instead.
- `offline()` in `flow.rs` also counts: HTTP 5xx and 429, body-read errors, and `bkt` / `acli`
  failures whose stderr matches a network pattern (listed next to `offline()`). 401/403 never
  count; they escalate at once with "log in again" in the card.
- The Bitbucket client in `vcs.rs` gets the same 45 s timeout as `hosted_vcs.rs`.
- ADR 0029, from the cards since the baseline: a failed `docker pull`
  (`runner.rs`, a plain `ensure!` today) and request-send errors (`client error (SendRequest)`)
  count too; a state that only waits for the member (`worker_free` minus the posting states)
  keeps waiting on a lost connection and never escalates on one.
- `offline()` is a classifier, not a state, so this change lands before E4 moves `App::step`.
- **Exit:** unit tests with a fake returning a timeout, a 503, a 429 and a `bkt` network failure:
  each is retried, not escalated; a 401 escalates at once. Connection escalations in the next
  `eval_summary.py` read are watched, not gated.

## E3. The other escalation causes
Agent gave up 15, package or config 7, red check 5, setup or push 3 (baseline). From E1's output:
- Read each card of a cause. A cause seen in 3 or more runs gets one behaviour commit with a test
  that reproduces it; known first candidate: a package that fails to parse escalates mid-run, so
  validate the package when the run starts.
- "Agent gave up" is reviewed for a shared pattern before anything is built; the failure-loop
  judge (VISION.md) stays in "Later" unless the pattern is a loop.
- ADR 0029: `verifier`'s `max_turns` goes 20 → 40 first, as a config commit (2 of the 3 cards;
  the limit predates the move to opus). "Ran out of turns" is then read first (3 of the 6 cards since the baseline).
  For each card, note what the turns went on (finding the test command, the layout, a
  convention). That note decides the three job-knowledge rows in "Later".
- ADR 0032: the package check widens to a run preflight after triage (repo,
  package, images; one card, no job). If 3+ "ran out of turns" remain after `verifier` 20 → 40,
  every role gets one rerun fed the last messages of its first job (writing roles from their
  checkpoint). Failing test names on the base if 3+ red-check escalations show base failures.
- **Exit:** each cause in `eval_summary.py` has a row in this section: fixed (commit) or accepted
  (reason).

Cause rows (reference window 2026-10-19..2026-11-14, [docs/eval/](eval/)):

| Cause | Issue / review | Status |
|---|---|---|
| connection (cli, transport) | 9 / 23 | fixed: E2 `d057abb` |
| connection/auth | 0 / 0 | none in the window after the rule was tightened; 401/403 escalate at once (`d057abb`) |
| wrong or missing repo | 5 / 0 | fixed: E0 `e8fd9fb`; preflight names a repo missing from the profile (`9a98de0`) |
| package or config | 3 / 5 | fixed: preflight `9a98de0` and the existing package check before any job; the 5 `codex_model` cards were one package edit that hit 5 running runs at once, accepted (a package change is checked by `dat package-check`) |
| ran out of turns | 1 / 0 | `verifier` 20 → 40 (`fea19c1`); the turn handoff waits for 3+ cards after it (ADR 0032) |
| red check | 12 / 0 | accepted: test-first gate refusals ("new tests still pass", "guard tests fail on the current code") are the gate working; base failing test names wait for 3+ base failures (2 seen) |
| setup or push | 3 / 2 | accepted: husky pre-push without `node_modules` (1), `cannot lock ref` on fetch (2), npm/yarn install (2); none in 3 runs |
| agent gave up | 13 / 0 | read card by card: something the ticket needs wasn't there, 5 (an existing PR's code, another repo's branch, the AYM MCP 2x, refiner on a PR to continue), partly E0; no runtime or tools in the box, 4 (no `node_modules`/network, no tools, a broken `.venv`), the box setup's job (the `dat-stack-setup` skill); attempt caps, 3 cards in 2 runs (EX-26, INI-403), under the 3-run bar, so the failure-loop judge stays in Later; one empty reply. Accepted for now |
| other | 2 / 0 | accepted: an empty JSON reply (1) and a duplicate inbox id (1), each once |

## E4. Transition table and the outer step
[ADR 0003](adr/0003-deterministic-workflows-stateless-agents.md) as amended by ADR 0027,
[workflows.md](parts/workflows.md#responsibility) (its state names, routes and removed states are
the later target, not E4).

**Spike first**, on an unmerged branch: move `review_loop` (`flow.rs`) with its tiebreak tail to
the shape below. Record in this file: whether it needed a new persisted field, and whether any
`Outcome` variant maps 1:1 to one next state. Either one means the shape is wrong; stop and
revisit ADR 0027 before E4a.

Shape:
- `workflow` is a module in `crates/dat`. A source-grep test forbids `tokio`, `rusqlite`,
  `reqwest`, `std::fs`, `std::process` and `db::now` in it.
- `step(track, state, prev, facts, outcome) -> Decision`.
  `Decision { next, prev, cards_open, cards_close, ctx_patch, answers_consumed }`; its constructor
  is private to `workflow`.
- `Outcome` is what the handler observed, with `Failure { Offline, NoQuota, HostWait(cause),
  Other(String) }` built from the downcasts in `crates/dat`.
- `facts` for the outer step: `now`, `quota_available`, `review_closed`, `is_light`, the
  package id, `profile.features()`, taken reviews, `ctx.inbox`, `ctx.host_wait`,
  `ctx.offline_since`, `untouched`, the stored `prev` (no DB reload inside a decision).
- `write_state` is the single writer and takes a `Decision`. It checks `allowed(track, from,
  prev) → to` before taking the DB lock; an illegal edge in release records an
  `illegal_transition` event and escalates, in tests it fails the test.
- The table includes the edges outside `handle`: stop (any → `DONE`), enqueue (`DONE` →
  `DETECTED`), ticket edit in `poll` (`NEEDS_INFO` → `TRIAGE`), changes requested on a finished
  run (`DONE` / `ESCALATED` → `PLANNING`), and `finish_review`'s per-review writes. Tests that set
  up states with edges no handler produces use a fixture writer that skips the check.

Sub-steps:
- **E4a. Test rerouting.** Tests that compare a handler's return (about 25) go through
  `step_until`, green on the old code.
- **E4b. Table at the writer.** `allowed` from the handlers plus the list above; every fixture
  edge allowed; walk test that every table edge is produced by some `step` input.
- **E4c. The outer step.** What `App::step`, `handle`'s guards and `waiting_for_me` decide,
  including `waiting_host`'s resume and `apply_move`'s wait reset, behind one `suspend` /
  `resume` pair. Cards and ctx changes go through `Decision`, which also closes the input-side
  crash windows: `take_reviews` closing cards before the save, and `inbox_add` committing a card
  before the state.
- **Exit:** the walk test and fixture test green; `scripts/check` and the scripted e2e green; no
  call to the writer outside `workflow`'s `Decision` (compiler); the spike result recorded.

After E4, re-read `eval_summary.py` against the Done targets and decide the "Later" rows below
that name E4.

## Later, each needing evidence first
Not scheduled. Each is its own change, starts only when its entry condition holds, and is
compared against the baseline. Specs stay in these docs as proposals.

| Change | Spec | Starts when |
|---|---|---|
| Review track, planning, chunk loop, PR pipeline through `step` (old E2b to E2e) | workflows.md, ADR 0027 | a change needs to touch the decisions of 3 or more handlers, or the Done targets are not met after E4 |
| One suspension: `WAITING_QUOTA`, `WAITING_HOST`, `ESCALATED` as a `suspension` | ADR 0004 (suspension half) | a suspension defect recurs after E0, or a new waiting kind is needed. Storage is additive: keep writing the old `state` / `prev_state` for one release, so rollback is a binary swap. Readers include `styles.css`, `util.tsx`, `Reviews.tsx`, `Tickets.tsx`, `Workflows.tsx`, the e2e scripts that query `state.db` by SQL, the sandbox skill, and state names inside JSON (`host_wait.resume_state`, card bodies) |
| Show the root and profile in the app (Settings › Setup and the window title) | MANUAL.md › Run a second checkout on your real data | someone again mistakes a second checkout's test data for lost data (first seen 2026-12-07: a `refactor` app build showed e2e data, read as "no repos, lost connections") |
| Numbered migrations (`PRAGMA user_version`) | data-model.md | the first schema change. Ship the version check one release earlier, in `dat`'s open and `dat-api`'s (`api/src/lib.rs` opens read-write); refuse a higher version; back up with `VACUUM INTO`; `dat_core::schema::SCHEMA` stays the test source; pattern in `crates/org/src/db.rs` |
| Effects outbox for outbound writes | ADR 0013 (job effects cut) | a lost or doubled write is recorded, or crash-injection tests against today's guards (`intend_push`, `adopt_interrupted_push`, `finish_review`) fail. Those tests need a scripted VC fake that fails mid-call; the live DB has 0 `cleanup` rows, so `cleanup` checks need a fixture |
| Auth unification, whoami + scope test, status chip, `relogin` card | ADR 0006, connectors.md | E2's split shows auth-caused escalations. Auth sites today: `tracker.rs`, `vcs.rs`, `hosted_vcs.rs`, `config.rs` (`provider_token`, `git_auth`, `git_credential`), `settings.rs`, `gates.rs`, `profile.rs`, `main.rs` (git-credential) |
| Split `crates/dat` further (`workflow`, `worker`, `update` as crates) | [02-containers](architecture/02-containers.md) | a dependency rule needs it; then a `cargo metadata` test with today's edges as a table |
| Checks declared by packages, check floor | ADR 0004 | a package needs a check `main` hard-codes |
| Replayed eval set (`dat eval`): frozen tickets and PRs, isolated root, scripted check answers, 3 runs each | this file | built as the first part of whichever starts first: routes, `chunk_lead`, or a prompt or package comparison |
| Routes and promotion | ADR 0022 | small tickets cost at least 2× on `team` vs `opus-light` at an equal pass rate in the live history; first try picking the package at triage |
| `chunk_lead`, `plan_reviewer` | ADR 0021, workflows.md | 5 or more multi-chunk `team` runs in the live history (today: one) |
| Review tiers: `must-read` path rules first; trace, mutation, `skip` later | ADR 0018 | first record them: minutes from `local_review` shown to answered (2.2 h mean wait in `inbox` today), and CI failures or remote "changes requested" after a local approve |
| Credential-injecting proxy | ADR 0012 | a spike on request |
| Registry mirror, private registries | ADR 0023 | a repo can't install through `setup_host`; ADR 0023 is first corrected (it misdescribes `main`) |
| One compute daemon, tmux sessions for jobs | ADR 0007 | attach-to-job is asked for; worker jobs in tmux first |
| Protocol version ranges | ADR 0017 | two releases must share a machine |
| Chat: start/follow runs, answer checks, debug tools, package authoring | chat.md | one at a time, on request |
| Self-development loop: dat tickets on the issue track; the dat repo entry in the member's overlay until the team profile repo exists, then in its repo list | ADR 0029, chat.md, team.md | after E0 (the wrong-repo fix guards it) |
| Repo instructions for pipeline roles (`CLAUDE.md`, `.claude/skills` from the base branch) | ADR 0029, knowledge.md | E3's read of "ran out of turns" shows rediscovery |
| Skills for roles from package and `skills/` files; facts file per repo | ADR 0029, knowledge.md | the row above changes turns used or escalations over 10 runs |
| Browser check (`Uat`, `UatLocal`, review-track `Uat`), crawl runtimes; CI flag in `MyReview` | ADR 0030, workflows.md, runtimes.md | a repo with `uat:` needs the check: met 2026-12-02 (`integrations`, `video-player`). Start: after E4 (decided 2026-12-04) |
| `verifier` confirms review-track findings by running code in a box | ADR 0030 option 2 | a repo on the review track has `stack.agent_shell`, and the eval set shows findings a run would have settled (verifier rejections or misses) |
| Guardrail counting and proposals | ADR 0024 | a manual read of the kept findings of one repo (172 stored today, no `rule_key`) finds the same problem in 3 runs |
| Team layer additions (catalogue repo, signing, shared-machine slots) | team.md, ADR 0015/0016 | a second member installs dat |
| Knowledge server, code index, learned facts with confirmations | knowledge.md, ADR 0008/0014 | a second member installs dat, and the files of the three ADR 0029 rows are shown not to be enough (size bound hit, or search needed across repos) |
| Failure-loop judge, tool pruning, design-first package | VISION.md | E3 finds a loop pattern in "agent gave up", or the baseline shows the cost they target |
| Hash routes, navigation by intent, inbox rendered from data | ui.md | with the next UI change that touches them |
| Per-repo variables (`env`, dev-only `secret_env`, reserved names) | ADR 0028, connectors.md, runtimes.md, ui.md | a repo needs a variable its gates or box can't get from `files:`; exit checks are threat model #1 and #26 |
| `VERIFY` arm dropped | parity.md | after E4c, own behaviour commit with a rule for a stored row in `VERIFY` |
| Research items with their own conditions: flaky rerun, review address rate, second-opinion model, property-based tests, scanners as gate commands, scheduled runs, multi-repo changes, 0018 review UI | ADR 0032, [research](research/ai-software-factories-vs-dat.md) | per row in ADR 0032 |

Proposed, no condition, not planned (from [parity.md](parity.md)): `opus-light` → `light`,
always-draft PRs, exact model IDs and `effort`, CI fix → `Chunks`, Codex reviewer by default,
`api`-only DB access, chat threads in `state.db`, dropping ssh workers, `creds` subcommands,
phone tab changes, move with worktree sync.

## Superseded milestones
Other docs still say "M1" to "M8" (the rebuild's milestones) or use ADR 0026's step numbers.
Read them as:

| Old | Now |
|---|---|
| M0 skeleton and harness; ADR 0026 E0 | E1 (and E0's wrong-repo fix) |
| M1 local end to end; ADR 0026 E2, E3, E4 | E4; the rest in "Later" |
| ADR 0026 E1 connections | E2 (lost connections); auth unification in "Later" |
| M2 real connectors, review track, gateway | already on `main`; E2 for lost connections |
| M3 UI | already on `main`; changes in "Later" |
| M4 compute units | already on `main`; daemon merge in "Later" |
| M5 chat | already on `main`; additions in "Later" |
| M6 team layer | already on `main` (`org`, `relay`); additions in "Later" |
| M7 knowledge server | "Later" |
| M8 crawl runtimes and borrowed ideas | "Later" |

## Threat-model checks
Each check in [06-threat-model](architecture/06-threat-model.md) that names a mechanism from
"Later" is an exit check of that change. Checks for behaviour `main` already has (gates from the
profile, outbound writes only in allowed states, redaction, pairing scope) get a named test
before a step touches that code; the step lists the test names in its section.
