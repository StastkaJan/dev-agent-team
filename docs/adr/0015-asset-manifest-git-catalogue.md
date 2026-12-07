# 0015. Asset manifest format and a git-repo catalogue

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
Workflow packages and AI assets (skills, agents, prompts, hooks, MCP configs) are shared across
the team and pinned by runs. Their manifest is a public contract: packages written by members,
by chat, or published to the catalogue must keep loading as dat evolves. Team size, asset count
and repo count are unknown, so a dedicated knowledge server can't be sized yet.

## Decision drivers
- Q5 modifiability: a new asset kind or field doesn't break old packages.
- Simplest thing that works at an unknown, probably small scale.
- Versions and signatures verifiable offline.

## Considered options
1. Manifest `asset.yaml`/`package.yaml` with `manifest: 1`; catalogue = one git repo, one
   directory per asset, **tags `<name>@<version>`** as versions, signed tags as signatures
   (ADR 0016); knowledge tools behind the gateway start as git checkout + grep.
2. Knowledge server with its own DB and upload API from the start.
3. Assets only inside each repo's `.claude/` (no catalogue).

## Decision
Option 1. Build the server (option 2) only when the numbers call for it: search too slow on grep,
or more assets/members than a git repo serves comfortably.

Manifest rules:
- `manifest: <n>` is required; dat reads every version it has ever shipped.
- Within a manifest version, changes are additive (new optional fields only).
- Unknown fields are refused by `package check` (no silent typos), except under `x-*`.

## Consequences
- Good: versioning, history, review (PRs to the catalogue) and signatures come from git; works
  offline from a local clone; nothing to operate at M7 beyond a git host.
- Bad: grep search is weak for large catalogues; publishing means a git push (chat publishing
  needs VC credentials, so it goes through the orchestrator as an effect); a repo of many assets
  grows slowly to clone.
- Revisit when: catalogue search takes more than 2 s, or asset count passes 200.

## Confirmation
`package check` tests: a `manifest: 1` package from M1 still loads after every later manifest
change; an unknown field is refused.
