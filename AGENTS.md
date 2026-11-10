# AGENTS.md

Instructions for coding agents working in this repo. Humans: start at [docs/README.md](docs/README.md).

## State of the repo
`refactor` branch = rebuild from the design in `docs/`. The previous working app is on `main`;
port code from it per part (`git show main:<path>`), never copy whole mixed files. Current
milestone and exit checks: [docs/roadmap.md](docs/roadmap.md).

## Before you change anything
- Read the part spec in `docs/parts/` for the area you touch, and the ADRs it links.
- A change that contradicts a spec or ADR: stop and propose an ADR update; don't build it.

## Commands
- Full check (run before claiming done): `scripts/check` (lands in M0: fmt, clippy, tests,
  dependency rules, cargo deny).
- Single test: `cargo test -p <crate> <name>`.

## Architecture rules
- Map: [docs/architecture/02-containers.md](docs/architecture/02-containers.md). Decisions: `docs/adr/`.
- `core` has no I/O crates and no workspace deps. `workflow` depends only on `core` and does no I/O.
- `connectors`, `runtime`, `compute`, `knowledge`, `chat` depend only on `core` (not `store`, not
  each other); they return values and only `dat` records events. Wiring lives in `dat`.
- Single writer: only `dat serve` writes state. The app/phone only call `api` (inside serve),
  which inserts `requests` rows; nothing else opens `state.db`.
- No new crate, service, store, queue or framework without an approved ADR. Propose it, don't build it.
- Every network call: timeout, one retry owner with jittered backoff, idempotency for side effects
  (see docs/architecture/04-deployment.md).
- State change + events + effects (outbox) in one SQLite transaction; effects run afterwards with
  an idempotency key (docs/adr/0013). Events are append-only.

## Security invariants (tests enforce them)
- No tracker, VC, MCP or knowledge credential inside a runtime. The proxy injects the model
  credential and refuses foreign keys; registries only through the read-only mirror. Box secrets
  are dev/test only. Residual risk: docs/adr/0012.
- Packages never go below the team's check floor; edits to files gates execute are a review finding.
- Secrets via stdin or files, never argv or logs; all captured output and
  every intent's text (PRs, comments) go through the redactor.
- Agents return intents; only the orchestrator calls outside systems, and only in allowed states.
- Gate commands come from the profile, never from files in the worktree.
- Hooks and MCP configs are applied at job start from approved versions; never fetched by an agent.
- `web-crawl` runtimes never mount private code.

## Code conventions
Detail and reasons: the `code-design` skill. These are the rules agents break most often.
- Reuse before writing: find the existing helper, type or pattern and follow it; never add a second one.
- DRY means one place per piece of *knowledge* (a rule, a format, a state table), not per similar-looking
  text. Merge duplicates on the third copy; until then a wrong abstraction costs more than a copy.
- SOLID, read for Rust: one reason to change per module (SRP); depend on a trait only at a real
  boundary with two implementations today (`Tracker`, `Vc`), not "for testing" (DIP/ISP);
  no inheritance-style hierarchies, compose (LSP rarely applies).
- Deep modules: a small public API hiding a lot. No `Manager`, `Helper`, `Util`; names from the
  [glossary](docs/glossary.md).
- Make illegal states unrepresentable: enums with data, not booleans + `Option` fields; `match`
  exhaustively, no `_ =>` on our own enums.
- Parse, don't validate: untrusted input (tickets, agent output, API bodies, config) is parsed once at
  the edge with serde into a precise type; inner code never re-checks it.
- Functional core, imperative shell: logic in pure functions (`workflow::step` is the model); I/O,
  time and randomness in `dat`, passed in as values.
- Errors: expected failures return `Result` with a typed error (`thiserror` in libraries, `anyhow`
  only in `dat`); bugs panic. Never swallow an error or return a silent default.
- Newtypes for ids and units (`RunKey`, `JobId`, `Usd`); no bare `String` ids across crate boundaries.
- Tests: red first, then green; property tests for parsers and the transition table; tests name the
  behaviour, not the function.
- Refactors go in their own commit, separate from behaviour changes, with tests green before and after.
- Minimal diffs; never rewrite a file to change a few lines.

## Agent, prompt and data code
- Prompts and schemas live in the package (`packages/<id>/prompts`, `schemas`); agent output is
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

## Skills in this repo
`.claude/skills/` holds copies of the maintainer's global skills that fit this codebase: `code-design`,
`software-architecture`, `databases`, `agentic-engineering`, `ui-design`, `ux-design`,
`web-accessibility`. Paths inside them to `*-kb` folders exist only on the maintainer's machine; the skills work
without them. At M7 they move to the knowledge server as the first catalogue assets.
Where a skill says `CLAUDE.md`, it means this file. Never add a `CLAUDE.md`: Claude Code reads
`AGENTS.md` only when no `CLAUDE.md` exists. Area rules go in `.claude/rules/` (loaded alongside).

## Conventions
- Docs: one topic per file; Mermaid diagrams; update the part spec in the same change as its code.
- Accepted ADRs are never edited; supersede them.
- Commits: Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`), small and one concern each.

## Done means
`scripts/check` green, the behaviour run once for real (not only tests), and the summary lists
what was not verified.
