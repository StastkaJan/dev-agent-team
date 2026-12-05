# 0024. Agent corrections become deterministic checks before prose

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-15
- Deciders: Jan Šťástka (agent-drafted)

## Context
Agents copy whatever the codebase shows them. A workaround, a deprecated call or a comment
justifying a quick fix becomes "the established pattern" and spreads. Today a correction lands
as prose: a line in `AGENTS.md`, a learned fact (knowledge.md), or a review finding that is
fixed once. Prose is not reproducible and can't be enforced. Agents also over-generalise one
correction into a hard rule, or write comments to argue their way out of it. This applies to
building dat itself and to the repos dat works on. Source: Lauren Tan, "All Code Is Slop
(Except Mine)", AI Engineer 2026-11-14, whose team reports 11k agent PRs/month with about 0.5%
reverts on this approach.

## Decision drivers
- Q0 outcome: fewer repeated findings per repo; review time drops as checks absorb them.
- Q3 control: whatever a check enforces no longer depends on an agent reading a rule.
- Q5 modifiability: rules live where they run, next to the code they constrain.

## Considered options
1. Ladder per correction: make it impossible in code (API, types, module/directory boundary)
   → lint or dependency rule whose message names the fix, with existing occurrences cleaned up
   in the same change → test → prose (`AGENTS.md`, fact) only for judgment calls. dat applies it
   to its own repo and offers it to member repos (`guardrail_proposal`).
2. Keep prose first (AGENTS.md lines, learned facts), checks added ad hoc.
3. Generate lint rules automatically from findings and install them without the member.

## Decision
Option 1. Option 2 is what fails at agent volume. Option 3 lets a model change files that
gates execute, which threat model #12 forbids without review.

## Consequences
- Good: review checklists shrink over time; must-read tiers catch new suppressions instead of
  relying on reviewers to notice them; learned facts stay for things no tool can check.
- Bad: lint rules cost setup per language; a too-broad rule blocks valid code (escape:
  a suppression with a reason, which is itself `must-read`); proposals add inbox items.
- Revisit when: `guardrail_proposal` items are mostly dismissed, or the repeat-finding rate does
  not drop after rules land.

## Confirmation
- dat repo: every rule in `AGENTS.md` marked *enforced* names its check in `scripts/check`;
  breaking one turns the check red (M0 exit).
- Review pack: a new `#[allow]`, `eslint-disable`, `@ts-ignore`, `# noqa` or a lint-config edit
  lands in `must-read` (test, M3).
- Workflows: `rule_key` (fixed category + free sub-key) counted per repo from M2; from M8, three
  kept findings with the same key from distinct runs raise one `guardrail_proposal` (test).
- Usage shows the repeat-finding rate and escape rate per repo (M3); the revisit condition reads
  them.
