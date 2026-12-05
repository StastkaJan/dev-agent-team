# 0017. Compute protocol and version negotiation

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted, from the docs review with session dev-agent-team-e0)

## Context
The orchestrator and compute daemons (local, personal workers, shared team machines) talk over a
Unix socket, LAN or the relay. They update independently (drain → swap → restart), and shared
machines serve several members whose dat versions differ. A half-compatible pair is the worst
case: jobs start and results can't be read.

## Decision drivers
- Q2 recoverability: results survive reconnects (op ids, keep until ack).
- Independent updates of orchestrator and daemons.
- One protocol for every transport.

## Considered options
1. One message protocol (messages in [compute-units.md](../parts/compute-units.md)) with
   `hello {protocol: {min, max}, caps}`; both sides pick the highest common version or refuse
   with "update needed". Within a protocol version, changes are additive (new optional fields,
   new message types the other side may ignore when not in `caps`).
2. Strict equal versions on both sides.
3. No negotiation; best effort.

## Decision
Option 1. Option 2 forces lockstep updates across machines several members share; option 3 is the
half-working case.

## Consequences
- Good: mixed versions keep working within the supported range; incompatibility is a clear
  status in the Machines list, never a mid-job failure.
- Bad: the daemon must keep old protocol versions until no supported orchestrator needs them;
  every message change needs a protocol-level decision (additive or new version).
- Revisit when: the supported range grows past two protocol versions.

## Confirmation
Tests: orchestrator at protocol N talks to a daemon supporting N-1..N; a daemon with no overlap
refuses at `hello`, and the run suspends `host` with "update needed".
