# 0014. Code index: who reads the repos, who filters results

- Status: accepted (2026-12-05, Jan Šťástka in chat) — option (a); confirm at M7 once repo count and size are known
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
Company-wide code RAG needs something to read every company repo. Compute units hold no VC
credentials, and ADR 0002 keeps credentials with each member. Results must be filtered to the
repos the asking member may see, and that check can't rest on a claim the member's orchestrator
sends, because a modified orchestrator could forge it.

## Decision drivers
- Q1 security: no member sees code they can't see on the VC host; no broad credential in a runtime.
- Simplicity: one indexing path.
- Freshness: index follows default branches.

## Considered options
1. **(a) Read-only indexing account held by the team server.** One VC account or app with read
   access to the company's repos; the team server runs the indexer and filters every query by the
   member's VC access, which it checks itself (the member's VC identity is linked at org
   enrolment; access lists are refreshed from the VC host with the same read-only account).
   A stated exception to ADR 0002.
2. **(b) Each member indexes what they can see.** Indexing runs in each member's orchestrator with
   their own credentials and uploads chunks tagged with the repos; the server only serves a
   member the chunks from repos that member uploaded or was granted.
3. **(c) Explicit repo list.** The team server indexes only repos an admin hands it (read-only
   deploy keys per repo); every member of the org may query them.

## Decision
**(a)**. The read-only indexing account lives on the team server only, never on compute units:
the indexer runs on the team server, or a compute unit gets a short-lived read-only token from it
for one indexing job. The server checks a member's access through the VC API, using the member's
VC handle recorded in org. This is a stated exception to ADR 0002 and a row in the threat model
(#15).

(b) doesn't remove the filtering problem: chunks uploaded by member A and served to member B
still need a server-side check of B's access, which is (a)'s problem plus partial coverage and
duplicated work. (c) drops per-member filtering.

## Consequences
- Good (a): one index, server-side filtering, no credential on compute units or in runtimes.
- Bad (a): a central read-only credential exists and becomes a target; the team server must map
  member ↔ VC identity and keep access lists fresh, and a stale list could over-share until the
  next refresh.
- Revisit when: the team needs repos from several VC hosts with different access models.

## Confirmation
Test: a member without access to repo X gets no `search_code` result from X; the indexing
credential appears in no runtime env and no compute unit config.
