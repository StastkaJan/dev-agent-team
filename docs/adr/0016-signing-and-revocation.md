# 0016. Signing keys and revocation for executable assets

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
Hooks and MCP configs execute code at job start, and workflow packages decide what agents may
do. ADR 0008 applies them only from approved, signed versions. That needs a key model: who signs,
how the orchestrator knows which keys to trust, and how a key or a version is withdrawn.

## Decision drivers
- Q1 security: a poisoned or stolen-key asset stops running quickly.
- No new infrastructure beyond the git catalogue (ADR 0015).

## Considered options
1. Signed git tags (SSH signing keys) by team admins; trusted keys listed in an
   `allowed_signers` file in the team profile; revocations listed in `revoked` (keys and tags);
   the orchestrator verifies at job start.
2. Sigstore/cosign keyless signing.
3. No signatures; trust anyone with push access to the catalogue.

## Decision
Option 1. It reuses git and SSH keys people already have; option 2 adds an external service and
identity flow; option 3 makes push access equal to code execution on every member's runtimes.

Rules:
- Only `hook`, `mcp` and `workflow` assets need a signature; text assets don't.
- Verification: tag signed by a key in `allowed_signers`, key and tag not in `revoked`.
- The team profile (with both files) is fetched on start and every 10 min; a run
  whose pinned asset was revoked stops at its next job start with an escalation.
- Members' local packages (not from the catalogue) are trusted by that member only.

## Consequences
- Good: offline verification; revocation within one profile refresh; audit trail in git.
- Bad: key management is manual (adding/removing admins edits a file); revocation is only as fast
  as the refresh interval; a compromised team profile repo compromises the trust list, so that
  repo needs protected branches and its own review.
- Revisit when: the team grows past a handful of admins, or needs faster revocation.

## Confirmation
Tests: unsigned hook refused; hook signed by an unknown key refused; revoked tag stops the run at
the next job start.
