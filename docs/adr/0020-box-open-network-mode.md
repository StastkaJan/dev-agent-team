# 0020. Box `open` network mode, from the profile only

- Status: accepted
- Date: 2026-11-10
- Deciders: Jan Šťástka (agent-drafted, from the parity review with `main`)

## Context
A `box` runs the project's compose stack. By default (`proxy`) its only uplink is the egress proxy
with a per-box allowlist. Some stacks need the open internet at runtime (third-party APIs,
webhooks, image pulls not on the mirror). `main` has `network: open`: an egress container NATs the
box to the internet and drops private ranges and host addresses. Code the agent edited runs in
the box, so `open` widens the way out (threat model #2, #24).

## Decision drivers
- Q1 security: no way out the member didn't choose.
- Real stacks must run their gates, or the box is useless for them.

## Considered options
1. Keep `open`, set only in the profile's repo entry; listed in the review evidence.
2. Drop `open`; every box goes through the proxy allowlist.
3. Keep `open` as on `main`, with no extra rules.

## Decision
Option 1. Option 2 breaks stacks that `main` supports today; option 3 lets nothing tell the member
that a run's code had the whole internet.

Rules:
- `network: open` is read from the profile's repo entry only, never from the worktree or a package.
- The egress container drops private ranges and the host's addresses.
- Agent sessions never get `open` egress themselves; only the box's stack does.
- The run's review evidence states that the box ran `open`.

## Consequences
- Good: stacks that need the internet keep working; the choice is visible and owned by the profile.
- Bad: exfiltration from agent-edited code in the box is possible to any public host; mitigated
  only by local review (#12) and the evidence line.
- Revisit when: the read-only mirror and allowlists cover the stacks that use `open` today.

## Confirmation
Tests (threat model #24): `open` in a worktree file is ignored; a box in `open` can't reach a
private address or the host; the evidence pack lists the mode.
