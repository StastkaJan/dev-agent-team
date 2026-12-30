# AGENTS.md

Instructions for coding agents working in this repo. Humans: start at [docs/README.md](docs/README.md).

## State of the repo
Only `main` exists: the `refactor` branch (ADR 0033) was merged and deleted. Work, commit and push
on `main`; never recreate `refactor`. The code is refactored in place (ADR 0025). Current step and
exit checks: [docs/roadmap.md](docs/roadmap.md). The rules below describe the target; on `main` they bind new
crates (`workflow` first) and code a step moves, not code a step doesn't touch. A proposed ADR is
a direction, not a rule: don't build on one before it is accepted.

## Before you change anything
- Read the part spec in `docs/parts/` for the area you touch, and the ADRs it links.
- A change that contradicts a spec or ADR: stop and propose an ADR update; don't build it.

## Commands
- Full check (run before claiming done): `scripts/check` (lands in E1: tests, clippy as a report;
  fmt only on crates created later).
- Single test: `cargo test -p <crate> <name>`.

## Architecture rules
- Map: [docs/architecture/02-containers.md](docs/architecture/02-containers.md). Decisions: `docs/adr/`.
- `core` has no I/O crates and no workspace deps. `workflow` depends only on `core` and does no I/O.
  (target; on `main`, `workflow` starts as a module in `crates/dat` held by a source-grep test,
  roadmap E4)
- `connectors`, `runtime`, `compute`, `knowledge`, `chat` depend only on `core` (not `store`, not
  each other); they return values and only `dat` records events. Wiring lives in `dat`. (enforced: dependency-rule test)
- Single writer: only `dat serve` writes state. The app/phone only call `api` (inside serve),
  which inserts `requests` rows; nothing else opens `state.db`.
- No new crate, service, store, queue or framework without an approved ADR. Propose it, don't build it.
  (enforced: workspace members must match the crate table in 02-containers.md)
- Every network call: timeout, one retry owner with jittered backoff, idempotency for side effects
  (see docs/architecture/04-deployment.md).
- State change + events + effects (outbox) in one SQLite transaction; effects run afterwards with
  an idempotency key (docs/adr/0013). Events are append-only.

## Security invariants (tests enforce them)
- No tracker, VC, MCP or knowledge credential inside a runtime. The model credential is in the
  job's container (docs/adr/0012 accepts it). Private registries go through the proxy's read-only
  mirror (docs/adr/0023); other traffic it checks by host and port only. Not built yet: the proxy
  injecting the model credential and refusing foreign keys. Box secrets are dev/test only.
- Packages never go below the team's check floor; edits to files gates execute are a review finding.
- Secrets via stdin or files, never argv or logs; all captured output and
  every intent's text (PRs, comments) go through the redactor. (enforced: runner
  command-builder test, M1)
- Agents return intents; only the orchestrator calls outside systems, and only in allowed states.
- Gate commands come from the profile, never from files in the worktree.
- Hooks and MCP configs are applied at job start from approved versions; never fetched by an agent.
- `web-crawl` runtimes never mount private code.

## Corrections become checks (ADR 0024)
When a human or reviewer corrects an agent here, fix it in this order and stop at the first that works:
1. Make it impossible in code: types, a narrower API, a crate or directory boundary.
2. A check in `scripts/check`: clippy `disallowed_methods`/`disallowed_types` (`clippy.toml`),
   the dependency-rule test, an ESLint rule for `app/`. The error message names the fix, not
   just "don't". Remove existing occurrences in the same change; if there are too many for one
   reviewable change, land the rule with a baseline that may only shrink (ADR 0036).
3. A test.
4. A line in this file, only for judgment calls. Mark lines here that a check enforces with
   `(enforced: <check>)`.
- Every `#[allow(...)]` has a `reason = "..."` (`clippy::allow_attributes_without_reason` is on).
- No comments that justify a workaround ("needed because…", "hack", "for now"). Fix the cause or
  escalate. Comments only for a *why* the code can't show; `///` docs on public items are fine.
  (enforced: `scripts/check` fails on `hack|workaround|for now|XXX` in comments outside tests)

## Code conventions
Detail and reasons: the `code-design` skill. These are the rules agents break most often.
- Reuse before writing: find the existing helper, type or pattern and follow it; never add a second one.
- DRY means one place per piece of *knowledge* (a rule, a format, a state table), not per similar-looking
  text. Merge duplicates on the third copy; until then a wrong abstraction costs more than a copy.
- SOLID, read for Rust: one reason to change per module (SRP); depend on a trait only at a real
  boundary with two implementations today (`Tracker`, `Vc`), not "for testing" (DIP/ISP);
  no inheritance-style hierarchies, compose (LSP rarely applies).
- Deep modules: a small public API hiding a lot. No `Manager`, `Helper`, `Util`; names from the
  [glossary](docs/glossary.md). (enforced: name test in `scripts/check`)
- Make illegal states unrepresentable: enums with data, not booleans + `Option` fields; `match`
  exhaustively, no `_ =>` on our own enums. (enforced: clippy `wildcard_enum_match_arm`; foreign
  enums take `#[allow(..., reason = "foreign enum")]`)
- Parse, don't validate: untrusted input (tickets, agent output, API bodies, config) is parsed once at
  the edge with serde into a precise type; inner code never re-checks it.
- Functional core, imperative shell: logic in pure functions (`workflow::step` is the model); I/O,
  time and randomness in `dat`, passed in as values.
- Errors: expected failures return `Result` with a typed error (`thiserror` in libraries, `anyhow`
  only in `dat`); bugs panic via `expect("invariant: …")` or `unreachable!`, never bare `unwrap()`.
  Never swallow an error or return a silent default. (enforced: `anyhow` placement by the
  dependency-rule test; clippy `unwrap_used` outside tests, `allow-unwrap-in-tests` in `clippy.toml`)
- Newtypes for ids and units (`RunKey`, `JobId`, `Usd`); no bare `String` ids across crate boundaries.
- Tests: red first, then green; property tests for parsers and the transition table; tests name the
  behaviour, not the function.
- File size: no source file over 1,000 lines; over-budget files may only shrink (ADR 0041).
  (enforced: `scripts/file_lines.py` in `scripts/check`, baseline `checks/baseline/file-lines.txt`)
  To add to a listed file, split it first in a refactor commit: `foo.rs` becomes `foo/mod.rs`
  (public API only) plus submodules by reason to change, tests in `foo/tests.rs`. No `part2.rs`,
  `misc.rs`, `helpers.rs`. After shrinking a file, run `scripts/file_lines.py --ratchet`.
- Refactors go in their own commit, separate from behaviour changes, with tests green before and after.
- Minimal diffs; never rewrite a file to change a few lines.

## Agent, prompt and data code
- Prompts, schemas and role skills live in the package (`packages/<id>/prompts`, `schemas`,
  `skills`); agent output is
  parsed against its schema and rejected, not repaired, when it doesn't match.
- Every loop that calls a model has a max-steps bound; hitting it is an escalation in runs and a
  visible error in chat, never a silent stop.
- SQLite: every invariant is a constraint (`UNIQUE`, FK, `CHECK`, `NOT NULL`); `INSERT … ON CONFLICT`
  instead of check-then-insert; migrations numbered and forward-only (docs/data-model.md).
- Never open a member's real `data/state.db` from tests or tools; use a temp DB.

## App UI (`app/`)
Detail: the `ui-design`, `ux-design` and `web-accessibility` skills.
- Native elements first (`<button>`, `<a href>`, `<dialog>`); every control has an accessible name;
  focus visible and managed on dialogs and route changes; contrast 4.5:1 in both themes; honour
  `prefers-reduced-motion`.
- The UI renders inbox actions from the item; it never hard-codes check kinds (docs/parts/ui.md).
- No `useEffect`, `setTimeout`, `requestAnimationFrame` or `requestIdleCallback` in components;
  only inside the hooks in `app/src/lib/`. Agents reach for them to patch over a design problem;
  fix the data flow instead. (enforced: ESLint `no-restricted-syntax`, a warning while M3 ports
  `main`'s app, an error once `app/src/lib/` has the replacement hooks)

## Skills in this repo
`.claude/skills/` holds copies of the maintainer's global skills that fit this codebase: `code-design`,
`software-architecture`, `databases`, `agentic-engineering`, `agent-trust-harness`, `ui-design`, `ux-design`,
`web-accessibility`. Paths inside them to `*-kb` folders exist only on the maintainer's machine; the skills work
without them. Later they may move to the knowledge server as the first catalogue assets.
Where a skill says `CLAUDE.md`, it means this file. Never add a `CLAUDE.md`: Claude Code reads
`AGENTS.md` only when no `CLAUDE.md` exists. Area rules go in `.claude/rules/` (loaded alongside).

## Conventions
- Docs: one topic per file; Mermaid diagrams; update the part spec in the same change as its code.
- Accepted ADRs are never edited; supersede them.
- Commits: Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`), small and one concern each.

## Done means
`scripts/check` green, the behaviour run once for real (not only tests), and the summary lists
what was not verified.
