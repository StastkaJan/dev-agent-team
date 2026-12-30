# Agent box shell: status

Status as of 2026-10-30: implemented and reviewed. Tasks 1–9 are done, each with a task review. An external Codex review (7 findings) and a final whole-branch review (I1–I3 plus minors) were fixed and re-reviewed. Then two adversarial reviews (Claude and Codex) and two rounds of re-verification by both; their findings are fixed (below). Task 10's atlas acceptance run was replaced by a local end-to-end run (below); the atlas run is still open. Draft PR: #15.

Spec: `docs/superpowers/specs/2026-10-29-agent-box-shell-design.md`
Plan: `docs/superpowers/plans/2026-10-29-agent-box-shell.md`

## Verified

- `cargo test -p dat`: 504 + 15 pass after the last grill round, including `worker::images`, run with stdin as an open pipe (the old hang came from a fake `docker` in `worker/setup.rs` that didn't answer the `noop` probe).
- `DAT_BOX_TESTS=1 cargo test -p dat shell_ -- --test-threads=1`: 18 pass, the box tests against real Sysbox boxes (`shell_stop_box_stops_every_service_and_the_next_call_starts_them` replaced the restart test).
- `node --test images/agent-base/dat-box.test.mjs`: 9 pass.
- Local e2e (temp root, calcstack sandbox with `agent_shell: true`, one Haiku lead): three `dat-box` calls (`app`, `redis`, `app`), all exit 0; `hello-from-box`, `PONG` and the `node --test` pass count reached the agent; `box_up` and `box_shell_closed` (restarted `app`, `redis`; nothing reverted) recorded; no leftovers. Run before the grill fixes: `box_shell_closed` now has `stopped` instead of `restarted`; not rerun.

## Still open

- The worker path end to end: `DAT_WORKER_E2E=1 scripts/worker-loopback-e2e.sh` has the shell phase but has not been run. Run it from a checkout with `data/sandbox/calcstack`, `.env` and `data/proxy`, and with no other `dat serve` on the same Docker (see below).
- atlas: create `~/.config/dat/atlas/box.env.local` (copy of `.env.local` with `GITLAB_NPM_TOKEN` set to a read-only deploy token, mode 0600), then in `config/local/default/repos.yaml` set `stack.agent_shell: true` and replace `.env.local` in `files:` with `{path: .env.local, from: ~/.config/dat/atlas/box.env.local}` (as in `docs/stacks/atlas.yaml`); `dat doctor` must pass the `from` check. Then the Task 10 acceptance run.

## Known limits (accepted)

- Nested repositories that already exist under a read-only path are one opaque entry; their contents aren't checked. New ones are removed.
- A mounted `files:` entry replaced by rename while a laptop box runs (an editor's safe write; checkout files and `from` files alike): only the new value is redacted.
- `mode: ro` jobs copy the read-only tree to a private store (reflink on btrfs/xfs, full copy on ext4). Every shell job has a store and a socket dir; ones a crashed dat or daemon left are removed at its next start (`boxshell::reap_leftovers`).
- Lines of a multi-line secret under 8 characters (the last line of a base64 body) are not redacted on their own.
- A writable `.gitignore` that is a fifo (outside the read-only paths) can still hang host git (`commit_all`) after the job: an agent without a shell could always do that.
- `mode: ro` roles: what branch code (setup scripts, stack services) wrote between the last gate and the job is part of the job-start tree, so the read-only backstop keeps it. Roles with a `readonly` list go back to their checkpoint instead.
- A retried job (transient error, quota) goes back with `reset_to(checkpoint)`, which drops uncommitted changes setup made before it, a lockfile among them (older than this branch); the next setup writes them again.
- An op a laptop saved before `readonly_base` existed, resumed after an upgrade, gets no read-only put-back.
- Laptop and workers must be upgraded together: an older worker can't run the `SnapshotTree` and `PutBack` git ops, so an `agent_shell` job's commit fails there.

## Grill fixes (2026-10-30)

Two adversarial reviews of the branch, one by Claude and one by Codex, each looking for ways an agent could get around the write limits, the redaction or the box boundary. Their deduplicated findings, fixed:

- Close stops every inner container of the box (called services or not, what ran in them, containers they started), sweeps, then restores; the next `ensure` runs `compose up -d`. A box that can't be stopped is torn down; if that fails, the job fails (was: only touched services restarted, failures logged). `<wt>.box-shell` marks an open shell: serve and daemon startup, and the next shell start, stop the box first; the start also resets the worktree.
- A gateway holds a per-worktree lock until its close (also a dropped one's background close) is done; the next gateway, and the executor's git, gate, restart and forget on that worktree, wait for it.
- Restore also lists with today's ignore rules: a file un-ignored since `take` is removed. Fifo rule files are removed before git runs; `git ls-files` is killed after 300 s.
- At most 8 connections per gateway, a 10 s deadline for the request line, accept errors retried.
- Redaction: `reverted` paths and service names in client lines and events; compose and docker diagnostics on kill, stop, sweep and teardown paths (scrubbed with `data/boxes/<key>/mounted.json`, the files the box mounted); multi-line values line by line; plain words aren't secrets; an unreadable mounted file fails closed (a call is refused, a gate's output withheld); `from` files must be readable. A gate keeps its result when today's `files:` don't resolve but the box's mounted files do.
- `compose_services` reads only a regular file of at most 1 MiB, never through a symlink. Codex jobs' prompt says 480 s and nothing about Bash timeouts.

## Grill fixes, round 2 (2026-10-30)

Both reviewers checked the fixes; what was only partly closed, and new bugs the fixes brought in:

- A close runs as its own task holding the worktree, so a job cancelled mid-close can't leave it half done.
- Every use of a worktree (git, gate, restart, agent job) settles one whose shell never closed cleanly: box stopped, reset to HEAD; not used while that fails.
- `box_running` and `STOP_ALL` treat a failed docker call as a failed stop; a box that died after its stop is fine.
- Boxes without `mounted.json` (older dat) withhold diagnostics and are rebuilt on reuse; redaction errors point at `dat stack down <key>`.
- Redaction: long lines of a multi-line secret are secrets even when they start with `/`; quoted values close at their quote (comments after it).
- `check_branch_ignores` is bounded (fifo rule files removed, git killed after 300 s) and runs off the runtime.
- No box stop at the end of a job that never called `dat-box`.
- The fifo walk skips directories ignored at take and never chmods.
- `agent_shell` repos: a job's commit puts its role's read-only paths back first (`readonly_put_back`).

## Grill fixes, round 3 (2026-10-30)

- Only docker's own not-found answer for the box (`No such object: dat-box-<key>`) counts as "no box"; `no such host`, a missing socket or context is a failed stop. Teardown's egress and network removals match the same way.
- A box without `mounted.json` is always rebuilt on reuse, also when today's `files:` are empty.
- The backstop goes back to the checkpoint for roles with a `readonly` list, and to the worktree at job start for `mode: ro` roles (so a lockfile setup wrote isn't lost); it passes only a count across the executor (a worker stores op results), and names reach git on stdin.
- The guard's listing removes fifo rule files in directories it had to unlock before listing again.

## Grill fixes, round 4 (2026-10-30)

- `mode: ro` roles: the box is swept before the job-start snapshot (a root-owned file a service left made `git add -A` fail the job), and the snapshot's tree id is saved with the remote op, so a resumed op puts back to it.
- Git's stderr names files: `snapshot_tree` and `put_back` don't quote it, and every git, gate, restart, settle and agent job error leaves the executor scrubbed of the box's mounted values.

## Pre-existing bug found (not from this branch)

`stack::reap` removes box networks it thinks are orphaned without checking `dat.root-id`: a `dat serve` on one root deletes the network another root just created for a box that has no container yet. Its only guard is its own `data/boxes/<key>.lock`, which is why the loopback script holds that lock. Fix: filter the orphan networks and egress containers by root, as `reap` already does for boxes.
