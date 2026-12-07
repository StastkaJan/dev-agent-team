# 0025. Refactor `main` in place; no rebuild

- Status: accepted
- Accepted 2026-11-16 by Jan Šťástka (directly, after the plan audit of the same day)
- Date: 2026-11-16
- Deciders: Jan Šťástka (agent-drafted)
- Supersedes: [0001](0001-rebuild-and-port-per-part.md)

## Context
ADR 0001 chose a rebuild because "in-place moves would be most of the work anyway". That was
never counted. Counted on `main` at `0659c35`:

| Code | Lines of Rust | Part of the stated problem? |
|---|---|---|
| Whole workspace | 107,500 | |
| `flow.rs` outside its tests + `review.rs` | 3,400 + 1,300 | yes (one `impl`, no transition table) |
| Connection auth (`tracker.rs`, `vcs.rs`, `hosted_vcs.rs`, `config`) | a few thousand | yes (auth in four places) |
| `worker/` + `update/` | 26,100 + 13,000 | no |
| `crates/remote` + `relay` + `org` | 10,800 + 7,900 + 7,600 | no |

So about 65,000 lines (61%) would be ported only to stay the same, and the M0 lint rules would
turn that port into edits throughout (about 7,600 `unwrap()` calls, 256 wildcard arms).

The audit also found what the rebuild costs before it delivers anything:
- First milestone usable for daily work was M4; only M1 had a time bound.
- `parity.md` missed about 25 behaviours of `main` and was 5 commits behind after 5 days.
  Every one of them is a regression risk in a rebuild and free in place.
- No import of `state.db`; two apps side by side; every fix on `main` ported twice.
- M1 mixed the port with about ten new mechanisms, so a regression could not be attributed.

Live use (48 runs, 2026-10-19 to 2026-11-14): 37 review-track, 11 issue-track; 65 escalations,
of which about 17 were lost connections to Bitbucket, 7 a wrong or missing repo, 5 a package
that failed to parse. None of these needs new crate boundaries.

## Decision drivers
- Q5 modifiability, as in ADR 0001: a new workflow or connector touches one module.
- The app stays usable every day; no second install, no fresh DB.
- Each change is judged against a baseline measured on `main`.

## Considered options
1. Refactor `main` in place, one extraction at a time.
2. Rebuild on `refactor`, port per part (ADR 0001).
3. Rebuild, but reordered into a vertical slice with a dated cutover.

## Decision
Option 1. The target design in these docs stays the direction; it is reached by extractions on
`main`, each merged behind `main`'s existing e2e scripts and the baseline. Order:

0. **Baseline.** Freeze 5 to 8 tickets from the run history (weighted to the review track),
   record pass rate, cost and escalations per run. `scripts/check` with fmt, clippy, tests and a
   dependency-rule test; no new lint bans on existing code.
1. **`crates/workflow`**: a pure `step` and the transition table (ADR 0003), moved out of
   `flow.rs` one state at a time. Review track first: it is most of the use and the smaller file.
2. **Effects outbox** (ADR 0013) for outbound writes, generalising the existing `cleanup` table.
3. **One suspension** (ADR 0004) replacing `WAITING_QUOTA`, `WAITING_HOST`, `ESCALATED`, with a
   forward migration of `state.db`.
4. **Connections**: one auth resolution and a whoami test (ADR 0006).

Not moved, not rewritten: `worker/`, `update/`, `crates/remote`, `relay`, `org`, `proxy`,
`mcp-gateway`, the app. Not done as part of this: the one-daemon merge (ADR 0007), renames
(`opus-light` → `light`, state names), `api`-only DB access.

New mechanisms (routes 0022, chunk lead 0021, plan reviewer, review tiers 0018, registry mirror
0023, guardrails 0024, knowledge server, team check floor) are separate changes after step 1,
each needing a baseline comparison or a measured need before it starts.

## Consequences
- Good: every `main` feature is kept by default; `parity.md` shrinks to the list of deliberate
  changes and drops. One codebase, one DB, fixes land once.
- Good: a regression points at one extraction.
- Bad: boundaries arrive gradually; `crates/dat` stays large until steps 1 to 4 are done. Old
  and new shapes of the flow coexist inside `main` during step 1.
- Bad: migrations of a live `state.db` must be written and tested (step 3).
- Follow-up: rewrite `roadmap.md` as the extraction list with an exit check each; cut
  `parity.md` to changes and drops; mark docs that describe the rebuild (README status, AGENTS.md
  "State of the repo", M0 to M8) as superseded. The `refactor` branch stays docs-only and is
  never merged into `main`.
- Revisit when: after the review track is extracted, `workflow` cannot stay free of I/O without
  rewriting more than half of the remaining `flow.rs`.

## Confirmation
Each extraction: `main`'s sandbox e2e and the scripts of the touched part green, baseline not
worse, and the transition-table test walking every edge extracted so far.
