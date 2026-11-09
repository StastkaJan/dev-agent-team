# Compute units

VISION part 6. Decision: [ADR 0007](../adr/0007-compute-units-tmux-sessions.md).

## Responsibility
Run runtimes and sessions on a machine, keep them alive across disconnects, and return results
reliably. The orchestrator decides what goes where; a compute unit only executes.

## Model
- One **compute daemon** per machine (including the member's own machine).
- Every task is a named **tmux session**: `dat/<run>/<job>` for jobs and gates, `dat/term/<id>`
  for shells the member opens.
- The daemon keeps a session's result until the orchestrator acknowledges it.
- A machine declares capabilities: cpu, memory, docker, images present, accepts
  `ticket | review | chat | shell`, owner (member) or shared (org).

## Protocol (orchestrator ↔ daemon)
| Message | Meaning | Idempotent by |
|---|---|---|
| `hello {version, caps}` | Connect, version check | — |
| `start {op_id, runtime_spec, job}` | Start a job in a new session | `op_id` |
| `status {op_id}` | Running / done / lost | — |
| `result {op_id}` | Fetch output (until ack) | `op_id` |
| `ack {op_id}` | Result stored; session may go | `op_id` |
| `cancel {op_id}` | Stop the job; session ends | `op_id` |
| `attach {session, member}` | Stream PTY to a UI | session + member scope |
| `sync_worktree {run, sha}` / `cleanup {run}` | Workspace on this machine | run + sha |
| `drain` | Finish or hand back sessions before update | — |

Transport: Unix socket locally; Noise over LAN or via the relay for remote machines. Same
messages everywhere. `hello` negotiates the protocol version range; no overlap = refused with
"update needed" ([ADR 0017](../adr/0017-compute-protocol-versioning.md)).

Platform: Linux, macOS or WSL2 for every compute daemon, including the member's own machine
(decided, ADR 0007).

## Placement
Order: run's explicit choice → repo/profile default → this machine. A shared machine admits by
org scope and capacity (admission like `main`'s box limits). Moving a run: cancel or finish the
current op, sync the worktree to the new machine, resume.

## Failure
- Link lost: sessions keep running; the orchestrator suspends the run (`host`) only when it needs
  the machine and can't reach it; reconnect resumes, results are fetched by op id.
- Daemon restart: sessions survive (tmux server keeps them); the daemon re-adopts them by name.
- Machine gone for good: member moves the run; the worktree is re-created from the branch.

## Security
Machine token (relay scope only); per-member workspaces on shared machines; attach checks the
member's scope; runtimes never get the Docker socket.

## Port from `main`
`worker/` (daemon, ops, link, paired, relay transport, stale handling, images, drain, update),
`crates/remote` (tmux sessions, PTY, term protocol), `crates/relay`. First step: worker jobs start
inside tmux sessions; then one daemon and one pairing.

## Open questions
- Fair-share policy on shared machines (per-member slots assumed).
