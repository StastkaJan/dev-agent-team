# 0027. Measured fixes first; extraction gated on fakes, decisions carry their writes

- Status: accepted
- Accepted 2026-11-23 by Jan Šťástka (directly, with the Done targets; no time budget)
- Date: 2026-11-23
- Deciders: Jan Šťástka (agent-drafted from the plan audit of 2026-11-16)
- Amends: the step order of [0026](0026-step-order-connections-first.md), the order and
  confirmation of [0025](0025-refactor-main-in-place.md), and the `Decision` signature and
  dependency rule of [0003](0003-deterministic-workflows-stateless-agents.md). The decision to
  refactor `main` in place (0025) stands.

## Context
Four independent reviews (codebase fit, design, implementation readiness, scope) of the roadmap,
ADR 0025 and ADR 0026 against `main` at `f03726e`, rechecked at `5c0429b`. Main findings:

**The steps don't aim at the measured causes.**
- E1 (connections) unifies auth, but the 21 "connection" escalations are lost connections, and
  no auth-caused escalation is recorded. On `main`, `offline()` in `flow.rs` counts only
  `reqwest` connect and timeout errors. A `bkt` or `acli` failure (Bitbucket, Jira), a 5xx, a
  429 or a body-read error escalates at once, and the Bitbucket client (`vcs.rs`,
  `reqwest::Client::new()`) has no timeout; the hosted client has 45 s.
- The 30-minute retry landed in `7a65a17` on 2026-11-10, inside the baseline window
  (2026-10-19 to 2026-11-14). The baseline doesn't split before and after it.
- 30 of 65 escalations have no step: agent gave up 15, package or config 7, red check 5, setup
  or push 3. E2 to E4 change no behaviour, so they move none of these.
- E3's one defect, the invisible escalation, is a small fix today. The path: an error in
  `WAITING_QUOTA` saves `ESCALATED` with prev `WAITING_QUOTA`; `retry` saves `WAITING_QUOTA`
  with prev `ESCALATED`; quota returns, the run goes to `ESCALATED` with no card and waits
  forever. Also, `WAITING_QUOTA` with no prev falls back to `TRIAGE` on the review track too.
- E4 has no measured defect, and a lost write leaves no event, so the history can't show one.

**E1 is not independent of E2.** The offline retry lives in `App::step`, the function E2a moves.
That is ADR 0026's own revisit condition.

**E2's shape fights the handlers.**
- Handlers open inbox cards, close cards and change ctx per branch before they return. With no
  effects in `Decision`, a handler still has to know the next state, so `Outcome` becomes a
  renamed `IssueState`.
- Decisions arrive as errors: `bail!`, `NoQuota`, `host::wait_cause`, `reqwest::Error`, sorted
  by downcasts in `App::step`. A `workflow` without `reqwest` needs a typed error class.
- State is written outside `save`: `finish_review` calls `write_state` per posted review; the
  enqueue upserts in `flow.rs` and `review.rs` set `DETECTED` by SQL with no event; stop writes
  `DONE` from any state; `poll` writes `NEEDS_INFO → TRIAGE` keeping `prev`. E2b's "posting
  left as it is" can't meet "no function returns `IssueState`".
- Loop state (`findings`, `round`, `attempt`, `responses`) lives in locals. A pure step per loop
  either stays an unenforced helper or needs persisted fields, which E2 forbids. The planned
  spike (`green_fix`) is the one loop with no carried data; `review_loop` is the hard case.
- About 25 test assertions compare a handler's return to an `IssueState`, and 21 tests `save`
  edges no handler produces. "No edited assertions" and "any changed assertion → stop" trip on
  the first extraction.
- A `debug_assert` in `save` panics while the DB mutex is held and poisons it; release builds
  skip the check.
- The exit grep matches `parse_state` and `load`, which must stay, and misses `finish_review`,
  which takes the state as a parameter.

**The gates are not deterministic.** The sandbox e2e and both loopback scripts run real Haiku
jobs. The loopback scripts exit 0 with "skipped" unless `DAT_WORKER_E2E=1` /
`DAT_WORKER_REVIEW_E2E=1`. E1's exit ("per 20 real runs lower") is a statistic, against the
roadmap's own rule. The issue sandbox can't reach `DONE` without a scripted merge.

**Migration mechanics.** A file copy of a WAL database can be torn. `dat-api` opens `state.db`
read-write itself and checks no version, so an older app writes into a migrated DB. Restoring an
old DB forgets what was posted since (dedupe is in ctx), so a rollback can post twice.

**No end.** Exits are per step; nothing says when the refactor is done or stops.

## Considered options
1. Keep ADR 0026's order and fix the wording.
2. Measured fixes first, then a harness on fakes, then one extraction (transition table and the
   outer step) with decisions that carry their in-transaction writes; the rest conditional,
   against written done targets.
3. Stop the structural refactor; do only measured fixes.

## Decision
Option 2. The roadmap is renumbered:

| Step | Content | Was |
|---|---|---|
| E0 | Three behaviour fixes: wrong repo, invisible escalation, review-track quota fallback | part of E0 |
| E1 | Harness: tests green, `scripts/check`, scripted-agent e2e, edge fixture, `eval_summary.py` | E0 |
| E2 | Lost connections: classify, retry what is transient, Bitbucket timeout | E1, narrowed |
| E3 | The other escalation causes, one behaviour commit per recurring cause | new |
| E4 | Transition table asserted at the single writer, and the outer step (old E2a) | E2a |
| Later | E2b to E2e, one suspension, effects outbox, auth unification | E2b–E2e, E3, E4, E1 |

Shape of the extraction (amends ADR 0003's `Decision { next, effects, events }` and "depends
only on `core`"):
- `Decision { next, prev, cards_open, cards_close, ctx_patch, answers_consumed }`, applied in
  the same transaction as the state write. These are local writes, not the outbox.
- `Outcome` carries a typed `Failure { Offline, NoQuota, HostWait(cause), Other(String) }`; the
  downcasts stay in `crates/dat` and build it.
- `workflow` starts as a module inside `crates/dat` with a source-grep test (no `tokio`,
  `rusqlite`, `reqwest`, `std::fs`, `std::process`, `db::now`). It becomes a crate when a
  dependency rule needs it. `now` is a field of `facts`.
- The writer takes only a `Decision` whose constructor is private to `workflow`. That is the
  compiler check; the "no function returns `IssueState`" grep goes.

Gates are deterministic: `cargo test` and a scripted-agent e2e on `FakeExecutor` with canned role
outputs. The live sandbox and loopback scripts are watched signals, run with their env vars set;
they pass on their `PASS:` line, not on exit 0.

## Consequences
- Good: the first three steps act on 8 + 21 + up to 30 measured escalations; the structural step
  comes after a baseline that can show whether anything moved.
- Good: the extraction's shape is tested on the hard loop before it is merged, and the type
  check replaces a grep that could pass meaninglessly.
- Bad: the structural refactor may stop after E4; `flow.rs` keeps most handlers as they are.
  ADR 0025's modifiability driver (Q5) is then met for the outer step only.
- Bad: a third renumbering; other docs' step names change again.
- Follow-up: ADR 0006 stays proposed and is not needed by E2. ADR 0004's suspension half and
  ADR 0013 wait for their conditions in "Later". The Done targets were accepted with this ADR;
  there is no time budget.
- Revisit when: E2's classification shows auth (401/403) causes most connection escalations
  after the retry commit; then auth unification comes back as a step.

## Confirmation
E0 to E3: their unit tests and the scripted e2e green, and `eval_summary.py` over the runs since
each step. E4: the review-loop spike result recorded before E4 merges.
