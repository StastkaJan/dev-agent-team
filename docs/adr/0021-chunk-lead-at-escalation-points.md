# 0021. Fixed chunk loop with general rules; a chunk lead only where it would escalate

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-13
- Deciders: Jan Šťástka (agent-drafted, from INI-403's escalations on `main`; reviewed by two
  fresh reviewers, design and codebase fit, whose findings are folded in)

## Context
On `main` the team engine's chunk loop is a fixed sequence: tests → red check → test review →
implement → gates → chunk review ([workflows.md](../parts/workflows.md#chunk-loop-team-engine)).
Each step has one hard-coded next step, and each role writes only its own files. When a case
doesn't fit, the only way out is an escalation to the member.

One multi-chunk ticket (INI-403, sales-agent, 17 chunks, 2026-11-12/13) escalated seven times in
two days, and two more problems turned up on the way. None was a real problem with the code:

| What happened | Rule that broke | What fixes it |
|---|---|---|
| A refactor chunk's acceptance tested a new function; its tests could never pass first | refactor ⇒ tests pass on current code | **judgement**: the chunk is a behaviour change |
| A replan restarted at chunk 0 and rebuilt finished chunks | replan resets `chunk_idx`; the manager isn't told what is done | rule: `done_chunks` |
| Lint failed in a test file once the code it imports existed | gate failures go to the implementer only | rule: route by file owner |
| Missing regression tests asked for in code review (13 implementer jobs blocked, 7 findings dropped as nits) | review findings go to the implementer, who can't write tests | rule: route by file owner |
| A tiebreak's instruction was applied and the chunk passed without re-review | tiebreak = approval | rule: re-review after the instruction |
| The member's directions used up the planning budget | human answers count as replans | rule: an answer buys one replan |
| A broken manifest made setup fail before the manager could plan its fix | setup failure blocks planning | rule: block only before the baseline |
| Frontend tests were never run, so "red" was impossible | gates didn't cover `frontend/` | config; not a flow problem |
| A fix chunk can't go green because the next chunk's red tests are already committed | chunks are sealed | **judgement**: merge the two chunks |

`main` has the six rules since 2026-11-12/13. Two cases need judgement about the plan or the
chunk's kind, and more of that kind will come. Today each one costs the member a round trip.

ADR [0003](0003-deterministic-workflows-stateless-agents.md): code drives, agents return intents.

## Decision drivers
- Q0 outcome: escalations only for real decisions.
- Q3 control: tests-first and independent review can't be skipped or weakened.
- Q2 recoverability: a restart resumes from stored state and doesn't ask a model twice.
- Cost close to today's: no model call on the normal path.

## Considered options
1. **Fixed sequence + general rules + a chunk lead called only where the loop would escalate.**
2. **A lead after every step** that picks the next one from a closed set. Most flexible, but
   10–15 extra calls per chunk for problems that occur a few times per ticket; the normal path
   stops being deterministic.
3. **Fixed sequence + rules only** (`main` today). Deterministic and cheap; every judgement case
   escalates to the member.
4. **One long lead job per chunk with subagents** (like `light` per ticket). No per-role mounts or
   put-back, no resume inside the chunk, steps invisible in events.
5. **Use `light` for such tickets.** Drops tests-first and independent review.

## Decision
Option 1.

### General rules (always on, no model)
1. Replans get `done_chunks` (earlier plans' finished chunks plus the current plan's chunks before
   `chunk_idx`); the manager plans only missing work.
2. Findings go to the role that owns the fix. Reviewers mark `fix_by: test_author | implementer`
   (a missing test has no file yet, so a path rule can't decide); a gate failure the implementer
   disputes as test-only goes to `test_author`.
3. After a tiebreak in the reviewer's favour, its instruction is applied and the reviewer checks
   that change once; still blocking → escalation.
4. A member's answer to an escalation buys one more planning round.
5. Setup failure blocks only before the baseline; later, the gates report it to the agents.

### The chunk lead
Called only at the points where the fixed loop gives up today:
- the red check or refactor guard still fails after its rounds;
- the implementer returns `blocked`, or disputes after the tiebreak bound;
- gate fixes run out (`gate_fix_rounds`);
- review still blocks after the re-review of rule 3.

Disputes between roles still go to `manager_tiebreak`; the lead doesn't judge tests against code.

The lead (`chunk_lead`, sonnet, workspace `none`) gets the chunk, the failure, the last gate output
(last 6000 bytes), the step history as one line per step, and the plan. It returns one action:

| Action | Effect | Limits |
|---|---|---|
| `retry(step, note)` | rerun one step with the note added to its input | once per step per chunk |
| `route(findings → role)` | send findings to another role, then resume the sequence | |
| `reclassify(reason)` | a `refactor` chunk becomes a behaviour chunk; its tests must now fail first | only refactor → behaviour; no member approval, also after PlanReview; shown in the review pack |
| `request_replan(merge_next \| split \| reorder, reason)` | to the manager with `done_chunks` and the chunk's partial diff since `chunk_base` | the manager decides; a plan with `plan_approve` goes back to PlanReview |
| `escalate(reason)` | inbox | the answer returns to the lead with the chunk's state, not to Planning |

There is no `done` and no `expect_red` action. A chunk ends only through the fixed sequence's own
checks, so the lead can unblock a chunk but never pass one.

### Invariants (code)
1. A chunk ends when a green gate run and a `chunk_reviewer` approval cover the same head (rule 3
   included). Ending a chunk advances `chunk_idx` and records that head; on `main` commits stay
   per job (`wip(role)`).
2. Tests first stays hard: `implement` runs only after `test_reviewer` approved the chunk's tests
   (unless `tests: false`). Not even a lead can skip it.
3. No review shopping: a head is reviewed once per role; open findings carry into the next review.
4. Tests changed after `test_reviewer` approved them are reviewed again by `test_reviewer` before
   the chunk ends (new rule; today the test author edits approved tests unreviewed). Deleted
   asserts also land in ADR 0018's `must-read`.
5. Roles keep their mounts, or their put-back guard on glob layouts.
6. Bound: `chunk_lead_calls` per chunk (default 3); then a plain escalation with the history.
7. Restart: the lead's action is stored in `runs.ctx` before its effect runs (ADR 0013 outbox), and
   so are the loop's round counters (on `main` they are local variables). A restart replays the
   stored action and never calls the lead again for the same point.

### Configuration
`package.yaml`: `chunk_lead: true` and `bounds.chunk_lead_calls`. Off in `team` until the eval set
says otherwise. Porting note: `main`'s `Package` rejects unknown fields, so the switch needs a field
there (or on the run's package selection).

## Consequences
- Good: the normal path stays deterministic and costs nothing extra; the five rules cover most
  cases with no model; a judgement case costs one sonnet call instead of a member round trip;
  the lead can unblock but not pass a chunk.
- Bad: `reclassify` and replan requests depend on a model, so two runs may differ at those points
  (shown in the review pack, bounded by invariant 6); the round counters and the stored action need
  new `Ctx` fields and a resume path inside the loops.
- Not solved: gates that don't cover part of the repo, a broken environment, missing credentials.
  The lead escalates them with the evidence.
- Revisit when: escalations per multi-chunk ticket don't drop, or `reclassify` shows up in escaped
  problems.

## Confirmation
- Transition tests without a model: each lead action allowed and refused (no chunk ends without
  invariant 1; `implement` before approved tests is refused; an approved test file changed later
  blocks the end until re-reviewed; a restart after a stored action doesn't call the lead).
- Replays of INI-403's escalation points with a scripted lead: c3 ends through `reclassify`, c12b
  through `request_replan(merge_next)`, the frontend gap through `escalate` naming the config.
- Eval set ([roadmap](../roadmap.md)): the 5 multi-chunk tickets, 3 runs each, with and without the
  lead. Default on when escalations drop by half, escapes don't rise, and cost rises at most 10%.

## Open questions
- None. Decided 2026-11-13 (Jan Šťástka): `reclassify` happens without the member, even after
  PlanReview; it shows in the local review pack with its reason.
