# LAN workers

How a run pinned to another Linux PC runs its agent jobs, gates and box there, over one JSON-lines RPC carried by ssh.

## High level

A LAN worker is a second Linux machine that runs a run's heavy work: agent containers, gates and the
compose box. The laptop keeps everything else: the tracker, `data/state.db`, git credentials, the push
and the PR. The worker gets no clone and no credentials. Code reaches it as git objects through a
tunnel inside the RPC, and the run's commits come back the same way.

The laptop side is `RemoteExecutor`, an implementation of the same `Executor` trait the local
`LocalExecutor` implements (see [01-orchestrator.md](01-orchestrator.md), [02-agent-runtime.md](02-agent-runtime.md)).
`flow.rs` picks it when `ctx.worker` is set (`dat start --on <worker>`). Each `Executor` call becomes a
durable *op* on the worker's `dat worker daemon`, which runs it with its own `LocalExecutor` after
checking every argument. Ops survive a dropped ssh link: the laptop reconnects and follows the op from
the last event it applied.

Short-lived tool connections (`ToolConn`) serve `dat worker status | check | setup`, `dat doctor`,
`dat stack ls` and the app's Settings → Workers tab. Setup itself also runs plain shell commands over
the owner's ssh login, never over the RPC.

```mermaid
flowchart LR
  subgraph Laptop["Laptop (dat serve / dat CLI)"]
    FL["flow.rs run"] --> RE["RemoteExecutor"]
    CLI["dat worker status/check/setup"] --> TC["ToolConn"]
    SRC["source checkout"]
    DL["Docker (local runs)"]
  end
  subgraph Net["ssh"]
    SSH["ssh user@host dat worker rpc --root R"]
  end
  subgraph Worker["Worker PC"]
    RPC["dat worker rpc (stdio pipe)"] --> SOCK["data/worker/daemon.sock"]
    SOCK --> D["dat worker daemon"]
    D --> LE["LocalExecutor (owned_only)"]
    LE --> DW["Docker + Sysbox (agents, gates, box)"]
    D --> BARE["bare repos data/repos"]
  end
  RE --> SSH
  TC --> SSH
  SSH --> RPC
  SRC <-->|"git tunnel in RPC chunks"| BARE
```

## Concepts

| Term | Meaning in code |
|---|---|
| Laptop | The machine running `dat serve`; owns the DB and the run. `client_id` = `<hostname>:<root>` ([mod.rs:94](../../crates/dat/src/worker/mod.rs#L94)). |
| Worker | Entry in `workers:` of `config/local/<profile>/profile.yaml`, type `profile::Worker` ([profile.rs:344](../../crates/dat/src/profile.rs#L344)): `ssh`, `root`, `jobs` (default 3), `drain`, `command`. |
| Worker root | dat root on the worker (`--root`). Holds `data/worker/`, `data/worktrees/`, `data/repos/`, `data/jobs/`, `data/boxes/`. No bundle, no profile, no DB. |
| Transport | Process that speaks the RPC on stdio: `ssh … dat worker rpc --root <root>` or a `command:` argv ([profile.rs:475](../../crates/dat/src/profile.rs#L475)). |
| Daemon | `dat worker daemon`, one per worker root (file lock), listening on `data/worker/daemon.sock`. Serves every laptop. |
| Pipe | `dat worker rpc`: copies stdio to the daemon socket, starting the daemon if needed. Only it dies when ssh drops. |
| Op | A durable unit of work on the daemon, keyed by a laptop-chosen random id; stored in `data/worker/ops/<id>/`. |
| Event / seq | An op's progress line, numbered from 0; replays after reconnect are dropped by `SeqGate`. |
| Verdict | An op's result (`ok` or `err`). Only a verdict lets the laptop forget an op (`settled_err`). |
| Tunnel | A byte stream inside the RPC (`chunk` messages) between a git process on one side and `git upload-pack` on the other, or a `box_files` upload. |
| Relay | `dat worker relay`: the command of git's `ext::` URL; connects to a socket and pipes git's protocol. |
| Session | One laptop connection on the daemon, with reader and writer tasks. Tunnels die with it. |
| Owner | The laptop (`client_id`) that first touched a box key or job id: `data/worker/owners/<key>`, `data/jobs/<job>/.owner`. Others are refused. |
| Turn | Per-worktree-key async mutex on the daemon: agent jobs, gates, git and `box_files` staging on one key run one at a time. |
| Staged files | `files:` contents shipped by the laptop into `data/worker/files/<key>`, copied into a box at its start. |
| Setup images | `dat/box`, `dat/egress`, `dat/proxy`, `dat/agent-base`, `dat/agent-playwright` ([status.rs:30](../../crates/dat/src/worker/status.rs#L30)); built only by `dat worker setup`. |
| Drain | `drain: true`: `dat start --on` refuses new runs; existing runs continue. |
| Loopback worker | A worker root on the same machine, reached by `command: [dat, worker, rpc, --root, /tmp/w]`; shares Docker with the laptop. |

## Components

```mermaid
flowchart TB
  subgraph Host["Laptop side"]
    flow["flow.rs (ctx.worker, settle_op, fetch_back, publish)"]
    remote["remote.rs RemoteExecutor + Conn"]
    client["client.rs ToolConn"]
    cli["cli.rs list/add/rm/drain/check/status"]
    setup["setup.rs dat worker setup"]
    statusL["status.rs laptop_needs, probe, status_all"]
    filesL["files.rs read_for_shipping"]
    tunnelL["tunnel.rs export, upload_pack_cmd, fetch"]
    settings["settings.rs workers_read / workers_save"]
    app["app Workers.tsx + crates/api"]
  end
  subgraph Wire["Shared"]
    proto["proto.rs Msg, framing, SeqGate"]
    modrs["mod.rs errors, version, digest"]
  end
  subgraph WorkerSide["Worker side"]
    pipe["pipe.rs rpc / relay"]
    daemon["daemon.rs Daemon"]
    ops["ops.rs OpStore"]
    filesW["files.rs stage, verify_staged, copy_into"]
    imagesW["images.rs build, setup_image"]
    statusW["status.rs gather, capacity, checks"]
    tunnelW["tunnel.rs init_bare, fetch, upload_pack"]
    local["executor LocalExecutor + stack.rs"]
  end
  flow --> remote
  cli --> client
  cli --> statusL
  setup --> client
  setup --> statusL
  statusL --> client
  app --> cli
  app --> setup
  cli --> settings
  remote --> proto
  client --> proto
  remote --> filesL
  remote --> tunnelL
  remote -->|"ssh transport"| pipe
  client -->|"ssh transport"| pipe
  setup -->|"owner shell: setup-image"| imagesW
  pipe --> daemon
  daemon --> proto
  daemon --> ops
  daemon --> filesW
  daemon --> statusW
  daemon --> tunnelW
  daemon --> local
  local --> filesW
  local --> imagesW
```

## Module reference

### mod.rs

Shared error types and identity helpers.

- `RESTARTED` text and `WorkerRestarted` error: an op the daemon failed at startup ([mod.rs:20](../../crates/dat/src/worker/mod.rs#L20), [mod.rs:24](../../crates/dat/src/worker/mod.rs#L24)).
- `VersionMismatch { worker, theirs }`: never retried ([mod.rs:35](../../crates/dat/src/worker/mod.rs#L35)).
- `WorkerLost { worker, secs, last }`: no connection for longer than `Timing::give_up` ([mod.rs:50](../../crates/dat/src/worker/mod.rs#L50)).
- `hostname()` reads `/proc/sys/kernel/hostname` ([mod.rs:64](../../crates/dat/src/worker/mod.rs#L64)).
- `digest()`: FNV-1a 64 as 16 hex digits; used for setup context labels and the workers-file revision ([mod.rs:74](../../crates/dat/src/worker/mod.rs#L74)).
- `version()`: `CARGO_PKG_VERSION+<digest of the binary>`, so a rebuild with the same crate version still counts as different ([mod.rs:85](../../crates/dat/src/worker/mod.rs#L85)).
- `client_id(root)` = `hostname:root` ([mod.rs:94](../../crates/dat/src/worker/mod.rs#L94)).
- `settled_err(e)`: true unless `WorkerLost` or `VersionMismatch`; only then may the laptop forget the op ([mod.rs:100](../../crates/dat/src/worker/mod.rs#L100)).

### proto.rs

Wire format: one JSON object per line, `{"<kind>": …}`; the handshake is `{"op":"hello",…}`.

- `VERSION = 1`, `CHUNK_MAX = 1 MiB`, `LINE_MAX = 4 MiB` ([proto.rs:12](../../crates/dat/src/worker/proto.rs#L12)).
- `enum Msg` ([proto.rs:20](../../crates/dat/src/worker/proto.rs#L20)); see [Protocol](#protocol).
- `Msg::chunk` asserts `len <= CHUNK_MAX`; `chunk_eof` ([proto.rs:80](../../crates/dat/src/worker/proto.rs#L80)).
- `encode` / `decode` ([proto.rs:91](../../crates/dat/src/worker/proto.rs#L91), [proto.rs:98](../../crates/dat/src/worker/proto.rs#L98)); `decode` refuses a hello without a u32 version.
- `unb64` checks the base64 length before decoding ([proto.rs:108](../../crates/dat/src/worker/proto.rs#L108)).
- `read_line_capped` returns `Text`, `TooLong` or `Eof` without buffering past `max` ([proto.rs:135](../../crates/dat/src/worker/proto.rs#L135)). A `TooLong` ends the session/connection.
- `SeqGate::accept`: duplicate seq → `false`, gap → error ([proto.rs:159](../../crates/dat/src/worker/proto.rs#L159)).
- `check_hello_reply`: version mismatch → `VersionMismatch`, returns the worker's own name ([proto.rs:180](../../crates/dat/src/worker/proto.rs#L180)).

### pipe.rs

Thread-based byte pipes; nothing parsed.

- `rpc(root)`: connect to `daemon.sock`, else `start_daemon` and poll up to `DAEMON_START` = 90 s ([pipe.rs:16](../../crates/dat/src/worker/pipe.rs#L16), [pipe.rs:54](../../crates/dat/src/worker/pipe.rs#L54)).
- `relay(socket, id)`: writes a `relay` header line (forwards `GIT_PROTOCOL` if set), then pipes ([pipe.rs:30](../../crates/dat/src/worker/pipe.rs#L30)).
- `start_daemon`: `setsid <exe> --root R worker daemon`, output appended to `data/worker/daemon.log` ([pipe.rs:41](../../crates/dat/src/worker/pipe.rs#L41)). Two pipes may race; the second daemon finds the lock taken and exits. Under logind `KillUserProcesses=yes` the daemon needs `loginctl enable-linger`.
- `pipe_stdio`: stdin→socket on a thread, socket→stdout flushed per read ([pipe.rs:71](../../crates/dat/src/worker/pipe.rs#L71)).

### daemon.rs

Owns all work on a worker. Every value from a laptop is checked here before the executor sees it.

- Constants ([daemon.rs:31](../../crates/dat/src/worker/daemon.rs#L31)–[daemon.rs:107](../../crates/dat/src/worker/daemon.rs#L107)): `OUT_CAP` 256, `HELLO_TIMEOUT` 30 s, `MAX_FOLLOWS` 64 per connection, `TUNNEL_STALL` 15 s, `FILES_WAIT` 60 s, `FILES_DEADLINE` 120 s, `FILES_AT_ONCE` 4, `STATUS_AT_ONCE` 2, `STAGED_STALE` 1 h, `FILES_ORPHANED` 24 h; `LEFTOVER_GATES_LIMIT` 60 s ([daemon.rs:380](../../crates/dat/src/worker/daemon.rs#L380)).
- `socket_path` = `data/worker/daemon.sock` ([daemon.rs:37](../../crates/dat/src/worker/daemon.rs#L37)).
- `Session` (id, client, outgoing queue, follow and status semaphores) ([daemon.rs:43](../../crates/dat/src/worker/daemon.rs#L43)); `Live` (watch of next seq, task handle) ([daemon.rs:63](../../crates/dat/src/worker/daemon.rs#L63)); `Tunnel` ([daemon.rs:70](../../crates/dat/src/worker/daemon.rs#L70)); `Daemon` ([daemon.rs:129](../../crates/dat/src/worker/daemon.rs#L129)).
- `run(root)`: takes `daemon.lock`, builds `LocalExecutor { boxes: worker_boxes(root), owned_only: true }`, writes `daemon.pid`, `serve`, then an hourly loop: thaw, `ops.cleanup` + `abandon`, `drop_orphaned_files` ([daemon.rs:270](../../crates/dat/src/worker/daemon.rs#L270)).
- `serve`: dir 0700, `OpStore`, `fail_running`, with host docker: `thaw`, `remove_stale_with`, `stop_crashed_shells`; then `boxshell::reap_leftovers`, `files::sweep_incoming`, `images::sweep_contexts`; bind socket 0600; accept loop ([daemon.rs:203](../../crates/dat/src/worker/daemon.rs#L203)).
- `lock_root` ([daemon.rs:257](../../crates/dat/src/worker/daemon.rs#L257)); `remove_stale_with` removes this root's `dat.job` containers, lost jobs' proxy allowlists, leftover gates ([daemon.rs:328](../../crates/dat/src/worker/daemon.rs#L328)).
- `worker_boxes` / `worker_jobs_max`: the owner's `boxes:` and `jobs_max` in `<root>/config/local/worker/profile.yaml` ([daemon.rs:384](../../crates/dat/src/worker/daemon.rs#L384), [daemon.rs:400](../../crates/dat/src/worker/daemon.rs#L400)). `jobs_max` is only reported.
- `session`: first line must be `hello` (or `relay`) within `HELLO_TIMEOUT`; replies `ok` with its version even on mismatch, then closes ([daemon.rs:541](../../crates/dat/src/worker/daemon.rs#L541)).
- `rpc_loop`: reader dispatches, separate writer drains the queue ([daemon.rs:574](../../crates/dat/src/worker/daemon.rs#L574)); `handle` ([daemon.rs:621](../../crates/dat/src/worker/daemon.rs#L621)).
- `start`: creates the op unless the id exists (idempotent); for `agent_job` the daemon picks the `proxy_key` and claims the job id ([daemon.rs:654](../../crates/dat/src/worker/daemon.rs#L654)). Ops run in `CatchPanic` so a panic becomes a failed op without the payload ([daemon.rs:483](../../crates/dat/src/worker/daemon.rs#L483)).
- `emit` appends an event and wakes followers ([daemon.rs:715](../../crates/dat/src/worker/daemon.rs#L715)); `box_sink` wraps stack events as `{"box": kind, "data": …}` ([daemon.rs:732](../../crates/dat/src/worker/daemon.rs#L732)).
- `own_worktree`: path must be a real dir directly in `data/worktrees`, named by a valid key, not `chat`, and claimable by this client ([daemon.rs:740](../../crates/dat/src/worker/daemon.rs#L740)). `turn(key)` ([daemon.rs:754](../../crates/dat/src/worker/daemon.rs#L754)).
- Ownership: `claim` ([daemon.rs:840](../../crates/dat/src/worker/daemon.rs#L840)), `release` ([daemon.rs:855](../../crates/dat/src/worker/daemon.rs#L855)), `claim_job` ([daemon.rs:867](../../crates/dat/src/worker/daemon.rs#L867)), `owners` ([daemon.rs:880](../../crates/dat/src/worker/daemon.rs#L880)).
- `status` (refuse if one in flight on this connection or 2 worker-wide) / `answer_status` ([daemon.rs:907](../../crates/dat/src/worker/daemon.rs#L907), [daemon.rs:931](../../crates/dat/src/worker/daemon.rs#L931)).
- `run_op`: op name dispatch ([daemon.rs:945](../../crates/dat/src/worker/daemon.rs#L945)); see [Daemon request dispatch](#daemon-request-dispatch).
- `check_gate`: key, file manifest, own worktree, drops `repo.source`, refuses `setup_host`, checks `stack.files` vs shipped files, preload image entries, repo image, base sha ([daemon.rs:1049](../../crates/dat/src/worker/daemon.rs#L1049)). `check_shell` for a job's box shell ([daemon.rs:1083](../../crates/dat/src/worker/daemon.rs#L1083)).
- `agent_job`: validates ids, token var, image; refuses laptop `/refs` paths and mounts its own copies (`ref_mounts`, max 256); emits `refs_missing`; redacts the token from lines, error and result ([daemon.rs:1097](../../crates/dat/src/worker/daemon.rs#L1097), [daemon.rs:1131](../../crates/dat/src/worker/daemon.rs#L1131)).
- Tunnels: `relay_session` ([daemon.rs:1147](../../crates/dat/src/worker/daemon.rs#L1147)), `drop_tunnel` ([daemon.rs:1162](../../crates/dat/src/worker/daemon.rs#L1162)), `chunk_in` ([daemon.rs:1176](../../crates/dat/src/worker/daemon.rs#L1176)).
- `sync` (laptop→worker git), `upload_pack` (worker→laptop), `box_files`, `receive_upload` ([daemon.rs:1237](../../crates/dat/src/worker/daemon.rs#L1237), [daemon.rs:1286](../../crates/dat/src/worker/daemon.rs#L1286), [daemon.rs:1315](../../crates/dat/src/worker/daemon.rs#L1315), [daemon.rs:1340](../../crates/dat/src/worker/daemon.rs#L1340)).
- `follow` / `follow_inner`: stored events from `from_seq`, then live ones, then the result; touches `followed` ([daemon.rs:1381](../../crates/dat/src/worker/daemon.rs#L1381)).
- `cancel`, `abandon`, `stop` ([daemon.rs:1426](../../crates/dat/src/worker/daemon.rs#L1426)–[daemon.rs:1436](../../crates/dat/src/worker/daemon.rs#L1436)): abort the task (drops the executor future and its containers), write the verdict.

Invariants: op ids and job ids match `[A-Za-z0-9_-]{1,128}`; the daemon never builds images a laptop shipped a Dockerfile for outside `images::build` rules; another laptop's box keys and job ids are refused; tunnels never outlive their session.

### ops.rs

Durable op store `data/worker/ops/<id>/`: `meta.json`, `status`, `events.jsonl`, `result`, `followed`. Arguments are never stored.

- `ABANDON_AFTER_SECS` 24 h, `KEEP_SECS` 7 days ([ops.rs:14](../../crates/dat/src/worker/ops.rs#L14)).
- `Status` Running/Done/Failed/Cancelled/Abandoned ([ops.rs:21](../../crates/dat/src/worker/ops.rs#L21)); `Meta { op, created, job, proxy_key }` ([ops.rs:52](../../crates/dat/src/worker/ops.rs#L52)).
- `write_atomic` (tmp + fsync + rename) ([ops.rs:97](../../crates/dat/src/worker/ops.rs#L97)); `valid_id` ([ops.rs:108](../../crates/dat/src/worker/ops.rs#L108)).
- `create` builds `.tmp-<id>` then renames; returns false for a known id ([ops.rs:131](../../crates/dat/src/worker/ops.rs#L131)).
- `recover` cuts a torn last event line ([ops.rs:173](../../crates/dat/src/worker/ops.rs#L173)); `append` refuses after a verdict ([ops.rs:193](../../crates/dat/src/worker/ops.rs#L193)); `EventReader::read_new` waits on a half line ([ops.rs:79](../../crates/dat/src/worker/ops.rs#L79)).
- `finish` writes result then status under one lock; first verdict wins ([ops.rs:215](../../crates/dat/src/worker/ops.rs#L215)).
- `fail_running` at startup → `RESTARTED` ([ops.rs:265](../../crates/dat/src/worker/ops.rs#L265)); `cleanup` deletes old finished ops and their job dirs, returns unfollowed running ops ([ops.rs:281](../../crates/dat/src/worker/ops.rs#L281)).

### remote.rs

Laptop side: `RemoteExecutor` implements `Executor` over one connection per worker.

- Timing constants ([remote.rs:31](../../crates/dat/src/worker/remote.rs#L31)–[remote.rs:48](../../crates/dat/src/worker/remote.rs#L48)): `PING_EVERY` 10 s, `SILENCE_LIMIT` 25 s, `WRITE_STALL` 25 s, `HELLO_TIMEOUT` 30 s, `TUNNEL_CAP` 64 chunks, `TUNNEL_BYTES_MAX` 64 MiB queued, `TUNNEL_TOTAL_MAX` 2 GiB per tunnel, `FOLLOWS` 48, `FILES_CHUNK` 256 KiB.
- `Transport::Command(argv)` ([remote.rs:54](../../crates/dat/src/worker/remote.rs#L54)); `Timing` default 1 s doubling to 30 s, give up after 15 min ([remote.rs:65](../../crates/dat/src/worker/remote.rs#L65)).
- `Conn`: reader, writer (also sends pings), watchdog tasks; dead once any ends ([remote.rs:112](../../crates/dat/src/worker/remote.rs#L112), [remote.rs:130](../../crates/dat/src/worker/remote.rs#L130)). `route` never blocks ([remote.rs:211](../../crates/dat/src/worker/remote.rs#L211)); `tunnel_chunk` / `fail_tunnel` ([remote.rs:230](../../crates/dat/src/worker/remote.rs#L230), [remote.rs:259](../../crates/dat/src/worker/remote.rs#L259)); `kill` removes `rpc.pid` if it is still ours ([remote.rs:288](../../crates/dat/src/worker/remote.rs#L288)); `start_op` ([remote.rs:329](../../crates/dat/src/worker/remote.rs#L329)).
- `remote_error` maps `WorkerRestarted…` text to the typed error ([remote.rs:340](../../crates/dat/src/worker/remote.rs#L340)).
- `OpState { next, offset, result }` in `data/workers/ops/<op>.seq` ([remote.rs:358](../../crates/dat/src/worker/remote.rs#L358)).
- `CancelGuard`: cancels the op if the caller drops mid-call ([remote.rs:382](../../crates/dat/src/worker/remote.rs#L382)).
- `RemoteExecutor` ([remote.rs:398](../../crates/dat/src/worker/remote.rs#L398)): `jobs` semaphore = worker's `jobs:`; `refs_sent` cache.
- `open` spawns the transport, writes `data/workers/<name>/rpc.pid`, handshakes ([remote.rs:468](../../crates/dat/src/worker/remote.rs#L468)). `conn` reconnects with backoff, shares the give-up clock, resends pending cancels ([remote.rs:511](../../crates/dat/src/worker/remote.rs#L511)).
- Cancels: `cancel_or_defer` writes `data/workers/<name>/pending-cancels/<op>` and sends; `spawn_cancel` follows with `from_seq = u64::MAX` and clears the file on a result ([remote.rs:595](../../crates/dat/src/worker/remote.rs#L595), [remote.rs:563](../../crates/dat/src/worker/remote.rs#L563)).
- `call_on` (one attempt), `call_inner` (resumes across reconnects), `call`, `call_once` (one connection, `Transient` on drop), `simple` ([remote.rs:647](../../crates/dat/src/worker/remote.rs#L647)–[remote.rs:763](../../crates/dat/src/worker/remote.rs#L763)).
- `follow_job`: writes worker lines into `data/jobs/<job>/stream.jsonl`, truncating to the recorded offset on resume; keeps the result until `ack` ([remote.rs:772](../../crates/dat/src/worker/remote.rs#L772)).
- Fetch-back: `fetch_via`, `serve_fetch_back`, `fetch_once` ([remote.rs:815](../../crates/dat/src/worker/remote.rs#L815), [remote.rs:846](../../crates/dat/src/worker/remote.rs#L846), [remote.rs:947](../../crates/dat/src/worker/remote.rs#L947)).
- `ship_files`: 3 attempts, each a new `box_files` op ([remote.rs:902](../../crates/dat/src/worker/remote.rs#L902)).
- `forward_box`: only `stack::SINK_KINDS` become laptop events ([remote.rs:986](../../crates/dat/src/worker/remote.rs#L986)); `serve_upload_pack` ([remote.rs:1012](../../crates/dat/src/worker/remote.rs#L1012)).
- `impl Executor` ([remote.rs:1043](../../crates/dat/src/worker/remote.rs#L1043)): `sync_code` (3 attempts, per-attempt export refs), `fetch_commits` (3 attempts), `prepare_worktree`, `restart`, `forget`, `agent_job` (ships shell files first), `resume_job` (no args), `ack`, `cancel`, `gate` (ships files first), `git`, `sweep`, `teardown`, `reap`.

### client.rs

`ToolConn`: short connection for status/check/setup. No local state, no reconnect.

- `STDERR_TAIL` 2048, `SECRET_MIN` 6 ([client.rs:24](../../crates/dat/src/worker/client.rs#L24)).
- `transport_secrets`: `command:` args ≥ 6 chars, `--flag=value` values and token env values, longest first ([client.rs:37](../../crates/dat/src/worker/client.rs#L37)); `render` redacts the stderr tail ([client.rs:63](../../crates/dat/src/worker/client.rs#L63)).
- `Group`: kills the transport's whole process group on drop ([client.rs:79](../../crates/dat/src/worker/client.rs#L79)).
- `connect` → `open_redacting` → `over_group`: hello, then one ping to measure `rtt` ([client.rs:137](../../crates/dat/src/worker/client.rs#L137), [client.rs:201](../../crates/dat/src/worker/client.rs#L201)).
- `status(args)`: assigns an id, matches `capacity` by id, maps an old daemon's `rpc: unknown message` to "update dat on" ([client.rs:260](../../crates/dat/src/worker/client.rs#L260)).
- `call` (tests only) ([client.rs:285](../../crates/dat/src/worker/client.rs#L285)).

### cli.rs

`dat worker list|add|rm|drain|check|status`.

- `STATUS_TIMEOUT` 15 s, `CHECK_TIMEOUT` 120 s ([cli.rs:26](../../crates/dat/src/worker/cli.rs#L26)).
- `clean` / `field` strip control chars from worker text ([cli.rs:35](../../crates/dat/src/worker/cli.rs#L35), [cli.rs:41](../../crates/dat/src/worker/cli.rs#L41)).
- `list` ([cli.rs:46](../../crates/dat/src/worker/cli.rs#L46)); `edit` read-change-save with revision guard ([cli.rs:65](../../crates/dat/src/worker/cli.rs#L65)); `add`, `rm`, `drain` ([cli.rs:74](../../crates/dat/src/worker/cli.rs#L74)–[cli.rs:91](../../crates/dat/src/worker/cli.rs#L91)).
- `connection_fix` maps errors to fixes (`ssh-copy-id`, host key, PATH, `setup --restart`) ([cli.rs:99](../../crates/dat/src/worker/cli.rs#L99)).
- `check_rows` / `check` / `status` ([cli.rs:118](../../crates/dat/src/worker/cli.rs#L118), [cli.rs:147](../../crates/dat/src/worker/cli.rs#L147), [cli.rs:163](../../crates/dat/src/worker/cli.rs#L163)).

### setup.rs

`dat worker setup <name>`, run on the laptop; also `ustar` and setup contexts.

- `ustar` reproducible tar ([setup.rs:25](../../crates/dat/src/worker/setup.rs#L25)); `proxy_binary` ([setup.rs:55](../../crates/dat/src/worker/setup.rs#L55)); `context_for(image)` from `images/` ([setup.rs:63](../../crates/dat/src/worker/setup.rs#L63)).
- `shell_quote`, `shell_path` ([setup.rs:80](../../crates/dat/src/worker/setup.rs#L80)).
- Timeouts: shell 60 s, copy 600 s, connect 120 s ([setup.rs:93](../../crates/dat/src/worker/setup.rs#L93)); build 35 min ([setup.rs:554](../../crates/dat/src/worker/setup.rs#L554)).
- `ImageMode { Build, Check }`, `Opts { restart, systemd, images }` ([setup.rs:100](../../crates/dat/src/worker/setup.rs#L100)).
- `probe_script` / `parse_probe` (8 lines) ([setup.rs:135](../../crates/dat/src/worker/setup.rs#L135), [setup.rs:145](../../crates/dat/src/worker/setup.rs#L145)).
- `plan_dat` → `UpToDate | Copy(dest) | Refuse` ([setup.rs:169](../../crates/dat/src/worker/setup.rs#L169)); `daemon_plan` → `Keep | Stop | Warn` ([setup.rs:213](../../crates/dat/src/worker/setup.rs#L213)).
- Scripts: `copy_script`, `stop_daemon_script`, `systemd_unit`, `systemd_script` ([setup.rs:227](../../crates/dat/src/worker/setup.rs#L227)–[setup.rs:245](../../crates/dat/src/worker/setup.rs#L245)). None runs `sudo`.
- `sh` runs a script in the worker's shell with redacted stderr tail ([setup.rs:254](../../crates/dat/src/worker/setup.rs#L254)).
- `run` (steps) ([setup.rs:315](../../crates/dat/src/worker/setup.rs#L315)); `run_cli` (text or JSON lines ending `{"done":true,"ok":…}`) ([setup.rs:520](../../crates/dat/src/worker/setup.rs#L520)).
- `build_argv`, `build_on`, `build_with`: pipe a context tar to `dat --root R worker setup-image <image> <digest>` over the owner's shell ([setup.rs:562](../../crates/dat/src/worker/setup.rs#L562)–[setup.rs:580](../../crates/dat/src/worker/setup.rs#L580)).

### status.rs

Status questions and answers; worker doctor.

- Limits: `MAX_REPOS` 64, `MAX_PLAIN` 32, `MAX_AGENT_IMAGES` 16, `PROBE_LIMIT` 5 s, `GATHER_LIMIT` 8 s ([status.rs:32](../../crates/dat/src/worker/status.rs#L32)–[status.rs:43](../../crates/dat/src/worker/status.rs#L43)).
- `StatusArgs`, `RepoNeeds`, `StackNeeds` (all `deny_unknown_fields`) ([status.rs:47](../../crates/dat/src/worker/status.rs#L47)–[status.rs:72](../../crates/dat/src/worker/status.rs#L72)).
- `Capacity`, `BoxLoad`, `MyBox`, `Jobs`, `Runnable`, `Check` ([status.rs:84](../../crates/dat/src/worker/status.rs#L84)–[status.rs:155](../../crates/dat/src/worker/status.rs#L155)).
- `Facts` and `gather` (git, setsid, findmnt, docker version/info/images/ps/image inspect, bounded) ([status.rs:178](../../crates/dat/src/worker/status.rs#L178), [status.rs:277](../../crates/dat/src/worker/status.rs#L277)).
- `check_args` ([status.rs:209](../../crates/dat/src/worker/status.rs#L209)); `runnable` (first missing need) ([status.rs:343](../../crates/dat/src/worker/status.rs#L343)); `checks` doctor rows ([status.rs:391](../../crates/dat/src/worker/status.rs#L391)); `capacity` ([status.rs:430](../../crates/dat/src/worker/status.rs#L430)).
- Laptop side: `WorkerStatus` ([status.rs:462](../../crates/dat/src/worker/status.rs#L462)), `laptop_needs` (repos with `setup_host` judged locally) ([status.rs:487](../../crates/dat/src/worker/status.rs#L487)), `probe` ([status.rs:547](../../crates/dat/src/worker/status.rs#L547)), `status_all` (parallel JoinSet) ([status.rs:581](../../crates/dat/src/worker/status.rs#L581)), `doctor_rows`, `ls_lines`, `summary` ([status.rs:603](../../crates/dat/src/worker/status.rs#L603)–[status.rs:641](../../crates/dat/src/worker/status.rs#L641)).

Invariant: the answer holds no path outside the worker root and no raw Docker text; other laptops' boxes appear only as counts.

### files.rs

`files:` (box secret/config files) shipped to a worker.

- Caps: 1 MiB per file, 200 files, 8 MiB total, mode mask 0755 ([files.rs:16](../../crates/dat/src/worker/files.rs#L16)–[files.rs:22](../../crates/dat/src/worker/files.rs#L22)).
- `check_rel` (no `..`, `.git`, `:`, `,`, controls, bidi) ([files.rs:42](../../crates/dat/src/worker/files.rs#L42)); `check_manifest` (no overlap) ([files.rs:52](../../crates/dat/src/worker/files.rs#L52)).
- Laptop: `read_for_shipping` reads each file once, manifest sizes are the shipped bytes ([files.rs:71](../../crates/dat/src/worker/files.rs#L71)).
- Worker: `staged_dir`, `staging_lock` (process-wide per dir) ([files.rs:92](../../crates/dat/src/worker/files.rs#L92), [files.rs:100](../../crates/dat/src/worker/files.rs#L100)); `read_regular` (no symlinks, dev/ino check) ([files.rs:112](../../crates/dat/src/worker/files.rs#L112)); `stage` all-or-nothing via `files-incoming/ship-*` + rename ([files.rs:165](../../crates/dat/src/worker/files.rs#L165)); `verify_staged` ([files.rs:191](../../crates/dat/src/worker/files.rs#L191)); `copy_into` box copies ([files.rs:216](../../crates/dat/src/worker/files.rs#L216)); `sweep_incoming`, `remove_staged` ([files.rs:234](../../crates/dat/src/worker/files.rs#L234), [files.rs:239](../../crates/dat/src/worker/files.rs#L239)).

### images.rs

Host images on a worker: preload builds and setup builds.

- `KEEP_VERSIONS` 3, `BUILD_TIMEOUT` 1 h ([images.rs:16](../../crates/dat/src/worker/images.rs#L16)); `SETUP_CONTEXT_MAX` 64 MiB, setup build 30 min, 4000 log lines ([images.rs:245](../../crates/dat/src/worker/images.rs#L245)–[images.rs:249](../../crates/dat/src/worker/images.rs#L249)).
- `check_image_name` (lowercase local name, no tag, not a setup image) ([images.rs:26](../../crates/dat/src/worker/images.rs#L26)); `check_entry` ([images.rs:41](../../crates/dat/src/worker/images.rs#L41)).
- `context_tree` (tree id at base = `dat.context` label) ([images.rs:73](../../crates/dat/src/worker/images.rs#L73)); `dat_tag` = `dat-<12 hex>` ([images.rs:87](../../crates/dat/src/worker/images.rs#L87)).
- `context_tar`: `git archive <base>:<context>` plus shipped files under the context; refuses overlaying tracked paths (`overlay_conflict`) ([images.rs:206](../../crates/dat/src/worker/images.rs#L206), [images.rs:150](../../crates/dat/src/worker/images.rs#L150)).
- `docker_build_args`: `--builder default`, no network flag, no secrets/mounts ([images.rs:230](../../crates/dat/src/worker/images.rs#L230)); `setup_build_args` ([images.rs:253](../../crates/dat/src/worker/images.rs#L253)).
- `pump` ([images.rs:267](../../crates/dat/src/worker/images.rs#L267)); `setup_build` ([images.rs:302](../../crates/dat/src/worker/images.rs#L302)); `setup_image` (digest check, per-image lock) ([images.rs:331](../../crates/dat/src/worker/images.rs#L331)).
- `prune_plan` / `prune` keep newest 3 `dat-*` tags ([images.rs:355](../../crates/dat/src/worker/images.rs#L355), [images.rs:364](../../crates/dat/src/worker/images.rs#L364)); `redact_contents` hides shipped lines in build logs ([images.rs:383](../../crates/dat/src/worker/images.rs#L383)); `build` ([images.rs:393](../../crates/dat/src/worker/images.rs#L393)).
- `sweep_contexts` removes `data/worker/build/ctx-*` at daemon start ([images.rs:159](../../crates/dat/src/worker/images.rs#L159)).

### tunnel.rs

git smart protocol (v0) through RPC chunks.

- `PUMP_BUF` 64 KiB, `FETCH_TIMEOUT` 1800 s ([tunnel.rs:18](../../crates/dat/src/worker/tunnel.rs#L18)); hardened host git ([tunnel.rs:22](../../crates/dat/src/worker/tunnel.rs#L22)).
- `ext_url`, `relay_argv` ([tunnel.rs:31](../../crates/dat/src/worker/tunnel.rs#L31), [tunnel.rs:37](../../crates/dat/src/worker/tunnel.rs#L37)).
- `has_commit`, `init_bare`, `set_config`, `update_refs`, `set_origin_branches` ([tunnel.rs:42](../../crates/dat/src/worker/tunnel.rs#L42)–[tunnel.rs:83](../../crates/dat/src/worker/tunnel.rs#L83)).
- `export` / `unexport` / `Unexport` guard: `refs/dat-export/<export>/<sha>` on the laptop ([tunnel.rs:104](../../crates/dat/src/worker/tunnel.rs#L104)–[tunnel.rs:130](../../crates/dat/src/worker/tunnel.rs#L130)).
- `fetch`: `protocol.ext.allow=always`, `fetch.fsckObjects=true`, no tags, no FETCH_HEAD, no submodules, optional `--depth` ([tunnel.rs:150](../../crates/dat/src/worker/tunnel.rs#L150)).
- `upload_pack_args` / `upload_pack_cmd`: all `allow*SHA1InWant=false`, `hideRefs=refs/` and `HEAD`, `!<show>`, `GIT_PROTOCOL` removed ([tunnel.rs:171](../../crates/dat/src/worker/tunnel.rs#L171), [tunnel.rs:184](../../crates/dat/src/worker/tunnel.rs#L184)).
- `pump_out` / `pump_in` ([tunnel.rs:193](../../crates/dat/src/worker/tunnel.rs#L193), [tunnel.rs:213](../../crates/dat/src/worker/tunnel.rs#L213)).

### testing.rs

Test-only doubles: `FakeExecutor` ([testing.rs:55](../../crates/dat/src/worker/testing.rs#L55)), `ScriptedExecutor` ([testing.rs:165](../../crates/dat/src/worker/testing.rs#L165)), raw protocol `Client` ([testing.rs:237](../../crates/dat/src/worker/testing.rs#L237)), `fake_job`, `shell_job`, `fake_docker_path`, `repo_with_commits`, `test_dat_exe`.

### Outside worker/: pinning and dispatch

- `Ctx.worker`, `Ctx.remote_op`, `Ctx.synced_sha` ([flow.rs:105](../../crates/dat/src/flow.rs#L105)); `RemoteOp` ([flow.rs:116](../../crates/dat/src/flow.rs#L116)).
- `start_manual` / `start_on` / `check_worker` (refuses unknown or draining) / `check_run_key` (≤ 64 chars, `valid_id`) / `pin_worker` (event `placed`) ([flow.rs:245](../../crates/dat/src/flow.rs#L245)–[flow.rs:290](../../crates/dat/src/flow.rs#L290)).
- `check_remote_repo` refuses `setup_host` ([flow.rs:302](../../crates/dat/src/flow.rs#L302)); MCP roles refused on a worker ([flow.rs:550](../../crates/dat/src/flow.rs#L550)).
- `executor(ctx)` and `remote(name)` (one `RemoteExecutor` per worker, cached) ([flow.rs:1231](../../crates/dat/src/flow.rs#L1231)).
- `settle_op`, `settle_remote`, `checkpoint`, `fetch_back`, `start_point`, `sync_refs`, `publish` ([flow.rs:1381](../../crates/dat/src/flow.rs#L1381)–[flow.rs:1536](../../crates/dat/src/flow.rs#L1536)).
- `box_keep` and the reaper's per-worker `reap` (60 s timeout) ([flow.rs:316](../../crates/dat/src/flow.rs#L316), [flow.rs:2042](../../crates/dat/src/flow.rs#L2042)).
- `settings::workers_read` / `workers_save` ([settings.rs:207](../../crates/dat/src/settings.rs#L207), [settings.rs:283](../../crates/dat/src/settings.rs#L283)).
- CLI wiring: `WorkerCmd` ([main.rs:229](../../crates/dat/src/main.rs#L229)); worker-side commands skip bundle/DB and set git worker mode ([main.rs:394](../../crates/dat/src/main.rs#L394)).

### UI (brief)

[app/src/Workers.tsx](../../app/src/Workers.tsx) loads/saves via `settings_action` `workers` / `workers-save`, polls `worker_status` every 30 s while shown, and calls `worker_check` and `worker_setup` (streamed). Commands live in [crates/api/src/cli.rs:102](../../crates/api/src/cli.rs#L102) (see [06-desktop-app.md](06-desktop-app.md)). [app/src/workers.ts](../../app/src/workers.ts) mirrors `Worker::check` and `parse_ssh`; both sides share `crates/dat/tests/fixtures/workers/cases.json`.

## Flows

### Add a worker

```mermaid
flowchart TD
  A["dat worker add / app form"] --> B["settings::workers_read (profile, revision)"]
  B --> C["push WorkerRow (jobs default 3)"]
  C --> D["settings::workers_save"]
  D --> E{"Worker::check each row"}
  E -->|fail| X["error"]
  E -->|ok| F["settings lock + revision match?"]
  F -->|changed| Y["changed outside the app, reload"]
  F -->|same| G["unfinished runs on removed or re-rooted worker?"]
  G -->|yes| Z["refused"]
  G -->|no| H["splice workers: block, verify, atomic write"]
```

Only the `workers:` block of `config/local/<profile>/profile.yaml` is rewritten. Refs: [cli.rs:74](../../crates/dat/src/worker/cli.rs#L74), [settings.rs:283](../../crates/dat/src/settings.rs#L283), [profile.rs:407](../../crates/dat/src/profile.rs#L407).

### Setup (stepwise)

```mermaid
flowchart TD
  S0["Worker::check"] --> S1{"command has dat worker rpc?"}
  S1 -->|no| F1["fail shell"]
  S1 -->|yes| S2["probe_script over owner shell (8 lines)"]
  S2 --> S3{"Linux?"}
  S3 -->|no| F2["fail"]
  S3 -->|yes| S4["plan_dat"]
  S4 -->|Copy| S5["copy_script with dat on stdin, re-probe version"]
  S4 -->|Refuse| F3["fail dat"]
  S4 -->|UpToDate| S6
  S5 --> S6{"socket exists?"}
  S6 -->|yes| S7["ToolConn status, daemon_plan"]
  S7 -->|Stop| S8["stop_daemon_script"]
  S7 -->|Warn or Keep| S9
  S8 --> S9["ToolConn connect (starts daemon)"]
  S6 -->|no| S9
  S9 --> S10["status: worker checks (not Image rows)"]
  S10 --> S11{"Docker usable?"}
  S11 -->|no| F4["fail images"]
  S11 -->|yes| S12["per SETUP_IMAGE: context_for, compare dat.setup label"]
  S12 -->|differs, Build| S13["build_on: tar to setup-image over owner shell"]
  S12 -->|differs, Check| W1["warn"]
  S12 -->|same| S14
  S13 --> S14{"--systemd?"}
  W1 --> S14
  S14 -->|yes| S15["systemd_script user unit"]
  S14 -->|no| S16["info hint"]
  S15 --> S17["final status summary"]
  S16 --> S17
```

Each step emits `{"step","state","detail"}`; build output is `{"log"}`. Images are never built over the RPC: a laptop limited to `dat worker rpc` could otherwise plant `dat/egress`, which runs with host networking. `dat/proxy` is built only for the same arch as the laptop. Refs: [setup.rs:315](../../crates/dat/src/worker/setup.rs#L315), [images.rs:331](../../crates/dat/src/worker/images.rs#L331).

### RPC framing: handshake, start, follow

```mermaid
sequenceDiagram
  participant L as RemoteExecutor
  participant P as ssh + dat worker rpc
  participant D as daemon
  L->>P: spawn transport
  P->>D: connect daemon.sock (start daemon if absent)
  L->>D: {"op":"hello","version":1,"client":"host:root"}
  D-->>L: {"ok":{"version":1,"worker":"name"}}
  L->>D: {"start":{"id":"a1","op":"git","args":{}}}
  D-->>L: {"started":{"id":"a1","status":"running","seq":0}}
  L->>D: {"follow":{"id":"a1","from_seq":0}}
  D-->>L: {"event":{"id":"a1","seq":0,"data":{}}}
  D-->>L: {"result":{"id":"a1","ok":{}}}
  L->>D: {"ping":7}
  D-->>L: {"pong":7}
```

One JSON object per line, at most `LINE_MAX` (4 MiB). An over-long line ends only that session or connection. A `start` with a known id returns the existing op's state. Refs: [proto.rs:20](../../crates/dat/src/worker/proto.rs#L20), [daemon.rs:541](../../crates/dat/src/worker/daemon.rs#L541), [remote.rs:468](../../crates/dat/src/worker/remote.rs#L468).

### Daemon request dispatch

```mermaid
flowchart TD
  M["line from session"] --> DEC{"decode"}
  DEC -->|error| E1["send error"]
  DEC --> H{"Msg"}
  H -->|start| ST["ops.create (idempotent), spawn run_op in CatchPanic, reply started"]
  H -->|follow| FO["follow permit (64) then stream events and result"]
  H -->|cancel| CA["stop: abort task, verdict cancelled"]
  H -->|ping| PO["pong"]
  H -->|chunk| CH["chunk_in to tunnel of this session"]
  H -->|status| SS["answer_status off the reader"]
  ST --> R{"run_op op"}
  R --> A1["agent_job: ids, token var, image, refs, own_worktree, turn, check_shell, claim_job"]
  R --> A2["gate: check_gate, turn"]
  R --> A3["git / restart: own_worktree, commit ids, turn"]
  R --> A4["prepare_worktree: key, branch, start sha, claim, source dropped"]
  R --> A5["forget / sweep / teardown: claim, drop staged, release"]
  R --> A6["reap: keep plus other laptops keys, drop staged, release"]
  R --> A7["sync_code / upload_pack / box_files: tunnels"]
  R --> A8["unknown op: error"]
```

Op results go to `ops.finish` (Done or Failed), then followers wake. Refs: [daemon.rs:621](../../crates/dat/src/worker/daemon.rs#L621), [daemon.rs:654](../../crates/dat/src/worker/daemon.rs#L654), [daemon.rs:945](../../crates/dat/src/worker/daemon.rs#L945).

### Code sync to the worker

```mermaid
sequenceDiagram
  participant F as flow.rs start_point
  participant R as RemoteExecutor.sync_code
  participant D as daemon.sync
  participant G as git fetch on worker
  participant Y as dat worker relay
  participant U as laptop upload-pack
  F->>R: SyncSpec wants, depth
  R->>R: export refs/dat-export/E/sha
  R->>D: start sync_code (call_once)
  D->>D: init_bare, set user.name/email, missing wants
  D->>G: git fetch ext::relay --depth
  G->>Y: spawn relay
  Y->>D: relay header on daemon.sock
  D-->>R: event tunnel id
  R->>U: serve_upload_pack showing only refs/dat-export/E/
  U-->>D: pack bytes as chunk messages
  D-->>U: git requests as chunk messages
  G-->>D: fetch done, wants present
  D-->>R: result fetched N
  R->>R: Unexport drops export refs
```

Wants land as `refs/dat-sync/<sha>` in `data/repos/<repo>` bare repo. A `/refs` sync (`branches` set) goes to the repo's refs copy at depth 1 and sets `refs/remotes/origin/*`; `refs_sent` skips unchanged maps. 3 attempts, each a new op and export id. Refs: [remote.rs:1048](../../crates/dat/src/worker/remote.rs#L1048), [daemon.rs:1237](../../crates/dat/src/worker/daemon.rs#L1237), [flow.rs:1477](../../crates/dat/src/flow.rs#L1477), [flow.rs:1504](../../crates/dat/src/flow.rs#L1504).

### Fetch-back of the run branch

```mermaid
sequenceDiagram
  participant F as flow.rs fetch_back
  participant R as RemoteExecutor.fetch_once
  participant G as laptop git fetch
  participant Y as laptop relay
  participant D as daemon upload_pack
  F->>R: FetchSpec repo, key, branch, source
  R->>G: fetch ext::relay +refs/heads/B:refs/dat-incoming/K
  G->>Y: spawn relay to temp socket
  Y->>R: relay header
  R->>D: start upload_pack (tunnel id = op id)
  D-->>R: upload-pack bytes as chunks (only refs/heads/B)
  R-->>D: git requests as chunks
  D-->>R: result
  R->>R: rev-parse, fsck connectivity, update refs/dat/run/K
  R-->>F: sha into ctx.synced_sha, event synced
```

The laptop caps a tunnel at 64 MiB queued and 2 GiB total. `publish` refuses a sha that does not contain `ctx.base_sha`. Refs: [remote.rs:815](../../crates/dat/src/worker/remote.rs#L815), [remote.rs:947](../../crates/dat/src/worker/remote.rs#L947), [daemon.rs:1286](../../crates/dat/src/worker/daemon.rs#L1286), [flow.rs:1536](../../crates/dat/src/flow.rs#L1536).

### File sync: box `files:` to the worker and back into a box

```mermaid
sequenceDiagram
  participant R as RemoteExecutor.gate / agent_job
  participant D as daemon.box_files
  participant S as files.rs
  participant B as stack::ensure on worker
  R->>R: read_for_shipping (manifest, bytes)
  R->>D: start box_files key, manifest (names, sizes, modes)
  D->>D: claim key, files slot (4), tunnel with budget
  D-->>R: event files send
  R->>D: chunks 256 KiB then eof
  D->>D: take key turn, staging lock
  D->>S: stage to data/worker/files/K (via files-incoming)
  D-->>R: result files, bytes
  R->>D: start gate with spec.files = manifest
  B->>S: verify_staged then copy_into data/boxes/K/files
```

Files go only laptop to worker; nothing comes back. Contents never enter op args, events, results or logs. Staged files are dropped on teardown, forget, reap, after 1 h stale without a box, and after 24 h orphaned. Refs: [remote.rs:902](../../crates/dat/src/worker/remote.rs#L902), [daemon.rs:1315](../../crates/dat/src/worker/daemon.rs#L1315), [files.rs:165](../../crates/dat/src/worker/files.rs#L165), stack.rs `mount_files` (see [03-stacks-and-boxes.md](03-stacks-and-boxes.md)).

### Image transfer

Images are never copied between machines. Two paths build them on the worker:

```mermaid
flowchart TD
  subgraph SetupPath["Setup images"]
    A1["laptop context_for: ustar of images/X Dockerfile (+ dat-proxy)"] --> A2["digest FNV"]
    A2 --> A3["ssh owner shell: dat worker setup-image X digest, tar on stdin"]
    A3 --> A4["check size 64 MiB, digest, image lock"]
    A4 --> A5["docker build --builder default, label dat.setup, tag X"]
  end
  subgraph PreloadPath["Preload images with context"]
    B1["gate on worker: resolve_source on_worker"] --> B2["context_tree at base in bare repo"]
    B2 --> B3{"image with dat.context=tree?"}
    B3 -->|yes| B4["use it"]
    B3 -->|no| B5["context_tar: git archive base:context + shipped files"]
    B5 --> B6["docker build, tag image:dat-tree12"]
    B6 --> B7["prune to newest 3 dat- tags"]
  end
```

Plain preload images (no context) must already exist on the worker as `<image>:latest`. A context the branch changed is built in the box instead. Refs: [setup.rs:63](../../crates/dat/src/worker/setup.rs#L63), [images.rs:331](../../crates/dat/src/worker/images.rs#L331), [images.rs:393](../../crates/dat/src/worker/images.rs#L393), [stack.rs:554](../../crates/dat/src/stack.rs#L554).

### Tunnel and port forwarding

There is no TCP port forwarding. The only transport is the ssh child's stdio; tunnels are multiplexed inside the RPC.

```mermaid
flowchart LR
  subgraph LaptopEnd["Laptop"]
    LG["git (fetch-back) or upload-pack (sync)"] <--> LR["Conn.tunnels / Fwd (64 MiB queue cap)"]
  end
  LR <-->|"chunk id seq b64 eof"| WR["Daemon.tunnels (SeqGate, 15 s stall)"]
  subgraph WorkerEnd["Worker"]
    WR <--> WG["relay socket of git fetch, or upload-pack, or box_files buffer"]
  end
```

A tunnel belongs to the session that started its op; chunks from other sessions are ignored. A stalled or bad chunk fails only that tunnel (`tunnel_error` event, laptop sends `cancel`). Ends with the session. Refs: [daemon.rs:1176](../../crates/dat/src/worker/daemon.rs#L1176), [remote.rs:230](../../crates/dat/src/worker/remote.rs#L230), [tunnel.rs:193](../../crates/dat/src/worker/tunnel.rs#L193).

### Status and health check

```mermaid
sequenceDiagram
  participant C as cli / app / doctor
  participant T as ToolConn
  participant D as daemon
  C->>C: laptop_needs (agent images, repos, own verdicts)
  C->>T: connect (deadline 15 s status, 120 s check)
  T->>D: hello, ping
  D-->>T: ok, pong (rtt)
  T->>D: status id=1 StatusArgs
  D->>D: semaphores, check_args, worker_boxes, gather (8 s)
  D-->>T: capacity id=1
  T-->>C: Capacity merged with own verdicts
```

`dat worker status` runs all workers in parallel. Any connect via `dat worker rpc` starts a stopped daemon. `doctor_rows` and `ls_lines` format for `dat doctor` and `dat stack ls`. Refs: [status.rs:547](../../crates/dat/src/worker/status.rs#L547), [daemon.rs:907](../../crates/dat/src/worker/daemon.rs#L907), [cli.rs:118](../../crates/dat/src/worker/cli.rs#L118).

### Drain and remove

Worker config has one state flag, `drain`. There is no persisted worker state machine; reachability is computed per probe.

```mermaid
stateDiagram-v2
  [*] --> Active: dat worker add
  Active --> Draining: dat worker drain
  Draining --> Active: dat worker drain --undo
  Active --> Removed: dat worker rm (no unfinished runs)
  Draining --> Removed: dat worker rm (no unfinished runs)
  Removed --> [*]
```

`check_worker` refuses `dat start --on` for a draining worker. `rm`, or a changed `root`, is refused while any run with `ctx.worker = name` is not `DONE`. `start_on` holds the settings lock so a worker cannot be removed between check and pin. Refs: [cli.rs:83](../../crates/dat/src/worker/cli.rs#L83), [cli.rs:91](../../crates/dat/src/worker/cli.rs#L91), [flow.rs:261](../../crates/dat/src/flow.rs#L261), [settings.rs:305](../../crates/dat/src/settings.rs#L305).

Op states on the daemon:

```mermaid
stateDiagram-v2
  [*] --> running: start (ops.create)
  running --> done: run_op Ok
  running --> failed: run_op Err or panic
  running --> failed: daemon restart (WorkerRestarted)
  running --> cancelled: cancel
  running --> abandoned: no follow 24 h or older than 7 d
  done --> [*]: deleted after 7 d
  failed --> [*]: deleted after 7 d
  cancelled --> [*]: deleted after 7 d
  abandoned --> [*]: deleted after 7 d
```

### Running an agent job remotely end to end

```mermaid
sequenceDiagram
  participant F as flow.rs agent()
  participant R as RemoteExecutor
  participant D as daemon
  participant X as LocalExecutor on worker
  F->>F: executor(ctx) = remote(name), no local --max-jobs permit
  F->>R: sync_refs (if workspace)
  F->>F: save ctx.remote_op (op, job, role, input digest)
  F->>R: agent_job(spec, op)
  R->>R: ship shell files first (if any)
  R->>R: jobs semaphore, open stream.jsonl at offset
  R->>D: start agent_job, follow from OpState.next
  D->>D: proxy_key, checks, turn, claim_job
  D->>X: exec.agent_job
  X-->>D: stream lines (token redacted) as events
  D-->>R: event line / box / refs_missing
  R->>R: append to data/jobs/JOB/stream.jsonl, save seq and offset
  D-->>R: result Outcome
  R->>R: keep result in .seq until ack
  R-->>F: Outcome
  F->>R: ack(op), checkpoint: commit_all + fetch_back
```

Before a job, `start_point` syncs the branch start and base; worktrees are made by `prepare_worktree` with `source = None` on the worker. Roles with MCP are refused. Refs: [flow.rs:507](../../crates/dat/src/flow.rs#L507), [remote.rs:1146](../../crates/dat/src/worker/remote.rs#L1146), [remote.rs:772](../../crates/dat/src/worker/remote.rs#L772), [daemon.rs:1097](../../crates/dat/src/worker/daemon.rs#L1097).

### Failure and reconnect

```mermaid
flowchart TD
  A["Conn dies: EOF, write stall 25 s, silence 25 s, line too long"] --> B["call_on returns None"]
  B --> C["conn.kill, sleep base"]
  C --> D["conn(): reopen with backoff 1 s to 30 s"]
  D -->|ok| E["resend pending cancels, start same id (no-op), follow from OpState.next"]
  D -->|VersionMismatch| V["error, never retried"]
  D -->|unreachable over 15 min| L["WorkerLost: op and seq kept, ctx.remote_op kept"]
  E --> F{"result"}
  F -->|WorkerRestarted| G["flow: sweep box, reset to checkpoint, redo job (up to 3)"]
  F -->|other verdict| H["forget op, normal error handling"]
  F -->|ok| I["Outcome"]
  L --> J["next attempt or serve restart: settle_op follows op again"]
```

`call_once` ops (`sync_code`, `box_files`, `upload_pack`) never resume: a drop is `Transient` and the caller retries with a new op (3 attempts). A dropped caller arms `CancelGuard`, which records a pending cancel. After a `dat serve` restart, `settle_remote` follows an unfinished op via `resume_job` (args `null`, no token), or discards uncommitted work. Daemon restart fails running ops, removes this root's stale containers and allowlists, thaws frozen boxes and stops leftover gates. Refs: [remote.rs:511](../../crates/dat/src/worker/remote.rs#L511), [remote.rs:694](../../crates/dat/src/worker/remote.rs#L694), [flow.rs:1381](../../crates/dat/src/flow.rs#L1381), [flow.rs:1414](../../crates/dat/src/flow.rs#L1414), [daemon.rs:203](../../crates/dat/src/worker/daemon.rs#L203).

### Reaping boxes on workers

`box_keep` groups runs by worker; for each worker with a run not `DONE` or finished within 24 h, the laptop reaper calls `reap(keep)` (60 s timeout). The daemon adds every other laptop's owned keys to `keep`, so a laptop reaps only its own boxes, then drops their staged files and releases ownership. Refs: [flow.rs:316](../../crates/dat/src/flow.rs#L316), [flow.rs:2042](../../crates/dat/src/flow.rs#L2042), [daemon.rs:1018](../../crates/dat/src/worker/daemon.rs#L1018).

## Protocol

All variants of `proto::Msg` ([proto.rs:20](../../crates/dat/src/worker/proto.rs#L20)). Direction: L = laptop, W = worker daemon.

| Message | Dir | Wire shape | Notes |
|---|---|---|---|
| `Hello` | L→W | `{"op":"hello","version":1,"client":"<id>"}` | First line; encoded by hand. |
| `Ok` | W→L | `{"ok":{"version":N,"worker":"<name>"}}` | Handshake reply; mismatch closes after it. |
| `Error` | both | `{"error":"…"}` | Undecodable or unexpected message, failed cancel, line too long. |
| `Start` | L→W | `{"start":{"id","op","args"}}` | Known id is not started twice. |
| `Started` | W→L | `{"started":{"id","status","seq"}}` | `running`/`done`/`failed`/`cancelled`/`abandoned` or `error: …`. |
| `Follow` | L→W | `{"follow":{"id","from_seq"}}` | Max 64 per connection; refusal comes as `result` with `err: "follow refused…"`. |
| `Event` | W→L | `{"event":{"id","seq","data"}}` | `data` kinds: `line`, `box`, `refs_missing`, `tunnel`, `tunnel_error`, `files:"send"`. |
| `Result` | W→L | `{"result":{"id","ok"}}` or `{"result":{"id","err"}}` | Terminal. |
| `Cancel` | L→W | `{"cancel":{"id"}}` | Idempotent. |
| `Ping` / `Pong` | L→W / W→L | `{"ping":n}` / `{"pong":n}` | Laptop pings every 10 s. |
| `Chunk` | both | `{"chunk":{"id","seq","b64","eof"}}` | ≤ 1 MiB decoded; `eof` closes the receiver's input. |
| `Relay` | relay→W, relay→L | `{"relay":{"id","git_protocol"}}` | First line of a relay socket connection. |
| `Status` | L→W | `{"status":{"id",…StatusArgs}}` | Not an op; nothing stored. |
| `Capacity` | W→L | `{"capacity":{…Capacity}}` | Echoes `id`; `error` set when refused. |

Ops accepted by `run_op` ([daemon.rs:945](../../crates/dat/src/worker/daemon.rs#L945)): `agent_job`, `gate`, `git`, `prepare_worktree`, `restart`, `forget`, `sweep`, `teardown`, `reap`, `sync_code`, `upload_pack`, `box_files`.

## Data

Laptop (dat root):

| Path / entry | Written by | Content |
|---|---|---|
| `config/local/<profile>/profile.yaml` `workers:` | `settings::workers_save` | Worker entries. Never in team profiles. |
| `data/workers/<name>/rpc.pid` | `RemoteExecutor::open` | Transport pid. |
| `data/workers/<name>/pending-cancels/<op>` | `cancel_or_defer` | Empty marker until the worker reports the op ended. |
| `data/workers/ops/<op>.seq` | `save_state` | `OpState` JSON: next seq, transcript offset, kept result. |
| `data/jobs/<job>/stream.jsonl` | `follow_job` | Worker agent lines, as for local jobs. |
| source repo `refs/dat-export/<id>/<sha>` | `tunnel::export` | Temporary, per sync attempt. |
| source repo `refs/dat-incoming/<key>`, `refs/dat/run/<key>` | `fetch_once` | Fetched run branch. |
| DB `issues.ctx` `worker`, `remote_op`, `synced_sha` | `pin_worker`, flow | Pinning and resume state. |
| DB events `placed`, `synced`, `refs_skipped`, `job_lost`, `box_down` (with `worker`) | flow | |

Worker (worker root):

| Path | Content |
|---|---|
| `data/worker/` (0700) | daemon dir. |
| `data/worker/daemon.sock` (0600), `daemon.lock`, `daemon.pid`, `daemon.log` | daemon process. |
| `data/worker/ops/<id>/{meta.json,status,events.jsonl,result,followed}` | op store. |
| `data/worker/owners/<key>` | owning `client_id` of a box key. |
| `data/worker/files/<key>/{0..n,manifest.json}` | staged `files:`. |
| `data/worker/files-incoming/ship-*` | in-flight staging, swept at start. |
| `data/worker/build/<image>.lock`, `ctx-*` | build locks and temp contexts. |
| `data/jobs/<job>/.owner` | owning laptop of a job id. |
| `data/worktrees/<key>` | run worktrees (must be on nosuid,nodev). |
| `data/repos/…` bare repos, refs copies | `LocalExecutor::bare_repo`, `refs_repo`. |
| `data/boxes/<key>/files` | box copies of staged files. |
| `data/proxy/allow/<proxy_key>` | per-job allowlist (removed after a crash). |
| `config/local/worker/profile.yaml` | owner's `boxes:` and `jobs_max`. |
| `~/.config/systemd/user/dat-worker.service` | optional, `setup --systemd`. |
| Docker labels `dat.setup=<digest>`, `dat.context=<tree>`, tags `<image>:dat-<tree12>` | images. |

## Limits and failure modes

- Protocol version must match exactly (`VERSION = 1`); a mismatch is reported as "update dat on <worker>" and never retried.
- `dat` is copied only for the same arch and only to `~/.local/bin/dat` or under the worker root. Worker must be Linux.
- A worker unreachable for 15 min yields `WorkerLost`; the op stays and is followed on the next attempt. There is no waiting state for it.
- Daemon restart fails every running op (`WorkerRestarted`); flow redoes the job from the checkpoint up to its transient budget (3).
- Ops unfollowed for 24 h are abandoned; finished ops deleted after 7 days.
- Run keys on workers: ≤ 64 chars, `[A-Za-z0-9_-]` (no dots).
- Repos with `setup_host` and roles using MCP cannot run on a worker.
- `files:` caps: 1 MiB/file, 200 files, 8 MiB total, 4 shipments at once worker-wide, 60 s per chunk, 120 s per shipment.
- Tunnels: 15 s stall on the worker side, 64 MiB queued / 2 GiB total on the laptop side; fetch timeout 30 min; protocol v0 only.
- Status: 2 answers worker-wide, 1 per connection, 8 s gather; laptop waits 15 s (check 120 s). A new daemon may need up to 90 s to listen.
- `jobs_max` on the worker is reported, not enforced; the laptop's `jobs:` semaphore is the only cap applied.
- Under logind `KillUserProcesses=yes` the daemon dies with the ssh session unless linger is enabled.
- Setup never runs `sudo`; Docker group, Sysbox and the nosuid,nodev mount must be fixed by hand.
- A `command:` transport must not prompt; it runs in its own process group and is killed on timeout.

## Tests

- Unit tests per module (`#[cfg(test)]`): protocol wire format and caps ([proto.rs:207](../../crates/dat/src/worker/proto.rs#L207)); op store durability ([ops.rs:338](../../crates/dat/src/worker/ops.rs#L338)); daemon trust boundary, ownership, tunnels, files, status ([daemon.rs:1471](../../crates/dat/src/worker/daemon.rs#L1471)–[daemon.rs:2768](../../crates/dat/src/worker/daemon.rs#L2768)); reconnect, cancel, resume, code sync, fetch-back, files ([remote.rs:1271](../../crates/dat/src/worker/remote.rs#L1271)–[remote.rs:2239](../../crates/dat/src/worker/remote.rs#L2239)); ToolConn ([client.rs:342](../../crates/dat/src/worker/client.rs#L342)); setup planning and scripts ([setup.rs:634](../../crates/dat/src/worker/setup.rs#L634)); status and doctor ([status.rs:676](../../crates/dat/src/worker/status.rs#L676)); files ([files.rs:259](../../crates/dat/src/worker/files.rs#L259)); images ([images.rs:455](../../crates/dat/src/worker/images.rs#L455)); tunnel ([tunnel.rs:240](../../crates/dat/src/worker/tunnel.rs#L240)). Most use an in-process daemon (`daemon::spawn`) with `FakeExecutor`.
- Flow-level worker tests in `flow.rs` (`WorkerRun`, e.g. `a_lost_worker_keeps_the_op_and_the_retry_follows_it`, [flow.rs:3001](../../crates/dat/src/flow.rs#L3001)).
- Process tests: [crates/dat/tests/worker_cli.rs](../../crates/dat/tests/worker_cli.rs) runs the real binary with a fake `docker` on PATH: rpc starts and reuses the daemon, second daemon exits, status/check/setup against a loopback worker, add/drain/rm, `setup-image` from stdin.
- Scripts (opt-in, cost agent jobs or real hosts): [scripts/worker-loopback-e2e.sh](../../scripts/worker-loopback-e2e.sh) (loopback run, pipe and daemon kills), [scripts/worker-setup-acceptance.sh](../../scripts/worker-setup-acceptance.sh) (`DAT_WORKER_SETUP=1`), [scripts/worker-aym-acceptance.sh](../../scripts/worker-aym-acceptance.sh) (`DAT_WORKER_AYM=1`), [scripts/worker-aym-shell-acceptance.sh](../../scripts/worker-aym-shell-acceptance.sh) (`DAT_WORKER_AYM_SHELL=1`).
- App validation parity: `crates/dat/tests/fixtures/workers/cases.json`, run by `app/scripts/workers-check.mjs` and a Rust test.

## Doc drift

- `docs/features/workers.md` flowchart says "start run with --worker or ctx.worker"; the CLI flag is `dat start <KEY> --on <worker>` ([main.rs:131](../../crates/dat/src/main.rs#L131), [flow.rs:261](../../crates/dat/src/flow.rs#L261)).
- `docs/MANUAL.md` §8 says `rm` is refused while unfinished runs use the worker; `workers_save` also refuses changing a worker's `root` in that case ([settings.rs:300](../../crates/dat/src/settings.rs#L300)).
- `worker/mod.rs` doc on `WorkerLost` says Plan 3 turns it into `WAITING_WORKER`; no such state exists in code. The error propagates and the op is kept for the next attempt.
- `profile::Worker::drain` doc says placement honours it in Plan 3; today `check_worker` already refuses `dat start --on` to a draining worker.
