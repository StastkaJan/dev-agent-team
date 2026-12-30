# How it works

An overview of the moving parts as they are implemented today. The
[architecture document](ARCHITECTURE.md) has the full design and rationale, and
the [manual](MANUAL.md) covers day-to-day use.

## The pieces

```
           tracker (Jira / local)       PR hosts (GitHub, GitLab, Bitbucket)
                  ▲                                ▲
                  │ REST or acli / bkt / gh / glab │
┌─────────────────┴────────────────────────────────┴──────────────────────┐
│ dat serve  (Rust, crates/dat)                                           │
│   flow/      ticket → PR state machine                                  │
│   review/    PR review state machine                                    │
│   pool.rs    Claude subscription choice + quota                         │
│   runner/    one `docker run` per agent call ──► agent container        │
│   gates.rs   tests / lint / build in a container                        │
│   stack/     per-run Sysbox box for repos with stack:                   │
│        │                                         └─► dat/proxy (egress) │
│        ▼                                                                │
│   data/state.db (SQLite)  data/worktrees/  data/repos/  data/jobs/      │
└────────▲────────────────────────────────────────────────────────────────┘
         │ reads the DB directly, runs `dat <subcommand>` for anything else
┌────────┴──────────────┐
│ dat-app (Tauri+React) │  tray, inbox notifications, tickets, reviews, settings
└───────────────────────┘
```

- **`dat serve`** is the only process that does work. It polls the tracker
  every 5 minutes, advances every run one step at a time, and runs up to
  `--max-jobs` (default 3) agent containers at once.
- **`dat` subcommands** (`tickets`, `start`, `review`, `settings`, `doctor`, …)
  are short-lived. They are used from a terminal and by the app.
- **`dat-app`** reads `data/state.db` for runs, inbox, usage and quota. It shells
  out to the `dat` CLI for anything that needs credentials (tracker, PR hosts,
  settings, secrets). Answers to inbox items go straight into the DB, and
  `dat serve` picks them up on its next tick.

## Code drives, agents think

Every transition, Git operation, check run, PR and comment is Rust code. An
agent is a stateless `claude -p` run inside a container. It gets a role prompt
(`prompts/<role>.md`, or a package's prompts) plus the task context, and must
answer with JSON matching `schemas/<role>.json`. The host validates the output
and decides what happens next. Loops (review rounds, fix attempts, debates) have
hard caps. Hitting a cap escalates to your inbox instead of looping forever.

### Ticket → PR (flow/)

```
DETECTED → TRIAGE ⇄ NEEDS_INFO → PLANNING ⇄ PLAN_REVIEW → CHUNKS
        → CODE_REVIEW → VERIFY → [LOCAL_REVIEW] → PR_DRAFT → CI_WAIT → UAT → PR_READY → PR_MONITOR → DONE
```

A run starts from **Send to dev team**, from `dat start`, or from your trigger
comment on a ticket in the automation query. It gets its own branch and worktree
(`data/worktrees/<key>`). Chunks are written tests first. Each agent's changes
are committed (`wip(<role>)`), so a failed or quota-interrupted job can be reset
to the last checkpoint. The host runs the repository's `commands` (test, lint,
build) as gates, then pushes and opens a draft PR. After that it waits for CI
and your review.

### PR review (review/)

```
DETECTED → REVIEW_CONTEXT → REVIEW_LOOP → MY_REVIEW → REVIEW_WATCH → DONE
```

The host checks out the PR head and merge base, then runs review rounds.
Independent reviewers each use one lens, every finding goes through a verifier,
and a gap hunter looks for what was missed. The result is drafted inline
comments in your inbox. Nothing is posted until you submit. New commits on the
PR start an incremental pass.

Any state can move to **ESCALATED** (needs your direction) or **WAITING_QUOTA**
(no subscription left, or none connected). Both resume where they left off. The **Workflows** tab
draws both lifecycles and shows which runs are at each step.

## Workflow packages

`packages/<id>/package.json` picks an **engine** and supplies prompts:

- `team`: the full role pipeline above (`config/agents.yaml` + `prompts/`).
- `single_agent`: one lead per phase (triage, work, review) with optional
  read-only helpers. The host still runs gates, publishing and the inbox.

A run records its package ID and version when it starts and keeps them.
Packages are data only: prompts and a manifest, never executable code. See
[Package authoring](PACKAGE_AUTHORING.md).

## Isolation and secrets

- An agent container gets **one** secret, its Claude token, passed in as an
  environment variable. Tracker and Git credentials never enter a container.
  The host does every push, PR and comment.
- Mounts come from the role config: read-only or writable parts of the worktree.
  For example, the implementer cannot edit `tests/`.
- Network access goes through the `dat/proxy` container with a per-job allowlist
  (`egress:` in the role config). The key is removed when the job ends. Jobs sit on
  `dat-agents`, an internal network with an isolated gateway (Docker 28+): the host
  has no address on it, so jobs can't reach services listening on the host. The
  proxy runs with IP forwarding off, so it is not a router either.
- Containers run as your user, non-root, with resource limits and no Docker
  socket.

## Stack boxes

Repositories with a `stack:` block run their gates in a **box** instead of a plain
gate container (`stack/`, see the [manual](MANUAL.md#7-project-stacks-boxes)).

- **What runs where.** One box per run, `dat-box-<key>`: a Sysbox container with its
  own Docker daemon (unix socket only). Each box has its own internal network,
  `dat-box-<key>`, with an isolated gateway (no host address on it, so no host
  services in reach) and one uplink on it, chosen per repo by `stack.network`:
  - `proxy` (default): `dat-proxy` is connected to the box network. The box gets a
    proxy key of its own (`box-…`, label `dat.proxykey`, `proxy_key` in `state.json`)
    and an allowlist file `data/proxy/allow/<key>`: Docker Hub, the known registries
    and the repo's `egress:`. The proxy variables are set on the box (so the inner
    dockerd pulls through it), in a Docker client config for inner containers and
    builds, and `NO_PROXY` lists `localhost` and the compose services (also put on every
    service by the override). Builds and Dockerfile gates use the box's network: the
    inner default bridge can't resolve `dat-proxy`. Anything that ignores the proxy
    variables has no way out.
  - `open`: the box's egress container, `dat-egress-<key>` (`NET_ADMIN`, forwarding
    on, nothing else), also sits on Docker's default bridge and masquerades the box's
    traffic to the public internet (IPv4 only: IPv6 is disabled and its policies are
    DROP; `no-new-privileges`). Its iptables drop every private, loopback, link-local
    and CGNAT destination and the host's IPv4 addresses as they were when it started,
    so the LAN, private VPN ranges, other boxes and agent containers stay out of reach.
    Public addresses are not: a public IPv4 the host gets later, the router's WAN
    address (port forwards), public ranges routed through a host VPN, and any public DNS
    resolver (the default ones, 1.1.1.1/8.8.8.8, aren't a limit; DNS tunnelling works).
    Traffic leaves from the user's public IP. dat sets the box's default
    route to it and public resolvers (Docker's embedded DNS doesn't forward from
    internal networks) after every start, and recreates it when a gate finds it gone.
    No proxy and no allowlist: tools that ignore proxy variables work, and so does
    sending anything in the box to any public host.

  A box keeps the mode it was made with; when the repo's `stack.network` changes, the
  next gate rebuilds it. The worktree is mounted at `/work`. Inside, the project's compose
  stack runs, and each gate command is a `compose exec`. The stack stays up between
  gates. Images come from a per-repo cache volume (leased by one box at a time) and
  are preloaded from the worker's image store, or built in the box when the branch
  changed the build context.
- **State.** Nothing in SQLite. Docker labels on the box carry the key, repo, memory
  and cache volume (and, in `proxy` mode, the proxy key). `data/boxes/<key>/` holds
  `state.json`, `override.yml`, `placeholders.json`, in `proxy` mode
  `docker-config.json`, `ready` and, after a failed reaper teardown, `last_error`. A
  box is reused only when it is running, has `ready`, its `state.json` names the same
  worktree, and it was made in the repo's current network mode. `data/boxes/<key>.lock` is held while a
  gate runs in the box and during teardown. Progress shows up as events: `box_up`
  (phase timings and image sources), `box_waiting`, `box_failed`, `box_down`,
  `box_teardown_failed`.
- **Admission.** Under `data/boxes/.admit.lock`, against `boxes.memory_budget`,
  `boxes.max` and `stack.max_boxes`. If it doesn't fit, it retries every 15 s for up
  to 2 hours, and `box_waiting` names the boxes holding capacity. A box that can never
  fit fails at once.
- **Failures.** Worker-side setup failures (inner daemon, Docker config, reset,
  preload, image prune, mount check, `files:`, admission) are errors and escalate the
  run. Failures the branch may cause (in-box builds, `compose config`, `prepare`,
  `compose up`) become the failed gate `box` that the agent fixes. Either way the box
  is torn down first.
- **Host safety.** Root in the box is the real root on the worktree, so: worktrees
  must be on a `nosuid,nodev` mount; the box is swept (`chown`, drop setuid/setgid)
  after setup, after every gate and at teardown. While the stack runs, a setuid/setgid
  leftover stops the run; a file a running service re-created as root right after the
  sweep is only recorded (`box_sweep_incomplete`), because teardown checks the worktree
  from the host once the box is gone. No host execution of worktree content; no privileged
  flags, Docker socket or published ports; `files:` are read-only mounts that never
  enter the worktree agent containers mount. That keeps secrets away from agents
  holding a Claude token; it does not stop a gate command (written by an agent) from
  copying them. A repository's cache volume is reused and writable by box root, so a
  previous run of the same repository could tamper with cached layers or images.
- **Agent shell.** For `agent_shell` repos, `boxshell/` serves a
  per-job unix socket (`data/jobs/<id>.box/box.sock`, mounted alone into the agent
  container; on a worker the daemon serves it) to the `dat-box` client in the agent image.
  The socket fixes the job, so a request can only reach its own run's box. A call takes
  `lock_key` like a gate, runs `ensure`, `compose exec` and the settle sweep, then restores
  the role's read-only paths from a baseline taken beforehand (changed, new and deleted
  files are put back; the reverted list goes to the client and the `box_exec` event). Output
  is redacted line by line against the `files:` values and cut at a cap; a vanished client
  kills its command. At job end every inner container of the box is stopped (`stop_box`:
  services called or not, what ran in them, what they started; the next `ensure` runs
  `compose up -d` again), the worktree is swept, the read-only paths are restored and
  `box_shell_closed` is emitted. A box that can't be stopped is torn down; if that fails too,
  the job fails. `<worktree>.box-shell` marks an open shell: after a crash, startup (and the
  next shell on that worktree) stops the box before the worktree is used. `{path, from}` files are box-only copies (mode 0600/0400, checked by
  `check_from_file`); worker jobs ship `files:` before a shell job starts.
- **Teardown.** The inner daemon is reset, the box is swept from inside, then
  `docker rm -f`, and the box network is removed with whichever uplink it had (proxy
  disconnected, egress container removed), so boxes of either mode, and of earlier dat
  versions, tear down the same way. The host then checks the worktree:
  no file owned by someone else, no setuid/setgid. If that fails, a one-shot
  network-less fixer box sweeps the tree and the check runs again. If it is still
  dirty, teardown errors: from a gate (`ensure`) the run escalates. Once clean, a
  `proxy` box's allowlist file and box dir are removed.
- **Reaper.** `serve` runs it in the background at startup and every 60 s. It
  removes boxes that `serve` created whose run is no longer in a gate state
  (Planning, Chunks, CodeReview, Verify), finishes leftover box dirs of such boxes
  (managed only), and removes box networks, egress containers and box allowlist files
  (`data/proxy/allow/box-*`) nothing owns. A box whose lock is held is
  skipped for that pass. A failing teardown is logged, recorded as
  `box_teardown_failed` when its error differs from the last one, and retried every
  minute; the reaper carries on with the next box. Boxes started by hand
  (`dat stack gate`) are never reaped; `dat stack ls` marks them `(manual: …)`, and
  `dat stack down <key>` removes one.

## LAN workers

A run can be pinned to a worker (`ctx.worker`). Its executor is then a `RemoteExecutor`,
which speaks JSON lines over `ssh <worker> dat worker rpc` to the worker's daemon (spec
`docs/superpowers/specs/2026-10-27-lan-workers-design.md`).

The handshake carries the protocol version (`proto::VERSION`, now 4); laptop and worker must
match, so update both sides together (`dat worker setup` copies this laptop's `dat`). Large
payloads travel as blobs over the same op and chunk framing: an op's arguments over 1 MiB
(a reviewer's input with a big diff) are uploaded first with `blob_put` (size and SHA-256
checked on arrival, a partial upload deleted, unclaimed ones swept after an hour) and the op
names the blob; a result over 1 MiB comes back as `{"$blob": …}` and is read with `blob_get`.
A blob is at most 256 MiB. Its id is random and its metadata holds only owner, size and digest:
never a credential.

The CLI and the app use short `ToolConn` connections that leave no state on the laptop:

- `dat worker status` sends a non-durable `status` message and gets back a `capacity`
  answer: dat's version, Docker, Sysbox, boxes, jobs, runnable repositories and doctor
  checks. The asking laptop's boxes appear by name, other laptops' only as counts.
- `dat worker setup` checks the worker through its owner's shell, copies `dat` when the
  versions differ, and pipes each of dat's image contexts over that shell to the hidden
  `dat worker setup-image` on the worker. Contexts never travel over the RPC: a laptop that
  can only reach `dat worker rpc` must not plant `dat/egress`, which runs with the host's
  network (spec §11a). `--json` streams `{"step", "state", "detail"}` lines and build
  output as `{"log"}`, ending with `{"done": true, "ok": …}`; the app reads that stream.

Workers are configured only in `config/local/<profile>/profile.yaml`. Settings → Workers
rewrites just the `workers:` block of that file, and refuses to save over a file that changed
since the form loaded.

**MCP on workers** (run host spec §6): prefetch runs on the laptop and travels in the job input. For live calls the job gets a `WorkerMcp { key, servers, endpoint }` and calls the worker's forwarder (`dat-mcp forward`, container `dat-mcp-fwd-<root id>` on `dat-agents`). The forwarder hands each request to the daemon over `data/worker/mcp/fwd.sock`. The daemon resolves the key to the job's route and sends `mcp_call` on that laptop's connection. The laptop checks it against the op's grant (`data/mcp/worker/<id>.json`; the run records only the id) and posts it to the gateway's agent listener on `127.0.0.1:8782`, and an `mcp_reply` goes back.

- **Not stored:** calls are messages, never op events.
- **Large bodies:** over 1 MiB they go as blobs.
- **No retries:** a broken connection gives the agent "outcome unknown", and nothing is retried.
- **Grants:** live from the worker's `{"mcp": "started"}` event, revoked once the job's verdict is saved (or it settles with an error, or is cancelled), and restored before a resume.

## MCP gateway and prefetch

Roles can read from MCP servers (for example Loki logs) without ever holding the
server's credentials. The `dat-mcp` container (image `dat/mcp`) is the only place
that has them. Each job gets a per-job key bound to a grant, a list of allowed
tools with argument limits (time range, result size, denied args). Every call is
checked against the grant, forwarded, size-capped and written to an audit file.
Two mechanisms use it: **prefetch** (dat runs a fixed set of queries before the
job and puts the capped results in `/job/input.json` under `mcp_prefetch`) and **live calls** (the agent
calls granted tools itself, up to `mcp_max_calls`). If a server is down or needs
a login, the job escalates and an inbox item is raised. Design:
[the MCP gateway spec](superpowers/specs/2026-10-26-mcp-gateway-design.md). Roles with MCP run
on LAN workers too: see **MCP on workers** under "LAN workers".

## Claude subscriptions and quota

`pool.rs` picks a subscription for each job. It skips exhausted ones and
respects each subscription's concurrency limit. Every agent run streams usage
signals back, which update the subscription's 5-hour and weekly utilization and
reset times (`credentials`, `quota_samples` tables). An exhausted subscription
is skipped until its reset. When none is left, runs wait in `WAITING_QUOTA` and
resume automatically. When no login exists for the model's provider, or every saved one was
refused, waiting doesn't help: an inbox item asks you to connect one.

Subscriptions are `CLAUDE_TOKEN_<NAME>` entries in `.env`. An optional
`config/credentials.yaml` sets per-subscription limits such as `max_concurrent`
or `enabled`.

## State and usage

`data/state.db` is SQLite:

| Table | Holds |
|---|---|
| `events` | Append-only log: every job start/finish (role, model, tokens, cost), state change, inbox answer |
| `issues` | One row per run (ticket key or `<repo>-pr<id>`), current state, context JSON |
| `inbox` | Questions and decisions waiting for you |
| `findings` | Review findings and verifier verdicts |
| `credentials`, `quota_samples` | Subscription state and quota readings over time |

The Usage tab is a set of queries over `events`: cost and tokens per model and
per time bucket, and per run and role ("What it was spent on"). Estimated quota
per job splits the measured rise of each quota window across the jobs that ran
during it, by cost.

Agent transcripts are kept in `data/jobs/<job>/stream.jsonl` and are shown live
in the run detail.

## Configuration layers

```
profiles/default/profile.yaml           base for every profile
  └ profiles/<name>/profile.yaml        team profile (in Git)
      └ config/local/<name>/profile.yaml   your Settings changes (not in Git)
profiles/<name>/repos.yaml              team repositories (in Git)
  └ config/local/<name>/repos.yaml      your repository changes (not in Git)
```

Layers deep-merge. Maps merge, other values replace, and `null` deletes a key or
repository. Settings writes only the difference from the team profile into
`config/local/`. **Reset to team profile** deletes that folder. The active
profile name is in `config/active_profile` (per machine) or `DAT_PROFILE`.

`dat serve` hashes these files plus `.env` and `config/credentials.yaml`. When
the hash changes, it finishes the current steps and reloads.

### Checkouts

Each repository resolves to a source checkout that worktrees are created from:

1. `source:` in the repository entry. A relative path is relative to the
   project folder, and `~/` means your home directory.
2. Otherwise `vcs_defaults.source_dir/<repo name>`.
3. If that folder is not on this machine, a managed bare clone in
   `data/repos/<vcs>/<owner>/<repo>.git`, cloned on first use.

### Credentials

| Service | Order |
|---|---|
| Jira | `JIRA_EMAIL` + `JIRA_TOKEN` → `acli` login |
| Bitbucket | `BITBUCKET_EMAIL` + `BITBUCKET_TOKEN` → `bkt` login |
| GitHub | `GITHUB_TOKEN` → `gh auth token` |
| GitLab | `GITLAB_TOKEN` → `glab` login token |
| Git (managed clones) | provider token over HTTPS (served by `dat git-credential`, never written to Git config) → your SSH key |

`dat doctor` reports which method each service uses on this machine.

### Finding the project folder

`dat` and `dat-app` use `DAT_ROOT` if set. Otherwise they look for the folder
that contains `profiles/default/profile.yaml`: `dat` checks the current directory
first, then both check the folders above the executable. So
`target/release/dat` works from anywhere inside or outside the checkout.

## Code map

Per-module detail with diagrams: [code reference](reference/README.md).

| Path | What |
|---|---|
| `crates/dat/src/flow/` | Ticket state machine, serve loop, job dispatch |
| `crates/dat/src/review/` | Review state machine |
| `crates/dat/src/runner/` | Agent containers, proxy, stream parsing |
| `crates/dat/src/pool.rs` | Subscription selection |
| `crates/dat/src/profile/` | Profiles, layering, checkouts |
| `crates/dat/src/settings/` | Settings read/save, secrets, package install, doctor |
| `crates/dat/src/config.rs` | `.env`, agents, credentials, provider tokens |
| `crates/dat/src/tracker.rs`, `vcs.rs`, `hosted_vcs.rs` | Jira/local tracker; Bitbucket/local and GitHub/GitLab |
| `crates/dat/src/packages.rs` | Workflow package manifests |
| `app/src-tauri/src/main.rs` | App backend: DB queries, `dat` calls, tray, notifications |
| `app/src/*.tsx` | App screens |
