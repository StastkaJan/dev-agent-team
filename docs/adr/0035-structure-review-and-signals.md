# 0035. Structure gets its own reviewer and rule-based signals

- Status: accepted
- Accepted 2026-12-05 by Jan Šťástka (directly)
- Date: 2026-12-05
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0018](0018-human-reviews-intent-tests-must-read.md) (findings rule, `must-read` rules)

## Context
ADR 0018 keeps only findings that cite `file:line` and give a concrete failing input. That filters
noise well, but structural decay never has a failing input: a file growing past 1,000 lines, a
special-case `if` pushed into a shared flow, an `any` cast to silence the compiler. Each one works,
passes gates and review, and the next agent copies it (ADR 0024). Over many runs the repo gets
harder for agents and members alike, and nothing in the review pack shows it.
Source: Cursor's `thermo-nuclear-code-quality-review` skill (github.com/cursor/plugins,
cursor-team-kit), which reviews for exactly this: file size thresholds, ad-hoc conditionals,
type escape hatches, and a "delete complexity, don't move it" bias.

## Decision drivers
- Q0 outcome: repos stay workable for agents after hundreds of runs, not just after one.
- Member time per review: structure must not turn into forty style opinions.
- Q3 control: what a tool can measure is measured, not left to a model (ADR 0024).
- Bounded runs: a reviewer must not grow a ticket into a refactor of the codebase.

## Considered options
1. Rule-based **structure signals** per hunk, plus a `structure_reviewer` role with its own
   evidence rule. Restructuring inside the diff is a finding; restructuring outside it goes to the
   nit backlog / `cleanup_proposal`.
2. Fold structure into the existing reviewers' prompt; keep the failing-input rule.
3. Hard gates on the signals (file over N lines fails the run).

## Decision
Option 1.
- **Signals**, computed by code when the run enters `local_review`, each putting the hunk in
  `must-read` with the signal as its reason: a file crossing `structure.max_file_lines` (default
  1000) from below; a new type escape (TS `any`, `as unknown as`, `@ts-expect-error`; Rust
  `unsafe`); nesting deeper than `structure.max_nesting` (default 4) introduced by the hunk.
  Thresholds are repo settings. Start with Rust and TS/JS; other languages get no signals until
  added, shown as "structure signals: not available" in the pack.
- **`structure_reviewer`** (mode `ro`, fresh context, on the same model and effort as the other
  reviewers) gets the diff and the signals. Its findings cite `file:line` and give the **simpler
  shape**: what the code should look like and what disappears (branches, helpers, modes, lines).
  The verifier confirms the claim against the code (the complexity exists, the proposed shape
  fits the surrounding code) instead of a failing input. Kept findings use category `structure`
  in `rule_key`, so repeats feed `guardrail_proposal`.
- **Bounds:** at most 3 kept structure findings per round, ranked by what they delete. A finding
  whose fix reaches code outside the diff is stored as a nit and goes to the nit backlog, never
  blocks the run.

Option 2 lets the failing-input rule silently drop every structural finding, or relaxes it for all
reviewers and brings the noise back. Option 3 blocks valid changes (a generated table, a parser
that is long for a reason) and the escape becomes a suppression nobody reads.

## Consequences
- Good: structural decay shows up per run, where it is cheapest to fix; signals cost no tokens;
  repeated structure findings turn into lint or dependency rules through ADR 0024.
- Bad: one more reviewer job per round (quota, minutes); "simpler shape" is a judgment the
  verifier can get wrong; per-language signal code.
- Revisit when: structure findings are dismissed more than half the time (`finding_dismissed`
  per role), or the eval set shows no change in later runs' review rounds per repo.

## Confirmation
- Tests: a hunk taking a file from 990 to 1010 lines, a new `as any` and a new 5-deep nesting each
  land in `must-read` with their signal; a file already over the threshold does not re-trigger.
- A structure finding without a proposed shape fails the reviewer schema.
- A structure finding whose fix touches a file outside the diff is stored as a nit (test).
- Eval set: dismissal rate and kept count per round for `structure_reviewer`.
