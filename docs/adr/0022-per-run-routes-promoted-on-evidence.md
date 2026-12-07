# 0022. Per-run routes, picked at triage and promoted on evidence

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-15
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0004](0004-checks-in-packages-one-suspension.md) (the engine is no longer fixed by the package)

## Context
The engine is chosen once at run start from the package. A one-line fix on the `team` package
still goes through scout + manager, the full chunk loop (test_author, test_reviewer, implementer,
gates, chunk_reviewer) and a CodeReview loop of at least `review.min_rounds` (2). Most of that
cost buys nothing on small tickets; the eval set has 6 small tickets out of 15. A fully generic,
package-defined graph was rejected in ADR 0004, and an agent-owned loop in ADR 0003.

## Decision drivers
- Q3 control: skipping must never skip a human check, a gate or an outbound rule.
- Cost and time per run on small tickets.
- The transition table stays pure, exhaustive and tested (ADR 0003).

## Considered options
1. A per-run `route` (`quick | standard | full`) picked at triage, checked by code, and only ever
   promoted to a heavier route when the work shows it was too light.
2. Per-stage skip flags in the package manifest.
3. Keep the engine fixed per package (today).

## Decision
Option 1. Option 2 multiplies flag combinations the table must cover and still can't react to
what the run finds; option 3 keeps paying for the full path on every ticket.

Rules:
- Triage's schema has `route` with a reason. The package lists the routes it allows
  (`routes: [quick, standard, full]`); the team profile may forbid routes (check floor). A route
  outside both is a schema rejection, not a fallback.
- The route is stored on the run; the transition table is `allowed(track, route, from)`.
- Promotion only goes heavier (`quick → standard → full`), is decided by code, and re-enters
  `Planning` keeping committed work, with the trigger as feedback. Triggers are facts, not the
  agent's opinion: diff over the route's `max_diff_lines`, on `quick` any `must-read` hunk (the
  risk-tier rules of review.md, no second rule set), gate fix rounds exhausted, or a confirmed
  blocking review finding. No heavier route allowed → escalation, as today.
- A member may force a route at start (CLI `--route`, chat `start_run.route`); a ticket with the
  plan-check label is forced to `full`. Forced routes must be allowed; promotion still applies.
- `plan_approve` exists only on `full` (the only route with a separate plan, as on `main`). A
  package or floor with `plan_approve: always` therefore allows only `full`.
- Only agent-effort stages vary by route (scout, manager, chunks, test roles, extra review rounds,
  Codex reviewer). Gates, `local_review` and the other checks of the floor, the redactor and
  "outbound only in allowed states" are the same on every route.

## Consequences
- Good: small tickets cost one lead job, gates and one review pass; the path still comes from one
  table; a wrong triage call costs money, never a skipped check.
- Bad: a promoted run pays for the discarded light attempt; thresholds need tuning; one more
  dimension in the transition table tests.
- Revisit when: the eval set shows promotions on most `quick` runs (triage is guessing badly), or
  a package needs a route the three can't express.

## Confirmation
Tests: every `(route, from)` pair walked; no route reaches `PrDraft` without the floor's checks;
a route is never lowered; each trigger promotes, and escalates when no heavier route is allowed.
Eval set: cost and time per route against the always-`full` baseline recorded at M1.
