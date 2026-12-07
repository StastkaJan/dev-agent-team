# 0007. One compute daemon per machine; tasks are tmux sessions

- Status: accepted (2026-12-05, Jan Šťástka in chat, with every other proposed ADR)
- Date: 2026-11-09
- Deciders: Jan Šťástka (agent-drafted)

## Context
`main` has a worker daemon (runs jobs, not attachable) and `dat remote serve` (tmux terminals)
with separate pairing and UI. Members want to offload work and watch it live.

## Decision drivers
- Q7 observability (attach to any job); Q2 recoverability across disconnects.
- One pairing, one machines list.

## Considered options
1. One daemon per machine; every task a named tmux session; results kept until ack.
2. Keep both systems; link them in the UI only.
3. Containers only, logs streamed (no tmux).

## Decision
Option 1, in steps: first worker jobs start inside tmux sessions, then the daemons merge.

## Consequences
- Good: tasks survive disconnects; attach from desktop or phone; one protocol.
- Platform (decided by Jan Šťástka, 2026-11-09): the orchestrator and the compute daemon require
  Linux, macOS or WSL2; only the Tauri app runs natively on Windows.
- Bad: tmux becomes a hard dependency, so Windows members run dat inside WSL2; merging the two
  daemons is the largest port (about 15k lines on `main`); session naming and cleanup need care.
- Revisit when: a target platform can't run tmux.

## Confirmation
Protocol and version negotiation: [ADR 0017](0017-compute-protocol-versioning.md).
Test: drop the link mid-job, reconnect, result fetched by op id. Attach test with the wrong member.
