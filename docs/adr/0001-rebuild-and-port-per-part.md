# 0001. Rebuild on a branch, port code from `main` per part

- Status: accepted
- Accepted 2026-11-09 by delegation from Jan Šťástka after review (delegation relayed by session
  dev-agent-team-e0)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
`main` works but its structure resists change: `crates/dat` holds 64% of the code; `flow.rs`
has one 2,500-line `impl` with 92 methods and a 44-field context; workers and remote terminals
are two systems; connection auth is spread over four files. The target structure is in VISION.md.

## Decision drivers
- Q5 modifiability: a new workflow, connector or runtime touches one module.
- Keep what is hard-won on `main` (worker recovery, drains, redaction, pairing).

## Considered options
1. Refactor `main` in place, step by step (strangler).
2. Rebuild on a `refactor` branch from the vision; port code from `main` per part.
3. Rewrite from scratch without porting.

## Decision
Option 2. The target crate boundaries differ enough that in-place moves would be most of the
work anyway, and porting per part keeps the tested logic.

## Consequences
- Good: clean boundaries from day one; dependency rules enforced from the first crate.
- Bad: no working product on the branch until M1; fixes on `main` must be ported twice; risk of
  losing subtle behaviour that only `main`'s tests encode.
- Follow-up: port each part's tests with its code; note "ported from" per module.
- Revisit when: the branch is more than **(confirm)** 8 weeks away from a working M1.

## Confirmation
Roadmap exit checks per milestone; `main`'s sandbox e2e scenarios re-run on the branch at M1.
