# dev-agent-team

A code-driven dev team of AI agents for every member of a team: tickets and review requests go in,
reviewed PRs come out, and you decide at a few fixed checks (plan, local code review, remote code
review).

**Status:** this `refactor` branch carries `main`'s code plus the target design in `docs/`.
The code is refactored in place, step by step ([ADR 0025](docs/adr/0025-refactor-main-in-place.md),
[ADR 0033](docs/adr/0033-build-on-refactor-branch.md), [roadmap](docs/roadmap.md)) and merged
into `main` when a step's exit check passes. App docs from `main`: [docs/MANUAL.md](docs/MANUAL.md).

**Design:** [docs/VISION.md](docs/VISION.md) for the picture, [docs/README.md](docs/README.md) for
the full documentation (architecture, part specs, ADRs, roadmap). Agents: [AGENTS.md](AGENTS.md).

License: see [LICENSE](LICENSE).
