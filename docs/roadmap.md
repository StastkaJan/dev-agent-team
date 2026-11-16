# Roadmap

`main` is refactored in place, one extraction at a time ([ADR 0025](adr/0025-refactor-main-in-place.md),
which supersedes the rebuild of ADR 0001). The design in these docs is the direction; this file is
the order. Every step is merged to `main` and ends in a pass/fail **exit check**. Durations are
not estimated until E1 shows the pace.

Rules for every step:
- The app stays usable daily: no second install, no fresh `state.db`, no behaviour change unless
  the step says so. Every feature of `main` is kept unless [parity.md](parity.md) lists it.
- Refactor commits and behaviour commits are separate; e2e green before and after.
- "Not worse than the baseline" means the E0 numbers, re-run on the same tickets.

## E0. Baseline and harness
- **Eval set:** 5 to 8 tickets frozen from `main`'s run history with their repo SHA and
  acceptance criteria: 4 review-track, the rest issue-track (the history of 2026-10-19 to
  2026-11-14 holds 37 review and 11 issue runs, one of them on `team`). Replayed against the
  local tracker and local VC.
- `dat eval <package>` runs the set once and records, per run: reached its end state without an
  escalation (yes/no), escalation count and reasons, cost, checks answered with "changes". The
  member labels each result pass/fail; no model judge until labels exist to calibrate one.
- `scripts/check`: `cargo fmt --check`, `cargo clippy -D warnings` at today's lint level,
  `cargo test`, and a dependency-rule test (`cargo metadata`) with the rules that hold today.
  No new lint bans on existing code; a new crate may opt into stricter lints for itself.
- Wrong-repo guard at triage (behaviour change, own commit): a run whose brief names paths that
  don't exist in the chosen repo asks "Which repo?" instead of starting the lead. About 7 of the
  65 escalations in the history were this.
- **Exit:** the set has run once on `main` for `team` and `opus-light` and the numbers are
  recorded in this repo; `scripts/check` is green in CI; breaking a dependency rule turns it red.

## E1. `crates/workflow`: pure step and transition table
[ADR 0003](adr/0003-deterministic-workflows-stateless-agents.md), [workflows.md](parts/workflows.md#responsibility).
- New crate `workflow`, depending only on `core`, no I/O: `step(run, outcome) -> Decision` and
  `allowed(track, from)`. Strict lints apply inside it.
- Moved out of `flow.rs` / `review.rs` one state at a time; the handler keeps doing the I/O and
  calls `step` for the decision. Old and new handlers coexist until the last state moves.
- Order: review track first (`REVIEW_CONTEXT`, `REVIEW_LOOP`, `MY_REVIEW`, `REVIEW_WATCH`): it is
  most of the use and the smaller file. Then the PR pipeline states, then Triage and Planning,
  the chunk loop last.
- State names, `state.db` and packages don't change in this step.
- **Exit:** every state decides through `step`; a test walks every edge of the transition table;
  `flow.rs` holds no decision logic outside tests (the handler `impl` is execute-only); sandbox
  e2e (issue and review track) green; baseline not worse.
- **Checkpoint:** after the review track is moved, if `workflow` can't stay free of I/O without
  rewriting more than half of what remains, stop and revisit ADR 0025.

## E2. Effects outbox
[ADR 0013](adr/0013-effects-outbox.md).
- Before code: ADR 0013 gets the idempotency-key formula per effect kind, the ordering rule
  (push → open PR → comment) and how an effect's result becomes an `Outcome`. Jobs are not
  effects in this step; only outbound writes are (push, PR create/update, review comments,
  tracker comments, cleanup).
- The existing `cleanup` table becomes the first effect kind; the others follow one at a time.
- **Exit:** crash-injection tests: kill between save and execute, and between execute and
  acknowledge, for a push, a PR create and a review comment; nothing is lost and nothing is
  posted twice. `worker-review-loopback-e2e.sh` green; baseline not worse.

## E3. One suspension
[ADR 0004](adr/0004-checks-in-packages-one-suspension.md), [workflows.md](parts/workflows.md#suspension).
- `WAITING_QUOTA`, `WAITING_HOST` and `ESCALATED` become a `suspension` on the run with the state
  to resume. Forward migration of `state.db`, numbered, tested on a copy of a real DB with runs
  in each of the three states.
- Escalation answer rules stay as on `main` (re-triage when nothing was built, review track
  treats text as retry, planning budget per engine): they move, they don't change.
- **Exit:** migration test passes on the copy; a run suspended before the upgrade resumes after
  it; the "invisible escalation" case (`prev_state` `ESCALATED` with no inbox card) can no longer
  be represented; baseline not worse.

## E4. Connections
[ADR 0006](adr/0006-connections-cli-logins-no-oauth.md), [connectors.md](parts/connectors.md).
- One auth resolution (secret store → vendor CLI → actionable error) used by tracker and VC
  code; Bitbucket joins the hosted VC path; a whoami + scope test with a status in Settings and
  `dat doctor`.
- Lost-connection handling moves into the one place too (about 17 of the 65 escalations in the
  history were connection errors to Bitbucket; some predate the 30-minute retry).
- **Exit:** an expired token shows `expired` before a run starts; one real ticket → PR and one
  real review per VC provider in use; no auth code left outside the connections module (grep
  test); baseline not worse.

## Later, each needing evidence first
Not scheduled. Each is its own change after E1, starts only when its entry condition holds, and
is compared against the baseline. Specs stay in these docs as proposals.

| Change | Spec | Starts when |
|---|---|---|
| Split `crates/dat` further (`worker`, `update` as crates, moved unchanged) | [02-containers](architecture/02-containers.md) | a dependency rule needs it |
| Checks declared by packages, check floor | ADR 0004 | a package needs a check `main` hard-codes |
| Routes and promotion | ADR 0022 | baseline shows small tickets cost much more on `team` than on `opus-light`, and picking the package at triage isn't enough |
| `chunk_lead`, `plan_reviewer` | ADR 0021, workflows.md | baseline has enough multi-chunk runs to compare (today: one) |
| Review tiers: `must-read` path rules first; trace, mutation, `skip` later | ADR 0018 | review time or escape rate is measured and shows the need |
| Credential-injecting proxy | ADR 0012 | the CLI spike succeeds (can run any time) |
| Registry mirror, private registries | ADR 0023 | a repo can't install through `setup_host`; ADR 0023 is first corrected (it misdescribes `main`) |
| One compute daemon, tmux sessions for jobs | ADR 0007 | attach-to-job is asked for; worker jobs in tmux first |
| Protocol version ranges | ADR 0017 | two releases must share a machine |
| Chat: start/follow runs, answer checks, debug tools, package authoring | chat.md | one at a time, on request |
| `Uat` doing real work, crawl runtimes | workflows.md, runtimes.md | a repo with `uat:` needs the check |
| Guardrail counting and proposals | ADR 0024 | a query over stored findings shows repeats |
| Team layer additions (catalogue repo, signing, shared-machine slots) | team.md, ADR 0015/0016 | a second member installs dat |
| Knowledge server, code index, learned facts | knowledge.md, ADR 0008/0014 | `/refs` + grep is shown not to be enough |
| Failure-loop judge, tool pruning, design-first package | VISION.md | baseline shows the cost they target |
| Hash routes, navigation by intent, inbox rendered from data | ui.md | with the next UI change that touches them |

## Superseded milestones
Other docs still say "M1" to "M8"; those were the rebuild's milestones. Read them as:

| Old | Now |
|---|---|
| M0 skeleton and harness | E0 (`scripts/check` only; no empty workspace) |
| M1 local end to end | E1 + E2 + E3; its new mechanisms are in "Later" |
| M2 real connectors, review track, gateway | already on `main`; E4 for connections |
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
