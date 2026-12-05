# 0036. Large guardrails land as a baseline, then ratchet down

- Status: accepted
- Accepted 2026-12-05 by Jan Šťástka (directly)
- Date: 2026-12-05
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0024](0024-corrections-become-checks.md) ("clean up the existing occurrences in the
  same PR")

## Context
ADR 0024 lands each new lint or dependency rule together with the cleanup of every existing
occurrence. In a small repo that is one short PR. In a large one a rule can hit hundreds of places:
the PR breaks the route's `max_diff_lines`, mixes a config change with a mass edit, and the member
either rubber-stamps it or dismisses the proposal, which then stops that `rule_key` for good.
Source: Cloudflare's `migrate-oxlint-config` skill (github.com/cloudflare/oxlint-config): commit
a passing baseline with newly failing rules switched off, then evaluate and fix one rule per
commit, keeping a rule off when it doesn't fit.

## Decision drivers
- Q3 control: a new rule protects new code from the day it lands.
- Member time per review: the config change and the mass fix are reviewed separately.
- Bounded runs: a guardrail run fits its route like any other run.

## Considered options
1. **Small:** existing occurrences fit the route's diff limit → cleanup in the same PR (as today).
   **Large:** the rule lands with a **baseline** of today's occurrences; the check fails on any new
   one and on a baseline that grows; the cleanup follows as separate runs, one rule per PR.
2. Keep "clean up in the same PR" for every size.
3. Land the rule as a warning only until the cleanup is done.

## Decision
Option 1.
- Size test: the guardrail run counts occurrences first; over the route's `max_diff_lines`
  estimate (or `guardrails.max_inline_fixes`, default 30) means large.
- Baseline: the linter's own suppression file where it has one (ESLint bulk suppressions), else
  `checks/baseline/<rule>.txt` with one `path:fingerprint` per occurrence, read by a wrapper in the
  repo's check command. Entries may only be removed; the check fails if the file gains one.
- The baseline file is a file gates execute, so it lands in `must-read` (ADR 0018). A shrinking
  baseline is a mechanical change verified by the check and can be `skip`.
- Cleanup: the same run raises a `cleanup_proposal` (create issue · dismiss) for the baseline;
  each cleanup run takes one rule, fixes a bounded slice and removes those entries.
- A rule that turns out wrong for the repo is switched off with a reason; that is a lint-config
  edit and lands in `must-read`.

Option 2 is what makes large proposals get dismissed. Option 3 lets new occurrences in while the
cleanup waits, so the count can grow and the rule never bites.

## Consequences
- Good: rules land in any repo size; new code is protected at once; each PR reviews one thing.
- Bad: baseline files to maintain; a fingerprint scheme for linters without suppression files;
  an old occurrence that moves may look new (fingerprint by rule + normalized line text, not line
  number).
- Revisit when: baselines stop shrinking (cleanup proposals dismissed), or moved code keeps
  tripping the check.

## Confirmation
- Tests: a guardrail over the limit produces a baseline commit and a `cleanup_proposal`; adding a
  new occurrence fails the check; adding a line to the baseline fails the check; removing a fixed
  occurrence and its entry passes.
- dat repo: `AGENTS.md` corrections ladder names the baseline option.
