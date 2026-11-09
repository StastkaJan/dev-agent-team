# 0011. SQLite with an event log per member as source of truth

- Status: accepted
- Accepted 2026-11-09 by delegation from Jan Šťástka after review (delegation relayed by session
  dev-agent-team-e0)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
One member's orchestrator writes; the app and phone read. State must survive restarts and
explain itself (UI timeline, cost, learning).

## Considered options
1. SQLite (WAL) per member: current state in `runs`, append-only `events`, one transaction per change.
2. Postgres per team.
3. Event sourcing only (state rebuilt from events).

## Decision
Option 1. One local writer and no server to run; option 3 adds replay cost without a need.

## Consequences
- Good: zero-ops; state and events commit together; backup is one file.
- Bad: no cross-member queries (a team view needs reported metadata); migrations ship with the
  binary; the app reading during writes needs WAL and short transactions.
- Revisit when: a team-wide query need appears that reported metadata can't answer.

## Confirmation
Test: a failure injected between state write and event append leaves neither.
