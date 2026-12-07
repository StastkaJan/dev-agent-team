# 0004. User checks declared by packages; one suspension mechanism

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
On `main`, checks are hard-coded states with one profile flag (`review_before_pr`), and three
waits (`WAITING_QUOTA`, `WAITING_HOST`, `ESCALATED`) each store their resume state differently.

## Decision drivers
- Q3 control; Q5 modifiability (a design-first package changes the plan check).
- Fewer code paths for pause and resume.

## Considered options
1. Checks configured in the package manifest; waits become one `Suspension {reason, resume}`.
2. Keep states as on `main`, add flags.
3. Fully generic workflow graph defined by packages.

## Decision
Option 1. Option 3 is more flexible but makes every package a program to review.

## Consequences
- Good: one resume path; packages turn checks on or off; inbox items are data.
- Bad: removed states need name aliases if old data is ever imported; the UI shows
  "suspended: reason" instead of distinct states.
- Revisit when: a package needs a check type the manifest can't express.

## Confirmation
State machine tests: each suspension reason resumes into its stored state; no outbound effect
while a check is open.
