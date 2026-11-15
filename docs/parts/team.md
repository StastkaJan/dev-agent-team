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
| team profile | Conventions, repo list, default packages, connection templates (no secrets), **check floor** (minimum user checks packages can't lower, and routes the team forbids) | Orchestrators (read-only, cached) |

## Scopes
- Member token: `store` (read/write own data, use catalogue, knowledge), optional `admin`.
- Machine token: `relay` only. No token holds both (ported rule from `main`'s org).
- Shared machine admission: by member scope and capacity; usage recorded per member.

## Team profile flow
1. The team profile is a **git repo** (start of M6; a service only if needed). Admin changes it by
   reviewed PR: repos, conventions, check floor, connection templates, `allowed_signers` and
   `revoked` (ADR 0016).
2. Members' orchestrators fetch it on start and every 10 min; cached for offline.
3. Member overrides live locally and win (except fields the team marks locked).

## Visibility
Each member sees their own runs. Team view of shared machines: run key, member, machine, state
and since, nothing else (no titles, code or transcripts).

## Offline
Without the team server a member keeps working locally: own machine, own workers on LAN, cached
team profile, no shared knowledge.

## Relay
A WebSocket forwarder that splices two dialled-out sockets; it sees only Noise ciphertext and is
trusted for availability only (a hostile relay can fake an outage, never gain authority: keys are
pinned).
- **Self-hosted:** rooms allowed by list (`--allow-room`); no org needed.
- **Hosted:** admission from an org snapshot fetched every 60 s; machine tokens per room; room
  quotas; usage posted to org. Room close codes: 4411 token revoked or expired (retried every
  5 min, every 15 s for 2 min after a new token), 4412 org unreachable, 4402 over quota. The
  member only sees "offline"; the machine's `connector relay show` says why and what to do. A token
  expiring within 14 days is shown with its last valid day.

## Org service
Orgs, handles, member and machine tokens, scopes, expiry, revocation, an audit log, relay
admission and usage. No web UI; `dat org` is its client. Deployed with the relay on one host by
`main`'s `deploy-org-relay.sh` (systemd units per service user, loopback behind Caddy, journald
namespace and access logs kept 14 days).

## Port from `main`
`crates/org`, `crates/relay`, `deploy/org-relay/`, `scripts/deploy-org-relay.sh`, `dat org` CLI,
`docs/org.md` and `docs/relay.md` (operator detail).
