# Roadmap

`main` is refactored in place, one extraction at a time ([ADR 0025](adr/0025-refactor-main-in-place.md),
which supersedes the rebuild of ADR 0001; step order from [ADR 0026](adr/0026-step-order-connections-first.md)). The design in these docs is the direction; this file is
the order. Every step is merged to `main` and ends in a pass/fail **exit check**. Durations are
not estimated until E2 shows the pace.

Rules for every step:
- The app stays usable daily: no second install, no fresh `state.db`, no behaviour change unless
  the step says so. Every feature of `main` is kept unless [parity.md](parity.md) lists it.
- Refactor commits and behaviour commits are separate. An extraction commit doesn't edit the
  assertions of an existing test; a test that must change shape moves in an earlier commit that
  is green on the old code.
- A step is verified by deterministic checks (tests, the scripted sandbox e2e), not by model-run
  statistics: 11 issue runs can't show a 1-in-10 regression. The live numbers below are watched
  after each step, not used as a gate.
- A fix to a state that is being moved lands after the move, in `workflow`, or blocks the move.
- A step that rests on a proposed ADR starts by getting that ADR accepted with its scope cut to
  the step.

## E0. Baseline and harness
**Baseline (recorded 2026-11-16 from the live `state.db`, runs of 2026-10-19 to 2026-11-14,
by a read-only query over its `issues`, `events` and `inbox` tables):**

| Track | Runs | Without escalation | Escalations | Checks answered with changes | Cost median / total |
|---|---|---|---|---|---|
| issue | 11 | 1 | 50 | 7 | $3.31 / $192 |
| review | 37 | 27 | 15 | 0 | $1.07 / $132 |

Escalations by cause: connection 21 (10 issue + 11 review), agent gave up 15, wrong or missing
repo 8, package or config 7, red check 5, setup or push 3, other 6. E0 adds that query as `scripts/eval_summary.py`. Re-run it after each
step over the runs since that step; a cause that grows is investigated before the next step.

Work:
- `scripts/sandbox-e2e.sh {issue|review}`: the `dat-sandbox-e2e` skill as a script with an
  asserted end (`DONE` / `REVIEW_WATCH`, no `ESCALATED` state event), in its own `DAT_ROOT`.
- `scripts/check` and `.github/workflows/check.yml` (pull requests and pushes to `main`,
  default members only). Measured on `main` 2026-11-16:
  - clippy: 14 warnings in `dat`'s non-test code, 45 more in its test targets and one
    deny-level error there (`remote_cli.rs`, non-octal permissions). Gate non-test code first.
    Don't apply `clippy --fix` blindly: its `cmp_owned` fix in `hosted_vcs.rs` (GitLab approver
    id) changes the result, and its cast removals in `boxshell/guard.rs` break other targets.
  - rustfmt: 131 files differ. Not checked on existing crates; `cargo fmt --check -p <crate>`
    only for crates created from E2 on.
  - `cargo test -p dat`: 5 to 6 tests fail locally, a different set per run. Causes found:
    `stack::…leftover_gates…` and `worker::daemon::…a_restarted_daemon…` always fail where
    `/bin/sh` is `dash`, because the fake docker logs with `echo`, which rewrites backslashes
    (use `printf '%s\n'`); `update::engine` tests read "ended" before the clean-up that
    follows it under the state lock (wait on the lock in `until_ended`). Seen once each, cause
    unknown: `review::…manual_review_posts_once…`, a `worker::connector` rekey test, a
    `boxshell` test. Each is fixed or marked `#[ignore]` with its reason before
    `scripts/check` can gate anything.
  - dependency-rule test (`crates/dat/tests/deps.rs` over `cargo metadata`): today's edges as a
    table (crate → allowed workspace deps), plus `dat-workflow → dat-model` only, so E2
    inherits it. A unit case feeds it a forbidden edge and expects failure.
- Numbered migrations: `PRAGMA user_version` in `dat`'s DB open, today's schema as version 1
  (`db.rs` is `CREATE TABLE IF NOT EXISTS` plus ignored `ALTER`s). `state.db` is copied to
  `state.db.v<N>` before a migration runs.
- Characterisation data: every `from → to` of the `state` events in the live DB, exported to a
  fixture. E2's table must allow all of them.
- Threat-model tests for behaviour `main` has: for gates from the profile, outbound writes only
  in allowed states, redaction and pairing scope, name the existing test or write it.
- Wrong-repo escalations (behaviour change, own commit): the refiner must return a repo from
  the list ("best guess" in `prompts/refiner.md` and `packages/opus-light/triage.md`), with no
  checkout, so a ticket whose repo is missing from the profile starts in a wrong one. Let it
  return `""`: `triage` already turns an unknown repo into the "Which repo?" question, which
  should also say to add a missing repo to the profile. A path check at triage isn't
  possible (no checkout yet).
- **Exit:** `scripts/check` green in CI on two consecutive runs; both sandbox e2e scripts exit 0;
  the edge fixture and the baseline table are committed.

Not in E0: a replayed eval set (`dat eval`). It is a subsystem of its own (frozen repos, PR
fixtures for the review track, scripted check answers) and refactor steps don't need it; it is
in "Later" for the first change that compares prompts or packages.

## E1. Connections
First because it is the largest measured failure (21 of 65 escalations) and depends on no other step.
[ADR 0006](adr/0006-connections-cli-logins-no-oauth.md), [connectors.md](parts/connectors.md).
- One auth resolution (secret store → vendor CLI → actionable error) used by tracker and VC
  code; Bitbucket joins the hosted VC path; a whoami + scope test with a status in Settings and
  `dat doctor`.
- Lost-connection handling moves into the one place too (about 17 of the 65 escalations in the
  history were connection errors to Bitbucket; some predate the 30-minute retry).
- **Exit:** an expired token shows `expired` before a run starts; one real ticket → PR and one
  real review per VC provider in use; no auth code left outside the connections module (grep
  test); connection escalations per 20 real runs lower than the baseline's (21 in 48).

## E2. `crates/workflow`: pure step and transition table
[ADR 0003](adr/0003-deterministic-workflows-stateless-agents.md), [workflows.md](parts/workflows.md#responsibility)
(its state names, routes and removed states are the later target, not E2).

Shape on `main`'s types:
- `dat-core` has I/O (`rusqlite`, filesystem), so `IssueState` and the types `step` needs move
  to a new serde-only crate `dat-model`; `dat-core` re-exports them. `dat-workflow` depends on
  `dat-model` only; the dependency test also forbids `tokio`, `rusqlite`, `reqwest`, `std::fs`
  and `std::process` in it.
- `Ctx` stays in `crates/dat`. Per state: `step(state, prev, facts, outcome) -> Decision
  { next, prev }`, where `facts` is a small struct of what that decision reads and `outcome` is
  what the handler observed. No `effects` in `Decision` until E4.
- Handlers return an `Outcome`, not an `IssueState`: only `workflow` can name the next state, so
  "execute-only" is checked by the compiler. Loops inside a handler (chunk sub-steps, review
  rounds, gate fix rounds) count as decisions and get their own `step` functions.
- `Track` is derived from `ctx.review`. `allowed(track, from)` is first written down from the
  handlers, including the cross-state edges; `save` debug-asserts it on every write.

Sub-steps, each merged on its own with `scripts/check` and the sandbox e2e of the touched track:
- **E2a. The outer step.** What `App::step`, `handle`'s guards and `waiting_for_me` decide for
  every state: review verdict shortcuts, error → `WAITING_QUOTA` / `WAITING_HOST` / `ESCALATED`,
  offline retry, closed PR, answer rules, the `prev_state` rule. The three waiting states are
  wrapped as they are; E3 later changes only this function.
- **E2b. Review track** (`REVIEW_CONTEXT`, `REVIEW_LOOP`, `MY_REVIEW`, `REVIEW_WATCH`), posting
  left as it is. Plus a spike: one chunk-loop sub-step (gate fix rounds) moved, to meet the hard
  case before the checkpoint.
- **Checkpoint** after E2b, countable: non-test lines changed in `flow.rs` / `review.rs` per
  state moved, and existing tests whose assertions had to change. If the spike needed more than
  **(confirm)** 300 changed lines or any changed assertion, stop and revisit ADR 0025.
- **E2c. Triage, planning, plan review, local review, code review.**
- **E2d. Chunk loop.**
- **E2e. PR pipeline** (`PR_DRAFT`, `CI_WAIT`, `UAT`, `PR_READY`, `PR_MONITOR`): decisions only;
  the outbound calls stay untouched until E4 so they are restructured once.

State names, `state.db` and packages don't change in E2. `VERIFY` keeps its arm; dropping it is
a separate behaviour commit after E2, with a rule for a stored row in `VERIFY`.

- **Exit:** no function outside `#[cfg(test)]` in `flow.rs` or `review.rs` returns `IssueState`
  (grep test in `scripts/check`); every edge in the E0 fixture is allowed by the table; every
  table edge is produced by some `step` input and every edge `step` can produce is in the table
  (walk test); both sandbox e2e scripts and `worker-loopback-e2e.sh`,
  `worker-review-loopback-e2e.sh` exit 0.

## E3. One suspension
[ADR 0004](adr/0004-checks-in-packages-one-suspension.md), [workflows.md](parts/workflows.md#suspension).
- Entry: ADR 0004 split; its suspension half accepted, package-declared checks stay proposed.
- `WAITING_QUOTA`, `WAITING_HOST` and `ESCALATED` become a `suspension` on the run with the state
  to resume. Only E2a's function changes. Forward migration of `state.db`, tested on a copy of a
  real DB plus fixtures for the nested cases: escalated out of `WAITING_HOST` with `host_wait`
  set; escalated out of `WAITING_QUOTA`; `WAITING_QUOTA` with `prev_state` NULL (falls back to
  `TRIAGE`); `ESCALATED` with an open card and with none.
- Readers of the three state names are in scope: `crates/api/src/db.rs`, `app/src/types.ts`,
  `Workflows.tsx`, `IssueDetail.tsx`, `worker/cli.rs`, `host.rs`, the e2e scripts. For one
  release `api` keeps reporting the three old names, derived from the suspension.
- Escalation answer rules stay as on `main` (re-triage when nothing was built, review track
  treats text as retry, planning budget per engine): they move, they don't change.
- **Exit:** migration test passes on the copy; a run suspended before the upgrade resumes after
  it; the "invisible escalation" case (`prev_state` `ESCALATED` with no inbox card) can no longer
  be represented; restoring `state.db.v<N>` with the previous binary works (documented, tried once).

## E4. Effects outbox (conditional)
[ADR 0013](adr/0013-effects-outbox.md).
- Entry: no lost or doubled outbound write is recorded in the history, and `main` has crash
  guards (`intend_push`, `adopt_interrupted_push`, `finish_review` in one transaction). So E4
  is done only if E2e shows those guards are hard to keep once decisions are split from the
  calls; the PR pipeline's calls are then restructured once, into effect form. Else it is skipped.
- Before code: ADR 0013 is accepted with job effects cut from its scope, and gets the idempotency-key formula per effect kind, the ordering rule
  (push → open PR → comment) and how an effect's result becomes an `Outcome`. Jobs are not
  effects in this step; only outbound writes are (push, PR create/update, review comments,
  tracker comments, cleanup).
- The existing `cleanup` table becomes the first effect kind, with a migration; the others
  follow one at a time.
- **Exit:** crash-injection tests: kill between save and execute, and between execute and
  acknowledge, for a push, a PR create and a review comment, against a scripted VC fake that
  fails mid-call; nothing is lost and nothing is posted twice. Pending `cleanup` rows from a
  copy of a real DB run after the upgrade. `worker-review-loopback-e2e.sh` green

## Later, each needing evidence first
Not scheduled. Each is its own change after E2, starts only when its entry condition holds, and
is compared against the baseline. Specs stay in these docs as proposals.

| Change | Spec | Starts when |
|---|---|---|
| Split `crates/dat` further (`worker`, `update` as crates, moved unchanged) | [02-containers](architecture/02-containers.md) | a dependency rule needs it |
| Checks declared by packages, check floor | ADR 0004 | a package needs a check `main` hard-codes |
| Routes and promotion | ADR 0022 | the eval set shows small tickets cost at least 2× on `team` vs `opus-light` at an equal pass rate; first try picking the package at triage |
| Replayed eval set (`dat eval`): frozen tickets and PRs, isolated root, scripted check answers, 3 runs each for the spread | this file, E0 note | the first change below that compares prompts, roles or packages |
| `chunk_lead`, `plan_reviewer` | ADR 0021, workflows.md | 5 or more multi-chunk `team` runs in the live history (today: one) and the eval set exists |
| Review tiers: `must-read` path rules first; trace, mutation, `skip` later | ADR 0018 | first record them: minutes from `local_review` shown to answered (in `inbox` today: 2.2 h mean wait), and CI failures or remote "changes requested" after a local approve |
| Credential-injecting proxy | ADR 0012 | not needed by any step; a spike on request |
| Registry mirror, private registries | ADR 0023 | a repo can't install through `setup_host`; ADR 0023 is first corrected (it misdescribes `main`) |
| One compute daemon, tmux sessions for jobs | ADR 0007 | attach-to-job is asked for; worker jobs in tmux first |
| Protocol version ranges | ADR 0017 | two releases must share a machine |
| Chat: start/follow runs, answer checks, debug tools, package authoring | chat.md | one at a time, on request |
| `Uat` doing real work, crawl runtimes | workflows.md, runtimes.md | a repo with `uat:` needs the check |
| Guardrail counting and proposals | ADR 0024 | a manual read of the kept findings of one repo (172 stored today, no `rule_key`) finds the same problem in 3 runs |
| Team layer additions (catalogue repo, signing, shared-machine slots) | team.md, ADR 0015/0016 | a second member installs dat |
| Knowledge server, code index, learned facts | knowledge.md, ADR 0008/0014 | `/refs` + grep is shown not to be enough |
| Failure-loop judge, tool pruning, design-first package | VISION.md | baseline shows the cost they target |
| Hash routes, navigation by intent, inbox rendered from data | ui.md | with the next UI change that touches them |
| No condition yet, not planned: `opus-light` → `light`, always-draft PRs, exact model IDs and `effort`, CI fix → `Chunks`, Codex reviewer by default, `api`-only DB access, chat threads in `state.db`, dropping ssh workers, `creds` subcommands, phone tab changes, move with worktree sync | [parity.md](parity.md) | someone asks for one |

## Superseded milestones
Other docs still say "M1" to "M8"; those were the rebuild's milestones. Read them as:

| Old | Now |
|---|---|
| M0 skeleton and harness | E0 (`scripts/check` only; no empty workspace) |
| M1 local end to end | E2 + E3 (+ E4); its new mechanisms are in "Later" |
| M2 real connectors, review track, gateway | already on `main`; E1 for connections |
| M3 UI | already on `main`; changes in "Later" |
| M4 compute units | already on `main`; daemon merge in "Later" |
| M5 chat | already on `main`; additions in "Later" |
| M6 team layer | already on `main` (`org`, `relay`); additions in "Later" |
| M7 knowledge server | "Later" |
| M8 crawl runtimes and borrowed ideas | "Later" |

## Threat-model checks
Each check in [06-threat-model](architecture/06-threat-model.md) that names a mechanism from
"Later" is an exit check of that change. Checks for behaviour `main` already has (gates from the
profile, outbound writes only in allowed states, redaction, pairing scope) need a test on `main`
before an extraction touches that code, and stay green through E1 to E4.
