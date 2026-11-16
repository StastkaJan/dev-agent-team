# 0026. Step order: connections first, outbox only if needed

- Status: accepted
- Accepted 2026-11-16 by Jan Šťástka (directly: "do what you think is worth it", on the
  recommendation below)
- Date: 2026-11-16
- Deciders: Jan Šťástka (agent-drafted)
- Amends: the step order in [0025](0025-refactor-main-in-place.md); its decision to refactor in place stands

## Context
ADR 0025 ordered the steps: workflow extraction, effects outbox, one suspension, connections.
Two fresh reviews of that roadmap and the baseline measured the same day disagree with the order:
- Connection errors are the largest escalation cause in the history: 21 of 65 (10 issue-track,
  11 review-track). The connections step touches `tracker.rs`, `vcs.rs`, `hosted_vcs.rs` and
  config, and depends on no other step.
- No lost or doubled outbound write is recorded, and `main` has crash guards for pushes and
  review posting. The outbox has no measured defect behind it, which ADR 0025 itself requires of
  new mechanisms.
- The suspension has one: runs with `prev_state` `ESCALATED` and no inbox card.
- Doing the outbox between the extraction and the PR pipeline would restructure the outbound
  handlers twice.

## Considered options
1. Keep ADR 0025's order.
2. Connections first; then extraction; then suspension; outbox last and conditional.
3. Drop the outbox.

## Decision
Option 2. Roadmap numbering from now on:

| Step | Was in ADR 0025 |
|---|---|
| E0 baseline and harness | 0 |
| E1 connections | 4 |
| E2 `crates/workflow` (E2a to E2e) | 1 |
| E3 one suspension | 3 |
| E4 effects outbox, only if E2e shows the existing guards are hard to keep | 2 |

Also amended: E0 records the baseline from the live run history (`scripts/eval_summary.py`)
instead of a replayed eval set, and steps are gated by deterministic checks, not model-run
statistics; the replayed set waits for the first change that compares prompts or packages.

## Consequences
- Good: the first step after the harness removes the most frequent interruption; the riskiest
  code (outbound writes) is restructured at most once.
- Bad: `flow.rs` stays as it is for one step longer.
- Revisit when: E1 turns out to need decisions that live in `flow.rs` handlers (then do E2a
  first).

## Confirmation
E1's exit: connection escalations per 20 real runs lower than the baseline's.
