# Agent box shell: agents run commands in the project stack

Status: draft for review, 2026-10-29. Builds on [stack boxes](2026-10-26-stack-boxes-design.md)
and [LAN workers](2026-10-27-lan-workers-design.md).

## 1. Why

Box repositories (`stack:`) run their gates in a Sysbox box, but agents never see the box.
Their container (`dat/agent-base`) has node and git, no PHP, no Docker, no database. For atlas
that means an agent can't run a test, `bin/console`, a migration or a DB query. It writes PHP
blind and waits a whole gate round (minutes) for each result, or it returns `blocked`: the
first ATLAS-2787 run did exactly that ("no PHP interpreter … no docker").

Goal: in a box repository that opts in, an agent can run any shell command in the run's
running stack, as one more tool next to Read/Edit/Bash, and use it however it needs to reach
its goal (tests, console commands, migrations, DB queries, debugging).

## 2. Goals, non-goals, anti-goals

Goals:
- A free shell in any compose service of the run's own box, from inside the agent container.
- Opt-in per repository. Repositories without it behave exactly as today.
- Works the same on the laptop and on a LAN worker.
- Every command is visible in the run timeline.
- Agents are told how the repository's checks run (§7), with or without the shell.

Non-goals:
- The PR review track and chat: they have no box (`needs_box` is false in their states).
- Changing the box's network modes. atlas stays `network: open`.
- Interactive TTY sessions (`psql` prompts, REPLs). One command in, output out.
- Protecting the box's secrets from a determined agent. With a free shell, anything mounted
  in the box is readable; §5 limits what is there and catches accidents, nothing more.

Anti-goals (a failure even if it works):
- The agent container gets the Docker socket, the box's network, or any route to the box
  other than the dat gateway.
- Command output (which may hold secrets) stored in the event log or the database.
- Any change in behaviour for repositories without `agent_shell`.
- A command one run sends reaching another run's box.

## 3. Configuration

```yaml
atlas:
  stack:
    agent_shell: true          # default false
    files:
      - {path: .env.local, from: ~/.config/dat/atlas/box.env.local}   # new form, see §5
      - "backend/src/**/config.local.neon"
      - _docker/app/injector.sh
      - _docker/assets/injector.sh
```

- `agent_shell` requires `stack.compose` (a `dockerfile:` stack has one container and may be
  supported later; reject it for now with a clear message).
- `files:` entries may now be `{path, from}` (§5). Plain strings keep their meaning.

## 4. How it works

### 4.1 The tool

The agent image gets a small client, `dat-box`, on `PATH` (node script; the image has node
and nothing else that speaks HTTP or unix sockets):

```
dat-box [--service <svc>] [--timeout <secs>] -- <shell command>
```

- Runs `sh -c '<command>'` via `compose exec` in `<svc>` (default `stack.service`), with the
  stack's `workdir` and `user` for the default service and the service's own defaults for
  others. This is what `stack::exec` already does for gates; reuse it.
- Streams the command's output back as it runs, then exits with the command's exit code.
- Default timeout 10 min, `--timeout` up to 30 min. On timeout dat kills the command the way
  it kills a hung gate (`kill_gate`) and the client exits non-zero with a note.
- The agent's own limits must not cut calls short *(author's call)*: jobs of `agent_shell`
  repositories get `BASH_DEFAULT_TIMEOUT_MS=600000` and `BASH_MAX_TIMEOUT_MS=1800000`, and
  their `timeout_secs` is raised to at least 45 min (box creation runs inside the first
  call). The Codex equivalent is the builder's to find; if there is none, the client caps
  calls below that runtime's limit and says so.

### 4.2 The gateway

- dat (the `serve` process on the laptop, the worker daemon on a worker: whichever starts
  the agent container) listens on a **per-job unix socket** and mounts only that socket
  into the agent container (e.g. `/run/dat/box.sock`). The socket identifies the job, so
  the job, its run key and its box. A request can't name another run's box.
- The agent container's network does not change (still `dat-agents` behind the proxy).
- The socket exists only for jobs of `agent_shell` repositories, in states where
  `needs_box` is true (Planning, Chunks, CodeReview, Verify), and only for roles that have
  the `Bash` tool (today `test_author`, `implementer`, `qa`, `pentester`, the opus-light
  lead). Roles with an empty `egress:` (e.g. `pentester`) get no socket: an `open` box
  would hand them the internet. Read-only roles keep their tools; giving reviewers Bash is
  out of scope. *(Author's call.)* Other jobs get no socket and `dat-box` prints that the
  shell isn't available here.
- The socket is removed when the job ends; calls in flight are killed.
- A client that disconnects (the agent's Bash tool killed it, the job ended) kills its
  command (`kill_gate`) and releases `lock_key` at once, so a dead call never holds up
  the next gate.
- Wire format between client and gateway: the builder's choice (HTTP over the unix socket
  or newline-delimited JSON). Requests carry `{service, timeout, command}`; responses
  stream output chunks, then `{exit, timed_out, secs}`.

### 4.3 Box lifecycle and locking

- A call goes through the same path as a gate: `lock_key` (one command or gate at a time
  per run, so parallel helpers queue), `ensure` (creates the box if it isn't up, preloads,
  `compose up`; `box_waiting` admission applies), then exec, then `settle_sweep`, so files
  the stack wrote as root don't block the agent or host git.
- If the box is being created, the client shows the box progress events while it waits.
- `BoxFreeze` keeps pausing the box only while the agent container is created; it's
  running for the rest of the job, which is when calls arrive.
- A box failure on dat's side (inner daemon, preload) is returned to the agent as a failed
  call with the error text, and recorded like a gate failure. It doesn't escalate the run
  from inside a call; the next gate does that as today.

### 4.4 Role write limits

The box mounts the whole worktree read-write, but agent roles have write limits
(config/agents.yaml: `implementer` has `readonly: ["{tests}"]`, `test_author` has
`readonly: ["{src}"]`, `mode: ro` roles may write nothing). The flow depends on them: the
implementer must not make tests pass by editing them. The shell keeps those limits by
checking after each command *(decided by the requester: option b)*:

- Before a call, dat records the state of every file under the job's read-only paths
  (the whole worktree for `mode: ro` roles): tracked files and untracked files that are
  not git-ignored.
- After the call (and its sweep), any such file that was changed, created or deleted is
  restored to its recorded state: content back, new files removed, deleted files put back.
- Git-ignored files are not checked (`tests/_output`, caches, `vendor/`).
- If anything was restored, the client prints, after the command's output, a note naming
  the files and why ("`tests/…` is read-only for the implementer; changes reverted"), and
  the `box_exec` event gets `reverted: [paths]`. The command's exit code is unchanged.
- How the state is recorded (content hashes, `git stash create`, a copy) is the builder's
  choice; it must be correct for binary files and not depend on the agent's commits.

### 4.5 Workers

- On a worker the agent container and the box both run there, so the gateway runs in the
  worker daemon, next to the code that starts agent jobs.
- `box_exec` (§6) joins `stack::SINK_KINDS` so worker events reach the laptop.
- `from:` files (§5) ship to the worker like any other `files:` entry.
- Today `JobSpec` carries no box config and `files:` ship just before each gate. For
  `agent_shell` repos the job carries the run's `GateSpec` and its files are shipped before
  the job starts; calls skip the daemon's per-key turn (the job already holds it) and rely
  on `lock_key`. Edits to `files:` on the laptop during a job apply from the next job.
  *(Author's call.)*

## 5. Secrets

With `agent_shell` on, every file in `files:` is readable by agents and by code they
write, and with `network: open` that code can reach any public host. So:

1. **Box-only copies (`from:`).** A `files:` entry can be `{path: <worktree path>, from:
   <file on this machine>}`. The box mounts `from` at `path` instead of the checkout's
   file. `path` keeps today's rules (must be git-ignored in the worktree; no globs in this
   form). `from` must exist, be a regular file and be readable only by the user (mode
   0600/0400; `dat doctor` and box start refuse otherwise). For atlas:
   `~/.config/dat/atlas/box.env.local` is a copy of `.env.local` whose `GITLAB_NPM_TOKEN` is
   the group deploy token `dat-box-npm-read` (scope `read_package_registry` on the `acme`
   group, verified 2026-10-29 to read `@acme/ui` metadata and tarballs). The developer's own
   `.env.local` keeps their personal token.
2. **Redaction.** Before any output reaches an agent (shell output and, for consistency,
   `gate_failure` text), dat replaces secret-looking values from the box's `files:` with
   `[redacted]`. Values are taken from `KEY=VALUE`, `key: value` and `"key": "value"`
   lines, kept when at least 8 characters and not a plain number, boolean or path-like
   dev default (builder's heuristic, unit-tested on atlas-shaped files). This catches stack
   traces and config dumps; it does not stop deliberate encoding.
3. **Docs and doctor.** MANUAL §7 states plainly that `agent_shell` makes `files:` readable
   by agents and that only dev values and scoped tokens belong there. `dat doctor` prints a
   `warn` per `agent_shell` repo listing the files agents can read.

## 6. Visibility

- One event per call, `box_exec`: `{job_id, service, command (redacted, cut to 500 chars),
  exit, timed_out, secs, output_bytes}`. No output in events or the DB.
- The run timeline shows it as a row: "`$ <command>` in <service>: exit N (Ns)".
- The job view's live transcript already shows the agent's Bash calls and their output
  (the agent saw it, redacted), so no new output viewer is needed.

## 7. What agents are told

For every repository with `stack:`, dat appends a note to each agent job's system prompt
(where `refs_note` is appended today, `runner.rs`), with the repo's `commands:` filled in:

- With `agent_shell`: the stack runs in a box; run commands in it with `dat-box`, the
  service names, the default service and workdir, and the configured check commands
  (`test: …`) as examples; the local container has no project runtime.
- Without it: the checks run in the project's stack after the job, failures come back as
  `gate_failure`; the container has no project runtime, so don't install one and don't
  return `blocked` for that.

No prompt files change; packages (team, opus-light) get it through the runner.

## 8. Testing

- Unit: config parsing and validation (`agent_shell` without compose, `from` mode and
  existence, `{path, from}` with a glob), redaction on sample env/neon files, the prompt
  note for both cases, `box_exec` event shape.
- Gateway: a job without `agent_shell` gets no socket; a request can only reach its own
  run's box; a timed-out call is killed; output and the exit code come back; a call during
  box creation waits and then runs; a disconnected client's command is killed and the lock
  released; an implementer's edit to a test file is reverted and reported, an ignored file
  under `tests/` is left alone.
- End to end on atlas (`dat-sandbox-e2e` style, Haiku): the agent runs codecept, a
  `bin/console` command and a `SELECT 1` against the `db` service through `dat-box`, and
  the timeline shows the three `box_exec` rows. One run on a LAN worker as well.

## 9. Left to the builder

The wire format, the client's implementation, redaction heuristics within §5.2, where the
socket file lives on the host, and how `--timeout` is capped. The rest is decided above.
