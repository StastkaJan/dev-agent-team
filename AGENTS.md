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

## Conventions
- Docs: one topic per file; Mermaid diagrams; update the part spec in the same change as its code.
- Accepted ADRs are never edited; supersede them.
- Commits: Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`), small and one concern each.
