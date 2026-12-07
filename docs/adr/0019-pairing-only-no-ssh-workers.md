# 0019. Compute units pair; no ssh transport

- Status: accepted
- Date: 2026-11-10
- Deciders: Jan Šťástka (agent-drafted, from the parity review with `main`)

## Context
`main` reaches workers two ways: `dat worker rpc` over ssh (setup over ssh too), and paired
workers whose connector speaks Noise directly on the LAN or through a relay room. ADR 0007 wants
one daemon and one pairing per machine; the compute protocol (ADR 0017) runs over a Unix socket,
Noise on the LAN, or the relay.

## Decision drivers
- One pairing, one machines list, one transport code path to port and test.
- Machines without ssh access or open ports (behind NAT, shared team machines) must work.
- Pinned machine keys and end-to-end encryption whatever the path.

## Considered options
1. Pairing only: Noise directly on the LAN or via the relay; ssh is not a transport.
2. Keep ssh as a fourth transport carrying the same protocol messages.

## Decision
Option 1. Option 2 keeps a second auth model (ssh keys and `authorized_keys` vs pinned Noise keys),
a second setup path and its own failure modes, for machines that can pair anyway.

## Consequences
- Good: one auth model; the ssh executor and ssh setup code are not ported; works behind NAT.
- Bad: setting up a machine needs a local install from the release tarball (or the member runs it
  over their own ssh session by hand); members used to `dat worker add user@host` re-learn setup.
- Revisit when: a machine can run the daemon but can't reach a relay or be reached on the LAN.

## Confirmation
Tests: pairing, re-pairing with `--replace` / `--replace-key`, and the dropped-link test of
ADR 0007 run on both the LAN and the relay path. No ssh code in `compute`.
