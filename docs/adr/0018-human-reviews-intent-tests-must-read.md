# 0018. The member reviews intent, tests and must-read hunks; machines review the rest

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-10
- Deciders: Jan Šťástka (agent-drafted)
- Amended by: [0039](0039-guided-review-steps-function-snippets.md) (`skip` may rest on narrow
  syntactic checks instead of a tool run; escapes counted per skip rule)

## Context
Agents write more code than a member can read line by line. Reviewing everything means either
rubber-stamping or becoming the bottleneck. Approval at `local_review` is where accountability
for pushed code sits, so what the approval covers must be explicit.

## Decision drivers
- Q3 control: nothing risky is pushed without the member having seen it.
- Q0 outcome: reviews catch real problems, not noise.
- Member time per review.

## Considered options
1. Member reviews intent (plan/spec), the trace, tests and rule-based `must-read` hunks, with
   verified findings and an evidence pack; other hunks are `skim` or tool-verified `skip`.
2. Member reviews the full diff (as on `main`).
3. AI review only; member approves on summaries.

## Decision
Option 1. Option 2 doesn't scale with agent output; option 3 removes the human from the decisions
that matter.

## Consequences
- Good: review effort goes where errors are expensive; approval has a defined meaning (every
  `must-read` hunk opened); evidence replaces mental re-execution.
- Bad: a wrong tier rule hides a real change in `skim`/`skip`; mutation testing and tracing add
  minutes and tooling per language; members may over-trust the tiers.
- Mitigation for the bad: `skip` only for tool-verified mechanical changes; moving paths out of
  `must-read` only via the team check floor; escaped problems are measured per package and repo.
- Revisit when: escape rate from `skim` hunks is measurably higher than from `must-read` ones,
  or review time doesn't drop.

## Confirmation
Tests: approval missing a `must-read` hunk id is refused; a deleted assert, a lockfile change and
an untraced hunk each land in `must-read`. Eval set records review time and escapes per tier.
