# Team layer

Decision: [ADR 0002](../adr/0002-orchestrator-per-member.md).

## Responsibility
Make dat work for every member of a team without centralising credentials: each member keeps
their own orchestrator; the team shares configuration, assets, knowledge and machines.

## Per member (local)
Orchestrator, state DB, connections and secrets, model subscriptions, inbox, identity on PRs and
tracker comments, chat conversations.

## Shared (team server)
| Service | Holds | Used by |
|---|---|---|
| org | Members, handles, member tokens, machine tokens, scopes, expiry, revocation, audit log | Orchestrators, relay, machines |
| relay | Connections between phones, orchestrators and machines | Everyone, no ports opened |
| knowledge | AI assets, workflow catalogue, facts, code index | Gateways (member tokens) |
| team profile | Conventions, repo list, default packages, connection templates (no secrets), **check floor** (minimum user checks packages can't lower) | Orchestrators (read-only, cached) |

## Scopes
- Member token: `store` (read/write own data, use catalogue, knowledge), optional `admin`.
- Machine token: `relay` only. No token holds both (ported rule from `main`'s org).
- Shared machine admission: by member scope and capacity; usage recorded per member.

## Team profile flow
1. The team profile is a **git repo** (start of M6; a service only if needed). Admin changes it by
   reviewed PR: repos, conventions, check floor, connection templates, `allowed_signers` and
   `revoked` (ADR 0016).
2. Members' orchestrators fetch it on start and every **(confirm)** 10 min; cached for offline.
3. Member overrides live locally and win (except fields the team marks locked).

## Visibility
Each member sees their own runs. **(confirm)** Optional team view: who runs what on shared
machines (run key, member, machine, state) without content.

## Offline
Without the team server a member keeps working locally: own machine, own workers on LAN, cached
team profile, no shared knowledge.

## Port from `main`
`crates/org`, `crates/relay`, org deploy scripts, `dat org` CLI.
