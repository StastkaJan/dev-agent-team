# 0033. Build on the `refactor` branch, carrying `main`'s code

- Status: accepted
- Accepted 2026-12-04 by Jan Šťástka (directly)
- Date: 2026-12-04
- Deciders: Jan Šťástka (agent-drafted)
- Amends: [0025](0025-refactor-main-in-place.md) (where the work happens, not what it is)

## Context
ADR 0025 chose to refactor `main`'s code in place instead of rebuilding, and kept `refactor` as a
docs-only branch that is never merged into `main`. The roadmap steps (ADR 0027, E0 to E4) were to
land as PRs on `main` directly. The user wants the build to start on `refactor`, next to the
design docs, without giving up 0025's reasons (no rewrite, no second install, every feature kept).

## Decision
- `main`'s code is merged into `refactor` (merge of `main` at `ba13e6d`, recorded with
  `-s ours` and `main`'s tree restored so `refactor`'s earlier deletions do not apply).
  `refactor` = `main`'s code + the design in `docs/`. `main`'s own docs stay where they were.
- Roadmap steps are built on `refactor` (or on short branches off it), in 0027's order.
- `main` is merged into `refactor` whenever `main` gets a fix, so the two never diverge in code.
- `refactor` is merged into `main` when a step's exit check passes. It is no longer "never merged".
- Still in force from 0025: in-place refactor of the existing code, no rebuild, no port per part,
  the app stays usable daily on the same `state.db`.

## Consequences
- Agents working on `refactor` now find code; `AGENTS.md` rules bind the code a step touches.
- Fixes made on `main` meanwhile cost one merge, not a port.
- `docs/roadmap.md`'s "merged to `main`" means merged through `refactor`.
