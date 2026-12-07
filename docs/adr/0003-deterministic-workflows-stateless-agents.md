# 0003. Pure state machine, stateless agents, intents

- Status: accepted
- Accepted 2026-11-09 by delegation from Jan Šťástka after review (delegation relayed by session
  dev-agent-team-e0)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
Carried over from `main`: code drives, agents think. On `main` the state machine is mixed with
I/O in `flow.rs`, so transitions are only testable with fakes for Docker, git and the network.

## Decision drivers
- Q3 control: nothing outbound outside allowed states.
- Q2 recoverability: resume from stored state.
- Testable transitions without I/O.

## Considered options
1. Pure `workflow` crate: `step(run, outcome) -> Decision {next, effects, events}`; `dat` executes effects.
2. Keep handlers that do I/O directly (as on `main`).
3. An agent framework that owns the loop.

## Decision
Option 1. Agents stay stateless (JSON in, JSON out, fresh runtime per job) and return intents
that code executes.

## Consequences
- Good: transition table tested exhaustively; diagrams generated from it; restarts are simple.
- Bad: an extra effect/outcome layer; CI polling and review loops need careful outcome types;
  every `flow.rs` handler must be split into decide + execute when ported.
- Revisit when: effect types grow past what one enum keeps readable.

## Confirmation
Dependency rule: `workflow` depends only on `core`. A test walks every allowed transition.
