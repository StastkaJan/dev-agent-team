# Compute units

VISION part 6. Decision: [ADR 0007](../adr/0007-compute-units-tmux-sessions.md).

## Responsibility
Run runtimes and sessions on a machine, keep them alive across disconnects, and return results
reliably. The orchestrator decides what goes where; a compute unit only executes.

## Model
- One **compute daemon** per machine (including the member's own machine).
- Every task is a named **tmux session** on the `dat` tmux server: `dat-job-<job>` for jobs (gates
  later), `dat-<n>` for shells the member opens. The Terminals screen lists job sessions
  read-only (attach `-r`, no close: cancel the job).
- Built (step 1): worker agent jobs run in sessions; without tmux they run as the daemon's
  children (worker check row "tmux: missing → jobs not attachable"). The session writes the
  container's stdout/stderr and exit code to `data/jobs/<job>/session/`; the login reaches it in
  a 0600 file the session removes at start.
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
(decided, ADR 0007). The `box` capability also needs Sysbox ([runtimes.md](runtimes.md#box)).

## Transport and pairing
No ssh transport ([ADR 0019](../adr/0019-pairing-only-no-ssh-workers.md)): every remote machine pairs, then
talks Noise directly on the LAN (`connector.listen`) or through a relay room. ssh is at most how
the member reaches the machine to install dat.
- On the machine: install from the release tarball (`dat worker setup --local --systemd`: checks
  Docker, Sysbox, git and the mount, installs into its own home, builds images, starts the daemon
  and connector units, reports whether linger is on); `connector relay init <url>` (self-hosted
  relay: allow the printed room; hosted: `--token-file` with a machine token); `pair` prints a
  5-minute code. Its direct address: `--direct`, else the first non-wildcard `connector.listen`,
  else the machine's Tailscale IP on a wildcard listener's port (`tailscale ip -4`, 2 s limit; a
  tailnet IP stays the same wherever the machine is), else relay only.
- On the member's side: `dat machine add <name> --pair <code>` or Settings → Machines. Both sides
  show the fingerprint; the machine's owner compares it and confirms. The machine's key is pinned.
- Later: `pair --endpoints` + `machine update-endpoints` (new room or address, no secret);
  `pair --replace` pairs another orchestrator and revokes the current one; a changed key needs
  re-pairing with `--replace-key`.

## Machine lifecycle
- **Drain:** no new placements; running sessions finish.
- **Remove:** refused while unfinished runs or pending cleanups use the machine
  (`--drop-cleanup` forgets the cleanups); unpairs best effort.
- **Controllers:** `worker controllers [rm <name>]` on the machine lists and removes the
  orchestrators allowed to drive it.
- **Cancel while unreachable:** the stop is recorded as a pending cancel and sent on the next
  connection; the job may run until then. A machine that refuses the cancel (job owned by another
  controller) is shown with the reason.
- **Clock:** more than 10 min skew between the two sides is refused with a fix (`timedatectl`).

## Self-update
A machine installed with `setup --local` updates itself; nothing ever kills a running job.
- Trigger: a paired orchestrator on a newer release asks for exactly its version on connect, or
  the owner runs `worker update [--to <version>]`. `update.auto: false` lets only the owner start
  one; `update.source` must be `https://` (or `http://` to loopback); an invalid block turns
  automatic updates off and says why.
- Steps: download the minisign-signed release ([04-deployment](../architecture/04-deployment.md#updates-and-releases)),
  build images while jobs run, drain (wait for an idle moment, or `--now`: refuse new jobs), swap,
  restart both units, wait for health.
- Retries: passing failures back off up to 30 min for at most 6 h; bad signature, version or hash,
  or the same build failure twice, fail at once. A failed release is retried only by `--to`.
- Rollback: an unhealthy release rolls back and is marked failed; a release whose manifest forbids
  going back (`rollback_to_previous: false`) stops the daemon and needs `setup --local` by hand.
- Downgrade only with `--allow-downgrade` (asks `y/N` when the installed release can't be read
  back by the older one). `--to <installed version>` cancels a pending update.
- `worker update status [--json]` reads the update state file only.

## Status shown to the member
One line per machine in Machines and on runs placed there, from `main`'s table: offline / relay
unreachable / relay busy (run suspends `host`); no longer accepts this orchestrator (re-pair);
key changed; clock skew; images don't match the release; updating to `<version>` (step);
owner must update or repair (with the exact command); machine newer than this orchestrator;
development build (install by hand); pending or refused cancel; `via relay` / `via direct`.
Wording is ported with the code, not invented again.

## Supported envelope
Link floor 1 Mbit/s each way and 300 ms round trip; a first code sync up to about 500 MiB at
≥ 5 Mbit/s inside the 30 min fetch limit; blobs up to 256 MiB with size-scaled deadlines; 2 GiB
per tunnel. `stack.history_depth` (default 20) shrinks a first sync on slow links. Beyond these
numbers a transfer fails explicitly, never hangs.

## Placement
Order: run's explicit choice → repo/profile default → this machine. A shared machine admits by
org scope and capacity (admission like `main`'s box limits). Moving a run: cancel or finish the
current op, sync the worktree to the new machine, resume.

## Failure
- Link lost: sessions keep running; the orchestrator suspends the run (`host`) only when it needs
  the machine and can't reach it; reconnect resumes, results are fetched by op id.
- Daemon restart: sessions survive (tmux server keeps them); the daemon re-adopts them by name,
  reading the login back from the running container to redact the rest. Jobs whose state lives
  only in the old daemon (box shell, glob guard, MCP route, Codex, browser check) fail as before.
- Machine gone for good: member moves the run; the worktree is re-created from the branch.

## Security
Machine token (relay scope only); per-member workspaces on shared machines; attach checks the
member's scope; runtimes never get the Docker socket.

## Port from `main`
`worker/` (daemon, ops, link, paired, relay transport, stale handling, images, drain, update),
`crates/remote` (tmux sessions, PTY, term protocol, Noise pairing), `crates/relay`, the worker
e2e and acceptance scripts (`worker-*-e2e.sh`, `worker-*-acceptance.sh`). Not ported: the ssh
executor and ssh setup path. First step: worker jobs start inside tmux sessions; then one daemon
and one pairing.

## Decisions (decided 2026-11-10)
- Fair share on shared machines: per-member slots (N concurrent jobs per admitted member, set
  on the machine); free slots go first come, first served.
