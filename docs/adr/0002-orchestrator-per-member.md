# 0002. One orchestrator per member, shared team layer

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
dat must serve every member of a team. Each member has their own tracker/VC identity and model
subscriptions; PRs must carry their name.

## Decision drivers
- Q1 security: credentials not concentrated in one place.
- Q8: a member keeps working when the team server is down.
- Shared machines, assets and knowledge across the team.

## Considered options
1. One orchestrator per member + shared team server (org, relay, knowledge, catalogue).
2. One central team orchestrator holding everyone's credentials.
3. Per member only, nothing shared.

## Decision
Option 1.

## Consequences
- Good: identity and secrets stay with each member; offline works; small blast radius.
- Bad: no single place sees all runs (a team view must be built from reported metadata); each
  member installs and updates dat; shared machines need admission and fair-share.
- Revisit when: the team wants runs that belong to nobody (e.g. a shared bot account).

## Confirmation
Threat model rows B4/B5; test that no member token can read another member's runs.
