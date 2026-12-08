# LAN workers

How a run pinned to another Linux PC runs its agent jobs, gates and box there, over one JSON-lines RPC carried by ssh.

## High level

A LAN worker is a second Linux machine that runs a run's heavy work: agent containers, gates and the
compose box. The laptop keeps everything else: the tracker, `data/state.db`, git credentials, the push
and the PR. The worker gets no clone and no credentials. Code reaches it as git objects through a
tunnel inside the RPC, and the run's commits come back the same way.

The laptop side is `RemoteExecutor`, an implementation of the same `Executor` trait the local
`LocalExecutor` implements (see [01-orchestrator.md](01-orchestrator.md), [02-agent-runtime.md](02-agent-runtime.md)).
`flow/` picks it when the run's host is a worker (`ctx.host`, mirrored into `ctx.worker` by
`host::set_host`). The host comes from `--on <worker|local>` on `dat start`, `dat start-chat` and
`dat review`, else from the repo's or profile's `run_on` once the repo is known; any Flow run can go to a
worker, PR reviews included (host choice in depth: [01-orchestrator.md](01-orchestrator.md)). Each
`Executor` call becomes a durable *op* on the worker's `dat worker daemon`, which runs it with its own
`LocalExecutor` after checking every argument. Ops survive a dropped ssh link: the laptop reconnects and
follows the op from the last event it applied. Payloads over 1 MiB (big job inputs, big git results)
travel as *blobs* through the same chunk tunnels.

Before a step that needs the worker, the laptop probes it (one handshake) and judges its images
against this laptop's setup contexts (`worker::stale`). A worker that does not answer, drains, or has
stale images makes the run wait in `WAITING_HOST` instead of failing.

Roles with MCP run on workers too, but the gateway, its grants and the upstream credentials
stay on the laptop. Prefetch runs on the laptop and travels in the job input. For live calls the
agent calls a forwarder container on the worker (`dat-mcp forward`), which hands each request to
the daemon over a unix socket; the daemon sends it as an `mcp_call` message on the job's laptop
connection, and the laptop's relay checks it against the op's grant and posts it to the gateway on
`127.0.0.1:8782`. No port is opened on either machine's network.

Short-lived tool connections (`ToolConn`) serve `dat worker status | check | setup`, `dat doctor`,
`dat stack ls` and the app's Settings → Workers tab. Setup itself also runs plain shell commands over
the owner's ssh login (`setup-labels`, `setup-image`), never over the RPC.

```mermaid
flowchart LR
  subgraph Laptop["Laptop (dat serve / dat CLI)"]
    FL["flow/ run (host = worker)"] --> RE["RemoteExecutor"]
    FL --> ST["stale.rs image verdict"]
    RE --> ST
    CLI["dat worker status/check/setup"] --> TC["ToolConn"]
    SRC["source checkout"]
    DL["Docker (local runs)"]
    RLY["mcp_relay (grant check)"]
    GW["dat-mcp gateway 127.0.0.1:8782"]
    RE --> RLY
    RLY --> GW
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
    D --> BL["blobs data/worker/blobs"]
    FW["forwarder dat-mcp-fwd-ROOT"] -->|"data/worker/mcp/fwd.sock"| D
    DW -->|"agent MCP calls"| FW
  end
  RE --> SSH
  TC --> SSH
  SSH --> RPC
  SRC <-->|"git tunnel in RPC chunks"| BARE
```

## Concepts

| Term | Meaning in code |
|---|---|
| Laptop | The machine running `dat serve`; owns the DB and the run. `client_id` = `<hostname>:<root>` ([mod.rs:133](../../crates/dat/src/worker/mod.rs#L133)). |
| Worker | Entry in `workers:` of `config/local/<profile>/profile.yaml`, type `profile::Worker` ([profile/worker.rs:6](../../crates/dat/src/profile/worker.rs#L6)): `ssh`, `root`, `jobs` (default 3), `drain`, `command`. |
| Worker root | dat root on the worker (`--root`). Holds `data/worker/`, `data/worktrees/`, `data/repos/`, `data/jobs/`, `data/boxes/`. No bundle, no profile, no DB. |
| Transport | Process that speaks the RPC on stdio: `ssh … dat worker rpc --root <root>` or a `command:` argv ([profile/worker.rs:187](../../crates/dat/src/profile/worker.rs#L187)). |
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
| Setup images | `dat/box`, `dat/egress`, `dat/proxy`, `dat/mcp`, `dat/agent-base`, `dat/agent-playwright` ([status/mod.rs:30](../../crates/dat/src/worker/status/mod.rs#L30)); built only by `dat worker setup`. |
| Drain | `drain: true`: the worker takes no new runs (`check_worker` returns `HostUnavailable`, so an explicit `--on` fails and a default placement waits); runs already there continue. |
| Host | `host::Host` (`Local` or `Worker(name)`) in `ctx.host`; `local` is reserved and no worker may take it ([host.rs:11](../../crates/dat/src/host.rs#L11)). `set_host` is the only writer of `ctx.worker` ([host.rs:58](../../crates/dat/src/host.rs#L58)). |
| `run_on` | Default host in the local profile or local repos layer; a `Default` run is placed when its repo is known. See [01-orchestrator.md](01-orchestrator.md). |
| `WAITING_HOST` | A run whose worker is unreachable, draining or has stale images; probed once a minute, Inbox after `host_wait`. |
| Blob | Payload over `BLOB_INLINE_MAX` (1 MiB): an upload in `data/worker/blobs/<id>` or a spilled result in `ops/<id>/result.blob`, named by `BlobRef { id, size, sha256 }`. |
| Stale image | A setup image whose `dat.setup` label is not this laptop's context digest (`worker::stale`). |
| Cleanup | A row in the laptop's `cleanup` table: a finished PR review's checkout and refs still to remove on its host. |
| Forwarder | Container `dat-mcp-fwd-<root id>` (image `dat/mcp`, `dat-mcp forward`) on `dat-agents`: the MCP endpoint of the worker's agents. No port published, no policy. |
| Route | Worker daemon entry `bearer key → (op, laptop, servers, session)` for one MCP job (`mcp_fwd::Routes`), added at the job's start, removed at its end. |
| MCP relay | Laptop side (`mcp_relay::Relay`): per op, the grant a worker's `McpCall` must match before it goes to the gateway. Not the `dat worker relay` of git tunnels. |
| Worker grant | Laptop record `data/mcp/worker/<id>.json` of a worker job's MCP key and tools; its grant file is live from the job's start until revoke (see [07-config-chat-mcp.md](07-config-chat-mcp.md)). `RemoteOp.mcp_grant` holds the id. |
| Loopback worker | A worker root on the same machine, reached by `command: [dat, worker, rpc, --root, /tmp/w]`; shares Docker with the laptop. |

## Components

```mermaid
flowchart TB
  subgraph Host["Laptop side"]
    flow["flow/ (host_ready, settle_op, fetch_back, publish, cleanups)"]
    hostrs["host.rs Host, HostChoice, set_host"]
    review["review/ review_context, self_review"]
    remote["remote/ RemoteExecutor + Conn (probe, images_ready, blobs)"]
    relayM["mcp_relay.rs Relay (op grants, gateway POST)"]
    gwL["dat-mcp gateway (07)"]
    staleL["stale.rs verdict, needed, images.json"]
    client["client.rs ToolConn"]
    cli["cli/ list/add/rm/drain/check/status"]
    setup["setup/ dat worker setup"]
    statusL["status/ laptop_needs, probe, status_all"]
    filesL["files.rs read_for_shipping"]
    tunnelL["tunnel.rs export, upload_pack_cmd, fetch"]
    settings["settings/ workers_read / workers_save"]
    app["app Workers.tsx + crates/api"]
  end
  subgraph Wire["Shared"]
    proto["proto.rs Msg, framing, SeqGate"]
    modrs["mod.rs errors, version, digest"]
  end
  subgraph WorkerSide["Worker side"]
    pipe["pipe.rs rpc / relay"]
    daemon["daemon/ Daemon"]
    ops["ops.rs OpStore (+ result.blob)"]
    blobsW["blobs.rs Incoming, take, sweep"]
    filesW["files.rs stage, verify_staged, copy_into"]
    imagesW["images.rs build, setup_image"]
    statusW["status/ gather, capacity, checks"]
    tunnelW["tunnel.rs init_bare, fetch, upload_pack"]
    local["executor LocalExecutor + stack/"]
    fwd["mcp_fwd.rs Routes, fwd.sock, forwarder container"]
    fwdC["dat-mcp forward container"]
  end
  flow --> remote
  flow --> hostrs
  review --> remote
  flow --> staleL
  remote --> staleL
  cli --> staleL
  setup --> staleL
  statusL --> staleL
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
  setup -->|"owner shell: setup-labels, setup-image"| imagesW
  pipe --> daemon
  daemon --> proto
  daemon --> ops
  daemon --> blobsW
  daemon --> filesW
  daemon --> statusW
  daemon --> tunnelW
  daemon --> local
  local --> filesW
  local --> imagesW
  remote --> relayM
  relayM --> gwL
  relayM -->|"blob_get, blob_put"| remote
  daemon --> fwd
  fwd --> blobsW
  fwdC -->|"FwdRequest line"| fwd
  local -->|"agent calls http://dat-mcp-fwd-ROOT:8080"| fwdC
```

## Module reference

### mod.rs

Shared error types and identity helpers.

- `RESTARTED` text and `WorkerRestarted` error: an op the daemon failed at startup ([mod.rs:59](../../crates/dat/src/worker/mod.rs#L59), [mod.rs:63](../../crates/dat/src/worker/mod.rs#L63)).
- `VersionMismatch { worker, theirs }`: never retried ([mod.rs:74](../../crates/dat/src/worker/mod.rs#L74)).
- `WorkerLost { worker, secs, last }`: no connection for longer than `Timing::give_up` ([mod.rs:89](../../crates/dat/src/worker/mod.rs#L89)).
- `hostname()` reads `/proc/sys/kernel/hostname` ([mod.rs:103](../../crates/dat/src/worker/mod.rs#L103)).
- `digest()`: FNV-1a 64 as 16 hex digits; used for setup context labels and the workers-file revision ([mod.rs:113](../../crates/dat/src/worker/mod.rs#L113)).
- `version()`: `CARGO_PKG_VERSION+<digest of the binary>`, so a rebuild with the same crate version still counts as different ([mod.rs:124](../../crates/dat/src/worker/mod.rs#L124)).
- `client_id(root)` = `hostname:root` ([mod.rs:133](../../crates/dat/src/worker/mod.rs#L133)).
- `settled_err(e)`: true unless `WorkerLost` or `VersionMismatch`; only then may the laptop forget the op ([mod.rs:271](../../crates/dat/src/worker/mod.rs#L271)).

### proto.rs

Wire format: one JSON object per line, `{"<kind>": …}`; the handshake is `{"op":"hello",…}`.

- `VERSION = 6` (6 added peer worktrees on a worker, `refresh_peer`, peer files, `dat-box` cwd, `JobSpec.peers` (the runner mounts only those peers' checkouts); workers on 4 show as incompatible until updated; 5 is reserved; 4 added the connector's `via` principal, op owners, `forbidden:`, `updating:` and `admin`; 2 added blobs, `GitOp::ChangedFiles`, detached `prepare_worktree`; 3 added `mcp_call`, `mcp_reply`, `blob_get` of a stored blob, `mcp_probe`) ([proto.rs:17](../../crates/dat/src/worker/proto.rs#L17)); `BLOB_INLINE_MAX = 1 MiB`, `BLOB_MAX = 256 MiB` ([proto.rs:26](../../crates/dat/src/worker/proto.rs#L26), [proto.rs:28](../../crates/dat/src/worker/proto.rs#L28)); `CHUNK_MAX = 1 MiB`, `LINE_MAX = 4 MiB` ([proto.rs:30](../../crates/dat/src/worker/proto.rs#L30), [proto.rs:32](../../crates/dat/src/worker/proto.rs#L32)).
- `BlobRef { id, size, sha256 }`; `check` wants a `valid_id`, at most 256 MiB, 64 lowercase hex ([proto.rs:36](../../crates/dat/src/worker/proto.rs#L36)). `sha256_hex` ([proto.rs:58](../../crates/dat/src/worker/proto.rs#L58)); `blob_result` wraps as `{"$blob": ref}`, `as_blob_result` reads back only that exact one-key wrapper ([proto.rs:63](../../crates/dat/src/worker/proto.rs#L63), [proto.rs:116](../../crates/dat/src/worker/proto.rs#L116)).
- `McpCall { req, op, server, headers, body | blob }` (worker → laptop) and `McpReply { req, status, headers, body | blob }` ([proto.rs:71](../../crates/dat/src/worker/proto.rs#L71), [proto.rs:85](../../crates/dat/src/worker/proto.rs#L85)): messages, never op events, so nothing stores them; bodies base64, over `BLOB_INLINE_MAX` a blob. `McpReply::rpc` builds a JSON-RPC error over HTTP 200 ([proto.rs:97](../../crates/dat/src/worker/proto.rs#L97)). `Debug` of both leaves out headers and body.
- `enum Msg` ([proto.rs:123](../../crates/dat/src/worker/proto.rs#L123)); see [Protocol](#protocol).
- `Msg::chunk` asserts `len <= CHUNK_MAX`; `chunk_eof` ([proto.rs:213](../../crates/dat/src/worker/proto.rs#L213)).
- `encode` / `decode` ([proto.rs:224](../../crates/dat/src/worker/proto.rs#L224), [proto.rs:231](../../crates/dat/src/worker/proto.rs#L231)); `decode` refuses a hello without a u32 version.
- `unb64` checks the base64 length before decoding ([proto.rs:241](../../crates/dat/src/worker/proto.rs#L241)).
- `read_line_capped` returns `Text`, `TooLong` or `Eof` without buffering past `max` ([proto.rs:268](../../crates/dat/src/worker/proto.rs#L268)). A `TooLong` ends the session/connection.
- `SeqGate::accept`: duplicate seq → `false`, gap → error ([proto.rs:302](../../crates/dat/src/worker/proto.rs#L302)).
- `check_hello_reply`: version mismatch → `VersionMismatch`, returns the worker's own name ([proto.rs:313](../../crates/dat/src/worker/proto.rs#L313)).

### pipe.rs

Thread-based byte pipes; nothing parsed.

- `rpc(root)`: connect to `daemon.sock`, else `start_daemon` and poll up to `DAEMON_START` = 90 s ([pipe.rs:16](../../crates/dat/src/worker/pipe.rs#L16), [pipe.rs:54](../../crates/dat/src/worker/pipe.rs#L54)).
- `git_pipe(socket, id)`: writes a `relay` header line (forwards `GIT_PROTOCOL` if set), then pipes ([pipe.rs:30](../../crates/dat/src/worker/pipe.rs#L30)).
- `start_daemon`: `setsid <exe> --root R worker daemon`, output appended to `data/worker/daemon.log` ([pipe.rs:41](../../crates/dat/src/worker/pipe.rs#L41)). Two pipes may race; the second daemon finds the lock taken and exits. Under logind `KillUserProcesses=yes` the daemon needs `loginctl enable-linger`.
- `pipe_stdio`: stdin→socket on a thread, socket→stdout flushed per read ([pipe.rs:71](../../crates/dat/src/worker/pipe.rs#L71)).

### daemon/

Owns all work on a worker. Every value from a laptop is checked here before the executor sees it.

- Constants ([daemon/mod.rs:48](../../crates/dat/src/worker/daemon/mod.rs#L48)–[daemon/worktrees.rs:8](../../crates/dat/src/worker/daemon/worktrees.rs#L8)): `OUT_CAP` 256, `HELLO_TIMEOUT` 30 s, `MAX_FOLLOWS` 64 per connection, `TUNNEL_STALL` 15 s, `FILES_WAIT` 60 s, `FILES_DEADLINE` 120 s, `FILES_AT_ONCE` 4, `STATUS_AT_ONCE` 2, `STAGED_STALE` 1 h, `FILES_ORPHANED` 24 h, `BLOB_DEADLINE` 600 s per upload, `BLOBS_AT_ONCE` 4 worker-wide ([daemon/transfer.rs:19](../../crates/dat/src/worker/daemon/transfer.rs#L19), [daemon/transfer.rs:21](../../crates/dat/src/worker/daemon/transfer.rs#L21)); `LEFTOVER_GATES_LIMIT` 60 s ([daemon/startup.rs:309](../../crates/dat/src/worker/daemon/startup.rs#L309)).
- `socket_path` = `data/worker/daemon.sock` ([daemon/mod.rs:56](../../crates/dat/src/worker/daemon/mod.rs#L56)).
- `Session` (id, client, outgoing queue, follow and status semaphores) ([daemon/mod.rs:83](../../crates/dat/src/worker/daemon/mod.rs#L83)); `Live` (watch of next seq, task handle) ([daemon/mod.rs:117](../../crates/dat/src/worker/daemon/mod.rs#L117)); `Tunnel` ([daemon/mod.rs:124](../../crates/dat/src/worker/daemon/mod.rs#L124)); `Daemon` ([daemon/mod.rs:165](../../crates/dat/src/worker/daemon/mod.rs#L165)).
- `run(root)`: takes `daemon.lock`, builds `LocalExecutor { boxes: worker_boxes(root), owned_only: true }`, writes `daemon.pid`, `serve`, then an hourly loop: thaw, `ops.cleanup` + `abandon`, `drop_orphaned_files`, `blobs::sweep` ([daemon/startup.rs:167](../../crates/dat/src/worker/daemon/startup.rs#L167), [daemon/startup.rs:157](../../crates/dat/src/worker/daemon/startup.rs#L157)).
- `serve`: dir 0700, `OpStore`, `fail_running`, with host docker: `thaw`, `remove_stale_with`, `stop_crashed_shells`; then `boxshell::reap_leftovers`, `files::sweep_incoming`, `blobs::drop_parts`, `images::sweep_contexts`; bind socket 0600; accept loop ([daemon/startup.rs:6](../../crates/dat/src/worker/daemon/startup.rs#L6), [worker/daemon/startup.rs:47](../../crates/dat/src/worker/daemon/startup.rs#L47)).
- `lock_root` ([daemon/startup.rs:154](../../crates/dat/src/worker/daemon/startup.rs#L154)); `remove_stale_with` removes this root's `dat.job` containers, lost jobs' proxy allowlists, leftover gates ([daemon/startup.rs:246](../../crates/dat/src/worker/daemon/startup.rs#L246)).
- `worker_boxes` / `worker_jobs_max`: the owner's `boxes:` and `jobs_max` in `<root>/config/local/worker/profile.yaml` ([daemon/startup.rs:313](../../crates/dat/src/worker/daemon/startup.rs#L313), [daemon/startup.rs:329](../../crates/dat/src/worker/daemon/startup.rs#L329)). `jobs_max` is only reported.
- `session`: first line must be `hello` (or `relay`) within `HELLO_TIMEOUT`; replies `ok` with its version even on mismatch, then closes ([daemon/session.rs:153](../../crates/dat/src/worker/daemon/session.rs#L153)).
- `rpc_loop`: reader dispatches, separate writer drains the queue ([daemon/session.rs:226](../../crates/dat/src/worker/daemon/session.rs#L226)); `handle` ([daemon/dispatch.rs:20](../../crates/dat/src/worker/daemon/dispatch.rs#L20)).
- `start`: creates the op unless the id exists (idempotent); for `agent_job` the daemon picks the `proxy_key` and claims the job id ([daemon/dispatch.rs:73](../../crates/dat/src/worker/daemon/dispatch.rs#L73)). Ops run in `CatchPanic` so a panic becomes a failed op without the payload ([daemon/dispatch.rs:5](../../crates/dat/src/worker/daemon/dispatch.rs#L5)). An `Ok` result goes through `spill` first ([daemon/dispatch.rs:190](../../crates/dat/src/worker/daemon/dispatch.rs#L190)).
- `spill`: a result over `BLOB_INLINE_MAX` of JSON is written to the op's `result.blob` (refused over 256 MiB) and the op's result becomes `{"$blob": …}` ([daemon/dispatch.rs:190](../../crates/dat/src/worker/daemon/dispatch.rs#L190)).
- `emit` appends an event and wakes followers ([daemon/dispatch.rs:235](../../crates/dat/src/worker/daemon/dispatch.rs#L235)); `box_sink` wraps stack events as `{"box": kind, "data": …}` ([daemon/dispatch.rs:252](../../crates/dat/src/worker/daemon/dispatch.rs#L252)).
- `own_worktree`: path must be a real dir directly in `data/worktrees`, or a peer's `data/worktrees/peers/<repo>/<key>` (a valid peer name, real dirs at every level), named by a valid key, not `chat`, and claimable by this client ([daemon/worktrees.rs:14](../../crates/dat/src/worker/daemon/worktrees.rs#L14)). `turn(key)` ([daemon/worktrees.rs:35](../../crates/dat/src/worker/daemon/worktrees.rs#L35)).
- Ownership: `claim` ([daemon/worktrees.rs:125](../../crates/dat/src/worker/daemon/worktrees.rs#L125)), `release` ([daemon/worktrees.rs:140](../../crates/dat/src/worker/daemon/worktrees.rs#L140)), `claim_job` ([daemon/worktrees.rs:152](../../crates/dat/src/worker/daemon/worktrees.rs#L152)), `owners` ([daemon/worktrees.rs:165](../../crates/dat/src/worker/daemon/worktrees.rs#L165)).
- `status` (refuse if one in flight on this connection or 2 worker-wide) / `answer_status` ([daemon/run_op.rs:98](../../crates/dat/src/worker/daemon/run_op.rs#L98), [daemon/run_op.rs:122](../../crates/dat/src/worker/daemon/run_op.rs#L122)).
- MCP: `Daemon.mcp` holds the `mcp_fwd::Routes` ([daemon/mod.rs:230](../../crates/dat/src/worker/daemon/mod.rs#L230)); `serve` starts the forwarder socket listener ([daemon/startup.rs:6](../../crates/dat/src/worker/daemon/startup.rs#L6)). A session's end calls `session_ended` ([daemon/session.rs:150](../../crates/dat/src/worker/daemon/session.rs#L150)); a `Follow` rebinds the op's routes to this session ([daemon/dispatch.rs:27](../../crates/dat/src/worker/daemon/dispatch.rs#L27)); an `McpReply` goes to `Routes::reply`, and an unmatched reply's blob is deleted at once ([daemon/dispatch.rs:48](../../crates/dat/src/worker/daemon/dispatch.rs#L48)). `start` of an `agent_job` with `worker_mcp` registers its laptop connection with `Routes::follow` before anything awaits ([daemon/dispatch.rs:128](../../crates/dat/src/worker/daemon/dispatch.rs#L128)).
- `run_op`: op name dispatch ([daemon/run_op.rs:136](../../crates/dat/src/worker/daemon/run_op.rs#L136)); see [Daemon request dispatch](#daemon-request-dispatch). `agent_job` with `input_blob` takes the blob (owner and digest checked, then deleted) into `input`; both set is refused ([daemon/run_op.rs:142](../../crates/dat/src/worker/daemon/run_op.rs#L142)). `git` checks `ChangedFiles { base }` as a commit id ([daemon/run_op.rs:183](../../crates/dat/src/worker/daemon/run_op.rs#L183)). `prepare_worktree` with `detached` wants an empty branch and a commit id ([daemon/run_op.rs:224](../../crates/dat/src/worker/daemon/run_op.rs#L224)).
- `blob_put`: `BlobRef::check`, a `BLOBS_AT_ONCE` slot (60 s wait), `blobs::Incoming`, chunks streamed to disk via `receive_chunks`, `finish` off the runtime; result `{"blob": id}` ([daemon/run_op.rs:292](../../crates/dat/src/worker/daemon/run_op.rs#L292)). `blob_get`: with `{"op"}` streams that op's `result.blob` back with `tunnel::pump_out` on this op's tunnel id, any session may read it by the random op id; with `{"blob"}` takes a blob this worker stored for this laptop (an MCP request body), owner checked, read once ([daemon/run_op.rs:305](../../crates/dat/src/worker/daemon/run_op.rs#L305)). `mcp_probe` (`dat worker check`): `check_worker_mcp`, `ensure_forwarder`, a route under the probe key, then `probe_container` (or `probe_in_process` without host docker); errors redacted of the key; result `{"tools": n}` ([daemon/run_op.rs:153](../../crates/dat/src/worker/daemon/run_op.rs#L153)).
- `check_gate`: key, file manifest, own worktree, drops `repo.source`, refuses `setup_host`, checks `stack.files` vs shipped files, preload image entries, repo image, base sha ([daemon/run_op.rs:348](../../crates/dat/src/worker/daemon/run_op.rs#L348)). `check_shell` for a job's box shell ([daemon/run_op.rs:411](../../crates/dat/src/worker/daemon/run_op.rs#L411)).
- `agent_job`: validates ids, token var, image, `worker_mcp` (`check_worker_mcp`); refuses laptop `/refs` paths and mounts its own copies (`ref_mounts`, max 256); emits `refs_missing`. With `worker_mcp` it ignores the laptop's endpoint, runs `ensure_forwarder`, adds the route keyed by the bearer for this op id, sets `spec.mcp.endpoint` to the forwarder and emits `{"mcp": "started"}` ([daemon/run_op.rs:473](../../crates/dat/src/worker/daemon/run_op.rs#L473)). Redacts the token and the MCP key from lines, box events, error and result (`redact_all`, `redact_value`, [daemon/run_op.rs:53](../../crates/dat/src/worker/daemon/run_op.rs#L53)) ([daemon/run_op.rs:427](../../crates/dat/src/worker/daemon/run_op.rs#L427)).
- `ensure_forwarder`: under `Routes.forwarder` (held until the route is added, so a parallel start counts it live), `mcp_fwd::ensure_forwarder` off the runtime; without host docker only the name ([daemon/run_op.rs:491](../../crates/dat/src/worker/daemon/run_op.rs#L491)).
- Tunnels: `pipe_session` ([daemon/transfer.rs:121](../../crates/dat/src/worker/daemon/transfer.rs#L121)), `drop_tunnel` ([daemon/transfer.rs:136](../../crates/dat/src/worker/daemon/transfer.rs#L136)), `chunk_in` ([daemon/transfer.rs:150](../../crates/dat/src/worker/daemon/transfer.rs#L150)).
- Peer repos (run-level view in [08-peer-repos.md](08-peer-repos.md)): `refresh_peer` (peer name, commit id, `check_gate`, the peer must be in the spec, then the run's turn) ([daemon/run_op.rs:194](../../crates/dat/src/worker/daemon/run_op.rs#L194)); `prepare_peer_worktrees` (key, each peer's name, commit id and branch, `keep` names, claim, turn; any other peer worktree of the run is removed, and after a drop-only change the laptop sends it with no peers to prune) ([daemon/run_op.rs:204](../../crates/dat/src/worker/daemon/run_op.rs#L204)); `git` also takes `GitOp::IsClean` ([daemon/run_op.rs:189](../../crates/dat/src/worker/daemon/run_op.rs#L189)); `box_files` with `repo` stages a peer's files (`files::stage_peer`) ([daemon/transfer.rs:293](../../crates/dat/src/worker/daemon/transfer.rs#L293)).
- `sync` (laptop→worker git), `upload_pack` (worker→laptop), `box_files` (takes a `FILES_AT_ONCE` slot, buffers in RAM; `repo` names a peer), `receive_chunks` (shared by `box_files` and `blob_put`: sends the `ask` event, then hands each chunk to a sink; `FILES_WAIT` per chunk, a caller deadline overall, never more than the declared total) ([daemon/transfer.rs:211](../../crates/dat/src/worker/daemon/transfer.rs#L211), [daemon/transfer.rs:261](../../crates/dat/src/worker/daemon/transfer.rs#L261), [daemon/transfer.rs:290](../../crates/dat/src/worker/daemon/transfer.rs#L290), [daemon/transfer.rs:329](../../crates/dat/src/worker/daemon/transfer.rs#L329)).
- `follow` / `follow_inner`: stored events from `from_seq`, then live ones, then the result; touches `followed` ([daemon/dispatch.rs:258](../../crates/dat/src/worker/daemon/dispatch.rs#L258)).
- `cancel`, `abandon`, `stop` ([daemon/dispatch.rs:309](../../crates/dat/src/worker/daemon/dispatch.rs#L309)–[daemon/dispatch.rs:320](../../crates/dat/src/worker/daemon/dispatch.rs#L320)): abort the task (drops the executor future and its containers), write the verdict.

Invariants: op ids and job ids match `[A-Za-z0-9_-]{1,128}`; the daemon never builds images a laptop shipped a Dockerfile for outside `images::build` rules; another laptop's box keys and job ids are refused; tunnels never outlive their session.

### ops.rs

Durable op store `data/worker/ops/<id>/`: `meta.json`, `status`, `events.jsonl`, `result`, `followed`, and `result.blob` for a spilled result (`blob_path`, deleted with the op dir, [ops.rs:134](../../crates/dat/src/worker/ops.rs#L134)). Arguments are never stored.

- `ABANDON_AFTER_SECS` 24 h, `KEEP_SECS` 7 days ([ops.rs:14](../../crates/dat/src/worker/ops.rs#L14)).
- `Status` Running/Done/Failed/Cancelled/Abandoned ([ops.rs:21](../../crates/dat/src/worker/ops.rs#L21)); `Meta { op, created, job, proxy_key }` ([ops.rs:52](../../crates/dat/src/worker/ops.rs#L52)).
- `write_atomic` (tmp + fsync + rename) ([ops.rs:101](../../crates/dat/src/worker/ops.rs#L101)); `valid_id` ([ops.rs:112](../../crates/dat/src/worker/ops.rs#L112)).
- `create` builds `.tmp-<id>` then renames; returns false for a known id ([ops.rs:140](../../crates/dat/src/worker/ops.rs#L140)).
- `recover` cuts a torn last event line ([ops.rs:182](../../crates/dat/src/worker/ops.rs#L182)); `append` refuses after a verdict ([ops.rs:202](../../crates/dat/src/worker/ops.rs#L202)); `EventReader::read_new` waits on a half line ([ops.rs:83](../../crates/dat/src/worker/ops.rs#L83)).
- `finish` writes result then status under one lock; first verdict wins ([ops.rs:224](../../crates/dat/src/worker/ops.rs#L224)).
- `fail_running` at startup → `RESTARTED` ([ops.rs:274](../../crates/dat/src/worker/ops.rs#L274)); `cleanup` deletes old finished ops and their job dirs, returns unfollowed running ops ([ops.rs:290](../../crates/dat/src/worker/ops.rs#L290)).

### blobs.rs

Worker side of blob uploads: `data/worker/blobs/<id>` plus `<id>.meta` (`{owner, size, sha256}`), `<id>.part` while arriving. Spilled results live in the op dir instead (`OpStore::blob_path`).

- `STALE_SECS` 1 h ([blobs.rs:12](../../crates/dat/src/worker/blobs.rs#L12)); `dir` ([blobs.rs:14](../../crates/dat/src/worker/blobs.rs#L14)).
- `Incoming::create`: checks the ref, refuses an id already present, opens `<id>.part` 0600 with `create_new` ([blobs.rs:31](../../crates/dat/src/worker/blobs.rs#L31)); `write` counts and hashes, never past the declared size ([blobs.rs:47](../../crates/dat/src/worker/blobs.rs#L47)); `finish` checks size and digest, fsyncs, renames into place, then writes the meta ([blobs.rs:58](../../crates/dat/src/worker/blobs.rs#L58)). Dropped unfinished, the part is deleted ([blobs.rs:77](../../crates/dat/src/worker/blobs.rs#L77)).
- `store(root, ref, owner, bytes)`: a blob this worker makes for `owner` to fetch with `blob_get {"blob"}` (an MCP request body over 1 MiB) ([blobs.rs:86](../../crates/dat/src/worker/blobs.rs#L86)).
- `take(root, ref, owner)`: meta must exist and name this owner, bytes re-checked, then blob and meta deleted (read once) ([blobs.rs:94](../../crates/dat/src/worker/blobs.rs#L94)).
- `sweep`: hourly, any file older than 1 h ([blobs.rs:113](../../crates/dat/src/worker/blobs.rs#L113)); `drop_parts`: at daemon start, only `.part` files ([blobs.rs:130](../../crates/dat/src/worker/blobs.rs#L130)).

Invariant: a blob is used only complete and digest-checked; ids are random and never carry credentials.

### mcp_fwd.rs

Worker side of live MCP calls. The forwarder container hands each agent request to the daemon as one line on `data/worker/mcp/fwd.sock`; the daemon resolves the bearer key to one route and sends `McpCall` on that route's laptop connection only.

- `IN_FLIGHT` 4 per job, `REPLY_DEADLINE` 95 s (above the laptop's server `timeout_secs` + 30 s; the forwarder waits 100 s), `REQUEST_WAIT` 10 s for the forwarder's line ([mcp_fwd.rs:28](../../crates/dat/src/worker/mcp_fwd.rs#L28)-[mcp_fwd.rs:33](../../crates/dat/src/worker/mcp_fwd.rs#L33)).
- `check_worker_mcp`: a `valid_key` of at least 16 chars, 1 to 32 distinct valid server names ([mcp_fwd.rs:45](../../crates/dat/src/worker/mcp_fwd.rs#L45)).
- `forwarder_name` = `dat-mcp-fwd-<root id>`, never the gateway's `dat-mcp`, since a loopback worker shares the laptop's Docker ([mcp_fwd.rs:57](../../crates/dat/src/worker/mcp_fwd.rs#L57)). `forwarder_args`: read-only, `--cap-drop ALL`, no-new-privileges, 128 MiB, 0.5 CPU, the daemon's uid:gid, network `dat-agents` with its name as alias, no published port, labels `dat.mcp.mode=forward` and `dat.mcp.image=<id>`, `data/worker/mcp` mounted `:ro` ([mcp_fwd.rs:63](../../crates/dat/src/worker/mcp_fwd.rs#L63)).
- `ensure_forwarder`: needs image `dat/mcp`; replaces a forwarder of an older image only while no route is live; starts a stopped one; reconnects it to `dat-agents`; returns `http://<name>:8080` ([mcp_fwd.rs:78](../../crates/dat/src/worker/mcp_fwd.rs#L78)).
- `Routes` ([mcp_fwd.rs:134](../../crates/dat/src/worker/mcp_fwd.rs#L134)): `followers` (op → its laptop connection from Start on), `by_key` (key → `Route { op, client, servers, session, slots }`, [mcp_fwd.rs:111](../../crates/dat/src/worker/mcp_fwd.rs#L111)), `pending` (request id → waiting call), and the `forwarder` lock.
- `follow` at Start returns a `FollowerGuard`; `add` creates the route over the follower's latest session and returns a `RouteGuard` that removes it at the job's end ([mcp_fwd.rs:187](../../crates/dat/src/worker/mcp_fwd.rs#L187), [mcp_fwd.rs:193](../../crates/dat/src/worker/mcp_fwd.rs#L193)). `rebind` moves an op's routes to a new session of the same laptop only ([mcp_fwd.rs:212](../../crates/dat/src/worker/mcp_fwd.rs#L212)). `session_ended` clears routes' sessions and drops that session's pending calls, which then hear `OUTCOME_UNKNOWN` ([mcp_fwd.rs:222](../../crates/dat/src/worker/mcp_fwd.rs#L222)). `reply` accepts an answer only from the session the call went to; an unmatched one hands back its blob ([mcp_fwd.rs:238](../../crates/dat/src/worker/mcp_fwd.rs#L238)).
- `handle` ([mcp_fwd.rs:253](../../crates/dat/src/worker/mcp_fwd.rs#L253)): no bearer, unknown key, other server or a fifth call → `REFUSED`; no session → `NOT_MADE` at once; a body over 1 MiB is `blobs::store`d for the route's laptop; queue send within 5 s else `NOT_MADE` (its blob taken back); no answer by `REPLY_DEADLINE` → `OUTCOME_UNKNOWN`. A reply blob is taken (at most 16 MiB). An id-less error for a blob request gets the request's id (`with_request_id`, [mcp_fwd.rs:174](../../crates/dat/src/worker/mcp_fwd.rs#L174)).
- `listen`: dir 0700, socket 0600, one task per connection ([mcp_fwd.rs:318](../../crates/dat/src/worker/mcp_fwd.rs#L318)); `serve_one` reads one capped line, refuses bad JSON, an invalid server name or over 64 headers ([mcp_fwd.rs:344](../../crates/dat/src/worker/mcp_fwd.rs#L344)).
- Probes for `mcp_probe`: `probe_container` runs `dat/mcp probe` on `dat-agents` with the key in its environment only, 90 s, reads only stdout JSON ([mcp_fwd.rs:392](../../crates/dat/src/worker/mcp_fwd.rs#L392)); `probe_in_process` goes through the socket itself (no host docker) ([mcp_fwd.rs:375](../../crates/dat/src/worker/mcp_fwd.rs#L375)).

Invariant: a call goes only to the laptop whose op owns the key, nothing is resent, and nothing is kept beyond a large body's blob.

### mcp_relay.rs

Laptop side of a worker's live MCP calls: one `Relay` per `RemoteExecutor`, shared by its connections ([mcp_relay.rs:32](../../crates/dat/src/worker/mcp_relay.rs#L32)).

- `new`: a reqwest client with `no_proxy`, so the key goes to 127.0.0.1 only ([mcp_relay.rs:44](../../crates/dat/src/worker/mcp_relay.rs#L44)). `Auth` per op: grant id, key, servers, per-server deadlines, 4 slots, `live`, `expires` ([mcp_relay.rs:20](../../crates/dat/src/worker/mcp_relay.rs#L20)).
- `register(op, grant)`: `bind_worker_grant`, and for a grant already live (a restore) `activate_worker_grant` brings back a missing grant file ([mcp_relay.rs:56](../../crates/dat/src/worker/mcp_relay.rs#L56)). `started(op)` / `activate`: makes the grant live once, under `gate`, unless the op was revoked or re-registered meanwhile ([mcp_relay.rs:71](../../crates/dat/src/worker/mcp_relay.rs#L71), [mcp_relay.rs:79](../../crates/dat/src/worker/mcp_relay.rs#L79)). `revoke(op)`: forgets the op and `revoke_worker_op`, under the same `gate`, so a revoke always wins ([mcp_relay.rs:98](../../crates/dat/src/worker/mcp_relay.rs#L98)).
- `spawn` answers off the connection's reader task and sends one `McpReply` on the same connection ([mcp_relay.rs:107](../../crates/dat/src/worker/mcp_relay.rs#L107)).
- `answer` ([mcp_relay.rs:120](../../crates/dat/src/worker/mcp_relay.rs#L120)): `REFUSED` when the op has no auth, when there is not exactly one Authorization header equal to the grant's key, for a server outside the grant, over 4 in flight, or when the grant expired or was revoked. One deadline for the whole exchange: the server's `timeout_secs` + 30 s (89 s if unknown). A request blob is fetched with `Conn::download_blob` (failure: `NOT_MADE`). The request is rebuilt with only the grant's key and the allowed headers, `Host: 127.0.0.1`, posted to `<endpoint>/<server>`. Connect error → `NOT_MADE`; other send error, a body over 16 MiB (`read_capped`, [mcp_relay.rs:186](../../crates/dat/src/worker/mcp_relay.rs#L186)) or a failed reply upload → `OUTCOME_UNKNOWN`. A reply over 1 MiB goes up with `Conn::upload_blob`.

Invariant: nothing is retried or stored; logs name ids only.

### remote/

Laptop side: `RemoteExecutor` implements `Executor` over one connection per worker.

- Timing constants ([remote/mod.rs:32](../../crates/dat/src/worker/remote/mod.rs#L32)–[remote/mod.rs:67](../../crates/dat/src/worker/remote/mod.rs#L67)): `PING_EVERY` 10 s, `SILENCE_LIMIT` 25 s, `WRITE_STALL` 25 s, `HELLO_TIMEOUT` 30 s, `TUNNEL_CAP` 64 chunks, `TUNNEL_BYTES_MAX` 64 MiB queued, `TUNNEL_TOTAL_MAX` 2 GiB per tunnel, `FOLLOWS` 48, `IMAGES_FRESH` 30 s (a status answer reused for image verdicts), `STATUS_RETRY` 1.5 s ([remote/mod.rs:61](../../crates/dat/src/worker/remote/mod.rs#L61), [remote/mod.rs:63](../../crates/dat/src/worker/remote/mod.rs#L63)), `FILES_CHUNK` 256 KiB (also the blob upload chunk).
- `Transport::Command(argv)` ([remote/mod.rs:73](../../crates/dat/src/worker/remote/mod.rs#L73)); `Timing` default 1 s doubling to 30 s, give up after 15 min ([remote/mod.rs:102](../../crates/dat/src/worker/remote/mod.rs#L102)).
- `Conn`: reader, writer (also sends pings), watchdog tasks; dead once any ends ([remote/conn.rs:34](../../crates/dat/src/worker/remote/conn.rs#L34), [remote/conn.rs:62](../../crates/dat/src/worker/remote/conn.rs#L62)). It holds the executor's `Relay`; `route` never blocks and hands an `McpCall` to `Relay::spawn` ([remote/conn.rs:169](../../crates/dat/src/worker/remote/conn.rs#L169), [remote/conn.rs:189](../../crates/dat/src/worker/remote/conn.rs#L189)); `tunnel_chunk` / `fail_tunnel` ([remote/conn.rs:206](../../crates/dat/src/worker/remote/conn.rs#L206), [remote/conn.rs:236](../../crates/dat/src/worker/remote/conn.rs#L236)); `kill` removes `rpc.pid` if it is still ours ([remote/conn.rs:265](../../crates/dat/src/worker/remote/conn.rs#L265)); `start_op` ([remote/conn.rs:326](../../crates/dat/src/worker/remote/conn.rs#L326)). `ask_status` sends `status` on the run's own connection and waits for the `capacity` with its id (`Conn.asks`); a busy daemon's refusal is `StatusRefused` ([remote/conn.rs:308](../../crates/dat/src/worker/remote/conn.rs#L308), [remote/mod.rs:156](../../crates/dat/src/worker/remote/mod.rs#L156)).
- `remote_error` maps `WorkerRestarted…` text to the typed error ([remote/mod.rs:165](../../crates/dat/src/worker/remote/mod.rs#L165)).
- `OpState { next, offset, result }` in `data/workers/ops/<op>.seq` ([remote/mod.rs:234](../../crates/dat/src/worker/remote/mod.rs#L234)).
- `CancelGuard`: cancels the op if the caller drops mid-call ([remote/mod.rs:258](../../crates/dat/src/worker/remote/mod.rs#L258)).
- `RemoteExecutor` ([remote/mod.rs:277](../../crates/dat/src/worker/remote/mod.rs#L277)): `jobs` semaphore = worker's `jobs:`; `refs_sent` cache.
- `open` spawns the transport, writes `data/workers/<name>/rpc.pid`, handshakes ([remote/connection.rs:52](../../crates/dat/src/worker/remote/connection.rs#L52)).
- `probe(limit)`: a live connection, or one `open` within `limit` (no backoff, no 15 min give-up clock); used by `WAITING_HOST` ([remote/connection.rs:122](../../crates/dat/src/worker/remote/connection.rs#L122)).
- `images_ready(limit, needed)`: `None` when ready, else the reason. Reuses a status answer younger than `IMAGES_FRESH`; asks once more after `STATUS_RETRY` when refused as busy, else keeps the last answer; saves a fresh verdict for `dat hosts`; only `needed` stale images count; an unknown verdict always blocks ([remote/connection.rs:147](../../crates/dat/src/worker/remote/connection.rs#L147)). `status_once` probes, then `ask_status` ([remote/connection.rs:192](../../crates/dat/src/worker/remote/connection.rs#L192)). `conn` reconnects with backoff, shares the give-up clock, resends pending cancels ([remote/connection.rs:203](../../crates/dat/src/worker/remote/connection.rs#L203)).
- Cancels: `cancel_or_defer` writes `data/workers/<name>/pending-cancels/<op>` and sends; `spawn_cancel` follows with `from_seq = u64::MAX` and clears the file on a result ([remote/connection.rs:308](../../crates/dat/src/worker/remote/connection.rs#L308), [remote/connection.rs:258](../../crates/dat/src/worker/remote/connection.rs#L258)).
- One-connection helpers on `Conn` (the relay uses them on the call's own connection): `op_once` runs one op to its verdict, `None` if the connection died ([remote/conn.rs:343](../../crates/dat/src/worker/remote/conn.rs#L343)); `upload_blob` / `download_blob` ([remote/conn.rs:387](../../crates/dat/src/worker/remote/conn.rs#L387), [remote/conn.rs:435](../../crates/dat/src/worker/remote/conn.rs#L435)) with `CancelOnDrop` and `CloseTunnel`, so a caller that gives up leaves neither op nor tunnel ([remote/conn.rs:491](../../crates/dat/src/worker/remote/conn.rs#L491), [remote/conn.rs:504](../../crates/dat/src/worker/remote/conn.rs#L504)).
- `call_on` (one attempt, over `op_once`), `call_inner` (resumes across reconnects), `call`, `call_once` (one connection, `Transient` on drop), `simple` ([remote/call.rs:47](../../crates/dat/src/worker/remote/call.rs#L47)–[remote/call.rs:217](../../crates/dat/src/worker/remote/call.rs#L217)). Every verdict goes through `inline`, which fetches a `{"$blob": …}` result with `get_blob` ([remote/call.rs:166](../../crates/dat/src/worker/remote/call.rs#L166)).
- `put_blob`: up to 3 attempts of `Conn::upload_blob`, each a new blob id; on the `{"blob":"send"}` event a task sends 256 KiB chunks then eof ([remote/call.rs:174](../../crates/dat/src/worker/remote/call.rs#L174)). `get_blob`: up to 3 attempts of `Conn::download_blob` (`blob_get` on a fresh tunnel id, at most `size` bytes within 600 s, size and SHA-256 checked) ([remote/call.rs:197](../../crates/dat/src/worker/remote/call.rs#L197)).
- MCP grants: `relay` field ([remote/mod.rs:301](../../crates/dat/src/worker/remote/mod.rs#L301)), aimed at `mcp::agent_endpoint()`. `agent_job` with `spec.mcp` calls `relay.register(op, grant)` before Start, arms `UnstartedMcp` (revokes if the job never reaches the worker) and sends `worker_mcp { key, servers }` ([remote/executor.rs:145](../../crates/dat/src/worker/remote/executor.rs#L145), [remote/mod.rs:338](../../crates/dat/src/worker/remote/mod.rs#L338)). `follow_job` disarms it once `call_inner` owns the op and turns the `{"mcp":"started"}` event into `relay.started` ([remote/call.rs:259](../../crates/dat/src/worker/remote/call.rs#L259), [remote/call.rs:263](../../crates/dat/src/worker/remote/call.rs#L263)). Revoked on a received verdict before the ack ([remote/call.rs:101](../../crates/dat/src/worker/remote/call.rs#L101)), on a stored verdict read after a restart ([remote/call.rs:235](../../crates/dat/src/worker/remote/call.rs#L235)), on a settled error (`revoke_if_settled`, [remote/call.rs:292](../../crates/dat/src/worker/remote/call.rs#L292)), on cancel ([remote/connection.rs:310](../../crates/dat/src/worker/remote/connection.rs#L310)) and on `ack`. `mcp_restore` re-registers after a laptop restart ([remote/executor.rs:173](../../crates/dat/src/worker/remote/executor.rs#L173)). `mcp_probe` runs `dat worker check`'s probe as op `mcp_probe` under a probe grant ([remote/call.rs:124](../../crates/dat/src/worker/remote/call.rs#L124)).
- `follow_job`: after the `jobs` permit, uploads a big input with `put_blob` and sets `input_blob` (`resume_job` passes none, so a resume never uploads); writes worker lines into `data/jobs/<job>/stream.jsonl`, truncating to the recorded offset on resume; keeps the result until `ack` ([remote/call.rs:230](../../crates/dat/src/worker/remote/call.rs#L230)). `agent_job` nulls `spec.input` when its JSON is over `BLOB_INLINE_MAX` ([remote/executor.rs:137](../../crates/dat/src/worker/remote/executor.rs#L137)).
- Fetch-back: `fetch_via`, `serve_fetch_back`, `fetch_once` ([remote/transfer.rs:6](../../crates/dat/src/worker/remote/transfer.rs#L6), [remote/transfer.rs:37](../../crates/dat/src/worker/remote/transfer.rs#L37), [remote/transfer.rs:170](../../crates/dat/src/worker/remote/transfer.rs#L170)).
- `ship_files`: 3 attempts, each a new `box_files` op ([remote/transfer.rs:97](../../crates/dat/src/worker/remote/transfer.rs#L97)).
- `forward_box`: only `stack::SINK_KINDS` become laptop events ([remote/mod.rs:360](../../crates/dat/src/worker/remote/mod.rs#L360)); `serve_upload_pack` ([remote/transfer.rs:202](../../crates/dat/src/worker/remote/transfer.rs#L202)).
- `impl Executor` ([remote/executor.rs:3](../../crates/dat/src/worker/remote/executor.rs#L3)): `sync_code` (3 attempts, per-attempt export refs), `fetch_commits` (3 attempts), `prepare_worktree`, `restart`, `forget`, `agent_job` (ships shell files first), `resume_job` (no args), `ack`, `cancel`, `gate` (ships files first), `git`, `sweep`, `teardown`, `reap`.

### client.rs

`ToolConn`: short connection for status/check/setup. No local state, no reconnect.

- `STDERR_TAIL` 2048, `SECRET_MIN` 6 ([client.rs:24](../../crates/dat/src/worker/client.rs#L24)).
- `transport_secrets`: `command:` args ≥ 6 chars, `--flag=value` values and token env values, longest first ([client.rs:37](../../crates/dat/src/worker/client.rs#L37)); `render` redacts the stderr tail ([client.rs:63](../../crates/dat/src/worker/client.rs#L63)).
- `Group`: kills the transport's whole process group on drop ([client.rs:79](../../crates/dat/src/worker/client.rs#L79)).
- `connect` → `open_redacting` → `over_group`: hello, then one ping to measure `rtt` ([client.rs:145](../../crates/dat/src/worker/client.rs#L145), [client.rs:218](../../crates/dat/src/worker/client.rs#L218)).
- `status(args)`: assigns an id, matches `capacity` by id, maps an old daemon's `rpc: unknown message` to "update dat on" ([client.rs:277](../../crates/dat/src/worker/client.rs#L277)).
- `call` (tests only) ([client.rs:302](../../crates/dat/src/worker/client.rs#L302)).

### cli/

`dat worker list|add|rm|drain|check|status`.

- `STATUS_TIMEOUT` 15 s, `CHECK_TIMEOUT` 120 s ([cli.rs:26](../../crates/dat/src/worker/cli.rs#L26)).
- `clean` / `field` strip control chars from worker text ([cli.rs:35](../../crates/dat/src/worker/cli.rs#L35), [cli.rs:41](../../crates/dat/src/worker/cli.rs#L41)).
- `list` ([cli.rs:46](../../crates/dat/src/worker/cli.rs#L46)); `edit` reads, changes and saves with a revision guard ([cli.rs:74](../../crates/dat/src/worker/cli.rs#L74)); `add`, `rm [--drop-cleanup]`, `drain` ([cli.rs:83](../../crates/dat/src/worker/cli.rs#L83), [cli.rs:296](../../crates/dat/src/worker/cli.rs#L296), [cli.rs:380](../../crates/dat/src/worker/cli.rs#L380)).
- `connection_fix` maps errors to fixes (`ssh-copy-id`, host key, PATH, `setup --restart`) ([cli.rs:389](../../crates/dat/src/worker/cli.rs#L389)).
- `check_rows` (runs `stale::judge` on the answer, so stale `Image` rows fail, [cli.rs:430](../../crates/dat/src/worker/cli.rs#L430); adds the `MCP` row) / `mcp_row`: with an MCP server that has tools, `ensure_gateway` then a probe of the first one from the worker to this laptop's gateway on a second connection, within the check's limit ([cli.rs:453](../../crates/dat/src/worker/cli.rs#L453)); `ProbeGrant` revokes the probe grant however the probe ends ([cli.rs:472](../../crates/dat/src/worker/cli.rs#L472)) / `check` / `status` ([cli.rs:416](../../crates/dat/src/worker/cli.rs#L416), [cli.rs:492](../../crates/dat/src/worker/cli.rs#L492), [cli.rs:508](../../crates/dat/src/worker/cli.rs#L508)).

### setup/

`dat worker setup <name>`, run on the laptop; also `ustar` and setup contexts.

- `ustar` reproducible tar ([setup/mod.rs:26](../../crates/dat/src/worker/setup/mod.rs#L26)); `proxy_binary`, `mcp_binary`, `prebuilt_binary` (in `images/<x>/` of the root, else beside dat) ([setup/mod.rs:86](../../crates/dat/src/worker/setup/mod.rs#L86), [setup/mod.rs:91](../../crates/dat/src/worker/setup/mod.rs#L91), [setup/mod.rs:98](../../crates/dat/src/worker/setup/mod.rs#L98)); `context_for(image, bin)` from `images/` (`dat/agent-base` also ships `dat-box`; `dat/proxy` and `dat/mcp` get `prebuilt.Dockerfile` plus the binary `bin`) ([setup/mod.rs:118](../../crates/dat/src/worker/setup/mod.rs#L118)).
- `Labels { docker, images }` and `labels_script`: `dat --root R worker setup-labels` on the worker prints Docker's version and each setup image's `dat.setup` label, read without the daemon ([setup/mod.rs:182](../../crates/dat/src/worker/setup/mod.rs#L182), [setup/mod.rs:201](../../crates/dat/src/worker/setup/mod.rs#L201)).
- `images` (step 3): per `SETUP_IMAGES`, build what is missing or not this laptop's digest (or warn with `--images check`); records the digest of each prebuilt image (dat/proxy, dat/mcp) it judged by (`stale::record_prebuilt_digest`); a prebuilt image for another arch fails with a hint to build it there. Returns false when an image runs are judged by (`stale::expected`) could not be checked or built ([setup/mod.rs:422](../../crates/dat/src/worker/setup/mod.rs#L422)).
- `shell_quote`, `shell_path` ([setup/mod.rs:143](../../crates/dat/src/worker/setup/mod.rs#L143)).
- Timeouts: shell 60 s, copy 600 s, connect 120 s ([setup/mod.rs:156](../../crates/dat/src/worker/setup/mod.rs#L156)); build 35 min ([setup/mod.rs:709](../../crates/dat/src/worker/setup/mod.rs#L709)).
- `ImageMode { Build, Check }`, `Opts { restart, systemd, images }` ([setup/mod.rs:163](../../crates/dat/src/worker/setup/mod.rs#L163)).
- `probe_script` / `parse_probe` (8 lines) ([setup/mod.rs:225](../../crates/dat/src/worker/setup/mod.rs#L225), [setup/mod.rs:235](../../crates/dat/src/worker/setup/mod.rs#L235)).
- `plan_dat` → `UpToDate | Copy(dest) | Refuse` ([setup/mod.rs:259](../../crates/dat/src/worker/setup/mod.rs#L259)); `daemon_plan` → `Keep | Stop | Warn` ([setup/mod.rs:303](../../crates/dat/src/worker/setup/mod.rs#L303)).
- Scripts: `copy_script`, `stop_daemon_script`, `systemd_unit`, `systemd_script` ([setup/mod.rs:317](../../crates/dat/src/worker/setup/mod.rs#L317)–[setup/mod.rs:335](../../crates/dat/src/worker/setup/mod.rs#L335)). None runs `sudo`.
- `sh` runs a script in the worker's shell with redacted stderr tail ([setup/mod.rs:358](../../crates/dat/src/worker/setup/mod.rs#L358)).
- `run` (steps: shell, dat copy, images, daemon restart only if every judged image built, worker checks, systemd, summary) ([setup/mod.rs:507](../../crates/dat/src/worker/setup/mod.rs#L507)); `run_cli` (text or JSON lines ending `{"done":true,"ok":…}`) ([setup/mod.rs:688](../../crates/dat/src/worker/setup/mod.rs#L688)).
- `build_argv`, `build_on`, `build_with`: pipe a context tar to `dat --root R worker setup-image <image> <digest>` over the owner's shell ([setup/mod.rs:717](../../crates/dat/src/worker/setup/mod.rs#L717)–[setup/mod.rs:725](../../crates/dat/src/worker/setup/mod.rs#L725)).

### status/

Status questions and answers; worker doctor.

- Limits: `MAX_REPOS` 64, `MAX_PLAIN` 32, `MAX_AGENT_IMAGES` 16, `PROBE_LIMIT` 5 s, `GATHER_LIMIT` 8 s ([status/mod.rs:32](../../crates/dat/src/worker/status/mod.rs#L32)–[status/mod.rs:43](../../crates/dat/src/worker/status/mod.rs#L43)).
- `StatusArgs`, `RepoNeeds`, `StackNeeds` (all `deny_unknown_fields`) ([status/mod.rs:47](../../crates/dat/src/worker/status/mod.rs#L47)–[status/mod.rs:72](../../crates/dat/src/worker/status/mod.rs#L72)).
- `Capacity`, `BoxLoad`, `MyBox`, `Jobs`, `Runnable`, `Check` ([status/mod.rs:84](../../crates/dat/src/worker/status/mod.rs#L84)–[status/mod.rs:159](../../crates/dat/src/worker/status/mod.rs#L159)).
- `Facts` and `gather` (git, setsid, findmnt, docker version/info/images/ps/image inspect, bounded) ([status/mod.rs:181](../../crates/dat/src/worker/status/mod.rs#L181), [status/mod.rs:282](../../crates/dat/src/worker/status/mod.rs#L282)).
- `check_args` ([status/mod.rs:214](../../crates/dat/src/worker/status/mod.rs#L214)); `runnable` (first missing need) ([status/mod.rs:353](../../crates/dat/src/worker/status/mod.rs#L353)); `checks` doctor rows ([status/mod.rs:401](../../crates/dat/src/worker/status/mod.rs#L401)); `capacity` ([status/mod.rs:444](../../crates/dat/src/worker/status/mod.rs#L444)).
- `gather` returns no labels at all when `docker image inspect` fails, so the laptop reads "unknown", not "unlabelled" ([status/mod.rs:339](../../crates/dat/src/worker/status/mod.rs#L339)).
- Laptop side: `WorkerStatus` with `stale_images` ([status/mod.rs:476](../../crates/dat/src/worker/status/mod.rs#L476)), `judge_images` (applied in `status_all`; `summary` names stale images and the setup fix) ([status/mod.rs:511](../../crates/dat/src/worker/status/mod.rs#L511)), `laptop_needs` (repos with `setup_host` judged locally) ([status/mod.rs:530](../../crates/dat/src/worker/status/mod.rs#L530)), `probe` ([status/mod.rs:590](../../crates/dat/src/worker/status/mod.rs#L590)), `status_all` (parallel JoinSet) ([status/mod.rs:628](../../crates/dat/src/worker/status/mod.rs#L628)), `doctor_rows`, `ls_lines`, `summary` ([status/mod.rs:655](../../crates/dat/src/worker/status/mod.rs#L655)–[status/mod.rs:747](../../crates/dat/src/worker/status/mod.rs#L747)).

Invariant: the answer holds no path outside the worker root and no raw Docker text; other laptops' boxes appear only as counts.

### stale.rs

Laptop side: are a worker's setup images the ones this laptop's `dat worker setup` builds? Each image's `dat.setup` label must equal this laptop's context digest.

- `Verdict { Fresh, Stale(images), Unknown(cause) }` ([stale.rs:23](../../crates/dat/src/worker/stale.rs#L23)).
- `PREBUILT` = dat/proxy, dat/mcp: built from this laptop's binaries, judged only on its arch ([stale.rs:19](../../crates/dat/src/worker/stale.rs#L19)).
- `prebuilt_digest(image)`: the binary in `images/proxy/` or `images/mcp/` of the root, else the digest setup last built this worker's image from (`data/workers/<name>/dat-proxy.digest`, `dat-mcp.digest`), else the binary beside this dat ([stale.rs:38](../../crates/dat/src/worker/stale.rs#L38)); `record_prebuilt_digest` ([stale.rs:54](../../crates/dat/src/worker/stale.rs#L54)).
- `expected`: digest per setup image this laptop can build a context for; empty without `images/` ([stale.rs:63](../../crates/dat/src/worker/stale.rs#L63)).
- `verdict`: no Docker, a timed-out `docker images`, or a present image without labels → `Unknown`; `PREBUILT` images judged only on the laptop's arch; otherwise images whose label differs are `Stale` ([stale.rs:75](../../crates/dat/src/worker/stale.rs#L75)).
- `needed(root, profile, repo)`: `dat/agent-base`, every agent image in `config/agents.yaml`, `dat/proxy`, `dat/mcp` when an agent or the repo has `mcp:` entries (live calls; prefetch runs on the laptop), and `dat/box` + `dat/egress` for a `stack:` repo (any repo when none given) ([stale.rs:101](../../crates/dat/src/worker/stale.rs#L101)); `only` filters a stale list to needed ([stale.rs:127](../../crates/dat/src/worker/stale.rs#L127)).
- `why_for` / `unknown_why`: the `HostUnavailable` reason text, naming `dat worker setup <name>`; dat/proxy and dat/mcp say "this laptop's dat-proxy/dat-mcp changed" ([stale.rs:134](../../crates/dat/src/worker/stale.rs#L134), [stale.rs:145](../../crates/dat/src/worker/stale.rs#L145)).
- `mark` turns present `Image …` check rows of stale images into failures ([stale.rs:151](../../crates/dat/src/worker/stale.rs#L151)); `judge` = verdict + mark + save, used by `dat worker check` and `status` ([stale.rs:163](../../crates/dat/src/worker/stale.rs#L163)).
- `save` / `load`: last known verdict in `data/workers/<name>/images.json` (`Unknown` is never saved), read by `dat hosts` (`flow::hosts_json`) ([stale.rs:188](../../crates/dat/src/worker/stale.rs#L188), [stale.rs:203](../../crates/dat/src/worker/stale.rs#L203)).

### files.rs

`files:` (box secret/config files) shipped to a worker.

- Caps: 1 MiB per file, 200 files, 8 MiB total, mode mask 0755 ([files.rs:16](../../crates/dat/src/worker/files.rs#L16)–[files.rs:22](../../crates/dat/src/worker/files.rs#L22)).
- `check_rel` (no `..`, `.git`, `:`, `,`, controls, bidi) ([files.rs:42](../../crates/dat/src/worker/files.rs#L42)); `check_manifest` (no overlap) ([files.rs:52](../../crates/dat/src/worker/files.rs#L52)).
- Laptop: `read_for_shipping` reads each file once, manifest sizes are the shipped bytes ([files.rs:71](../../crates/dat/src/worker/files.rs#L71)).
- Worker: `staged_dir`, `staging_lock` (process-wide per dir) ([files.rs:92](../../crates/dat/src/worker/files.rs#L92), [files.rs:107](../../crates/dat/src/worker/files.rs#L107)); `read_regular` (no symlinks, dev/ino check) ([files.rs:119](../../crates/dat/src/worker/files.rs#L119)); `stage` all-or-nothing via `files-incoming/ship-*` + rename ([files.rs:172](../../crates/dat/src/worker/files.rs#L172)); `verify_staged` ([files.rs:209](../../crates/dat/src/worker/files.rs#L209)); `copy_into` box copies ([files.rs:234](../../crates/dat/src/worker/files.rs#L234)); `sweep_incoming`, `remove_staged` ([files.rs:252](../../crates/dat/src/worker/files.rs#L252), [files.rs:257](../../crates/dat/src/worker/files.rs#L257)).

### images.rs

Host images on a worker: preload builds and setup builds.

- `KEEP_VERSIONS` 3, `BUILD_TIMEOUT` 1 h ([images.rs:16](../../crates/dat/src/worker/images.rs#L16)); `SETUP_CONTEXT_MAX` 64 MiB, setup build 30 min, 4000 log lines ([images.rs:245](../../crates/dat/src/worker/images.rs#L245)–[images.rs:249](../../crates/dat/src/worker/images.rs#L249)).
- `check_image_name` (lowercase local name, no tag, not a setup image) ([images.rs:26](../../crates/dat/src/worker/images.rs#L26)); `check_entry` ([images.rs:41](../../crates/dat/src/worker/images.rs#L41)).
- `context_tree` (tree id at base = `dat.context` label) ([images.rs:73](../../crates/dat/src/worker/images.rs#L73)); `dat_tag` = `dat-<12 hex>` ([images.rs:87](../../crates/dat/src/worker/images.rs#L87)).
- `context_tar`: `git archive <base>:<context>` plus shipped files under the context; refuses overlaying tracked paths (`overlay_conflict`) ([images.rs:206](../../crates/dat/src/worker/images.rs#L206), [images.rs:150](../../crates/dat/src/worker/images.rs#L150)).
- `docker_build_args`: `--builder default`, no network flag, no secrets/mounts ([images.rs:230](../../crates/dat/src/worker/images.rs#L230)); `setup_build_args` ([images.rs:253](../../crates/dat/src/worker/images.rs#L253)).
- `pump` ([images.rs:267](../../crates/dat/src/worker/images.rs#L267)); `setup_build` ([images.rs:302](../../crates/dat/src/worker/images.rs#L302)); `setup_image` (digest check, per-image lock) ([images.rs:341](../../crates/dat/src/worker/images.rs#L341)).
- `prune_plan` / `prune` keep newest 3 `dat-*` tags ([images.rs:361](../../crates/dat/src/worker/images.rs#L361), [images.rs:370](../../crates/dat/src/worker/images.rs#L370)); `redact_contents` hides shipped lines in build logs ([images.rs:389](../../crates/dat/src/worker/images.rs#L389)); `build` ([images.rs:399](../../crates/dat/src/worker/images.rs#L399)).
- `sweep_contexts` removes `data/worker/build/ctx-*` at daemon start ([images.rs:159](../../crates/dat/src/worker/images.rs#L159)).

### tunnel.rs

git smart protocol (v0) through RPC chunks.

- `PUMP_BUF` 64 KiB, `FETCH_TIMEOUT` 1800 s ([tunnel.rs:18](../../crates/dat/src/worker/tunnel.rs#L18)); hardened host git ([tunnel.rs:22](../../crates/dat/src/worker/tunnel.rs#L22)).
- `ext_url`, `pipe_argv` ([tunnel.rs:31](../../crates/dat/src/worker/tunnel.rs#L31), [tunnel.rs:37](../../crates/dat/src/worker/tunnel.rs#L37)).
- `has_commit`, `init_bare`, `set_config`, `update_refs`, `set_origin_branches` ([tunnel.rs:42](../../crates/dat/src/worker/tunnel.rs#L42)–[tunnel.rs:83](../../crates/dat/src/worker/tunnel.rs#L83)).
- `export` / `unexport` / `Unexport` guard: `refs/dat-export/<export>/<sha>` on the laptop ([tunnel.rs:121](../../crates/dat/src/worker/tunnel.rs#L121)–[tunnel.rs:130](../../crates/dat/src/worker/tunnel.rs#L130)).
- `fetch`: `protocol.ext.allow=always`, `fetch.fsckObjects=true`, no tags, no FETCH_HEAD, no submodules, optional `--depth` ([tunnel.rs:167](../../crates/dat/src/worker/tunnel.rs#L167)).
- `upload_pack_args` / `upload_pack_cmd`: all `allow*SHA1InWant=false`, `hideRefs=refs/` and `HEAD`, `!<show>`, `GIT_PROTOCOL` removed ([tunnel.rs:188](../../crates/dat/src/worker/tunnel.rs#L188), [tunnel.rs:201](../../crates/dat/src/worker/tunnel.rs#L201)).
- `pump_out` / `pump_in` ([tunnel.rs:210](../../crates/dat/src/worker/tunnel.rs#L210), [tunnel.rs:230](../../crates/dat/src/worker/tunnel.rs#L230)).

### testing/

Test-only doubles: `FakeExecutor` ([testing/executor.rs:45](../../crates/dat/src/worker/testing/executor.rs#L45)), `ScriptedExecutor` ([testing/executor.rs:187](../../crates/dat/src/worker/testing/executor.rs#L187)), raw protocol `Client` ([testing/protocol.rs:4](../../crates/dat/src/worker/testing/protocol.rs#L4)), `laptop_with_images`, `labelled_docker`, `set_labels` (a fake docker reporting chosen `dat.setup` labels, for stale tests) ([testing/host.rs:92](../../crates/dat/src/worker/testing/host.rs#L92)–[testing/host.rs:117](../../crates/dat/src/worker/testing/host.rs#L117)), `fake_job`, `shell_job`, `fake_docker_path`, `repo_with_commits`, `test_dat_exe`. MCP: `FakeGateway` (job start without Docker, records prefetches) ([testing/gateway.rs:4](../../crates/dat/src/worker/testing/gateway.rs#L4)), `FakeHttp` with `HttpMode` (a fake gateway agent listener: `Echo`, `Big`, `Hang`, `Tools`) ([testing/gateway.rs:63](../../crates/dat/src/worker/testing/gateway.rs#L63), [testing/gateway.rs:43](../../crates/dat/src/worker/testing/gateway.rs#L43)), `mcp_calls` (a fake job's `mcp_calls` input sent through the forwarder socket) ([testing/gateway.rs:134](../../crates/dat/src/worker/testing/gateway.rs#L134)).

### Outside worker/: pinning and dispatch

Host choice itself (`HostChoice`, `run_on`, `dat move`, `WAITING_HOST` Inbox) is documented in [01-orchestrator.md](01-orchestrator.md); this list is the worker side.

- `Ctx.worker`, `Ctx.host`, `Ctx.host_choice`, `Ctx.host_wait`, `Ctx.remote_op`, `Ctx.synced_sha` ([flow/ctx.rs:62](../../crates/dat/src/flow/ctx.rs#L62)–[flow/ctx.rs:165](../../crates/dat/src/flow/ctx.rs#L165)); `RemoteOp` (records its `worker`, and `mcp_grant`, the worker grant id, never the key) ([flow/ctx.rs:251](../../crates/dat/src/flow/ctx.rs#L251), [flow/ctx.rs:78](../../crates/dat/src/flow/ctx.rs#L78)).
- `host::set_host` (only writer of `ctx.worker`), `HostUnavailable`, `wait_cause` (`HostUnavailable` or `WorkerLost` → wait), `placed_event` ([host.rs:58](../../crates/dat/src/host.rs#L58), [host.rs:95](../../crates/dat/src/host.rs#L95), [host.rs:108](../../crates/dat/src/host.rs#L108), [host.rs:128](../../crates/dat/src/host.rs#L128)).
- `start_run` / `start_run_locked`: every enqueue path, under the settings lock and an IMMEDIATE transaction; an explicit worker is `check_worker`ed against a fresh profile read, the key `check_run_key`ed ([flow/start.rs:64](../../crates/dat/src/flow/start.rs#L64), [flow/start.rs:73](../../crates/dat/src/flow/start.rs#L73)). `move_run` does the same checks for `dat move` ([flow/hosts.rs:41](../../crates/dat/src/flow/hosts.rs#L41)).
- `check_worker` (unknown → error, draining → `HostUnavailable`) / `check_run_key` (≤ 64 chars, `valid_id`) ([flow/hosts.rs:85](../../crates/dat/src/flow/hosts.rs#L85), [flow/hosts.rs:101](../../crates/dat/src/flow/hosts.rs#L101)).
- `check_remote_repo` refuses `setup_host` ([flow/hosts.rs:111](../../crates/dat/src/flow/hosts.rs#L111)); each agent job checks its own images with `images_ready` (`job_images`: its image, plus `dat/mcp` for a role with live MCP calls) ([flow/job.rs:234](../../crates/dat/src/flow/job.rs#L234), [flow/hosts.rs:267](../../crates/dat/src/flow/hosts.rs#L267)), again on a retry ([flow/job.rs:280](../../crates/dat/src/flow/job.rs#L280)). `mcp_prepare` runs prefetch on the laptop for worker jobs too; a live-MCP worker job gets `mcp::worker_grant` instead of `grant_for` ([flow/job.rs:322](../../crates/dat/src/flow/job.rs#L322)).
- `resolve_host` places a `Default` run under the settings lock (`check_loaded_worker`: the worker must match what this serve loaded) ([flow/hosts.rs:163](../../crates/dat/src/flow/hosts.rs#L163)); `check_host` / `host_ready`: skipped in `worker_free` states, else `probe` (10 s) then `images_ready` unless an op is pending ([flow/hosts.rs:212](../../crates/dat/src/flow/hosts.rs#L212), [flow/hosts.rs:222](../../crates/dat/src/flow/hosts.rs#L222), [flow/hosts.rs:256](../../crates/dat/src/flow/hosts.rs#L256)); `waiting_host` ([flow/hosts.rs:278](../../crates/dat/src/flow/hosts.rs#L278)); `worker_free` states ([workflow.rs:13](../../crates/dat/src/workflow.rs#L13)); `probe_failed` (a `VersionMismatch` escalates, anything else waits) ([flow/hosts.rs:19](../../crates/dat/src/flow/hosts.rs#L19)).
- `executor(ctx)` and `remote(name)` (one `RemoteExecutor` per worker, cached) ([flow/hosts.rs:454](../../crates/dat/src/flow/hosts.rs#L454)); `op_executor` (the op's recorded worker, so grants are restored and revoked there) ([flow/remote_ops.rs:218](../../crates/dat/src/flow/remote_ops.rs#L218)); `settle_op` calls `mcp_restore` before `resume_job` ([flow/remote_ops.rs:147](../../crates/dat/src/flow/remote_ops.rs#L147)).
- `settle_op`, `settle_remote`, `checkpoint`, `fetch_back`, `start_point`, `sync_refs`, `publish` ([flow/remote_ops.rs:140](../../crates/dat/src/flow/remote_ops.rs#L140)–[flow/remote_ops.rs:445](../../crates/dat/src/flow/remote_ops.rs#L445)).
- Reviews: `review_context` syncs `head`, `merge_base`, `since` to the worker, then `prepare_review_checkout` (detached) ([review/context.rs:7](../../crates/dat/src/review/context.rs#L7), [flow/remote_ops.rs:186](../../crates/dat/src/flow/remote_ops.rs#L186)); `self_review` reads head, diff and `changed_files` through the executor ([review/self_review.rs:6](../../crates/dat/src/review/self_review.rs#L6)).
- Cleanups: `cleanup_intent` (written with the `DONE` state), `finish_cleanups` (cancel op, `forget(key)`, drop pinned refs), `run_cleanups` every minute ([flow/cleanup.rs:74](../../crates/dat/src/flow/cleanup.rs#L74), [flow/cleanup.rs:145](../../crates/dat/src/flow/cleanup.rs#L145), [flow/cleanup.rs:232](../../crates/dat/src/flow/cleanup.rs#L232)).
- `box_keep` and the reaper's per-worker `reap` (60 s timeout) ([flow/serve.rs:9](../../crates/dat/src/flow/serve.rs#L9), [flow/serve.rs:232](../../crates/dat/src/flow/serve.rs#L232)).
- `hosts_json` for `dat hosts`: a worker with a saved stale verdict for the needed images gets `unavailable` ([flow/hosts.rs:69](../../crates/dat/src/flow/hosts.rs#L69)).
- `settings::workers_read` / `workers_save` ([settings/workers.rs:158](../../crates/dat/src/settings/workers.rs#L158), [settings/workers.rs:262](../../crates/dat/src/settings/workers.rs#L262)).
- CLI wiring: `WorkerCmd` ([cli/mod.rs:296](../../crates/dat/src/cli/mod.rs#L296)); worker-side commands (`daemon`, `rpc`, `git-pipe`, `setup-image`, `setup-labels`) skip bundle/DB and set git worker mode ([cli/mod.rs:743](../../crates/dat/src/cli/mod.rs#L743)).

### UI (brief)

[app/src/Workers.tsx](../../app/src/Workers.tsx) loads/saves via `settings_action` `workers` / `workers-save`, polls `worker_status` every 30 s while shown, and calls `worker_check` and `worker_setup` (streamed). Commands live in [crates/api/src/cli.rs:171](../../crates/api/src/cli.rs#L171) (see [06-desktop-app.md](06-desktop-app.md)). [app/src/workers.ts](../../app/src/workers.ts) mirrors `Worker::check` and `parse_ssh`; both sides share `crates/dat/tests/fixtures/workers/cases.json`.

## Flows

### Add a worker

```mermaid
flowchart TD
  A["dat worker add / app form"] --> B["settings::workers_read (profile, revision)"]
  B --> C["push WorkerRow (jobs default 3)"]
  C --> D["settings::workers_save"]
  D --> E{"Worker::check each row"}
  E -->|"fail (e.g. name local)"| X["error"]
  E -->|ok| F["settings lock + revision match?"]
  F -->|changed| Y["changed outside the app, reload"]
  F -->|same| R{"removed worker named by a run_on?"}
  R -->|yes| Z
  R -->|no| G["unfinished runs on removed or re-rooted worker?"]
  G -->|yes| Z["refused"]
  G -->|no| P{"pending cleanups on it?"}
  P -->|"yes, removed with drop_cleanup"| H
  P -->|yes otherwise| Z
  P -->|no| H["splice workers: block, verify, atomic write"]
  H --> PD["then, still under the lock: delete dropped workers' cleanup rows, event cleanup_dropped"]
```

Only the `workers:` block of `config/local/<profile>/profile.yaml` is rewritten; cleanup rows are dropped after the file write, under the settings lock. Refs: [cli.rs:78](../../crates/dat/src/worker/cli.rs#L78), [settings/workers.rs:262](../../crates/dat/src/settings/workers.rs#L262), [profile/worker.rs:97](../../crates/dat/src/profile/worker.rs#L97).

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
  S4 -->|UpToDate| L1
  S5 --> L1["setup-labels over owner shell (Docker version, dat.setup labels)"]
  L1 --> S11{"labels read and Docker usable?"}
  S11 -->|no| F4["fail images (images_ok false if any judged)"]
  S11 -->|yes| S12["per SETUP_IMAGE: context_for, compare dat.setup label"]
  S12 -->|differs, Build| S13["build_on: tar to setup-image over owner shell"]
  S12 -->|differs, Check| W1["warn"]
  S12 -->|same| R1["record prebuilt digest (dat/proxy, dat/mcp)"]
  S13 --> R1
  W1 --> S6
  R1 --> S6{"socket exists?"}
  F4 --> S6
  S6 -->|yes| S7["ToolConn status, daemon_plan"]
  S7 -->|"Stop and images_ok"| S8["stop_daemon_script"]
  S7 -->|"Stop but an image failed"| W2["warn: keep old daemon"]
  S7 -->|Warn or Keep| S9
  W2 --> S9
  S8 --> S9["ToolConn connect (starts daemon)"]
  S6 -->|no| S9
  S9 --> S10["status: worker checks"]
  S10 --> S14{"--systemd?"}
  S14 -->|yes| S15["systemd_script user unit"]
  S14 -->|no| S16["info hint"]
  S15 --> S17["final status summary"]
  S16 --> S17
```

Each step emits `{"step","state","detail"}`; build output is `{"log"}`. Images are never built over the RPC: a laptop limited to `dat worker rpc` could otherwise plant `dat/egress`, which runs with host networking. `dat/proxy` and `dat/mcp` are built only for the same arch as the laptop. Images come before the daemon restart, and a failed image keeps the old daemon: a new daemon must never run jobs in old images. Labels are read with `setup-labels` over the shell, not from the daemon that may be about to restart. Refs: [setup/mod.rs:422](../../crates/dat/src/worker/setup/mod.rs#L422), [setup/mod.rs:493](../../crates/dat/src/worker/setup/mod.rs#L493), [images.rs:331](../../crates/dat/src/worker/images.rs#L331).

### RPC framing: handshake, start, follow

```mermaid
sequenceDiagram
  participant L as RemoteExecutor
  participant P as ssh + dat worker rpc
  participant D as daemon
  L->>P: spawn transport
  P->>D: connect daemon.sock (start daemon if absent)
  L->>D: {"op":"hello","version":3,"client":"host:root"}
  D-->>L: {"ok":{"version":3,"worker":"name"}}
  L->>D: {"start":{"id":"a1","op":"git","args":{}}}
  D-->>L: {"started":{"id":"a1","status":"running","seq":0}}
  L->>D: {"follow":{"id":"a1","from_seq":0}}
  D-->>L: {"event":{"id":"a1","seq":0,"data":{}}}
  D-->>L: {"result":{"id":"a1","ok":{}}}
  L->>D: {"ping":7}
  D-->>L: {"pong":7}
```

One JSON object per line, at most `LINE_MAX` (4 MiB). An over-long line ends only that session or connection. A `start` with a known id returns the existing op's state. Refs: [proto.rs:140](../../crates/dat/src/worker/proto.rs#L140), [daemon/session.rs:153](../../crates/dat/src/worker/daemon/session.rs#L153), [remote/connection.rs:52](../../crates/dat/src/worker/remote/connection.rs#L52).

### Daemon request dispatch

```mermaid
flowchart TD
  M["line from session"] --> DEC{"decode"}
  DEC -->|error| E1["send error"]
  DEC --> H{"Msg"}
  H -->|start| ST["ops.create (idempotent), spawn run_op in CatchPanic, reply started"]
  H -->|follow| FO["Routes.rebind, follow permit (64), stream events and result"]
  H -->|cancel| CA["stop: abort task, verdict cancelled"]
  H -->|ping| PO["pong"]
  H -->|chunk| CH["chunk_in to tunnel of this session"]
  H -->|status| SS["answer_status off the reader"]
  H -->|mcp_reply| MR["Routes.reply: same session only, else drop its blob"]
  ST --> R{"run_op op"}
  R --> A1["agent_job: input_blob taken, ids, token var, image, worker_mcp, refs, own_worktree, turn, check_shell, claim_job, forwarder and route"]
  R --> A2["gate: check_gate, turn"]
  R --> A3["git / restart: own_worktree, commit ids (ChangedFiles too), turn"]
  R --> A4["prepare_worktree: key, branch or detached commit id, claim, source dropped"]
  R --> A12["refresh_peer: peer name, commit id, check_gate, turn"]
  R --> A13["prepare_peer_worktrees: key, peer names, commit ids, branches, claim, turn"]
  R --> A9["blob_put: BlobRef check, slot of 4, Incoming via receive_chunks"]
  R --> A10["blob_get: pump result.blob of the named op, or take a stored blob"]
  R --> A11["mcp_probe: forwarder, route, probe container"]
  R --> A5["forget / sweep / teardown: claim, drop staged, release"]
  R --> A6["reap: keep plus other laptops keys, drop staged, release"]
  R --> A7["sync_code / upload_pack / box_files (a peer's with repo): tunnels"]
  R --> A8["unknown op: error"]
```

Op results go through `spill` (over 1 MiB → `result.blob`), then `ops.finish` (Done or Failed), then followers wake. The forwarder socket is a separate listener (`mcp_fwd::listen`), not a session. Refs: [daemon/dispatch.rs:20](../../crates/dat/src/worker/daemon/dispatch.rs#L20), [daemon/dispatch.rs:73](../../crates/dat/src/worker/daemon/dispatch.rs#L73), [daemon/run_op.rs:136](../../crates/dat/src/worker/daemon/run_op.rs#L136).

### Code sync to the worker

```mermaid
sequenceDiagram
  participant F as flow/ start_point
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

Wants land as `refs/dat-sync/<sha>` in `data/repos/<repo>` bare repo. A `/refs` sync (`branches` set) goes to the repo's refs copy at depth 1 and sets `refs/remotes/origin/*`; `refs_sent` skips unchanged maps. 3 attempts, each a new op and export id. Refs: [remote/executor.rs:10](../../crates/dat/src/worker/remote/executor.rs#L10), [daemon/transfer.rs:211](../../crates/dat/src/worker/daemon/transfer.rs#L211), [flow/remote_ops.rs:336](../../crates/dat/src/flow/remote_ops.rs#L336), [flow/remote_ops.rs:386](../../crates/dat/src/flow/remote_ops.rs#L386).

### Fetch-back of the run branch

```mermaid
sequenceDiagram
  participant F as flow/ fetch_back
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

The laptop caps a tunnel at 64 MiB queued and 2 GiB total. `publish` refuses a sha that does not contain `ctx.base_sha`. Refs: [remote/transfer.rs:6](../../crates/dat/src/worker/remote/transfer.rs#L6), [remote/transfer.rs:170](../../crates/dat/src/worker/remote/transfer.rs#L170), [daemon/transfer.rs:261](../../crates/dat/src/worker/daemon/transfer.rs#L261), [flow/remote_ops.rs:427](../../crates/dat/src/flow/remote_ops.rs#L427).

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

Files go only laptop to worker; nothing comes back. Contents never enter op args, events, results or logs. Staged files are dropped on teardown, forget, reap, after 1 h stale without a box, and after 24 h orphaned. Refs: [remote/transfer.rs:97](../../crates/dat/src/worker/remote/transfer.rs#L97), [daemon/transfer.rs:290](../../crates/dat/src/worker/daemon/transfer.rs#L290), [files.rs:172](../../crates/dat/src/worker/files.rs#L172), stack/ `mount_files` (see [03-stacks-and-boxes.md](03-stacks-and-boxes.md)).

### Blob upload: a big agent job input

```mermaid
sequenceDiagram
  participant R as RemoteExecutor.agent_job
  participant P as put_blob
  participant D as daemon blob_put
  participant I as blobs.rs Incoming
  participant J as daemon agent_job
  R->>R: input JSON over 1 MiB, spec.input = null
  R->>P: follow_job, after the jobs permit
  P->>D: Conn.upload_blob, blob_put BlobRef (random id, size, sha256)
  D->>D: BlobRef.check, slot of 4 (wait 60 s)
  D->>I: create id.part (0600, create_new)
  D-->>P: event blob send
  P->>D: chunks of 256 KiB then eof
  D->>I: write (count, hash), at most size
  D->>I: finish: size and digest, fsync, rename, write meta
  D-->>P: result blob id
  P-->>R: BlobRef, set args.input_blob
  R->>J: start agent_job with input_blob
  J->>I: take: owner and digest checked, blob deleted
  J->>J: spec.input = blob JSON, then the normal job
```

A drop or a bad chunk makes the upload `Transient`; `put_blob` retries up to 3 times with a new id. A dropped `Incoming` deletes its part, a daemon start drops every part, and the hourly sweep drops blobs nobody took within 1 h. A resumed job (`resume_job`) never uploads again. Refs: [remote/executor.rs:159](../../crates/dat/src/worker/remote/executor.rs#L159), [remote/call.rs:174](../../crates/dat/src/worker/remote/call.rs#L174), [daemon/run_op.rs:292](../../crates/dat/src/worker/daemon/run_op.rs#L292), [daemon/run_op.rs:142](../../crates/dat/src/worker/daemon/run_op.rs#L142), [blobs.rs:58](../../crates/dat/src/worker/blobs.rs#L58), [blobs.rs:94](../../crates/dat/src/worker/blobs.rs#L94).

### Blob download: a big op result

```mermaid
sequenceDiagram
  participant C as RemoteExecutor call
  participant D as daemon
  participant O as ops dir of op A
  C->>D: start op A (e.g. git diff)
  D->>D: run_op returns a big JSON value
  D->>O: spill: write result.blob (atomic)
  D-->>C: result ok with $blob ref (id A, size, sha256)
  C->>C: inline sees $blob
  C->>D: blob_get op A, new tunnel id T
  D->>O: open result.blob
  D-->>C: chunks on tunnel T, then eof
  D-->>C: result size
  C->>C: check size and sha256, parse JSON
```

The blob lives as long as op A (deleted with its dir after 7 days). `get_blob` retries up to 3 times; a worker error is not retried. Refs: [daemon/dispatch.rs:190](../../crates/dat/src/worker/daemon/dispatch.rs#L190), [daemon/run_op.rs:305](../../crates/dat/src/worker/daemon/run_op.rs#L305), [remote/call.rs:166](../../crates/dat/src/worker/remote/call.rs#L166), [remote/call.rs:197](../../crates/dat/src/worker/remote/call.rs#L197).

### Image transfer

Images are never copied between machines. Two paths build them on the worker:

```mermaid
flowchart TD
  subgraph SetupPath["Setup images"]
    A1["laptop context_for: ustar of images/X Dockerfile (+ dat-proxy or dat-mcp)"] --> A2["digest FNV"]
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

Plain preload images (no context) must already exist on the worker as `<image>:latest`. A context the branch changed is built in the box instead. Refs: [setup/mod.rs:118](../../crates/dat/src/worker/setup/mod.rs#L118), [images.rs:331](../../crates/dat/src/worker/images.rs#L331), [images.rs:389](../../crates/dat/src/worker/images.rs#L389), [stack/egress.rs:40](../../crates/dat/src/stack/egress.rs#L40).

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

A tunnel belongs to the session that started its op; chunks from other sessions are ignored. A stalled or bad chunk fails only that tunnel (`tunnel_error` event, laptop sends `cancel`). Ends with the session. Refs: [daemon/transfer.rs:146](../../crates/dat/src/worker/daemon/transfer.rs#L146), [remote/conn.rs:206](../../crates/dat/src/worker/remote/conn.rs#L206), [tunnel.rs:210](../../crates/dat/src/worker/tunnel.rs#L210).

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

`dat worker status` runs all workers in parallel. Any connect via `dat worker rpc` starts a stopped daemon. `doctor_rows` and `ls_lines` format for `dat doctor` and `dat stack ls`. Refs: [status/mod.rs:628](../../crates/dat/src/worker/status/mod.rs#L628), [daemon/session.rs:153](../../crates/dat/src/worker/daemon/session.rs#L153), [cli.rs:508](../../crates/dat/src/worker/cli.rs#L508).

### Drain and remove

Worker config has one state flag, `drain`. There is no persisted worker state machine; reachability is computed per probe.

```mermaid
stateDiagram-v2
  [*] --> Active: dat worker add
  Active --> Draining: dat worker drain
  Draining --> Active: dat worker drain --undo
  Active --> Removed: dat worker rm (no run_on, no unfinished runs, no pending cleanups)
  Draining --> Removed: dat worker rm (same checks)
  Active --> Removed: dat worker rm --drop-cleanup (pending cleanups forgotten)
  Draining --> Removed: dat worker rm --drop-cleanup
  Removed --> [*]
```

`check_worker` returns `HostUnavailable` for a draining worker: an explicit `--on` start fails, a `Default` placement or a step waits in `WAITING_HOST`; runs already placed there continue. `workers_save` refuses to remove a worker that a `run_on` (local profile or repos layer) names. Removing it, or changing its `root`, is refused while any run with `ctx.worker` or `ctx.remote_op.worker` = name is not `DONE`, and while `cleanup` rows have it as `host` or `op_worker`. `--drop-cleanup` (remove only) deletes its cleanup rows, clears ops recorded on it for rows on other hosts, and logs `cleanup_dropped`; the checkouts stay on the worker. `start_run` and `resolve_host` hold the settings lock so a worker cannot be removed between check and placement. Refs: [cli.rs:83](../../crates/dat/src/worker/cli.rs#L83), [cli.rs:380](../../crates/dat/src/worker/cli.rs#L380), [flow/hosts.rs:85](../../crates/dat/src/flow/hosts.rs#L85), [settings/workers.rs:292](../../crates/dat/src/settings/workers.rs#L292), [settings/workers.rs:303](../../crates/dat/src/settings/workers.rs#L303), [settings/workers.rs:316](../../crates/dat/src/settings/workers.rs#L316), [settings/workers.rs:341](../../crates/dat/src/settings/workers.rs#L341).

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
  participant F as flow/ agent()
  participant R as RemoteExecutor
  participant D as daemon
  participant X as LocalExecutor on worker
  F->>F: executor(ctx) = remote(name), no local --max-jobs permit
  F->>R: images_ready(needed + job_images), stale means HostUnavailable
  F->>F: mcp_prepare (prefetch here), worker_grant if live MCP
  F->>R: sync_refs (if workspace)
  F->>F: save ctx.remote_op (op, job, role, input digest, worker, mcp_grant)
  F->>R: agent_job(spec, op)
  R->>R: ship shell files first (if any)
  R->>R: input over 1 MiB becomes a blob
  R->>R: relay.register(op, grant), spec.worker_mcp = key and servers
  R->>R: jobs semaphore, put_blob if any, open stream.jsonl at offset
  R->>D: start agent_job, follow from OpState.next
  D->>D: take input_blob, proxy_key, checks, turn, claim_job
  D->>D: worker_mcp: forwarder, route, event mcp started
  D->>X: exec.agent_job
  X-->>D: stream lines (token and MCP key redacted) as events
  D-->>R: event line / box / refs_missing
  R->>R: append to data/jobs/JOB/stream.jsonl, save seq and offset
  D-->>R: result Outcome
  R->>R: keep result in .seq until ack, revoke the MCP grant
  R-->>F: Outcome
  F->>R: ack(op), checkpoint: commit_all + fetch_back
```

Before a job, `start_point` syncs the branch start and base; worktrees are made by `prepare_worktree` with `source = None` on the worker. A role with prefetch gets its results in the input; a role with live MCP calls gets a worker grant and calls through the forwarder (next flow). The image check runs before the op is recorded, so a stale worker leaves no op behind; an op already recorded is followed whatever the images are now. Refs: [flow/remote_ops.rs:336](../../crates/dat/src/flow/remote_ops.rs#L336), [flow/job.rs:234](../../crates/dat/src/flow/job.rs#L234), [flow/job.rs:280](../../crates/dat/src/flow/job.rs#L280), [flow/job.rs:322](../../crates/dat/src/flow/job.rs#L322), [remote/executor.rs:126](../../crates/dat/src/worker/remote/executor.rs#L126), [remote/call.rs:230](../../crates/dat/src/worker/remote/call.rs#L230), [daemon/run_op.rs:427](../../crates/dat/src/worker/daemon/run_op.rs#L427).

### MCP call from an agent on a worker

```mermaid
sequenceDiagram
  participant RE as RemoteExecutor (laptop)
  participant Rl as mcp_relay Relay (laptop)
  participant Dm as worker daemon
  participant Ag as agent container (worker)
  participant Fw as dat-mcp-fwd forwarder
  participant Gw as gateway agent_api 127.0.0.1:8782
  participant Up as MCP upstream
  RE->>Rl: register(op, grant): bind_worker_grant, no grant file yet
  RE->>Dm: start agent_job with worker_mcp key and servers
  Dm->>Dm: Routes.follow(op, session), check_worker_mcp
  Dm->>Fw: ensure_forwarder (docker run dat-mcp-fwd-ROOT on dat-agents)
  Dm->>Dm: Routes.add(key to op, servers, laptop session)
  Dm-->>RE: event mcp started
  RE->>Rl: started(op): activate_worker_grant writes the grant file
  Dm->>Ag: exec.agent_job, --mcp-config http://dat-mcp-fwd-ROOT:8080/S
  Ag->>Fw: POST /S, Bearer KEY
  Fw->>Dm: FwdRequest line on data/worker/mcp/fwd.sock
  Dm->>Dm: route by KEY, server in route, slot of 4, live session
  opt body over 1 MiB
    Dm->>Dm: blobs.store for this laptop
  end
  Dm->>RE: mcp_call (req, op, server, headers, body or blob) on the op's connection
  RE->>Rl: spawn off the reader
  Rl->>Rl: op auth, one Authorization equal to the key, server, slot of 4, live and unexpired
  opt request blob
    Rl->>Dm: blob_get with the blob ref (download_blob)
    Dm-->>Rl: chunks, blob taken once
  end
  Rl->>Gw: POST /S, only the grant key and allowed headers, until timeout plus 30 s
  Gw->>Up: grant, limits, tools/call (07-config-chat-mcp.md)
  Up-->>Gw: result
  Gw-->>Rl: status, headers, body up to 16 MiB
  opt reply over 1 MiB
    Rl->>Dm: blob_put (upload_blob)
  end
  Rl->>Dm: mcp_reply (req, status, headers, body or blob) on the same connection
  Dm->>Dm: Routes.reply from the same session only, take the reply blob
  Dm-->>Fw: FwdReply line
  Fw-->>Ag: HTTP answer
  Dm-->>RE: result Outcome, route dropped
  RE->>Rl: revoke(op): grant file and record deleted
```

Failures never resend a call. No route or an unknown key: `REFUSED` (-32003) from the daemon. No live laptop session, a full queue for 5 s, a failed request blob, or the gateway's listener not answering: `NOT_MADE` (-32002). A session that ends after the call left, no reply within 95 s, a gateway send error or a failed reply upload: `OUTCOME_UNKNOWN` (-32001). A reconnecting laptop's `Follow` rebinds the op's routes, so later calls go over the new connection; another laptop's `Follow` takes nothing. A laptop restart restores the grant (`mcp_restore`) before `resume_job`, with the same key and expiry. A stop, a queued job that never started (`UnstartedMcp`), a verdict or a settled error revokes it. The gateway itself refuses an expired or deleted grant. Refs: [remote/executor.rs:149](../../crates/dat/src/worker/remote/executor.rs#L149), [daemon/dispatch.rs:128](../../crates/dat/src/worker/daemon/dispatch.rs#L128), [daemon/run_op.rs:473](../../crates/dat/src/worker/daemon/run_op.rs#L473), [mcp_fwd.rs:253](../../crates/dat/src/worker/mcp_fwd.rs#L253), [remote/conn.rs:189](../../crates/dat/src/worker/remote/conn.rs#L189), [mcp_relay.rs:120](../../crates/dat/src/worker/mcp_relay.rs#L120), [daemon/dispatch.rs:48](../../crates/dat/src/worker/daemon/dispatch.rs#L48), [remote/call.rs:101](../../crates/dat/src/worker/remote/call.rs#L101), [flow/remote_ops.rs:154](../../crates/dat/src/flow/remote_ops.rs#L154).

`dat worker check` runs the same path once: `probe_grant` (live at once, one call), op `mcp_probe`, and a `dat/mcp probe` container on the worker calling the forwarder with `initialize` and `tools/list`. Refs: [cli.rs:453](../../crates/dat/src/worker/cli.rs#L453), [remote/call.rs:124](../../crates/dat/src/worker/remote/call.rs#L124), [daemon/run_op.rs:153](../../crates/dat/src/worker/daemon/run_op.rs#L153).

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
  L --> W["wait_cause: run enters WAITING_HOST"]
  W --> J["probe answers: resume state, settle_op follows op again"]
```

One-connection ops (`call_once`: `sync_code`, `box_files`, `upload_pack`, `mcp_probe`; `Conn::op_once`: `blob_put`, `blob_get`) never resume: a drop is `Transient` and the caller retries with a new op (3 attempts). A dropped caller arms `CancelGuard`, which records a pending cancel. After a `dat serve` restart, `settle_remote` follows an unfinished op via `resume_job` (args `null`, no token), or discards uncommitted work. Daemon restart fails running ops, removes this root's stale containers and allowlists, thaws frozen boxes and stops leftover gates. Refs: [remote/connection.rs:203](../../crates/dat/src/worker/remote/connection.rs#L203), [remote/call.rs:70](../../crates/dat/src/worker/remote/call.rs#L70), [flow/remote_ops.rs:147](../../crates/dat/src/flow/remote_ops.rs#L147), [flow/remote_ops.rs:261](../../crates/dat/src/flow/remote_ops.rs#L261), [daemon/startup.rs:6](../../crates/dat/src/worker/daemon/startup.rs#L6).

### Reaping boxes on workers

`box_keep` groups runs by worker; for each worker with a run not `DONE` or finished within 24 h, the laptop reaper calls `reap(keep)` (60 s timeout). The daemon adds every other laptop's owned keys to `keep`, so a laptop reaps only its own boxes, then drops their staged files and releases ownership. Refs: [flow/serve.rs:9](../../crates/dat/src/flow/serve.rs#L9), [flow/serve.rs:232](../../crates/dat/src/flow/serve.rs#L232), [daemon/run_op.rs:267](../../crates/dat/src/worker/daemon/run_op.rs#L267).

PR review checkouts are not boxes; they are removed by the review cleanup below.

### Placing a run on a worker and waiting for it

The worker side of host choice (states and Inbox: [01-orchestrator.md](01-orchestrator.md)).

```mermaid
flowchart TD
  A["step of a run (handle)"] --> B{"WAITING_HOST?"}
  B -->|yes| WH["waiting_host: probe once a minute"]
  B -->|no| C["resolve_host"]
  C --> C1{"host set, or repo unknown?"}
  C1 -->|no| C2["default_for: repo run_on, profile run_on, local"]
  C2 --> C3["settings lock: check_worker, check_run_key, check_loaded_worker"]
  C3 --> C4["set_host + placed event in one write"]
  C1 -->|yes| D
  C4 --> D{"worker_free state?"}
  D -->|yes| OK["step runs, no worker contact"]
  D -->|no| E{"host is a worker?"}
  E -->|no| OK
  E -->|yes| F["check_run_key, probe 10 s"]
  F -->|VersionMismatch| ESC["escalate"]
  F -->|fails| HU["HostUnavailable unreachable"]
  F -->|ok| G{"op pending?"}
  G -->|yes| OK
  G -->|no| H["images_ready (needed images)"]
  H -->|"stale or unknown"| HU2["HostUnavailable with setup hint"]
  H -->|fresh| OK
  HU --> WT["wait_cause: WAITING_HOST with resume_state"]
  HU2 --> WT
  WH -->|host_ready ok| RS["resume exactly resume_state"]
  WH -->|still down| WH
```

A draining default leaves the host unset and waits. `WorkerLost` from a call also waits (`wait_cause`). The probe is a single handshake without the 15 min reconnect clock, so the two waits never add up. Refs: [flow/hosts.rs:199](../../crates/dat/src/flow/hosts.rs#L199), [flow/hosts.rs:222](../../crates/dat/src/flow/hosts.rs#L222), [flow/hosts.rs:278](../../crates/dat/src/flow/hosts.rs#L278), [host.rs:108](../../crates/dat/src/host.rs#L108), [remote/connection.rs:122](../../crates/dat/src/worker/remote/connection.rs#L122).

### Stale image check

```mermaid
sequenceDiagram
  participant F as flow/ images_ready
  participant R as RemoteExecutor.images_ready
  participant S as stale.rs
  participant D as daemon status
  F->>S: needed(root, profile, repo) plus job_images
  F->>R: images_ready(15 s, needed)
  R->>S: expected (laptop context digests)
  alt no images/ on this laptop
    R-->>F: None (cannot judge)
  else answer younger than 30 s
    R->>R: reuse cached Capacity
  else ask
    R->>D: status id N on the run connection
    D-->>R: capacity id N (labels, checks)
    R->>R: busy refusal: retry once after 1.5 s, else last answer
  end
  R->>S: verdict(expected, cap)
  R->>S: save fresh verdict to images.json
  R-->>F: None, or why (stale needed images, or unknown cause)
  F->>F: Some(why) becomes HostUnavailable
```

`dat worker check` and `status` judge the same way (`stale::judge`, with stale `Image` rows marked failed); `dat hosts` reads `images.json` without contacting the worker. `dat worker setup` rebuilds the images and records the dat/proxy and dat/mcp digests, so the next probe finds the worker ready. Refs: [flow/hosts.rs:256](../../crates/dat/src/flow/hosts.rs#L256), [remote/connection.rs:147](../../crates/dat/src/worker/remote/connection.rs#L147), [stale.rs:75](../../crates/dat/src/worker/stale.rs#L75), [stale.rs:101](../../crates/dat/src/worker/stale.rs#L101), [flow/hosts.rs:69](../../crates/dat/src/flow/hosts.rs#L69).

### PR review on a worker

```mermaid
sequenceDiagram
  participant V as review/ review_context
  participant G as laptop git source
  participant R as RemoteExecutor
  participant D as daemon
  V->>G: fetch_pr, pin refs/dat/KEY/GEN/head, base, since
  V->>V: save pending pass (gen, head, merge_base, since)
  V->>V: drop_stale_op of the previous pass
  V->>R: sync_code wants head, merge_base, since
  R->>D: sync_code (git tunnel)
  V->>V: finish_cleanups of this key on this host
  V->>V: save worktree_intent = host
  V->>R: prepare_worktree detached at head, branch empty
  R->>D: prepare_worktree (commit id checked, nothing fetched)
  D-->>R: worktree path
  V->>V: activate pass, review_pass event
  V->>R: reviewer agent jobs (read-only roles)
```

Diffs for reviewers, posting and the app's Code review pane come from `review_snapshot` on the laptop's pinned commits, so posting and the pane never need the worker. Issue-run `self_review` on a worker reads `head`, `diff` and `changed_files` (`GitOp::ChangedFiles`) through the executor; a big diff comes back as a blob. Refs: [review/mod.rs:197](../../crates/dat/src/review/mod.rs#L197), [flow/remote_ops.rs:186](../../crates/dat/src/flow/remote_ops.rs#L186), [daemon/run_op.rs:224](../../crates/dat/src/worker/daemon/run_op.rs#L224), [review/self_review.rs:6](../../crates/dat/src/review/self_review.rs#L6).

### Review cleanup on a worker

```mermaid
flowchart TD
  A["PR review run reaches DONE"] --> B["cleanup_intent: key, gen, host, worker root, source, op, op_worker"]
  B --> C["state change and cleanup row in one transaction"]
  C --> D["run_cleanups every minute, or a new run of the same key"]
  D --> E{"cleanup turn of the key free?"}
  E -->|"no, loop"| N["skip until next pass"]
  E -->|yes| F["cancel and ack the op on op_worker"]
  F --> G["forget(key) on host"]
  G --> H["drop refs/dat/KEY/GEN on the laptop"]
  H --> I["delete row"]
  F -->|error or 60 s| J["tries + 1, backoff 1 to 30 min"]
  G -->|error or 60 s| J
```

A new run of a reused review key finishes its cleanups on the host first (waiting for the turn, without the 60 s cut), so an old `forget` cannot remove the new checkout. Issue runs keep their worktree at `DONE`. Refs: [flow/cleanup.rs:74](../../crates/dat/src/flow/cleanup.rs#L74), [flow/cleanup.rs:145](../../crates/dat/src/flow/cleanup.rs#L145), [flow/cleanup.rs:232](../../crates/dat/src/flow/cleanup.rs#L232).

## Protocol

All variants of `proto::Msg` ([proto.rs:123](../../crates/dat/src/worker/proto.rs#L123)). Direction: L = laptop, W = worker daemon.

| Message | Dir | Wire shape | Notes |
|---|---|---|---|
| `Hello` | L→W | `{"op":"hello","version":3,"client":"<id>"}` | First line; encoded by hand. |
| `Ok` | W→L | `{"ok":{"version":N,"worker":"<name>"}}` | Handshake reply; mismatch closes after it. |
| `Error` | both | `{"error":"…"}` | Undecodable or unexpected message, failed cancel, line too long. |
| `Start` | L→W | `{"start":{"id","op","args"}}` | Known id is not started twice. |
| `Started` | W→L | `{"started":{"id","status","seq"}}` | `running`/`done`/`failed`/`cancelled`/`abandoned` or `error: …`. |
| `Follow` | L→W | `{"follow":{"id","from_seq"}}` | Max 64 per connection; refusal comes as `result` with `err: "follow refused…"`. |
| `Event` | W→L | `{"event":{"id","seq","data"}}` | `data` kinds: `line`, `box`, `refs_missing`, `tunnel`, `tunnel_error`, `files:"send"`, `blob:"send"`, `mcp:"started"` (an MCP job's container is about to run; the laptop makes its grant live). |
| `Result` | W→L | `{"result":{"id","ok"}}` or `{"result":{"id","err"}}` | Terminal. An `ok` over 1 MiB is `{"$blob":{"id","size","sha256"}}`, fetched with `blob_get`. |
| `Cancel` | L→W | `{"cancel":{"id"}}` | Idempotent. |
| `Ping` / `Pong` | L→W / W→L | `{"ping":n}` / `{"pong":n}` | Laptop pings every 10 s. |
| `Chunk` | both | `{"chunk":{"id","seq","b64","eof"}}` | ≤ 1 MiB decoded; `eof` closes the receiver's input. |
| `Relay` | relay→W, relay→L | `{"relay":{"id","git_protocol"}}` | First line of a relay socket connection. |
| `Status` | L→W | `{"status":{"id",…StatusArgs}}` | Not an op; nothing stored. Sent by `ToolConn` and, for image verdicts, on a `RemoteExecutor` connection. |
| `Capacity` | W→L | `{"capacity":{…Capacity}}` | Echoes `id`; `error` set when refused. |
| `McpCall` | W→L | `{"mcp_call":{"req","op","server","headers","body"}}` or `"blob"` instead of `body` | An agent's MCP request on the op's laptop connection. Not an op event; nothing stored. |
| `McpReply` | L→W | `{"mcp_reply":{"req","status","headers","body"}}` or `"blob"` | Answer on the same connection; accepted only from the session the call went to. |

Ops accepted by `run_op` ([daemon/run_op.rs:136](../../crates/dat/src/worker/daemon/run_op.rs#L136)): `agent_job`, `gate`, `git`, `prepare_worktree`, `restart`, `forget`, `sweep`, `teardown`, `reap`, `sync_code`, `upload_pack`, `box_files`, `blob_put` (args `BlobRef`, bytes as chunks of this op id, result `{"blob": id}`), `blob_get` (args `{"op"}` for a spilled result or `{"blob": BlobRef}` for a blob this worker stored for this laptop, bytes as chunks of this op id, result `{"size"}`), `mcp_probe` (args `{"mcp": WorkerMcp, "server"}`, result `{"tools": n}`).

No `Msg` variant was added in protocol 2; blobs reuse `start`, `event`, `chunk` and `result`. Protocol 3 adds `McpCall` and `McpReply`; their large bodies reuse `blob_put` and `blob_get`.

## Data

Laptop (dat root):

| Path / entry | Written by | Content |
|---|---|---|
| `config/local/<profile>/profile.yaml` `workers:` | `settings::workers_save` | Worker entries. Never in team profiles. |
| `data/workers/<name>/rpc.pid` | `RemoteExecutor::open` | Transport pid. |
| `data/workers/<name>/pending-cancels/<op>` | `cancel_or_defer` | Empty marker until the worker reports the op ended. |
| `data/workers/ops/<op>.seq` | `save_state` | `OpState` JSON: next seq, transcript offset, kept result. |
| `data/workers/<name>/images.json` | `stale::save` | Last known image verdict `{checked_at, stale}`, read by `dat hosts`. |
| `data/workers/<name>/dat-proxy.digest`, `dat-mcp.digest` | `stale::record_prebuilt_digest` (setup) | dat/proxy and dat/mcp context digests the worker was built from. |
| `data/mcp/worker/<id>.json` (0600) | `mcp::worker_grant`, `probe_grant`, relay | Worker grant record with the key; grant file `data/mcp/grants/<key>.json` only while live. See [07-config-chat-mcp.md](07-config-chat-mcp.md). |
| `data/jobs/<job>/stream.jsonl` | `follow_job` | Worker agent lines, as for local jobs. |
| source repo `refs/dat-export/<id>/<sha>` | `tunnel::export` | Temporary, per sync attempt. |
| source repo `refs/dat-incoming/<key>`, `refs/dat/run/<key>` | `fetch_once` | Fetched run branch. |
| source repo `refs/dat/<key>/<gen>/{head,base,since}` | `git::fetch_pr` | Pinned PR review pass; dropped by the review cleanup. |
| DB `issues.ctx` `host`, `host_choice`, `worker`, `host_wait`, `worktree_intent`, `remote_op` (with `worker`, `mcp_grant`), `synced_sha` | `host::set_host`, flow | Placement, wait and resume state. |
| DB `cleanup` `(key, gen, host, root, source, op, op_worker, tries, next_at, error)` | `cleanup_intent` | Pending removal of a finished review's checkout. |
| DB `move_requests` | `move_run` | `dat move` requests, applied between steps. |
| DB events `placed` (`machine`, `reason`), `synced`, `refs_skipped`, `job_lost`, `box_down` (with `worker`), `cleanup_dropped` | flow, settings | |

Worker (worker root):

| Path | Content |
|---|---|
| `data/worker/` (0700) | daemon dir. |
| `data/worker/daemon.sock` (0600), `daemon.lock`, `daemon.pid`, `daemon.log` | daemon process. |
| `data/worker/ops/<id>/{meta.json,status,events.jsonl,result,followed,result.blob}` | op store; `result.blob` only for a spilled result. |
| `data/worker/blobs/<id>`, `<id>.meta`, `<id>.part` | uploaded blobs and stored MCP request bodies (0600), taken once, swept after 1 h. |
| `data/worker/mcp/` (0700), `fwd.sock` (0600) | forwarder socket, mounted `:ro` into the forwarder container. |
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
| container `dat-mcp-fwd-<root id>`, labels `dat.mcp.mode=forward`, `dat.mcp.image=<id>`, `dat.root` | the MCP forwarder, `--restart unless-stopped`. |

## Limits and failure modes

- Protocol version must match exactly (`VERSION = 3`); a mismatch is reported as "update dat on <worker>", never retried, and escalates a run at once instead of waiting.
- `dat` is copied only for the same arch and only to `~/.local/bin/dat` or under the worker root. Worker must be Linux.
- A worker unreachable for 15 min yields `WorkerLost`; the op stays, the run waits in `WAITING_HOST` and follows the op once a probe succeeds. A probe is one handshake within 10 s, once a minute; after `host_wait` (default 15 min) the Inbox asks.
- Daemon restart fails every running op (`WorkerRestarted`); flow redoes the job from the checkpoint up to its transient budget (3).
- Ops unfollowed for 24 h are abandoned; finished ops deleted after 7 days.
- Run keys on workers: ≤ 64 chars, `[A-Za-z0-9_-]` (no dots).
- Repos with `setup_host` cannot run on a worker.
- MCP on a worker: 4 calls in flight per job (both sides), bodies up to 16 MiB either way, over 1 MiB as blobs; the daemon waits 95 s for the laptop, the laptop the server's `timeout_secs` + 30 s. Calls are never resent: a break after a call left gives `OUTCOME_UNKNOWN`. A live MCP job needs a fresh `dat/mcp` on the worker; a forwarder of an older image is replaced only while no route is live. A laptop gateway from an older dat (no 8782) makes worker calls fail with `NOT_MADE` until it is recreated.
- Blobs: 1 MiB inline limit, 256 MiB per blob either way, 4 uploads at once worker-wide (60 s wait for a slot), 600 s per upload; an untaken blob is swept after 1 h. A worker on protocol 1 cannot take blobs.
- Images: a worker whose needed setup images are stale, or whose images cannot be judged (no Docker answer, `docker image inspect` failed), takes no run and no new job. A laptop without `images/` judges nothing. dat/proxy and dat/mcp are judged only when the worker has the laptop's arch. Status answers are reused for 30 s.
- A finished PR review's checkout stays on a worker until the cleanup loop reaches it (backoff up to 30 min); `dat worker rm --drop-cleanup` leaves it there for good.
- Review checkouts on a worker are shallow (history depth 20 by default): reviewers get head, merge base and `since`, nothing older is guaranteed.
- `files:` caps: 1 MiB/file, 200 files, 8 MiB total, 4 shipments at once worker-wide, 60 s per chunk, 120 s per shipment.
- Tunnels: 15 s stall on the worker side, 64 MiB queued / 2 GiB total on the laptop side; fetch timeout 30 min; protocol v0 only.
- Status: 2 answers worker-wide, 1 per connection, 8 s gather; laptop waits 15 s (check 120 s). A new daemon may need up to 90 s to listen.
- `jobs_max` on the worker is reported, not enforced; the laptop's `jobs:` semaphore is the only cap applied.
- Under logind `KillUserProcesses=yes` the daemon dies with the ssh session unless linger is enabled.
- `dat worker setup` keeps the old daemon when an image it judges by fails to build; runs then wait on stale images until a later setup succeeds.
- Box allowlist names carry the root id (`box-<root id>-…`), so on a shared Docker (loopback worker) each root reaps only its own.
- Setup never runs `sudo`; Docker group, Sysbox and the nosuid,nodev mount must be fixed by hand.
- A `command:` transport must not prompt; it runs in its own process group and is killed on timeout.

## Tests

- Unit tests per module (`#[cfg(test)]`): protocol wire format and caps ([proto.rs:380](../../crates/dat/src/worker/proto.rs#L380)); op store durability ([ops.rs:343](../../crates/dat/src/worker/ops.rs#L343)); daemon trust boundary, ownership, tunnels, files, status ([daemon/tests/restart.rs:4](../../crates/dat/src/worker/daemon/tests/restart.rs#L4)–[daemon/tests/update.rs:96](../../crates/dat/src/worker/daemon/tests/update.rs#L96)); reconnect, cancel, resume, code sync, fetch-back, files ([remote/tests/refusals.rs:6](../../crates/dat/src/worker/remote/tests/refusals.rs#L6)–[remote/tests/mcp.rs:365](../../crates/dat/src/worker/remote/tests/mcp.rs#L365)); ToolConn ([client.rs:366](../../crates/dat/src/worker/client.rs#L366)); setup planning and scripts ([setup/tests.rs:4](../../crates/dat/src/worker/setup/tests.rs#L4)); status and doctor ([status/tests.rs:10](../../crates/dat/src/worker/status/tests.rs#L10)); files ([files.rs:278](../../crates/dat/src/worker/files.rs#L278)); images ([images.rs:457](../../crates/dat/src/worker/images.rs#L457)); tunnel ([tunnel.rs:257](../../crates/dat/src/worker/tunnel.rs#L257)); blobs: take once, digest, sweep, restart ([blobs.rs:145](../../crates/dat/src/worker/blobs.rs#L145)), `blob_put` digest and dropped session ([daemon/tests/transfer.rs:34](../../crates/dat/src/worker/daemon/tests/transfer.rs#L34)), detached prepare ([daemon/tests/sessions.rs:90](../../crates/dat/src/worker/daemon/tests/sessions.rs#L90)), big job input and big git result as blobs ([remote/tests/calls.rs:4](../../crates/dat/src/worker/remote/tests/calls.rs#L4), [remote/tests/calls.rs:39](../../crates/dat/src/worker/remote/tests/calls.rs#L39)); stale images: verdict, unknown, needed, proxy digest, kept verdict ([stale.rs:227](../../crates/dat/src/worker/stale.rs#L227)), `images_ready` against a labelled fake docker and a busy worker ([remote/tests/status.rs:85](../../crates/dat/src/worker/remote/tests/status.rs#L85)). Most use an in-process daemon (`daemon::spawn`) with `FakeExecutor`.
- MCP on workers: wire format and hidden secrets ([proto.rs:343](../../crates/dat/src/worker/proto.rs#L343)); `mcp_fwd.rs` routing, refusals, fifth call, lost laptop, own-laptop rebind, blobs both ways, deadline ([mcp_fwd.rs:433](../../crates/dat/src/worker/mcp_fwd.rs#L433)-[mcp_fwd.rs:621](../../crates/dat/src/worker/mcp_fwd.rs#L621)); daemon: probe answer without the key, calls routed to the job's laptop, drop mid-call, follow again, reconnect before the route exists, key blanked everywhere, bad `worker_mcp`, socket refuses an unknown key ([daemon/tests/mcp.rs:37](../../crates/dat/src/worker/daemon/tests/mcp.rs#L37)-[daemon/tests/mcp.rs:195](../../crates/dat/src/worker/daemon/tests/mcp.rs#L195)); laptop relay through a real daemon: probe, call under its grant, revoke on verdict and settled error, stalled blobs end by the deadline, mismatched call refused, exactly the grant's key, big bodies, a silent gateway, queued jobs hold no live grant ([remote/tests/mcp.rs:45](../../crates/dat/src/worker/remote/tests/mcp.rs#L45)-[remote/tests/mcp.rs:272](../../crates/dat/src/worker/remote/tests/mcp.rs#L272)); `dat worker check` probe grants ([cli.rs:934](../../crates/dat/src/worker/cli.rs#L934)-[cli.rs:952](../../crates/dat/src/worker/cli.rs#L952)); dat/mcp needed and judged ([stale.rs:287](../../crates/dat/src/worker/stale.rs#L287), [stale.rs:301](../../crates/dat/src/worker/stale.rs#L301)), its setup context ([setup/tests.rs:130](../../crates/dat/src/worker/setup/tests.rs#L130)); flow: a live MCP role on a worker, a laptop restart keeping the grant, a lost reply never resubmitted, a stop revoking at once, a stale dat/mcp, prefetch-only roles and a big prefetch as a blob ([flow/tests/worker_jobs.rs:104](../../crates/dat/src/flow/tests/worker_jobs.rs#L104)-[flow/tests/worker_jobs.rs:249](../../crates/dat/src/flow/tests/worker_jobs.rs#L249)).
- Flow-level worker tests in `flow/` (`WorkerRun`, e.g. `a_lost_worker_keeps_the_op_and_the_retry_follows_it`, [flow/tests/worker_ops.rs:326](../../crates/dat/src/flow/tests/worker_ops.rs#L326)); an unreachable worker makes the run wait and resume ([flow/tests/worker_wait.rs:20](../../crates/dat/src/flow/tests/worker_wait.rs#L20)), old images make it wait until setup ([flow/tests/worker_wait.rs:176](../../crates/dat/src/flow/tests/worker_wait.rs#L176)), a job checks its own image ([flow/tests/worker_wait.rs:226](../../crates/dat/src/flow/tests/worker_wait.rs#L226)); review passes and cleanups (`a_review_pass_is_pinned_then_checked_out_detached_then_activated` [flow/tests/step.rs:82](../../crates/dat/src/flow/tests/step.rs#L82), `a_key_reused_after_a_stop_finishes_the_old_cleanup_before_its_checkout` [flow/tests/cleanup.rs:212](../../crates/dat/src/flow/tests/cleanup.rs#L212)).
- Process tests: [crates/dat/tests/worker_cli.rs](../../crates/dat/tests/worker_cli.rs) runs the real binary with a fake `docker` on PATH: rpc starts and reuses the daemon, second daemon exits, status/check/setup against a loopback worker, add/drain/rm, `setup-image` from stdin, `setup_builds_images_before_it_restarts_the_daemon` ([worker_cli.rs:374](../../crates/dat/tests/worker_cli.rs#L374)), `images_not_built_from_this_laptop_are_stale_and_the_worker_unavailable` ([worker_cli.rs:515](../../crates/dat/tests/worker_cli.rs#L515)).
- Scripts (opt-in, cost agent jobs or real hosts): [scripts/worker-loopback-e2e.sh](../../scripts/worker-loopback-e2e.sh) (loopback run, pipe and daemon kills), [scripts/worker-review-loopback-e2e.sh](../../scripts/worker-review-loopback-e2e.sh) (`DAT_WORKER_REVIEW_E2E=1`: a PR review on a loopback worker, posting and watch with the daemon killed, incremental second pass, cleanup after merge), [scripts/worker-mcp-loopback-e2e.sh](../../scripts/worker-mcp-loopback-e2e.sh) (`DAT_WORKER_MCP_E2E=1`: prefetch-only role, `dat worker check` MCP row and a live call from a loopback worker to the laptop's gateway, checking the audit, no published port, no key on the worker's disk, no leftover grant), [scripts/worker-setup-acceptance.sh](../../scripts/worker-setup-acceptance.sh) (`DAT_WORKER_SETUP=1`), [scripts/worker-aym-acceptance.sh](../../scripts/worker-aym-acceptance.sh) (`DAT_WORKER_AYM=1`), [scripts/worker-aym-shell-acceptance.sh](../../scripts/worker-aym-shell-acceptance.sh) (`DAT_WORKER_AYM_SHELL=1`).
- App validation parity: `crates/dat/tests/fixtures/workers/cases.json`, run by `app/scripts/workers-check.mjs` and a Rust test.

## Doc drift

- `docs/features/workers.md` flowchart says "start run with --worker or ctx.worker"; the flag is `--on <worker|local>` on `dat start`, `dat start-chat` and `dat review`, and without it `run_on` decides ([cli/mod.rs:118](../../crates/dat/src/cli/mod.rs#L118), [flow/start.rs:64](../../crates/dat/src/flow/start.rs#L64)). The page also has no `run_on`, `WAITING_HOST`, reviews on workers or stale images, and its "rm: refused while unfinished runs use it" misses the `run_on` and pending-cleanup refusals ([settings/workers.rs:292](../../crates/dat/src/settings/workers.rs#L292), [settings/workers.rs:316](../../crates/dat/src/settings/workers.rs#L316)).
- `docs/MANUAL.md` commands table: `dat worker rm` is also refused while a `run_on` names the worker, and changing a worker's `root` is refused while unfinished runs use it, not only for pending cleanups ([settings/workers.rs:275](../../crates/dat/src/settings/workers.rs#L275), [settings/workers.rs:282](../../crates/dat/src/settings/workers.rs#L282)).
- `docs/MANUAL.md` says "Large reviews' inputs and results travel as blobs"; any agent job input or op result over 1 MiB does, issue runs included ([remote/executor.rs:137](../../crates/dat/src/worker/remote/executor.rs#L137), [daemon/dispatch.rs:190](../../crates/dat/src/worker/daemon/dispatch.rs#L190)).
- `worker/mod.rs` doc on `WorkerLost` says Plan 3 turns it into `WAITING_WORKER` and that the run escalates; the run now waits in `WAITING_HOST` via `host::wait_cause` ([mod.rs:89](../../crates/dat/src/worker/mod.rs#L89), [host.rs:108](../../crates/dat/src/host.rs#L108)).
- `profile::Worker::drain` doc says placement honours it in Plan 3; `check_worker` already applies it at enqueue, `dat move` and default placement ([profile/worker.rs:17](../../crates/dat/src/profile/worker.rs#L17), [flow/hosts.rs:85](../../crates/dat/src/flow/hosts.rs#L85)).
