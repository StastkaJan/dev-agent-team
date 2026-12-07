# Documentation

Target design for `main`, which is refactored in place ([ADR 0025](adr/0025-refactor-main-in-place.md));
this branch holds docs only. Where a doc says "rebuild", "port" or a milestone "M0" to "M8", read
[roadmap.md](roadmap.md): the app's code and its own docs stay on `main`.
Everything here is a draft (2026-11-09); measures marked **(confirm)** are proposals, not agreed.

Reading order:

1. [VISION.md](VISION.md): the target picture in one page.
2. [glossary.md](glossary.md): the words used everywhere else.
3. Architecture
   - [01-context.md](architecture/01-context.md): goals, non-goals, quality scenarios, C4 context.
   - [02-containers.md](architecture/02-containers.md): deployable units, crates, dependency rules.
   - [03-runtime.md](architecture/03-runtime.md): the main scenarios step by step.
   - [04-deployment.md](architecture/04-deployment.md): machines and every network boundary.
   - [05-crosscutting.md](architecture/05-crosscutting.md): secrets, state, errors, observability, versioning.
   - [06-threat-model.md](architecture/06-threat-model.md): trust boundaries and STRIDE.
4. Parts (one spec each)
   - [connectors.md](parts/connectors.md): tickets, VC, accounts and connections.
   - [workflows.md](parts/workflows.md): packages, the state machine, user checks.
   - [chat.md](parts/chat.md)
   - [runtimes.md](parts/runtimes.md): sandboxed runtimes (repo, crawl).
   - [compute-units.md](parts/compute-units.md): machines, tmux sessions, relay.
   - [knowledge.md](parts/knowledge.md): knowledge server, AI assets, code RAG.
   - [team.md](parts/team.md): team layer, org, shared machines.
   - [ui.md](parts/ui.md): desktop and mobile UI.
   - [review.md](parts/review.md): reviewing agent-written code (risk tiers, trace, evidence).
   - [subscriptions.md](parts/subscriptions.md): model subscriptions, quota, credential choice.
   - [gateway.md](parts/gateway.md): MCP gateway, grants, prefetch.
   - [cli.md](parts/cli.md): the `dat` commands.
   - [ui-mockups/](ui-mockups/README.md): clickable HTML mockups and screenshots of every screen.
5. [data-model.md](data-model.md): stores, tables, events, run context.
6. [adr/](adr/README.md): decisions that are hard to reverse.
7. [roadmap.md](roadmap.md): the extraction steps on `main` with exit checks, and what waits for evidence.
8. [parity.md](parity.md): what the design changes or drops against `main`; everything else is kept.

Rules for these docs: one topic per file; decisions go in an ADR, never edited once accepted
(supersede instead); diagrams are Mermaid next to the text; "Today" means the `main` branch.
