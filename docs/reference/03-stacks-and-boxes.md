# Stack boxes, agent shell and agent terminals

How dat runs a repository's compose stack in a per-run Sysbox box, lets agents run commands in it (`dat-box`), and runs interactive `claude`/`codex` terminals in an agent container.

## High level

A repository with a `stack:` block in its repo config does not run gates on the host. Each run (issue key or review key) gets a **box**: a container under the `sysbox-runc` runtime that runs its own `dockerd`. The run's worktree is bind-mounted at `/work`, the project's compose stack (or a Dockerfile image) runs inside, and every gate command is a `docker compose exec` (or `docker run`) through the inner daemon. Box state lives in Docker labels and in `data/boxes/<key>/`, never in SQLite, so the same code runs on a LAN worker ([stack.rs:1](../../crates/dat/src/stack.rs#L1)).

With `stack.agent_shell: true`, an agent job also gets a per-job unix socket. The `dat-box` client in the agent image sends one shell command per connection; the **gateway** (`boxshell/`) runs it in the box under the same key lock as gates, streams redacted output back, then uses the **guard** to put back any file under the role's read-only paths that the command changed.

`agent_term.rs` is a separate, smaller feature: `dat agent-term` runs an interactive `claude` or `codex` for a phone/desktop terminal inside a hardened agent container, with the terminal's folder at `/work`. It shares the agent container setup, not the box.

```mermaid
flowchart LR
  Orch["Orchestrator (flow.rs, gates.rs)"] -->|"gate on stack repo"| Stack["stack.rs boxes"]
  Exec["executor.rs"] -->|"open_shell"| BS["boxshell gateway"]
  Agent["agent container (02-agent-runtime)"] -->|"dat-box over unix socket"| BS
  BS -->|"stack::shell"| Stack
  BS --> Guard["boxshell/guard.rs"]
  Stack --> Docker["host Docker + Sysbox"]
  Stack --> Proxy["dat-proxy"]
  Worker["LAN worker daemon (04-workers)"] --> Stack
  Remote["dat remote serve (05-remote-and-relay)"] -->|"dat agent-term"| Term["agent_term.rs"]
  Term --> Docker
  Doctor["dat doctor (07-config-chat-mcp)"] -.->|"checks"| Stack
```

Neighbours: gate scheduling in [01-orchestrator.md](01-orchestrator.md), agent containers and dat-proxy in [02-agent-runtime.md](02-agent-runtime.md), worker side in [04-workers.md](04-workers.md), the terminal launcher in [05-remote-and-relay.md](05-remote-and-relay.md), `Stack`/`Boxes` config in [07-config-chat-mcp.md](07-config-chat-mcp.md).

## Concepts

| Term | Meaning in code |
|---|---|
| stack | `Repo.stack` (`profile::Stack`): `compose` or `dockerfile`, `service`, `user`, `workdir`, `preload_images`, `files`, `cache`, `prepare`, `memory`, `cpus`, `max_boxes`, `network`, `agent_shell`. |
| box | Container `dat-box-<key>` from image `dat/box` (pinned `docker:29.9.2-dind`), entrypoint `dockerd --host=unix:///var/run/docker.sock`, runtime `sysbox-runc`. |
| key | Run key, also the worktree directory name. `valid_key`: ASCII alnum, `-`, `_`, `.`, no `..`, not ending `.gitdir`. |
| Sysbox | OCI runtime that lets a non-privileged container run its own dockerd. Box root still owns files it writes to `/work` as host root, hence sweeps. |
| checkout | [stack.rs:195](../../crates/dat/src/stack.rs#L195) `Checkout`: one repo's worktree in the box. `checkouts` ([stack.rs:1804](../../crates/dat/src/stack.rs#L1804)) lists the primary first (`/work`, project `None`), then each peer. |
| peer | A second repo whose stack runs in the same box for one ticket ([peers.rs:9](../../crates/dat/src/peers.rs#L9) `Peer`). Mount `/peers/<repo>`, compose project `-p <repo>`, override `/dat/override-<repo>.yml`. On a worker too since protocol 6. |
| peer worktree | `data/worktrees/peers/<repo>/<key>`, inside the `data/worktrees` mount (same `nosuid,nodev`), detached at a recorded sha. |
| `DAT_CACHE` | Env var for `prepare`: that checkout's cache root, `/var/lib/docker/dat-cache` for the primary, `/var/lib/docker/dat-cache/<repo>` for a peer ([stack.rs:233](../../crates/dat/src/stack.rs#L233)). |
| compose project | Project compose file plus dat's `/dat/override.yml` (sysfs tmpfs masks, `NO_PROXY`, build network, cache mounts). |
| box network | Internal Docker network `dat-box-<key>` with isolated gateway. Only the box and its uplink are on it. |
| network mode | `proxy` (default): uplink is `dat-proxy` with a per-box proxy key `box-<random>` and an allowlist. `open`: uplink is an egress container. |
| egress container | `dat-egress-<key>` from `dat/egress` (alpine + iptables): NAT to the public internet, drops private ranges and host addresses. |
| cache volume | `dat-boxcache-<repo>-<n>`, mounted at the inner `/var/lib/docker`; leased by one box at a time, `n < max_boxes`. |
| preload | Copy a host image into the box (`docker save | docker load`) or build it in the box if the branch changed its context. |
| `files:` | Git-ignored secret files mounted read-only into `/work/<path>`; `{path, from}` entries mount a private 0600/0400 file. |
| sweep | `chown` everything under `/work` back to the host uid and drop setuid/setgid, run as box root. |
| ready | `data/boxes/<key>/ready`: written last in setup; a box without it is never reused. |
| managed | `dat.managed=true`: created by `serve`, reaped automatically. `dat stack gate` boxes are unmanaged. |
| agent_shell | Stack flag that gives qualifying agent jobs a box shell socket. |
| gateway | `boxshell::Gateway`: the per-job unix socket server. |
| guard | `boxshell::guard`: snapshot and restore of read-only paths, symlink-safe. |
| shell marker / taint marker | `<wt>.box-shell`, `<wt>.box-tainted` next to the worktree: a shell that never closed, or a restore that failed. |
| agent terminal | `dat agent-term`: interactive `claude`/`codex` in an implementer-like container, label `dat.term`. |

## Components

```mermaid
flowchart TB
  subgraph Host["host process (dat serve or worker daemon)"]
    Gates["gates.rs run"]
    StackRs["stack.rs exec, shell, ensure, teardown, reap"]
    GW["boxshell::Gateway"]
    GuardRs["guard::Snapshot"]
    Reaper["flow.rs reap_boxes"]
  end
  subgraph FS["dat root data/"]
    BoxDir["data/boxes/KEY/"]
    Locks["data/boxes/KEY.lock and .admit.lock"]
    Allow["data/proxy/allow/box-*"]
    Sock["data/jobs/ID.box/box.sock"]
    Store["data/jobs/ID.box.guard/"]
    WT["data/worktrees/KEY"]
  end
  subgraph DockerHost["host Docker"]
    subgraph BoxNet["network dat-box-KEY (internal)"]
      Box["dat-box-KEY (sysbox-runc)"]
      Up["uplink: dat-proxy or dat-egress-KEY"]
    end
    Vol["volume dat-boxcache-REPO-N"]
    AgentC["agent container"]
  end
  subgraph Inner["inside the box"]
    Dockerd["inner dockerd"]
    Svc["compose services"]
  end
  Gates --> StackRs
  GW --> StackRs
  GW --> GuardRs
  Reaper --> StackRs
  StackRs --> Box
  StackRs --> BoxDir
  StackRs --> Locks
  StackRs --> Allow
  Box --> Dockerd --> Svc
  Vol --- Box
  WT --- Box
  BoxDir -->|"mounted at /dat ro"| Box
  AgentC -->|"/run/dat ro"| Sock
  Sock --- GW
  GuardRs --> Store
  Box --> Up
```

## Module reference

### crates/dat/src/stack.rs

Box lifecycle, gate execution in a box, box shell execution, networking, secret file mounts, teardown and reaping. All Docker access is through the `docker` CLI.

Names and constants:
- `BOX_IMAGE = "dat/box"`, `EGRESS_IMAGE = "dat/egress"`, `DOCKERFILE_TAG = "dat-stack:latest"` [stack.rs:13](../../crates/dat/src/stack.rs#L13)
- `MASKED`: `/sys/class/thermal`, `/sys/class/hwmon` get a tmpfs in every service (Sysbox fakes them, ClickHouse aborts) [stack.rs:15](../../crates/dat/src/stack.rs#L15)
- `DOCKER_HOSTS`, `BOX_PROXY_KEY = "box-"`, `RESOLVERS` (1.1.1.1, 8.8.8.8), `BLOCKED` CIDRs [stack.rs:19](../../crates/dat/src/stack.rs#L19)
- `box_name`, `box_network` (both `dat-box-<key>`), `egress_name`, `cache_volume` [stack.rs:32](../../crates/dat/src/stack.rs#L32)
- `valid_key`, `check_key` [stack.rs:1145](../../crates/dat/src/stack.rs#L1145)

Listing and admission:
- `BoxInfo`, `PS_FORMAT`, `parse_ps`: box state read from labels `dat.box`, `dat.repo`, `dat.memory`, `dat.boxcache`, `dat.proxykey`, `dat.managed`, `dat.root-id`, `dat.root` [stack.rs:53](../../crates/dat/src/stack.rs#L53)
- `list()`: `docker ps -a --filter label=dat.box` [stack.rs:1127](../../crates/dat/src/stack.rs#L1127)
- `limits()`: budget = `boxes.memory_budget` or half of `MemTotal` (fallback 8 GiB / 2) [stack.rs:97](../../crates/dat/src/stack.rs#L97)
- `admit()` returns `Admit::Volume | Wait | Never`. Never: `boxes.max` or `max_boxes` is 0, or the stack's memory exceeds the budget. Wait: box count, memory sum, per-repo cap, or every cache volume leased. Volume: the first free `dat-boxcache-<repo>-<n>` [stack.rs:118](../../crates/dat/src/stack.rs#L118)
- `machine`, `ls_line`, `budget_line` for `dat stack ls` [stack.rs:149](../../crates/dat/src/stack.rs#L149)

Docker arguments (pure, unit tested):
- `BoxSpec`, `box_run_args`: `--runtime=sysbox-runc`, own network, labels, `--memory`, `--cpus`, `--pids-limit 8192`, root labels, proxy env in proxy mode, mounts `wt:/work`, `volume:/var/lib/docker`, each file `:ro`, `box_dir:/dat:ro`, `--storage-driver` = host driver [stack.rs:239](../../crates/dat/src/stack.rs#L239)
- `exec_args`: compose `exec -T -e DAT_GATE=<gate> [-u user] [-w workdir] <service> sh -c CMD`; Dockerfile stacks `docker run --rm --name dat-gate-<gate> --network host -v /work:/work dat-stack:latest sh -c CMD` [stack.rs:323](../../crates/dat/src/stack.rs#L323)
- `kill_args`, `kill_script`/`kill_marked` (kill by `DAT_GATE=` in `/proc/*/environ`, two passes), `restart_args` [stack.rs:433](../../crates/dat/src/stack.rs#L433), [stack.rs:360](../../crates/dat/src/stack.rs#L360)
- `override_yaml`, `compose_services` (from `compose config --format json`), `docker_config`, `allowlist` [stack.rs:471](../../crates/dat/src/stack.rs#L471)
- `egress_run_args`, `egress_script`, `route_script`, `host_addrs` [stack.rs:572](../../crates/dat/src/stack.rs#L572)
- `build_cmd`: `docker build --network host --progress=plain` [stack.rs:2202](../../crates/dat/src/stack.rs#L2202)

Scripts run in the box:
- `sweep_script`, `owner_check_script`, `setuid_check` (all `-xdev`, so read-only file mounts are skipped) [stack.rs:844](../../crates/dat/src/stack.rs#L844)
- `RESET_SCRIPT`: remove all inner containers, prune volumes and networks, keep images [stack.rs:862](../../crates/dat/src/stack.rs#L862)
- `RESOLV_FIX` (drop `ndots:0`), `COPY_CONFIG` [stack.rs:867](../../crates/dat/src/stack.rs#L867)
- `LEFTOVER_GATES` (remove `dat-gate-*`, kill every `DAT_GATE=` process in each inner container) [stack.rs:376](../../crates/dat/src/stack.rs#L376)
- `STOP_ALL`: `docker stop -t 10` all inner containers, up to 3 passes [stack.rs:1617](../../crates/dat/src/stack.rs#L1617)

Run-facing API:
- `Target` (root, key, repo, wt, base_sha, boxes, managed, sink, shipped) and `Shipped` (worker inputs) [stack.rs:911](../../crates/dat/src/stack.rs#L911)
- `Sink`, `SINK_KINDS` (`box_up`, `box_failed`, `box_waiting`, `box_sweep_incomplete`, `gate_started`, `box_exec`, `box_shell_closed`) [stack.rs:888](../../crates/dat/src/stack.rs#L888)
- `exec()` / `exec_timeout()`: one gate; called from [gates.rs:167](../../crates/dat/src/gates.rs#L167) [stack.rs:1369](../../crates/dat/src/stack.rs#L1369)
- `shell()`: one box shell call with streamed output; `ShellGuard` kills and sweeps on drop [stack.rs:1559](../../crates/dat/src/stack.rs#L1559), [stack.rs:1510](../../crates/dat/src/stack.rs#L1510)
- `stop_box()`: stop all inner containers, write `stopped` marker, sweep; teardown if the stop fails [stack.rs:1630](../../crates/dat/src/stack.rs#L1630)
- `sweep_now()`: sweep a running box before host git runs, skipped if the key lock is busy [stack.rs:1718](../../crates/dat/src/stack.rs#L1718)
- `teardown()`, `down()` (`dat stack down`) [stack.rs:2445](../../crates/dat/src/stack.rs#L2445)
- `reap()` [stack.rs:2649](../../crates/dat/src/stack.rs#L2649)
- `stop_leftover_gates_with`, `stop_all_leftover_gates_with` (after a dat crash) [stack.rs:392](../../crates/dat/src/stack.rs#L392)
- `box_files`, `box_secrets`, `scrub` [stack.rs:1845](../../crates/dat/src/stack.rs#L1845), [stack.rs:1059](../../crates/dat/src/stack.rs#L1059)
- `image_hints` (`dat stack images`), `resolve_source`, `ImageSource` [stack.rs:2213](../../crates/dat/src/stack.rs#L2213), [stack.rs:695](../../crates/dat/src/stack.rs#L695)
- `mount_ok`, `MOUNT_FIX`, `SYSBOX_FIX`, `needs_egress_image`, `BUDGET_FIX` (used by doctor) [stack.rs:726](../../crates/dat/src/stack.rs#L726)

Internal:
- `ensure()`: reuse or create the box; the main lifecycle function [stack.rs:1934](../../crates/dat/src/stack.rs#L1934)
- `setup_box()`: dockerd wait, config, reset, preload, build, prepare, up, final sweep, `ready` [stack.rs:2097](../../crates/dat/src/stack.rs#L2097)
- `Step` and `branch_caused()`: which setup failures become gate `box` (agent fixes) vs an infra error (escalates) [stack.rs:1288](../../crates/dat/src/stack.rs#L1288)
- `reuse_decision()` [stack.rs:1788](../../crates/dat/src/stack.rs#L1788)
- `box_net_up`, `egress_up`, `route_box`, `box_net_down` [stack.rs:1216](../../crates/dat/src/stack.rs#L1216)
- `preload()` [stack.rs:2253](../../crates/dat/src/stack.rs#L2253)
- `teardown_locked()` [stack.rs:2477](../../crates/dat/src/stack.rs#L2477)
- `docker_timed()`: streams stdout+stderr into one buffer, `None` status on timeout; only the client is killed [stack.rs:1006](../../crates/dat/src/stack.rs#L1006)
- `lock_key`, `try_lock_key`: `data/boxes/<key>.lock` with `File::lock` [stack.rs:1164](../../crates/dat/src/stack.rs#L1164)

Invariants:
- The box never gets `--privileged`, the host Docker socket, published ports, `--cap-add`, `--device`, or host networking; asserted by `box_run_args_are_locked_down` [stack.rs:2797](../../crates/dat/src/stack.rs#L2797).
- `state.json` is written before the allowlist file, so the reaper never sees an unclaimed new allowlist [stack.rs:1999](../../crates/dat/src/stack.rs#L1999).
- Admission and `docker run` happen under `data/boxes/.admit.lock` so two runs cannot lease one volume [stack.rs:1983](../../crates/dat/src/stack.rs#L1983).
- `ready` is the last file written in setup [stack.rs:2189](../../crates/dat/src/stack.rs#L2189).
- Every error text that may contain box output is passed through `scrub`/`redact` with the mounted file values before it leaves the module.

### crates/dat/src/boxshell/mod.rs

The per-job gateway. Protocol: one request line `{"command","service","timeout"}`, then `{"out": ...}` lines, then `{"exit","timed_out","secs","reverted","error"}`. The client keeps its write half open; EOF cancels the call ([mod.rs:2](../../crates/dat/src/boxshell/mod.rs#L2)).

- Constants: `DEFAULT_TIMEOUT` 600 s, `MAX_TIMEOUT` 1800 s, `MAX_STREAM` 1 MiB, `MAX_REQUEST` 64 KiB, `MAX_EVENT_COMMAND` 500 chars [mod.rs:22](../../crates/dat/src/boxshell/mod.rs#L22); `CALL_GRACE` 30 s, `REQUEST_TIMEOUT` 10 s, `MAX_CONNECTIONS` 8 [mod.rs:163](../../crates/dat/src/boxshell/mod.rs#L163)
- `ShellSpec`: gate spec plus the role's `readonly`, `whole_ro`, `writable` [mod.rs:31](../../crates/dat/src/boxshell/mod.rs#L31)
- `shell_allowed()`: `agent_shell` on, state in `needs_box` (Planning, Chunks, CodeReview, Verify), role has `Bash`, non-empty `egress`, workspace mode not `none` [mod.rs:44](../../crates/dat/src/boxshell/mod.rs#L44)
- `compose_services()`: service names for the prompt, read via `guard::read_regular` (no symlinks, no fifo, at most 1 MiB) [mod.rs:59](../../crates/dat/src/boxshell/mod.rs#L59)
- `stack_note()`: system prompt text; with no shell, tells the agent gates run after the job [mod.rs:69](../../crates/dat/src/boxshell/mod.rs#L69)
- `Runner`, `Stopper`: injected `stack::shell` and `stack::stop_box` (fakes in tests) [mod.rs:133](../../crates/dat/src/boxshell/mod.rs#L133)
- `Ctx`: job id, target, guard baseline, `others` (whole-tree snapshots of the box's other checkouts), `turn` mutex (one call at a time), last secrets, `called` flag, held worktree locks [mod.rs:172](../../crates/dat/src/boxshell/mod.rs#L172)
- `Other`, `other_checkouts()`: in a peered run, every checkout of the box but the target's (the primary in a peer chunk, every other peer) [mod.rs:205](../../crates/dat/src/boxshell/mod.rs#L205), [mod.rs:212](../../crates/dat/src/boxshell/mod.rs#L212)
- `worktree_lock`, `wait_closed` (per-process lock per worktree) [mod.rs:228](../../crates/dat/src/boxshell/mod.rs#L228)
- `shell_marker`, `taint_marker` [mod.rs:243](../../crates/dat/src/boxshell/mod.rs#L243), [mod.rs:528](../../crates/dat/src/boxshell/mod.rs#L528)
- `settle_worktree()`: before git/gate/agent work, a marked worktree has its box stopped and is reset to HEAD [mod.rs:253](../../crates/dat/src/boxshell/mod.rs#L253)
- `stop_after_crash()`: startup path, stops the box when the shell marker exists [mod.rs:279](../../crates/dat/src/boxshell/mod.rs#L279)
- `reap_leftovers()`: removes `data/jobs/*.box`, `*.box.guard`, `data/b/*` when no gateway of this process is live [mod.rs:289](../../crates/dat/src/boxshell/mod.rs#L289)
- `Gateway::start` / `start_with`: take the worktree locks (target and others, in path order), recover every marked one from crash/taint, take the guard baseline and the others' snapshots, bind socket mode 0600, write a shell marker beside each guarded checkout, spawn accept loop [mod.rs:315](../../crates/dat/src/boxshell/mod.rs#L315)
- `Gateway::shutdown` -> `finish` -> `close`: stop box if any call happened, restore (`restore_now`: the baseline, then each other checkout whole, [mod.rs:597](../../crates/dat/src/boxshell/mod.rs#L597)), emit `box_shell_closed`, remove the markers; on error `discard_all` (every guarded checkout to HEAD, [mod.rs:508](../../crates/dat/src/boxshell/mod.rs#L508)) [mod.rs:437](../../crates/dat/src/boxshell/mod.rs#L437), [mod.rs:629](../../crates/dat/src/boxshell/mod.rs#L629)
- `Drop for Gateway`: background close, or (no runtime) restore under a blocking key lock [mod.rs:458](../../crates/dat/src/boxshell/mod.rs#L458)
- `discard_work()`: write taint marker, remove special rule files, `git reset` to HEAD, remove marker [mod.rs:541](../../crates/dat/src/boxshell/mod.rs#L541)
- `guard_store()`: `<socket dir>.guard`, beside the socket dir (which is mounted into the agent) [mod.rs:581](../../crates/dat/src/boxshell/mod.rs#L581)
- `Out`: line redactor plus 1 MiB cap with a forced flush for very long lines [mod.rs:687](../../crates/dat/src/boxshell/mod.rs#L687)
- `progress_sink()`: forwards `box_waiting`/`box_up`/`box_failed` as `[dat] ...` lines to the client [mod.rs:730](../../crates/dat/src/boxshell/mod.rs#L730)
- `call_service()`: service name `[A-Za-z0-9][A-Za-z0-9_.-]*`; the default service maps to `None` so stack `user`/`workdir` apply [mod.rs:782](../../crates/dat/src/boxshell/mod.rs#L782)
- `serve()`: one connection [mod.rs:793](../../crates/dat/src/boxshell/mod.rs#L793)

Lock order: `turn`, then the box key lock ([mod.rs:186](../../crates/dat/src/boxshell/mod.rs#L186)).

### crates/dat/src/boxshell/guard.rs

Write-limit guard. Every path is opened one component at a time with `O_NOFOLLOW` via rustix, so a command in the box cannot redirect dat outside the worktree ([guard.rs:1](../../crates/dat/src/boxshell/guard.rs#L1)).

- `Meta` (ino, size, mode, mtime, ctime), `racy_from()` (now minus 1 s) [guard.rs:23](../../crates/dat/src/boxshell/guard.rs#L23)
- `Entry`: `File{meta, copy}`, `Link(target)`, `Dir` (nested repo, contents not compared) [guard.rs:46](../../crates/dat/src/boxshell/guard.rs#L46)
- `Snapshot`: paths, whole flag, except list, private store, files, outside rule files, ignored dirs, `seen` cache [guard.rs:52](../../crates/dat/src/boxshell/guard.rs#L52)
- `GIT_LIMIT` 300 s (5 s in tests), `output_within()` kills a hung git [guard.rs:91](../../crates/dat/src/boxshell/guard.rs#L91)
- `ls()`: `git ls-files --cached --others`, re-run after unlocking directories git could not open, up to `MAX_RULE_PASSES` 32 [guard.rs:121](../../crates/dat/src/boxshell/guard.rs#L121)
- `list`, `ignored_dirs`, `ro_ignore_files`, `outside_rules` (ancestor `.gitignore`s and `info/exclude` in a non-linked checkout) [guard.rs:189](../../crates/dat/src/boxshell/guard.rs#L189)
- `remove_special_rule_files()`: unlink `.gitignore`s that are fifo/socket/device (git would block on them) [guard.rs:286](../../crates/dat/src/boxshell/guard.rs#L286)
- `retry`, `unlock_dir`, `open_dir`, `parent` (component walk, optional create) [guard.rs:349](../../crates/dat/src/boxshell/guard.rs#L349)
- `read()` (copy bytes to store, `O_NONBLOCK`), `read_regular()` [guard.rs:413](../../crates/dat/src/boxshell/guard.rs#L413)
- `set()`: remove whatever is there, recreate with `O_EXCL|O_NOFOLLOW` and the saved mode [guard.rs:501](../../crates/dat/src/boxshell/guard.rs#L501)
- `move_aside`, `move_back` [guard.rs:521](../../crates/dat/src/boxshell/guard.rs#L521)
- `take()`: store must be outside the worktree, mode 0700 [guard.rs:639](../../crates/dat/src/boxshell/guard.rs#L639)
- `Snapshot::unchanged`, `fix`, `restore`, `restore_into` [guard.rs:698](../../crates/dat/src/boxshell/guard.rs#L698)

`check_branch_ignores` in stack.rs also uses `remove_special_rule_files` and `output_within` ([stack.rs:780](../../crates/dat/src/stack.rs#L780)).

### crates/dat/src/agent_term.rs

`dat agent-term`: interactive agent in a container. Not a box; included here because it is the other "agent shell" path.

- `TEMPLATE = "implementer"` (image, egress), `LABEL = "dat.term"` (not `dat.job`, so serve recovery does not remove it) [agent_term.rs:15](../../crates/dat/src/agent_term.rs#L15)
- `CLAUDE_SETUP`, `CODEX_SETUP`: write throwaway `$HOME/.claude.json` / `.codex/auth.json`; exit 122 on failure [agent_term.rs:23](../../crates/dat/src/agent_term.rs#L23)
- `SETUP_FAILED = 122`, `FOLDER_GONE = 121` [agent_term.rs:29](../../crates/dat/src/agent_term.rs#L29)
- `is_codex_command()`: first word must be `claude` or `codex` [agent_term.rs:33](../../crates/dat/src/agent_term.rs#L33)
- `PROTECTED`, `protected_dirs`, `env_protected` (`$XDG_CONFIG_HOME`, `$SSH_AUTH_SOCK` dir, `/run/user/<uid>`, docker/containerd/podman sockets, `/tmp/.X11-unix`) [agent_term.rs:43](../../crates/dat/src/agent_term.rs#L43)
- `Mount::{DatWorktree, Grant}`, `Workdir{mount, rel}` [agent_term.rs:69](../../crates/dat/src/agent_term.rs#L69)
- `check_cwd()`: folder policy [agent_term.rs:136](../../crates/dat/src/agent_term.rs#L136)
- `docker_args()`: `runner::base_args` with `dat.job` relabelled, `-it`, `/work:rw`, worktree git dir `:ro` at its own path, `sh -c "<setup>\ncd -- /work/<rel> || exit 121\n<command>"` [agent_term.rs:238](../../crates/dat/src/agent_term.rs#L238)
- `automatic`, `states`, `pick`, `list`: credential choice, human-reserved first [agent_term.rs:266](../../crates/dat/src/agent_term.rs#L266)
- `prepare`, `check`, `run` [agent_term.rs:321](../../crates/dat/src/agent_term.rs#L321)
- `git_dir()`: only for a dat worktree, from its pin [agent_term.rs:385](../../crates/dat/src/agent_term.rs#L385)
- `launched()`: 125..=127 docker failure, 121, 122 mapped to errors [agent_term.rs:394](../../crates/dat/src/agent_term.rs#L394)

### images/box/Dockerfile

`FROM docker:29.9.2-dind@sha256:...` plus `findutils coreutils` (the sweep needs GNU `find -perm /6000`, `chown -h`). dat overrides the entrypoint to `dockerd` on a unix socket only; the stock dind entrypoint would open `:2375` ([Dockerfile:1](../../images/box/Dockerfile#L1)).

### images/egress/Dockerfile

`alpine:3.20` plus `iptables iproute2`. The rules come from `egress_script` as the command ([Dockerfile:2](../../images/egress/Dockerfile#L2)).

### images/agent-base/dat-box

Node client copied to `/usr/local/bin/dat-box` in the agent image ([images/agent-base/Dockerfile:6](../../images/agent-base/Dockerfile#L6)).

- `HEADROOM` 120 s, `DEFAULT_TIMEOUT` 480 s, `MAX_TIMEOUT` 1680 s [dat-box:10](../../images/agent-base/dat-box#L10)
- Args: `--service`, `--timeout` (positive int), `--` then the rest joined by spaces; exit 2 on usage errors [dat-box:22](../../images/agent-base/dat-box#L22)
- `DAT_BOX_CAP` (Codex: 600) caps timeouts at `max(60, min(1680, cap-120))` [dat-box:44](../../images/agent-base/dat-box#L44)
- Socket `DAT_BOX_SOCK` or `/run/dat/box.sock` [dat-box:49](../../images/agent-base/dat-box#L49)
- `[dat] ` lines go to stderr, others to stdout; final line maps to exit (124 timed out, 125 dat error or null exit) [dat-box:71](../../images/agent-base/dat-box#L71), [dat-box:93](../../images/agent-base/dat-box#L93)

### scripts/setup-stack.sh

`scripts/setup-stack.sh <repo> [block.yaml] [checkout]`: merges a repo block (with `$SOURCE`, `$UID`, `$GID`) into `config/local/<profile>/repos.yaml` via PyYAML, checks every `files:` entry (pattern exists in checkout; `from` absolute, regular, mode `& 0177 == 0`), builds `dat/box` and `dat/egress`, runs the `docker build` lines from `dat stack images`, prints the sudo `mount --bind -o nosuid,nodev` lines if needed, then `dat doctor` ([setup-stack.sh:2](../../scripts/setup-stack.sh#L2)).

### scripts/box-acceptance.sh, scripts/box-shell-e2e.sh

See [Tests](#tests).

### .claude/skills/dat-stack-setup/SKILL.md

Operator procedure: run the project by hand, apply the block with `setup-stack.sh`, prove one `dat stack gate`, only then set `agent_shell`, then one real Haiku run. Lists gate-command pitfalls (`pgrep -f` matching itself, `cmd | head` exit codes).

## Flows

### Peer repos

A run can carry peer repos, chosen per ticket (refiner, `dat start --peer/--no-peers`, `peers:` answers, the app start dialog). Peers run on workers too (wire protocol 6). Design: [peer repos spec](../superpowers/specs/2026-11-11-peer-repos-design.md), writable peers: [writable peers spec](../superpowers/specs/2026-11-11-writable-peers-design.md). The run-level view (choosing peers, what each job can see and write, chunks, MRs) is [08-peer-repos.md](08-peer-repos.md); this section covers the box.

- One box, one inner dockerd, one `Checkout` per repo. Peer names must be valid compose project names (they become `-p <repo>`).
- Mounts: primary `/work`, peer `/peers/<repo>`; a peer's `files:` mount read-only at `/peers/<repo>/<rel>`.
- Compose: peers run as `-p <repo>` with override `/dat/override-<repo>.yml` (primary: `/dat/override.yml`). Service names of all projects feed one `NO_PROXY`.
- Cache: primary `dat-cache/<svc>/<i>`, peer `dat-cache/<repo>/<svc>/<i>`; `prepare` gets `DAT_CACHE` for its own repo, so it must write under `$DAT_CACHE`, not a hard-coded path.
- Setup ([stack.rs:2097](../../crates/dat/src/stack.rs#L2097)): preload, config, overrides and build for every checkout, then all prepares, then all `up -d`, so a network one prepare creates is there for every `up`.
- Size: memory and cpus of all checkouts add up for the box and for admission. Egress is the union of every repo's allowlist.
- State: `state.json` has `peers: [{repo, wt, sha}]` ([stack.rs:2397](../../crates/dat/src/stack.rs#L2397)).
- Health check: before each gate `check_peers` ([stack.rs:1400](../../crates/dat/src/stack.rs#L1400)) looks at every peer project: the stack's own `service` is down unless `running`, any other service when restarting, dead or exited non-zero (one-shots exit 0). A down service gets one `up -d`; still down, or a failed `up -d`, fails with `peer <repo>: <service> is down` (plus `(up -d failed: …)`) and escalates.
- Refresh: at chunk start, light rounds, self-review and rebase the flow calls `refresh_peer` ([stack.rs:1446](../../crates/dat/src/stack.rs#L1446)) when a peer's sha moved: `compose -p <repo> stop`, sweep `/peers/<repo>`, `git checkout --force --detach <sha>` + `git clean -fd`, `compose -p <repo> build`, `compose -p <repo> up -d --force-recreate`, event `peer_updated {repo, from, to}`. A failed step reads `peer <repo>: <step> failed: ...`.
- MR: the description gets a "Tested with" list, one line `<repo> @ <ref> (<sha>)` per peer, from the last green gate. A failing gate after a peer moved since that gate starts with `<repo> moved <from>→<to> since the last green gate`.
- Agents: `dat-box --repo <peer>` runs in that peer's stack ([mod.rs:106](../../crates/dat/src/boxshell/mod.rs#L106)). The `dat/agent-base` image must be rebuilt for the flag to exist, and an old serve ignores `--repo` and runs the command in the primary. `dat-box` also sends its cwd: the gateway maps `/work[/<rel>]` to the checkout mount for `docker exec -w` ([mod.rs:149](../../crates/dat/src/boxshell/mod.rs#L149) `work_dir`); a cwd outside `/work`, or none (old image), uses the checkout mount.

#### Writable peers

A plan chunk may name a peer `repo`. Approving the plan makes that peer writable ([flow.rs:2408](../../crates/dat/src/flow.rs#L2408) `make_writable`; the plan is checked by [flow.rs:4566](../../crates/dat/src/flow.rs#L4566) `check_plan_repos`): a run branch `profile.branch(key)` at the peer's sha and its own state. The plan card shows `MRs in: <repo>, … · running only: <repo>, …`. `readonly: <repo>` keeps a peer read-only (refused once it has commits); `--peer <repo>:rw` pre-marks it. Light packages and `existing_pr` runs refuse writable peers.

- Chunks work in their repo (`Ctx.chunk_repo`, `None` = primary). Every writable repo's Green gate passes before code review and before the push; each repo is rebased onto its own MR target ([flow.rs:3599](../../crates/dat/src/flow.rs#L3599)). Feedback lines name their repo (`[<repo>] file:line: …`).
- Publish ([flow.rs:3730](../../crates/dat/src/flow.rs#L3730) `publish_all`, [flow.rs:3798](../../crates/dat/src/flow.rs#L3798) `publish_repo`) is resumable: it looks up an existing MR by source branch before `create_pr`, opens one MR per repo with commits (a repo with none is skipped), and bodies carry `Related MRs`, `Merge order` and `Tested with`. CI waits for every MR.
- `pr_ready_all` ([flow.rs:4023](../../crates/dat/src/flow.rs#L4023)): one tracker comment lists every MR, one `pr_ready` inbox item with `prs`.
- Monitoring: each MR is watched; a merged or closed repo is frozen. The run is DONE when every MR is merged or closed and a multi-repo run writes `done {merged, closed}`. Cleanup deletes the writable peers' local run branches.
- Single-repo runs and read-only peers behave as before.

### Box lifecycle

```mermaid
stateDiagram-v2
  [*] --> Absent
  Absent --> Waiting: admit Wait
  Waiting --> Waiting: poll 15 s
  Waiting --> Failed: 2 h passed
  Absent --> Failed: admit Never
  Absent --> Started: admit Volume and docker run
  Waiting --> Started: admit Volume
  Started --> SettingUp: setup_box
  SettingUp --> Ready: final sweep ok, ready written
  SettingUp --> TornDown: Step failed
  Ready --> Ready: exec or shell, sweep clean
  Ready --> NotReady: setuid left, sweep failed, leftover gates unknown
  Ready --> Stopped: stop_box
  Stopped --> Ready: start_stopped compose up -d
  Stopped --> NotReady: compose up failed
  NotReady --> TornDown: next ensure
  Ready --> TornDown: reaper or dat stack down
  TornDown --> Absent: worktree clean
  TornDown --> DirtyLeft: worktree still dirty
  DirtyLeft --> TornDown: reaper retry with backoff
```

`ensure` reads `docker inspect`, `state.json` and `ready`, and decides with `reuse_decision`: reuse only if running, ready, same worktree, same network mode ([stack.rs:1788](../../crates/dat/src/stack.rs#L1788)). A running box for a different worktree is an error (`dat stack down` first). Anything else that exists is torn down first, then the worktree mount is checked (`nosuid,nodev`), files resolved, memory parsed, admission looped ([stack.rs:1940](../../crates/dat/src/stack.rs#L1940)).

### Box setup phases

```mermaid
flowchart TD
  A["docker exec docker info, 60 x 0.5 s"] --> B{"uplink"}
  B -->|proxy| C["COPY_CONFIG, RESOLV_FIX"]
  B -->|open| D["route_box via egress IP"]
  C --> E["RESET_SCRIPT"]
  D --> E
  E --> F["preload each image"]
  F --> G["image prune, builder prune keep 10GB"]
  G --> H{"dockerfile?"}
  H -->|yes| I["docker build -t dat-stack:latest"]
  H -->|no| J{"compose?"}
  I --> J
  J -->|yes| K["compose config, write overrides, compose build (every checkout)"]
  J -->|no| L
  K --> L{"prepare?"}
  L -->|yes| M["sh -c prepare with DAT_CACHE (every checkout, before any up)"]
  L -->|no| N
  M --> N{"compose?"}
  N -->|yes| O["compose up -d (primary, then peers)"]
  N -->|no| P
  O --> P["sweep, setuid fatal"]
  P --> Q["write ready, emit box_up"]
```

Phases timed as `dockerd`, `images`, `build`, `prepare`, `up` and reported in `box_up` ([stack.rs:2097](../../crates/dat/src/stack.rs#L2097)). On failure `setup_failed` emits `box_failed` with `escalated`, the box is torn down, and either a failed `GateResult{name:"box"}` (branch-caused steps: in-box build, compose config/build/up, prepare, preload build) or an error (everything else) is returned ([stack.rs:2071](../../crates/dat/src/stack.rs#L2071), [stack.rs:2037](../../crates/dat/src/stack.rs#L2037)).

### Preload image source

```mermaid
flowchart TD
  E["preload_images entry"] --> P{"Plain or Built"}
  P -->|Plain| L{"host image:latest exists"}
  L -->|yes| H["Host id"]
  L -->|no| X["error: build it by README"]
  P -->|Built| W{"on worker"}
  W -->|"no"| D{"context dirty or changed vs base"}
  D -->|"changed"| B["Build in box"]
  D -->|"labelled dat.context=tree found"| H
  D -->|"not changed, no label"| L
  W -->|"yes"| C{"branch changed context"}
  C -->|yes| B
  C -->|no| T{"labelled by base tree"}
  T -->|yes| H
  T -->|no| HB["HostBuild from bare repo"]
  HB --> H
  H --> S["docker save pipe docker load if absent, tag latest, rmi other ids"]
  B --> S2["docker build in box, tag latest"]
```

`resolve_source` ([stack.rs:695](../../crates/dat/src/stack.rs#L695)), `preload` ([stack.rs:2253](../../crates/dat/src/stack.rs#L2253)). The load has a 1800 s timeout. Worker builds use the box's own verified file copies, not the staging dir.

### Network and egress setup

```mermaid
sequenceDiagram
  participant S as stack.rs
  participant D as host docker
  participant E as dat-egress-KEY
  participant B as dat-box-KEY
  S->>D: network inspect dat-box-KEY
  alt missing
    S->>D: require_isolated_gateways
    S->>D: network create --internal isolated gateway, labels dat.box dat.network root
  end
  alt proxy mode
    S->>D: ensure_network, network connect dat-box-KEY dat-proxy
    S->>S: write data/proxy/allow/box-RANDOM
  else open mode
    S->>D: inspect dat-egress-KEY running
    S->>D: run dat/egress on host network, ip -o -4 addr show (cached 60 s)
    S->>D: run dat-egress-KEY on bridge, NET_ADMIN NET_RAW, read-only, 64m
    E-->>S: logs contain ready (40 x 250 ms)
    S->>D: network connect dat-box-KEY dat-egress-KEY
    S->>D: inspect egress IP on box network
  end
  S->>D: docker run box on dat-box-KEY
  alt open mode
    S->>B: ip route replace default via egress, resolv.conf 1.1.1.1 8.8.8.8
  end
```

`egress_script` sets ip6tables policies to DROP, iptables INPUT/FORWARD DROP, accepts established, drops `BLOCKED`, the uplink subnet and host addresses, then accepts and masquerades out of the uplink; it prints `ready` and sleeps ([stack.rs:590](../../crates/dat/src/stack.rs#L590)). An empty host address list fails closed ([stack.rs:674](../../crates/dat/src/stack.rs#L674)). On reuse, `box_net_up` runs again and the route is re-set, since dat-proxy or the egress may have been recreated ([stack.rs:1949](../../crates/dat/src/stack.rs#L1949)). In proxy mode the box gets `HTTP(S)_PROXY=http://box-KEY:x@dat-proxy:3128`, a Docker client config with the proxy, and `NO_PROXY` with localhost and the compose services ([stack.rs:260](../../crates/dat/src/stack.rs#L260)). Allowlist = Docker Hub hosts + `gates::REGISTRIES` + repo `egress:` ([stack.rs:534](../../crates/dat/src/stack.rs#L534)).

### Secret files injection

```mermaid
flowchart TD
  A["stack.files"] --> B{"Shipped (worker)"}
  B -->|no| C["resolve_patterns: git ls-files --others --ignored in source, max 50 per pattern, regular file, inside checkout"]
  C --> D["mapped from entries: absolute, check_from_file"]
  B -->|yes| E["verify_staged against manifest"]
  D --> F["check_branch_ignores: git check-ignore in worktree"]
  E --> F
  F --> G["admission"]
  G --> H["mount_files: worker copies into data/boxes/KEY/files 0700"]
  H --> I["write mounted.json"]
  I --> J["secrets = redact::secrets of files"]
  J --> K["docker run -v SRC:/work/REL:ro"]
  K --> L["placeholders.json lists REL for teardown"]
```

Every match must be ignored both in the source and in the run's branch, so a mounted file is never committed ([stack.rs:737](../../crates/dat/src/stack.rs#L737), [stack.rs:780](../../crates/dat/src/stack.rs#L780)). Redaction uses `mounted.json` so a reused box is scrubbed by what it actually mounted ([stack.rs:1885](../../crates/dat/src/stack.rs#L1885)). A box dir with `state.json` but no `mounted.json` (older dat) is never reused and its diagnostics are withheld ([stack.rs:1666](../../crates/dat/src/stack.rs#L1666), [stack.rs:1092](../../crates/dat/src/stack.rs#L1092)). Teardown removes the empty root-owned mount-point files Docker created, without following symlinks ([stack.rs:2348](../../crates/dat/src/stack.rs#L2348)).

### Gate execution inside the box

```mermaid
sequenceDiagram
  participant G as gates.rs run
  participant S as stack::exec_timeout
  participant B as dat-box-KEY
  G->>G: sink gate_started
  G->>S: exec(t, name, cmd)
  S->>S: lock_key data/boxes/KEY.lock
  S->>S: ensure (may return gate box failure)
  S->>B: docker exec compose exec -T -e DAT_GATE=ID service sh -c cmd
  alt 3600 s timeout
    S->>B: kill_args by DAT_GATE marker
    alt kill failed (compose)
      S->>B: compose restart service
    end
  end
  S->>B: sweep_script, owner check, setuid check
  S->>S: settle_sweep (drop ready on setuid or failure)
  S->>S: box_secrets, redact then tail
  S-->>G: GateResult
```

`EXEC_TIMEOUT` is 3600 s ([stack.rs:980](../../crates/dat/src/stack.rs#L980)). The gate id is 12 random chars. Output is redacted before `gates::tail`, so a cut secret leaves no fragment ([stack.rs:1693](../../crates/dat/src/stack.rs#L1693)). If secrets cannot be read the verdict stands but the output is withheld ([stack.rs:1387](../../crates/dat/src/stack.rs#L1387)).

### Agent shell command path

```mermaid
sequenceDiagram
  participant A as agent Bash
  participant C as dat-box (node)
  participant GW as Gateway serve
  participant SH as stack::shell
  participant B as box service
  participant GU as guard Snapshot
  A->>C: dat-box --service S -- 'cmd'
  C->>GW: connect /run/dat/box.sock, request line
  GW->>GW: read_request 10 s, call_service check
  GW->>GW: called = true, wait turn
  GW->>GW: box_secrets, LineRedactor
  GW->>SH: run ShellCall (timeout clamp 1..1800)
  SH->>SH: lock_key, ensure
  SH->>B: compose exec -T -e DAT_GATE=ID sh -c cmd
  B-->>SH: output chunks
  SH-->>GW: on_out chunks
  GW-->>C: out lines, redacted, max 1 MiB
  SH->>SH: sweep, release lock
  SH-->>GW: ShellResult exit, timed_out, secs
  GW->>SH: lock_key again
  GW->>GU: restore baseline
  GW->>GW: sink box_exec
  GW-->>C: final line exit, timed_out, secs, reverted, error
  C-->>A: exit code
```

The executor opens the gateway before the agent container starts ([executor.rs:659](../../crates/dat/src/executor.rs#L659)); the socket dir is mounted read-only at `/run/dat` and Claude jobs get `BASH_DEFAULT_TIMEOUT_MS=600000`, `BASH_MAX_TIMEOUT_MS=1800000`, Codex jobs `DAT_BOX_CAP=600` ([runner.rs:221](../../crates/dat/src/runner.rs#L221)). If the client disconnects or does not take a write within 30 s, the run future is dropped: `ShellGuard` kills by marker and sweeps before releasing the lock ([mod.rs:860](../../crates/dat/src/boxshell/mod.rs#L860), [stack.rs:1516](../../crates/dat/src/stack.rs#L1516)). `stack::shell` returns when `sh` exits, not when background children close pipes (1 s drain) ([stack.rs:1601](../../crates/dat/src/stack.rs#L1601)). A ninth concurrent connection gets one error line and is closed ([mod.rs:406](../../crates/dat/src/boxshell/mod.rs#L406)).

### Guard allow/deny decision

```mermaid
flowchart TD
  T["take at gateway start"] --> T1["remove fifo/socket .gitignore files"]
  T1 --> T2["record ignored dirs"]
  T2 --> T3["list tracked + untracked-not-ignored under readonly minus writable"]
  T3 --> T4["copy each file to store, record links and nested repos"]
  T4 --> T5["record outside rule files"]
  R["restore after each call and at close"] --> R1["remove special rule files"]
  R1 --> R2["move today's outside rules aside, put take-time ones in place"]
  R2 --> R3["fix .gitignore files under readonly until stable, max 32"]
  R3 --> R4["list with take-time rules"]
  R4 --> R5["move today's rules back"]
  R5 --> R6["list with today's rules too"]
  R6 --> R7["union with snapshot paths"]
  R7 --> U{"unchanged"}
  U -->|"lstat matches seen"| K["keep"]
  U -->|"type, size, mode differ"| F["set from snapshot"]
  U -->|"bytes differ"| F
  U -->|"not in snapshot"| D["remove"]
  F --> O["report path in reverted"]
  D --> O
```

Allowed: any change outside the role's read-only paths, changes under `writable` exceptions, and files git ignores at take time (unless today's rules stop ignoring them). Denied: any change, creation or deletion of a listed path under the read-only paths; it is reverted and named in `reverted` ([guard.rs:814](../../crates/dat/src/boxshell/guard.rs#L814)). A path that cannot be restored does not stop the others; all errors are returned together. A gateway restore error at close leads to `discard_all` (`discard_work` on every guarded checkout: reset to HEAD).

In a peered run the box mounts every checkout read-write and a call can reach each one (`dat-box --repo`, or a path), but only the target's repo may change in a job. The gateway takes a whole-tree snapshot (`guard::take` with `whole`, no read-only list) of each other checkout at its start and restores it with the baseline after every call and at the close; those paths come back in `reverted` as `<repo>:<path>` and are not counted in the role's put-back tally ([mod.rs:597](../../crates/dat/src/boxshell/mod.rs#L597)).

### Box shell close and crash recovery

```mermaid
sequenceDiagram
  participant X as executor
  participant GW as Gateway
  participant S as stack
  participant FS as worktree
  X->>GW: shutdown
  GW->>GW: stop accepting, cancel calls
  GW->>GW: turn lock, box_secrets
  GW->>S: lock_key
  alt a call reached the box
    GW->>S: stop_box (STOP_ALL, stopped marker, sweep)
  end
  GW->>FS: restore baseline, other checkouts whole
  GW->>X: sink box_shell_closed
  alt errors
    GW->>FS: discard_all (taint marker, reset HEAD, each checkout)
  else clean
    GW->>FS: remove .box-shell markers
  end
```

At `serve` start: `thaw_stranded_boxes`, then `sweep_surviving_boxes` (once per process: `stop_leftover_gates_with` on this root's running boxes, then `sweep_now`), then `stop_crashed_shells` (`stop_after_crash` for every non-DONE local run with a worktree), then `recover` (which calls `reap_leftovers`) ([flow.rs:4366](../../crates/dat/src/flow.rs#L4366)). The worker daemon does the same for its runs ([daemon.rs:428](../../crates/dat/src/worker/daemon.rs#L428), [daemon.rs:647](../../crates/dat/src/worker/daemon.rs#L647), [daemon.rs:654](../../crates/dat/src/worker/daemon.rs#L654)). Before any git, gate or job on a worktree, the executor calls `settle_worktree` ([executor.rs:614](../../crates/dat/src/executor.rs#L614)). After a stop, the next `ensure` runs `compose up -d` again ([stack.rs:1679](../../crates/dat/src/stack.rs#L1679)).

While an agent container is being created, the run's box is paused (`BoxFreeze`) so nothing in it can swap a workspace path for a symlink; dropping the freeze unpauses ([runner.rs:638](../../crates/dat/src/runner.rs#L638)).

### Teardown

```mermaid
flowchart TD
  A["teardown_locked"] --> B{"box container or box dir"}
  B -->|neither| N["box_net_down only"]
  B -->|yes| C["state.json wt and proxy_key, else inspect /work mount and label"]
  C --> D{"container exists"}
  D -->|yes| E["start if stopped, wait docker info 40 x 0.5 s"]
  E --> F["RESET_SCRIPT and sweep if usable"]
  F --> G["docker rm -f box"]
  D -->|no| H
  G --> H["box_net_down: disconnect dat-proxy, rm egress, network rm"]
  H --> I["remove placeholders"]
  I --> J{"host_dirty find not user or perm 6000"}
  J -->|clean| M["remove allowlist and box dir"]
  J -->|dirty| K["dat-fix-KEY: sysbox, network none, sweep, 600 s"]
  K --> L{"host_dirty again"}
  L -->|clean| M
  L -->|dirty| Z["error, box dir kept"]
```

A missing worktree counts as clean ([stack.rs:2550](../../crates/dat/src/stack.rs#L2550)). Without `state.json` and without a `/work` mount the worktree is unknown and teardown errors ([stack.rs:2469](../../crates/dat/src/stack.rs#L2469)).

### Cleanup, reaper and orphans

```mermaid
flowchart TD
  R["flow.rs reap_boxes, at start and every 60 s"] --> T["thaw_stranded_boxes"]
  T --> K["box_keep: runs in Planning, Chunks, CodeReview, Verify"]
  K --> S["stack::reap"]
  S --> C1["managed boxes of this root not kept"]
  S --> C2["box dirs with managed state.json, no container, not kept"]
  C1 --> L{"try_lock_key and reap_due"}
  C2 --> L
  L -->|busy| SK["skip"]
  L -->|due| TDN["teardown_locked"]
  TDN -->|ok| EV1["event box_down"]
  TDN -->|err| NF["note_failure: next_try, last_error"]
  NF --> EV2["event box_teardown_failed if error changed"]
  S --> O["orphan networks and egress by label, not kept, no dir, not other root"]
  O --> ON["box_net_down under key lock"]
  S --> AL["reap_allowlists: box-* files no box or state claims"]
  R --> W["ask each worker to reap its keys, 60 s timeout"]
```

Backoff after failures: 1, 2, 4, ... minutes, max 30 ([stack.rs:2571](../../crates/dat/src/stack.rs#L2571)). A worker daemon calls `reap` with `owned_only`, skipping orphan passes ([executor.rs:907](../../crates/dat/src/executor.rs#L907)). The run's own teardown happens when the executor finishes its gate states ([executor.rs:829](../../crates/dat/src/executor.rs#L829)).

### Readiness and health checks

- Inner dockerd: `docker exec <box> docker info` up to 60 times every 500 ms ([stack.rs:2105](../../crates/dat/src/stack.rs#L2105)).
- Egress: `docker logs` contains `ready`, up to 40 times every 250 ms ([stack.rs:1246](../../crates/dat/src/stack.rs#L1246)).
- Running state: `box_running` treats only Docker's "No such object/container/network" as not running; any other inspect failure is an error ([stack.rs:1759](../../crates/dat/src/stack.rs#L1759)).
- There is no compose healthcheck wait: `compose up -d` returns and the stack's own `test` command must wait for services (skill notes this).

### Caching and reuse

- Box reuse across gates of a run: `ready` + same worktree + same network ([stack.rs:1788](../../crates/dat/src/stack.rs#L1788)).
- Cache volume per repo slot keeps inner images and build cache across runs; `RESET_SCRIPT` keeps images, `docker builder prune --keep-storage 10GB` bounds the build cache ([stack.rs:2128](../../crates/dat/src/stack.rs#L2128)).
- `stack.cache` service dirs bind from `/var/lib/docker/dat-cache/<svc>/<i>` in the volume (peers: `dat-cache/<repo>/<svc>/<i>`); they survive reset ([stack.rs:462](../../crates/dat/src/stack.rs#L462)).
- Preloaded images skip the copy if the inner store already has the id; other versions of that image are removed ([stack.rs:2311](../../crates/dat/src/stack.rs#L2311)).
- Host addresses for egress are cached 60 s in process ([stack.rs:648](../../crates/dat/src/stack.rs#L648)).

### Agent terminal session

```mermaid
sequenceDiagram
  participant R as dat remote serve
  participant AT as agent_term
  participant D as docker
  R->>AT: check(cwd, command, credential)
  AT->>AT: is_codex_command, load profile grants
  AT->>AT: check_cwd folder policy
  AT->>AT: implementer template, pick credential
  R->>AT: run
  AT->>AT: install SIGHUP and SIGTERM handlers
  AT->>AT: cred.token, ensure_network
  AT->>AT: write data/proxy/allow/KEY from template egress
  AT->>D: docker run -it dat-term-KEY12, /work rw, env token by name
  alt agent exits
    D-->>AT: exit code via launched
  else hangup
    AT-->>R: 129
  else terminate
    AT-->>R: 143
  end
  AT->>D: ContainerCleanup rm -f and remove allowlist
```

```mermaid
flowchart TD
  A["cwd canonical"] --> B{"cwd holds dat root"}
  B -->|yes| X1["refuse"]
  B -->|no| C{"inside dat root or data dirs"}
  C -->|yes| D{"single dat worktree with .git"}
  D -->|no| X2["refuse"]
  D -->|yes| E{"overlaps protected dir"}
  E -->|yes| X3["refuse"]
  E -->|no| M1["Mount DatWorktree"]
  C -->|no| F{"home known"}
  F -->|no| X4["refuse"]
  F -->|yes| G{"home or above, or protected overlap"}
  G -->|yes| X5["refuse"]
  G -->|no| H["grants: agent_terminal_dirs + repo sources, canonical"]
  H --> I{"outermost usable grant covering cwd, not reached through another grant"}
  I -->|yes| M2["Mount Grant"]
  I -->|no| X6["refuse with reason"]
```

[agent_term.rs:136](../../crates/dat/src/agent_term.rs#L136), [agent_term.rs:350](../../crates/dat/src/agent_term.rs#L350). The shell `cd`s to `/work/<rel>` inside the container rather than using `-w`, because the folder may have become a symlink since the check ([agent_term.rs:257](../../crates/dat/src/agent_term.rs#L257)).

## Data

Files under the dat root:

| Path | Written by | Content |
|---|---|---|
| `data/boxes/.admit.lock` | `ensure` | flock for admission + `docker run` |
| `data/boxes/<key>.lock` | `lock_key` | flock held by exec, shell, stop, teardown, reaper |
| `data/boxes/<key>/state.json` | `write_state` | `{"wt", "managed", "proxy_key"?, "peers"?}` |
| `data/boxes/<key>/mounted.json` | `ensure` | list of mounted source paths, for redaction |
| `data/boxes/<key>/override.yml` | `write_box_files`, `setup_box` | compose override, mounted at `/dat/override.yml`; peers: `override-<repo>.yml` |
| `data/boxes/<key>/placeholders.json` | `write_box_files` | worktree-relative mount points to remove at teardown |
| `data/boxes/<key>/docker-config.json` | proxy mode | Docker client proxy config, copied to `/root/.docker/config.json` |
| `data/boxes/<key>/files/` | worker `mount_files` | 0700 copies of shipped files |
| `data/boxes/<key>/ready` | `setup_box` | empty; reuse allowed |
| `data/boxes/<key>/stopped` | `stop_box` | empty; next `ensure` runs `compose up -d` |
| `data/boxes/<key>/next_try`, `last_error` | `note_failure` | `<unix secs> <failures>`, last teardown error |
| `data/proxy/allow/box-<random>` | proxy mode | box allowlist, one host per line |
| `data/proxy/allow/<random>` | `agent_term::run` | terminal allowlist |
| `data/jobs/<id>.box/box.sock` or `data/b/<rand8>/box.sock` | executor, gateway | job socket, dir 0700, socket 0600 ([executor.rs:389](../../crates/dat/src/executor.rs#L389)) |
| `data/jobs/<id>.box.guard/` | `guard::take` | 0700 store of read-only file copies |
| `data/worktrees/peers/<repo>/<key>` | `peers::worktree` | peer worktree |
| `data/worktrees/<key>.box-shell`, `data/worktrees/peers/<repo>/<key>.box-shell` | gateway | shell open or not closed cleanly, beside each checkout it guards |
| `data/worktrees/<key>.box-tainted` | `discard_work` | reset to HEAD pending |

Docker objects:

| Object | Name | Labels |
|---|---|---|
| box container | `dat-box-<key>` | `dat.box`, `dat.repo`, `dat.memory`, `dat.boxcache`, `dat.managed`, `dat.root`, `dat.root-id`, `dat.proxykey` (proxy) |
| box network | `dat-box-<key>` (internal, isolated gateway) | `dat.box`, `dat.network=proxy|open`, root labels |
| egress container | `dat-egress-<key>` | `dat.egress`, root labels |
| address lister | `dat-addrs-<random>` (`--rm`) | none |
| fixer | `dat-fix-<key>` (`--rm`) | none |
| cache volume | `dat-boxcache-<repo>-<n>` | none, never removed by dat |
| inner gate container | `dat-gate-<id>` (inside the box) | none |
| agent terminal | `dat-term-<key12>` | `dat.term`, root labels |

DB writes: none in these modules. Events go through `Sink`; the orchestrator stores them as event rows (`box_up`, `box_waiting`, `box_failed`, `box_sweep_incomplete`, `gate_started`, `box_exec`, `box_shell_closed`, plus `box_down`, `box_teardown_failed` from the reaper in flow.rs). A worker forwards only `SINK_KINDS` to the laptop ([remote.rs:1653](../../crates/dat/src/worker/remote.rs#L1653)). `box_exec` carries job id, service, command (redacted, 500 chars), exit, timed_out, secs, output_bytes, reverted; never the output.

## Limits and failure modes

| Item | Value | Where |
|---|---|---|
| gate command | 3600 s, then kill by marker (60 s), else compose restart (300 s) | [stack.rs:980](../../crates/dat/src/stack.rs#L980) |
| box capacity wait | poll 15 s, give up after 2 h (60 s / 3 s in tests) | [stack.rs:983](../../crates/dat/src/stack.rs#L983) |
| inner dockerd start | 30 s | [stack.rs:2108](../../crates/dat/src/stack.rs#L2108) |
| reset / sweep | 300 s each, checks 120 s | [stack.rs:1344](../../crates/dat/src/stack.rs#L1344) |
| in-box builds | 3600 s; compose config 60 s; prepare 1800 s; compose up 900 s; prune 600 s | [stack.rs:2097](../../crates/dat/src/stack.rs#L2097) |
| image load | 1800 s | [stack.rs:2315](../../crates/dat/src/stack.rs#L2315) |
| host address lister | 60 s | [stack.rs:645](../../crates/dat/src/stack.rs#L645) |
| fixer | 600 s | [stack.rs:2556](../../crates/dat/src/stack.rs#L2556) |
| STOP_ALL | 300 s | [stack.rs:1642](../../crates/dat/src/stack.rs#L1642) |
| pids per box | 8192 | [stack.rs:251](../../crates/dat/src/stack.rs#L251) |
| shell call | gateway default 600 s, clamp 1..1800 s; client default 480, max 1680 (Codex cap 480) | [mod.rs:22](../../crates/dat/src/boxshell/mod.rs#L22), [dat-box:10](../../images/agent-base/dat-box#L10) |
| shell output | 1 MiB streamed, rest counted | [mod.rs:25](../../crates/dat/src/boxshell/mod.rs#L25) |
| shell request | 64 KiB, 10 s to arrive; 8 connections | [mod.rs:26](../../crates/dat/src/boxshell/mod.rs#L26) |
| guard git | 300 s per `git ls-files` | [guard.rs:91](../../crates/dat/src/boxshell/guard.rs#L91) |
| `files:` pattern | max 50 matches | [stack.rs:732](../../crates/dat/src/stack.rs#L732) |

Failure modes:
- Only the `docker` client is killed on a timeout; what it started keeps running, which is why gates are marked with `DAT_GATE` and killed explicitly ([stack.rs:1006](../../crates/dat/src/stack.rs#L1006)).
- A dat killed mid-gate leaves gate processes running; startup runs `LEFTOVER_GATES`, and if it cannot confirm, drops `ready` so the box is rebuilt ([stack.rs:392](../../crates/dat/src/stack.rs#L392)).
- A setuid/setgid file after a sweep is fatal for the run step; a root-owned file a running service re-created is only `box_sweep_incomplete` ([stack.rs:1700](../../crates/dat/src/stack.rs#L1700)).
- A dirty worktree after the fixer keeps the box dir; the reaper retries with backoff.
- A `Drop` of `Gateway` outside a tokio runtime does not stop the box; the shell marker stays and the next use stops and resets ([mod.rs:458](../../crates/dat/src/boxshell/mod.rs#L458)).
- Egress host addresses are a snapshot at egress start: later host IP changes reach a box only when its egress restarts ([stack.rs:621](../../crates/dat/src/stack.rs#L621)).
- Resolvers are fixed to 1.1.1.1 and 8.8.8.8 (a `ponytail:` note marks this) ([stack.rs:25](../../crates/dat/src/stack.rs#L25)).
- Agent terminal: docker exit 125..127, 121, 122 become errors kept on the terminal ([agent_term.rs:394](../../crates/dat/src/agent_term.rs#L394)).

`dat doctor` box checks, for repos with `stack:` ([settings.rs:1151](../../crates/dat/src/settings.rs#L1151)):
- images `dat/box`, and `dat/egress` if any repo uses `open`;
- Sysbox runtime registered (`SYSBOX_FIX`);
- `data/worktrees` on a `nosuid,nodev` mount (`MOUNT_FIX`);
- `prepare` subnets that overlap existing box subnets (warning);
- `stack.memory` fits the box budget (`BUDGET_FIX`);
- per `agent_shell` repo a warning listing what agents can read, and `from` file mode checks ([settings.rs:1027](../../crates/dat/src/settings.rs#L1027));
- each `preload_images` entry present on this machine.

Doctor does not start a box.

## Tests

Unit tests (no Docker), in `crates/dat/src/stack.rs` from [stack.rs:2726](../../crates/dat/src/stack.rs#L2726): locked-down `docker run` args, `exec_args`/`kill_args` shapes, override YAML, egress script contents, address caching and fail-closed, admission rules, image source table, `files:` resolution and ignore checks, sweep scripts, placeholder cleanup, `state.json` round trip, reaper backoff and carry-on, orphan selection across roots, redaction of mounted files, `SINK_KINDS` completeness (scans the source).

Docker + Sysbox tests run only when `DAT_BOX_TESTS=1`, Sysbox is registered and `dat/box` exists (`box_tests_enabled`, [stack.rs:4022](../../crates/dat/src/stack.rs#L4022)): proxy and open boxes running compose gates and cleaning up, `shell` streaming, background processes not hanging, `stop_box` then restart, dropped calls killing the command.

`boxshell/mod.rs` tests ([mod.rs:893](../../crates/dat/src/boxshell/mod.rs#L893)) use a fake `Runner`/`Stopper`: protocol round trip, timeout clamp, 1 MiB cap, secret redaction in output and events, reverted paths, queued calls, disconnect cancel, socket mode and removal, shutdown order, crash markers, connection cap, fifo compose file, leftover reaping. `node_client_through_a_real_gateway` runs the real `dat-box` client against a gateway (skipped without node).

`boxshell/guard.rs`: 33 tests on revert of edits, new and deleted files, ignored and writable paths, whole-tree mode, rule-file tricks, symlinks, fifos, locked directories.

`agent_term.rs`: docker args, quoted `cd`, exit code mapping, and the folder policy (grants, nested grants, symlinks, credential folders, dat data on another disk, missing HOME).

`images/agent-base/dat-box.test.mjs` (`node --test`): output order and exit code, request fields, defaults (480 s), cap under the agent limit, bad reply, `[dat]` lines to stderr, final line handling, missing socket and bad args, large stderr to a slow reader.

Scripts:
- `scripts/box-acceptance.sh`: two-box aym acceptance (preload vs in-box build, third box waits, volume reuse, cache volume hygiene, host safety after teardown). Needs Sysbox, aym images and checkout (`AYM_SRC`); `NETWORK=open` for open mode.
- `scripts/box-shell-e2e.sh`: one Haiku job on the calcstack sandbox with `agent_shell`, asserts at least 3 `box_exec` events, box output in the transcript, `box_up` and `box_shell_closed`. Runs only with `DAT_BOX_SHELL_E2E=1`.

## Doc drift

- docs/HOW_IT_WORKS.md "State" lists `state.json`, `override.yml`, `placeholders.json`, `docker-config.json`, `ready`, `last_error` in `data/boxes/<key>/`. Code also writes `mounted.json` (redaction, reuse gate), `stopped` (after a box shell close), `next_try` (reaper backoff) and, on workers, `files/`.
- docs/HOW_IT_WORKS.md "Agent shell" gives the socket as `data/jobs/<id>.box/box.sock`; code falls back to `data/b/<random8>/box.sock` when the path would exceed 107 bytes ([executor.rs:389](../../crates/dat/src/executor.rs#L389)).
- docs/MANUAL.md §7 says `dat-box` defaults to 480 s and a maximum of 1680 s. That is the client. The gateway itself defaults to 600 s and clamps at 1800 s ([mod.rs:22](../../crates/dat/src/boxshell/mod.rs#L22)). Those values apply only to a client that omits `timeout`.
- `images/agent-base/dat-box` cites "spec §4.1", `boxshell/mod.rs` cites "spec §4.2" for the same protocol.
