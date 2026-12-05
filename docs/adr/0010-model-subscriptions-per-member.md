# 0010. Model subscriptions stay per member, unchanged

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka

## Context
`main` manages Claude/Codex subscriptions per member: own screen, rotation, quota waits. Folding
them into the shared connections model, or pooling them for the team, was considered.

## Considered options
1. Keep as on `main` (per member, own screen, rotation, `quota` suspension).
2. Treat them as connections (same setup flow).
3. Team pool.

## Decision
Option 1 (member's decision). A team pool would also need checking against the providers' terms
for personal subscriptions.

## Consequences
- Good: no change to a part that works; no terms risk.
- Bad: two setup flows in Settings (connections vs subscriptions).
- Revisit when: the team moves to organisation API keys.

## Confirmation
Port of `pool.rs` and its quota tests from `main`.
