# 0034. E4 is the outer step and the transition table; handler loops stay

- Status: accepted
- Accepted 2026-12-05 by Jan Šťástka (directly, option (c) of the E4 spike)
- Date: 2026-12-05
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0027](0027-measured-fixes-first-extraction-on-fakes.md) (E4's scope)

## Context
ADR 0027's E4 spike moved `review_loop` (the chunk reviewer ↔ author loop) to
`step(track, state, prev, facts, outcome) -> Decision`. Read on `refactor` at `95a78fa`, it needs
new persisted fields (round, open findings, responses, the tiebreak's instruction) and every
outcome maps to "stay in `CHUNKS`" or an escalation. By the roadmap's rule that means the shape is
wrong for code that loops inside one state.

## Decision
E4 covers:
- **The table at the writer (E4b).** `workflow::allowed(track, from, to)`, checked by
  `write_state` for every write; an illegal edge fails the test in tests and in release records an
  `illegal_transition` event and escalates. Every edge of the live fixture is allowed.
- **The outer step (E4c).** What `App::step` decides after a handler returns (next state, stored
  `prev`, the lost-connection retry, quota and host waits, escalation and its card) and what
  `waiting_for_me` decides from an answer, as pure functions in `workflow`, which a source-grep
  test keeps free of I/O.

E4 does not move handler bodies or loops inside a state (`review_loop`, `chunk`, the review
track's rounds). They stay effectful handlers returning the next state. E4a (rerouting handler
tests through `step_until`) is dropped: handler return types don't change.

## Consequences
- The modifiability target (a new waiting kind or outer-step rule touches only `workflow` and
  its tests) is reachable; a change inside a handler's loop still touches that handler.
- No new persisted fields.
- Revisit if a Done target misses because of in-state loop behaviour (then option (b) of the
  spike: persisted sub-steps like `chunk_step`).
