# 0013. Effects outbox in the state transaction

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
The pure state machine returns `Decision {next, effects, events}` (ADR 0003). If the orchestrator
saves the new state and then crashes before running the effects, they are lost; if it runs them
and crashes before saving, they run again on resume. Tracker write-back was described as
"queued" with no table to hold the queue. `main` already writes cleanup intents in the same
transaction as the end state, which is the same pattern for one effect kind.

## Decision drivers
- Q2 recoverability: no effect lost or duplicated across a restart.
- Q3 control: effects only from allowed states, traceable.

## Considered options
1. `effects` table written in the same transaction as the state change and its events; an
   executor runs pending rows and marks them done; each row has an idempotency key.
2. Run effects first, then save state (at-least-once, relies on every effect being idempotent
   with no record of what ran).
3. Separate queue (process or broker).

## Decision
Option 1. Cleanup becomes one effect kind; tracker write-back, PR create/update, comments,
review posts, job starts and cancels are others.

## Consequences
- Good: crash-safe hand-off; every outbound action has a row (who, when, done, error); retries
  have one owner (the executor), with jittered exponential backoff between attempts and a bound
  that escalates the run.
- Bad: every effect kind needs an idempotency key and a way to check "already done" at the far
  side (e.g. find the PR by branch); a stuck row needs a visible status and a bound.
- Revisit when: effects need ordering across runs (today ordering is per run only).

## Confirmation
Test: failure injected after commit and before execution → effect runs exactly once after restart;
failure after execution and before `done_at` → idempotency key prevents a second outbound write.
