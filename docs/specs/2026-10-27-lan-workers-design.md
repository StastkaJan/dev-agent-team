# LAN workers: issue-track runs on other machines

Status: draft for review, 2026-10-27. Tracking: #6. Builds on stack boxes (#7, PR #8).

## 1. Goal

A ticket's run, meaning its agent jobs, gates and stack box, can execute on another machine
on the LAN (a "worker"). Meanwhile the laptop keeps the state machine, the SQLite DB, the
tracker and VCS credentials, push and PR creation, and the app.

A worker is a Linux PC with Docker, Sysbox, git, sshd and `dat`:
- It needs **no clone of the project and no git or tracker credentials.** The laptop ships
  code, `files:` and per-job Claude tokens over SSH.
- It may be someone's everyday PC that dat doesn't own, so dat never runs `sudo` there.
- It can sit on an unstable network: short drops must not cost work.

Non-goals for v1:
- the PR review track, chat and package authoring (they stay on the laptop);
- workers outside the LAN or behind NAT (SSH reachability is assumed);
- Windows and macOS workers;
- resuming an agent job in the middle of a job.

## 2. Decisions

| Topic | Decision |
|---|---|
| Split | The laptop orchestrates. A run is pinned to one machine (laptop or worker) for its lifetime, until it migrates. |
| Code structure | An `Executor` trait: `LocalExecutor` is today's code, and `RemoteExecutor` sends each call as an RPC. On the worker, `dat worker` runs the same `LocalExecutor`. |
| Transport | SSH plus stdio RPC (JSON lines). Auth and encryption come from SSH keys and sshd. |
| Network drops | A detached worker daemon owns the work. Ops are durable and idempotent, and the laptop resumes them after reconnecting. |
| Code sync | git's smart protocol tunnelled through the RPC. Shallow first fetch, incremental after that, and the agent's commits are fetched back. No bundles and no worker credentials. |
| `files:` | Shipped from the laptop with each box, mounted read-only, deleted at teardown. |
| Host images | Built on the worker from its fetched git history at the run's base commit, labelled with the context tree hash. |
| Placement | Automatic, by free capacity. Per-repo `run_on: local \| workers \| any`; `dat start --on <machine>` overrides. |
| Worker loss | Wait (`WAITING_WORKER`), then migrate from the last synced commit. |
| Configuration | Workers live in the laptop's local layer only. They can be edited in the app (Settings → Workers) or in the file, which the app can open externally. |
| v1 scope | The issue track (`flow.rs`) only. |

## 3. Architecture

```
laptop: dat serve ── flow.rs ── App::executor(run) ─┬─ LocalExecutor (runner, gates, stack, git)
   DB, tracker, VCS, push, app                       └─ RemoteExecutor(worker)
                                                          │ ssh <target> dat worker rpc   (stdio pipe)
                                                          ▼
                                    worker: dat worker daemon (unix socket) ── LocalExecutor
                                            data/worker/ops/<id>/{status,events.jsonl,result}
```

### 3.1 The `Executor` trait
These are the operations the issue track performs on the machine that owns a run. They
replace the direct calls from `flow.rs` to `runner::run`, `gates::*`, `stack::*` and the
worktree `git::*` functions.

- `capacity() -> Capacity`: box budget (total, used), running boxes, free job slots, Docker
  and Sysbox health, and per repo whether it's runnable (images available or buildable).
- `sync_code(repo, wants)` / `fetch_commits(repo, key, since) -> sha`: §5.
- `prepare_worktree(key, repo, branch, start)`, `restart(key, branch, base)`, `forget(key)`.
- `agent_job(JobSpec) -> stream<Signal> + Outcome`. `JobSpec` holds the agent config, role
  prompt, schema, input JSON, token (variable and value), proxy key and refs.
- `gate(Target, kind: setup | tests | green) -> stream<box event> + Vec<GateResult>`.
- git on the worktree: `head`, `diff(base, stat)`, `changed_files(base)`, `commit_all(msg)`,
  `reset_to(sha)`, `squash(base, msg)`.
- `sweep(key)`, `teardown(key)`, `reap(keep)`.

The laptop-side `RemoteExecutor` writes incoming `Signal`s to its own
`data/jobs/<id>/stream.jsonl` and applies `pool::apply` locally, so the app's live transcript
and quota tracking work unchanged.

Not in the trait, because they stay on the laptop: `git::push`, the PR and tracker calls,
`ensure_source`, the DB, the inbox and credential selection.

### 3.2 The run's record
- `ctx.worker: Option<String>` is the worker name; `None` means the laptop. It's set at
  placement (§6) and changed only by migration (§7).
- `ctx.synced_sha` is the last agent checkpoint the laptop has fetched back.

The app shows the machine in the run detail, and `dat status` and `dat stack ls` gain a machine
column.

## 4. RPC protocol

### 4.1 Processes
- **`dat worker daemon`.** Runs detached on the worker. It is started by `dat worker rpc` with
  `setsid` if it isn't running, or as a systemd user unit (`dat worker setup` offers one). It
  listens on `data/worker/daemon.sock` (mode 0600). One daemon serves all laptops that
  connect.
- **`dat worker rpc`.** A thin pipe between stdio and the daemon socket. The laptop starts it
  with
  `ssh -o BatchMode=yes -o ServerAliveInterval=10 -o ServerAliveCountMax=2 <target> dat worker rpc --root <root>`.
  When SSH drops, only this pipe dies.
- **Transport for tests.** `RemoteExecutor` takes a pluggable command. Tests use
  `dat worker rpc --root <dir>` without SSH (§10).

### 4.2 Messages (one JSON object per line)
- **Handshake:** `{"op":"hello","version":N,"client":"<laptop id>"}` →
  `{"ok":{"version":N,"worker":"<name>"}}`. A mismatch fails with "update dat on <worker>".
- **Start:** `{"start":{"id":"<uuid>","op":"<name>","args":{…}}}`. The laptop generates the id.
  Starting an id the daemon already knows is deduplicated, and the daemon answers with the
  op's current state.
- **Follow:** `{"follow":{"id":"<uuid>","from_seq":S}}` returns the stored events with
  `seq ≥ S`, then streams new ones as `{"event":{"id":…,"seq":n,"data":{…}}}`, ending with
  `{"result":{"id":…,"ok":…}}` or `{"result":{"id":…,"err":"…"}}`.
- **Cancel:** `{"cancel":{"id":"<uuid>"}}` kills the op's containers or processes and marks it
  cancelled.
- **Ping:** `{"ping":n}` → `{"pong":n}`, every 10 s.
- **Bulk data** (`files:` contents, git tunnel bytes) travels as
  `{"chunk":{"id":…,"seq":n,"b64":"…"}}`, up to 1 MiB per chunk.

### 4.3 Durability and resume
- Every op lives in `data/worker/ops/<id>/`:
  - `status`: running, done, failed or cancelled;
  - `events.jsonl`: append-only, with sequence numbers;
  - `result`.

  Secret material (tokens, `files:` contents) is never written there; only names and sizes are.
- **Reconnect.** After a missed pong or EOF, the laptop reconnects with backoff (1, 2, 4 … 30 s),
  sends `hello`, then `follow` for every op it still awaits, using its last seen `seq`. On the
  laptop, events are applied once per (op, seq), so `stream.jsonl` gets no gaps and no
  duplicates.
- **Laptop restart.** Op ids are stored in the run's ctx (`ctx.remote_op`), so a restarted
  `dat serve` resumes following them.
- **Worker cleanup.** An op no client has followed for 24 h is cancelled and marked abandoned.
  Op dirs older than 7 days are deleted.
- **Daemon restart.** Ops still running are failed with `WorkerRestarted`, and their containers
  are removed by the box reaper and `runner`'s orphan cleanup. The laptop handles this like a
  failed job and redoes it from the last checkpoint.

### 4.4 Concurrency and limits
One SSH connection per worker carries all ops. The worker enforces its own limits:
- the box budget, from its own `boxes:` settings;
- its own `jobs:` limit, set by the laptop's worker entry but capped by the worker's local
  config.

`start` answers `busy` when the worker is out of slots, and the laptop's scheduler waits. The
laptop's `--max-jobs` now limits laptop-local jobs only.

## 5. Code sync

- **Worker storage.** One shallow bare repo per repository: `data/repos/remote/<repo>.git`. It
  is filled only through the tunnel.
- **Laptop → worker** (`sync_code`). The worker runs
  `git fetch --depth=<depth> --update-shallow ext::"dat worker relay <op>"` for the base commit,
  the run's start point, and the existing PR branch if the run continues a PR. The relay pipes
  git's protocol over RPC chunks to `git upload-pack <source>` on the laptop.
  - **The first fetch** is shallow; `depth` defaults to 20, and the repo's `stack.history_depth`
    can override it.
  - **Later runs** send only the objects the worker lacks; git negotiates them.
  - **A base older than the shallow boundary** makes the worker deepen just enough
    (`--deepen`).
- **Worker → laptop** (`fetch_commits`). After every agent checkpoint (`commit_all`), the
  laptop runs `git fetch ext::"…" refs/heads/<run branch>:refs/dat/run/<key>` against
  `git upload-pack` on the worker, through the same tunnel.
  - **Only the run's branch** is fetched, so a worker can't change any other ref on the laptop.
  - **After the fetch** the laptop sets `ctx.synced_sha`.
  - **Push and PR creation** use the laptop's `refs/dat/run/<key>`.
- **Failures.** A dropped transfer is simply retried: git discards partial packs and
  renegotiates. `git fsck --connectivity-only` runs on the fetched tip before
  `synced_sha` moves.
- **Requirements:** `git` on the worker (doctor checks it). There are no credentials on the
  worker, and it never contacts a forge itself.

## 6. Images and `files:` on workers

### 6.1 `files:`
- **Resolved on the laptop.** When `ensure` needs a new box on a worker, the laptop resolves
  `files:` from its own source checkout. All of today's rules apply: matches must be
  gitignored in the source and in the run's branch, must be regular files, at most 50 per
  pattern, and no magic pathspecs.
- **Sent before the gate op.** The contents travel as chunks in a separate `box_files` op that
  runs before each gate op; the gate op carries only names, sizes and modes. The worker writes
  them to `data/boxes/<key>/files/` and mounts each one read-only, at its worktree path, into
  the box only. They are deleted when the box is torn down, forgotten or reaped.
- **Checked, not re-resolved.** The worker can't re-run the laptop's `files:` patterns, so it
  checks the shipped list itself: names, caps, modes, and that a repo with patterns ships files
  and one without ships none. A laptop could ship other files than its patterns name, but only
  into its own box, read-only.
- **Modes.** The directory is 0700, so other users on the worker host can't reach the files.
  Each file keeps its source mode masked to 0755, as a local run would: in-box services
  running as another uid (the app container's own user) must read them, and build-context scripts keep
  their exec bit. Setuid, setgid, sticky and group/other write are never shipped.

### 6.2 Host images
- **A `preload_images` entry with a `context`:**
  1. The worker looks for an image labelled `dat.context=<tree hash of the context at the run's
     base commit>`. If there is one, it's used.
  2. Otherwise the worker builds one from its bare repo, outside any box:
     `git archive <base> <context>` plus the shipped `files:` that live under the context
     (e.g. `docker/app/entrypoint.sh`), piped to
     `docker build --label dat.context=<tree> --build-arg … -t <image> -`.
- **Never from the branch.** Builds always use the **base** commit, never the agent's branch.
  A branch-changed context still builds inside the box, exactly as today, so agent-written
  Dockerfiles never run on the worker host.
- **Disk.** Per image, only the newest three `dat.context` versions are kept.
- **A plain entry** (no `context`) can't be built automatically. Capacity reports the repo as
  not runnable on that worker until the image exists, and doctor says so.
- **Box image.** `dat/box`, `dat/egress` and `dat/proxy` are built on the worker by
  `dat worker setup` (§9).

## 7. Placement and capacity

### 7.1 Configuration (laptop, local layer only)
```yaml
# config/local/<profile>/profile.yaml
workers:
  desk-pc:
    ssh: mrc@desk-pc.lan        # user@host[:port]
    root: ~/dat-worker          # dat root on the worker
    jobs: 3                     # agent jobs at once on that worker
    drain: false                # true = no new runs; existing runs finish
```
- **The local layer only.** `workers` is refused in the team profile layer: profile load fails
  with "workers belong in config/local/…".
- **Per repo:** `run_on: local | workers | any`, default `any`. It is allowed in the team
  profile, because it holds no machine names.

### 7.2 Placing a run
- **When.** A run is placed the first time it needs a machine: worktree creation in
  Planning.
- **Candidates:**
  - machines allowed by `run_on` or `dat start --on <machine>`;
  - only workers that are reachable, healthy and runnable for the repo;
  - `drain: true` workers are excluded.
- **Order.** Candidates are ordered by free box memory (stack repos) or free job slots
  (others), then by fewest running runs. The laptop is a candidate under `local | any` and
  is used when no worker qualifies.
- **When nothing fits,** the run waits as today, with `box_waiting` or the job semaphore,
  re-placing every minute.
- **A pure function.** `place(run_on, override, capacities) -> Choice` emits a `placed` event
  with the machine and the reason.

### 7.3 Workers in the app (Settings → Workers)
- **A table with one row per worker:**
  - name, SSH target, root, jobs, drain;
  - live status from `dat worker status --json`, refreshed every 30 s while the tab is open:
    reachable (with round-trip time), dat version, Docker, Sysbox, box budget (used/total),
    running boxes and jobs, and which repos are runnable.
- **Edit in place.**
  - Rows can be added, edited and removed inline.
  - Validation: the name is a valid key; `ssh` matches `user@host[:port]`; the root is
    absolute or `~/…`; jobs ≥ 1.
  - Saving goes through `dat settings workers-save` (JSON on stdin), which writes only the
    local layer. `dat serve` reloads through its config hash.
  - If the file changed on disk since the form loaded, saving is refused with "changed outside
    the app — reload".
- **Per-row actions:**
  - **Test connection** runs `dat worker check <name>`: SSH, the handshake, and the worker
    doctor, with the results inline.
  - **Set up** runs `dat worker setup <name>` (§9), streaming into a panel.
  - **Drain/Undrain.**
- **Open config file** opens `config/local/<profile>/profile.yaml` with the system editor
  (the Tauri opener's `open_path`), for anything the form doesn't cover.
- **The CLI matches:** `dat worker list | add | rm | check | setup | drain | status`.

## 8. Worker loss and migration

- **Reconnects are invisible.** The run stays attached through reconnects (§4.3).
- **After `worker_timeout`** (default 15 min) without a connection, the run goes to the new
  state `WAITING_WORKER`. It shows in the app and inbox as information, not an escalation.
- **Migration.** After `migrate_after` (default 0 extra minutes), the run migrates:
  1. **Place.** It is placed again (§7.2), excluding the lost worker.
  2. **Reset.** The new machine syncs code (§5) and creates the worktree at `ctx.synced_sha`.
     Work after that commit is redone; at most one agent job is lost. The old box isn't reused;
     the new machine builds a fresh one.
  3. **Record.** `ctx.worker` changes, and a `migrated` event records from, to and synced_sha.
- **Old worker returns.** The laptop cancels the run's ops there and sends `forget(key)`
  (teardown plus worktree removal). The laptop's `refs/dat/run/<key>` is the only truth.
- **No machine has room.** The run stays in `WAITING_WORKER` and escalates after 2 h.
- **Manual moves.** `dat run move <key> --on <machine>` and `--local` move a run on demand,
  for example before shutting a worker down. Both use the same migration path, and the old
  worker is cleaned up immediately.

## 9. Worker setup and doctor

- **What a worker needs:**
  - Linux, Docker ≥ 28, Sysbox, git and sshd, with the laptop's key in `authorized_keys`;
  - `dat` at the laptop's version;
  - a worker root with `data/worktrees` on a `nosuid,nodev` mount.
- **`dat worker setup <name>`**, run on the laptop over SSH. It is idempotent:
  - **Checks** every requirement and prints the exact fix: the Sysbox install hint, the mount
    plus fstab line, `usermod -aG docker`. **dat never runs `sudo` there.**
  - **Copies the laptop's `dat` binary** when the worker's version differs (same architecture
    only, otherwise it prints how to install it).
  - **Builds `dat/box`, `dat/egress` and `dat/proxy`** on the worker. Their Dockerfiles and
    build contexts are shipped over RPC.
  - **Starts the daemon,** and offers a systemd user unit.
- **Worker-side settings.** `<root>/config/local/worker/profile.yaml` holds `boxes:` (budget,
  max) and `jobs_max`. The worker's owner decides how much of their PC dat may use, and the
  laptop can't raise it.
- **The laptop's `dat doctor`** gains a Workers section: per worker, whether it is reachable,
  its version, its health, and which repos are runnable.

## 10. Testing

- **Unit:**
  - the RPC codec: framing, chunks, seq ordering, idempotent `start`, resume from `seq`,
    version mismatch;
  - `place()` over capacities and `run_on`;
  - the migration decision;
  - workers config validation, and the refusal in the team layer;
  - `files:` shipping, with no contents written to op logs;
  - the git tunnel's ref restriction (only the run branch accepted).
- **Loopback e2e, on one machine, no SSH:**
  - The `RemoteExecutor` command is `dat worker rpc --root <tmp worker root>`.
  - A full issue-track run on the e2e sandbox: a calcstack box on the "worker", commits fetched
    back, a push to the local VCS from the laptop root.
  - **Fault injection:**
    - kill the pipe mid-agent-job → resume, with no duplicate `stream.jsonl` lines;
    - kill the daemon → the job is redone from the checkpoint;
    - block reconnects longer than `worker_timeout` → `WAITING_WORKER` → migration to local.
- **Flaky network:** a relay that drops the connection every N seconds during a run; the run
  must still reach PR_DRAFT.
- **A real LAN run:** a second PC running atlas in `network: open` (recipe from PR #8).
  Acceptance:
  - the run reaches PR_DRAFT, with agent jobs and gates on the worker and the push from the
    laptop;
  - the worker has no clone of atlas and no git credentials;
  - `dat worker status` shows the box during the run.
- **Docs:** a MANUAL chapter on workers (setup, the app, moving runs), HOW_IT_WORKS, and this
  spec.

## 11. Resolved review points
- **`--max-jobs`** covers laptop-local jobs only. Each worker has its own limit (§4.4). There is no
  global cap on top.
- **Shallow `depth: 20`** is the default. Deeper history can be fetched on demand later.
- **One daemon serving several laptops** is supported. Op ids are random, so laptops don't see
  each other's ops, and they share the worker's box budget and job limit.

## 11a. Decisions from planning
These came up while writing Plan 1 against the current code.

- **Commit identity.** The worker's bare repo uses the laptop's `user.name`/`user.email`, sent with
  `sync_code`, so commits look like local runs.
- **Workers never run commands on their host.** `setup_host` exists to use the laptop user's own
  git/npm credentials, and a worker has none, so worker runs use only the repo's `setup:`. That runs
  in the repo's image container, or in the box, behind the proxy.
  - A repo whose setup needs private credentials gets them as a box's `files:` (e.g. an `.npmrc`
    with a token), like atlas's `GITLAB_NPM_TOKEN`.
  - A repo that has only `setup_host` can't run on workers. `--on` refuses it with this advice,
    placement skips workers for it (Plan 3), and doctor says why (Plan 4).
  - The one exception is §6.2's host image build. It runs a Dockerfile from the base commit, which
    is the project's committed code, exactly as `preload_images` does on the laptop. Such a build
    can `FROM` any image the worker can pull, and can reach the worker's LAN over Docker's default
    bridge. It gets no host network, mounts, socket, secrets or SSH, it is pinned to the default
    builder, and shipped `files:` may add files to the context but never replace tracked ones.
- **`/refs` mounts** (the profile's other repositories, read-only for agents) aren't available on
  workers in Plan 1. Plan 2 syncs them shallowly through the same tunnel.
  - Depth 1 is what an honest worker asks for. The laptop exports every branch tip of each profile
    repo (its `origin/*` tips, or its local heads when it has no origin), so a hostile worker can
    deepen and read the full history of those branches. That is the same trust as code sync: a
    worker sees what it is sent and its ancestry, and nothing outside the profile's repos.
- **The fetch-back ref is `refs/dat/run/<key>`,** not `refs/dat/<key>`. The review track already
  uses `refs/dat/<key>/head`, and git refuses a ref that is also a prefix.
- **Tunnel details.**
  - The laptop's `upload-pack` runs on the source's git dir with `--strict`. It exposes only temporary
    `refs/dat-export/<attempt>/<sha>` refs, one per commit the worker needs, and hides everything else
    (`uploadpack.hideRefs=refs/`, `uploadpack.hideRefs=HEAD`, then `!refs/dat-export/<attempt>`).
    All three `allow*SHA1InWant` options are passed as `false`. These are command-line `-c` options,
    which the repository's own config can't override. A worker therefore can fetch only the commits it
    was sent and their history. It can't fetch the laptop's other branches, or history not reachable
    from the commits it was sent, by name or by SHA. §5 doesn't say how upload-pack is restricted;
    this is how.
  - Each attempt's export refs are deleted when it ends, errors included. The worker keeps synced
    commits reachable as `refs/dat-sync/<sha>`.
  - **The tunnel always speaks protocol v0.** upload-pack never gets a `GIT_PROTOCOL` from the other
    side, because v2's `fetch` serves any object by id, hidden or not. git sets none for `ext::`
    commands anyway.
  - **Accepted probing limits.** Plain upload-pack still answers some questions about what it hides.
    A worker can use `deepen` (`--deepen`/`--depth`) to get as much of the sent commits' history as
    it likes. `deepen-not <ref>` tells it whether a guessed ref name exists, even a hidden one, and
    whether that ref is related to a sent commit. `have` and `shallow` lines tell it whether a SHA it
    already knows exists. None of these lets it fetch anything else.
  - Fetch-back goes into `refs/dat-incoming/<key>` with `fetch.fsckObjects=true`. It moves to
    `refs/dat/run/<key>` only after the connectivity check.
- **Shared Docker on the loopback e2e.** One machine means one Docker. The laptop's reaper never
  touches worker-owned boxes, the worker reaps only its own, and the test points the worker's
  allowlist dir at the shared proxy's.
- **One dat root per Docker host owns `dat-proxy`.** There is one `dat-proxy` per Docker host, and it
  mounts one root's `data/proxy/allow`. Every other root on that host must share that root's
  `data/proxy`, as a symlink or a bind mount. This covers a worker daemon on a PC that also runs its
  own `dat serve`, and the loopback e2e. If the running proxy mounts some other directory, dat refuses
  to start jobs. The error names the owning root and says what to share. dat never recreates the proxy
  out from under another root.
  - Even with a shared `data/proxy`, roots on one Docker host still share box network, egress
    container and allowlist names. A laptop's orphan pass can remove another root's box network or
    fresh allowlist while that root is creating a box. One box creation then fails, and its run
    retries or escalates.
  - Deferred (Plan 3): give networks, egress containers and box allowlists root labels or prefixes,
    and have the orphan passes skip other roots' (as `reap` does for boxes).
- **An `open` box's egress drops the Docker host's own addresses,** listed from the daemon's side
  (a short `--network host` container), not from wherever dat runs. That holds for a remote
  `DOCKER_HOST`, a docker context, or dat itself in a container (the PoC). The list is a snapshot
  taken when the egress starts: after a DHCP or VPN change, the next box start picks it up. An empty
  list is an error, never an egress that drops nothing.
- **A daemon restart stops the gates it left behind.** Gates run inside the box, and nothing times
  them out once their daemon is dead. Before it listens, a new daemon removes every inner `dat-gate-*`
  container in each running box of its own root. It also kills every process with `DAT_GATE=` in its
  environment, in every inner container. If it can't confirm that worked, it drops the box's `ready`
  marker, so the next gate rebuilds the box. `dat serve` does the same at start for its local boxes.
  The daemon thaws its root's stranded (paused) boxes at start and on every `reap`, like the laptop's
  reaper.
- **What a worker sends back is bounded.** Every message line is capped at `LINE_MAX`. A worker can
  send at most 2 GiB through one tunnel; past that the tunnel and its fetch fail. A fetch-back of a
  run branch is far smaller. Event counts per op and transcript size aren't capped yet.
- **`dat stack ls` machine column** moves to Plan 4, together with `dat worker status`.
- **Laptops sharing a worker are trusted to cooperate.** A laptop names itself in `hello`, and keys and
  job ids go to whoever claims them first. So a laptop can lock another one out of names it doesn't
  use, or claim to be another laptop. Laptops naming the same repo share its cache volumes. Laptops
  choose `network` and `managed`.
  - What the worker guarantees is the boundary between a laptop and the worker's **host**: no host
    code execution, and no host file reads or writes outside its own data dirs.
  - So git in `dat worker` processes ignores the worker owner's system and global git config and
    attributes file (`dat_core::git::set_worker_mode`): a laptop's `.gitattributes` can't pick the
    owner's filter drivers (`git lfs install`), and only the repository config dat writes applies.
    Commits on a worker carry the laptop user's identity, which the sync writes there.
  - It does not guarantee isolation between laptops that act against each other. Give hostile
    laptops separate workers, or separate worker roots.
- **Agent-written processes in a box can't race the agent container's mounts.** The run's box is
  paused while an agent container is created, then resumed. Every host git call on a worktree uses
  the git dir pinned when the worktree was created, never the worktree's agent-writable `.git` file
  (Task 5b).

## 12. Follow-ups
- Moving the PR review track and chat to workers.
- Resuming an agent job mid-job, with a checkpoint inside a Claude session.
- Workers behind NAT or off the LAN: a relay, or the worker dialling the laptop.
- macOS workers (Lima VM backend).
