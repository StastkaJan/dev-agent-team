# LAN workers

How a run pinned to another Linux PC runs its agent jobs, gates and box there, over one JSON-lines RPC carried by ssh.

## High level

A LAN worker is a second Linux machine that runs a run's heavy work: agent containers, gates and the
compose box. The laptop keeps everything else: the tracker, `data/state.db`, git credentials, the push
and the PR. The worker gets no clone and no credentials. Code reaches it as git objects through a
tunnel inside the RPC, and the run's commits come back the same way.

The laptop side is `RemoteExecutor`, an implementation of the same `Executor` trait the local
`LocalExecutor` implements (see [01-orchestrator.md](01-orchestrator.md), [02-agent-runtime.md](02-agent-runtime.md)).
`flow.rs` picks it when the run's host is a worker (`ctx.host`, mirrored into `ctx.worker` by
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

Short-lived tool connections (`ToolConn`) serve `dat worker status | check | setup`, `dat doctor`,
`dat stack ls` and the app's Settings → Workers tab. Setup itself also runs plain shell commands over
the owner's ssh login (`setup-labels`, `setup-image`), never over the RPC.

```mermaid
flowchart LR
  subgraph Laptop["Laptop (dat serve / dat CLI)"]
    FL["flow.rs run (host = worker)"] --> RE["RemoteExecutor"]
    FL --> ST["stale.rs image verdict"]
    RE --> ST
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
    D --> BL["blobs data/worker/blobs"]
  end
  RE --> SSH
  TC --> SSH
  SSH --> RPC
  SRC <-->|"git tunnel in RPC chunks"| BARE
```

## Concepts

| Term | Meaning in code |
|---|---|
| Laptop | The machine running `dat serve`; owns the DB and the run. `client_id` = `<hostname>:<root>` ([mod.rs:96](../../crates/dat/src/worker/mod.rs#L96)). |
| Worker | Entry in `workers:` of `config/local/<profile>/profile.yaml`, type `profile::Worker` ([profile.rs:350](../../crates/dat/src/profile.rs#L350)): `ssh`, `root`, `jobs` (default 3), `drain`, `command`. |
| Worker root | dat root on the worker (`--root`). Holds `data/worker/`, `data/worktrees/`, `data/repos/`, `data/jobs/`, `data/boxes/`. No bundle, no profile, no DB. |
| Transport | Process that speaks the RPC on stdio: `ssh … dat worker rpc --root <root>` or a `command:` argv ([profile.rs:486](../../crates/dat/src/profile.rs#L486)). |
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
| Drain | `drain: true`: the worker takes no new runs (`check_worker` returns `HostUnavailable`, so an explicit `--on` fails and a default placement waits); runs already there continue. |
| Host | `host::Host` (`Local` or `Worker(name)`) in `ctx.host`; `local` is reserved and no worker may take it ([host.rs:11](../../crates/dat/src/host.rs#L11)). `set_host` is the only writer of `ctx.worker` ([host.rs:58](../../crates/dat/src/host.rs#L58)). |
| `run_on` | Default host in the local profile or local repos layer; a `Default` run is placed when its repo is known. See [01-orchestrator.md](01-orchestrator.md). |
| `WAITING_HOST` | A run whose worker is unreachable, draining or has stale images; probed once a minute, Inbox after `host_wait`. |
| Blob | Payload over `BLOB_INLINE_MAX` (1 MiB): an upload in `data/worker/blobs/<id>` or a spilled result in `ops/<id>/result.blob`, named by `BlobRef { id, size, sha256 }`. |
| Stale image | A setup image whose `dat.setup` label is not this laptop's context digest (`worker::stale`). |
| Cleanup | A row in the laptop's `cleanup` table: a finished PR review's checkout and refs still to remove on its host. |
| Loopback worker | A worker root on the same machine, reached by `command: [dat, worker, rpc, --root, /tmp/w]`; shares Docker with the laptop. |

## Components

```mermaid
flowchart TB
  subgraph Host["Laptop side"]
    flow["flow.rs (host_ready, settle_op, fetch_back, publish, cleanups)"]
    hostrs["host.rs Host, HostChoice, set_host"]
    review["review.rs review_context, self_review"]
    remote["remote.rs RemoteExecutor + Conn (probe, images_ready, blobs)"]
    staleL["stale.rs verdict, needed, images.json"]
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
    ops["ops.rs OpStore (+ result.blob)"]
    blobsW["blobs.rs Incoming, take, sweep"]
    filesW["files.rs stage, verify_staged, copy_into"]
    imagesW["images.rs build, setup_image"]
    statusW["status.rs gather, capacity, checks"]
    tunnelW["tunnel.rs init_bare, fetch, upload_pack"]
    local["executor LocalExecutor + stack.rs"]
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
```

## Module reference

### mod.rs

Shared error types and identity helpers.

- `RESTARTED` text and `WorkerRestarted` error: an op the daemon failed at startup ([mod.rs:22](../../crates/dat/src/worker/mod.rs#L22), [mod.rs:26](../../crates/dat/src/worker/mod.rs#L26)).
- `VersionMismatch { worker, theirs }`: never retried ([mod.rs:37](../../crates/dat/src/worker/mod.rs#L37)).
- `WorkerLost { worker, secs, last }`: no connection for longer than `Timing::give_up` ([mod.rs:52](../../crates/dat/src/worker/mod.rs#L52)).
- `hostname()` reads `/proc/sys/kernel/hostname` ([mod.rs:66](../../crates/dat/src/worker/mod.rs#L66)).
- `digest()`: FNV-1a 64 as 16 hex digits; used for setup context labels and the workers-file revision ([mod.rs:76](../../crates/dat/src/worker/mod.rs#L76)).
- `version()`: `CARGO_PKG_VERSION+<digest of the binary>`, so a rebuild with the same crate version still counts as different ([mod.rs:87](../../crates/dat/src/worker/mod.rs#L87)).
- `client_id(root)` = `hostname:root` ([mod.rs:96](../../crates/dat/src/worker/mod.rs#L96)).
- `settled_err(e)`: true unless `WorkerLost` or `VersionMismatch`; only then may the laptop forget the op ([mod.rs:102](../../crates/dat/src/worker/mod.rs#L102)).

### proto.rs

Wire format: one JSON object per line, `{"<kind>": …}`; the handshake is `{"op":"hello",…}`.

- `VERSION = 2` (2 added blobs, `GitOp::ChangedFiles`, detached `prepare_worktree`) ([proto.rs:13](../../crates/dat/src/worker/proto.rs#L13)); `BLOB_INLINE_MAX = 1 MiB`, `BLOB_MAX = 256 MiB` ([proto.rs:15](../../crates/dat/src/worker/proto.rs#L15), [proto.rs:17](../../crates/dat/src/worker/proto.rs#L17)); `CHUNK_MAX = 1 MiB`, `LINE_MAX = 4 MiB` ([proto.rs:19](../../crates/dat/src/worker/proto.rs#L19), [proto.rs:21](../../crates/dat/src/worker/proto.rs#L21)).
- `BlobRef { id, size, sha256 }`; `check` wants a `valid_id`, at most 256 MiB, 64 lowercase hex ([proto.rs:25](../../crates/dat/src/worker/proto.rs#L25)). `sha256_hex` ([proto.rs:47](../../crates/dat/src/worker/proto.rs#L47)); `blob_result` wraps as `{"$blob": ref}`, `as_blob_result` reads back only that exact one-key wrapper ([proto.rs:52](../../crates/dat/src/worker/proto.rs#L52), [proto.rs:57](../../crates/dat/src/worker/proto.rs#L57)).
- `enum Msg` ([proto.rs:64](../../crates/dat/src/worker/proto.rs#L64)); see [Protocol](#protocol).
- `Msg::chunk` asserts `len <= CHUNK_MAX`; `chunk_eof` ([proto.rs:124](../../crates/dat/src/worker/proto.rs#L124)).
- `encode` / `decode` ([proto.rs:135](../../crates/dat/src/worker/proto.rs#L135), [proto.rs:142](../../crates/dat/src/worker/proto.rs#L142)); `decode` refuses a hello without a u32 version.
- `unb64` checks the base64 length before decoding ([proto.rs:152](../../crates/dat/src/worker/proto.rs#L152)).
- `read_line_capped` returns `Text`, `TooLong` or `Eof` without buffering past `max` ([proto.rs:179](../../crates/dat/src/worker/proto.rs#L179)). A `TooLong` ends the session/connection.
- `SeqGate::accept`: duplicate seq → `false`, gap → error ([proto.rs:203](../../crates/dat/src/worker/proto.rs#L203)).
- `check_hello_reply`: version mismatch → `VersionMismatch`, returns the worker's own name ([proto.rs:224](../../crates/dat/src/worker/proto.rs#L224)).

### pipe.rs

Thread-based byte pipes; nothing parsed.

- `rpc(root)`: connect to `daemon.sock`, else `start_daemon` and poll up to `DAEMON_START` = 90 s ([pipe.rs:16](../../crates/dat/src/worker/pipe.rs#L16), [pipe.rs:54](../../crates/dat/src/worker/pipe.rs#L54)).
- `relay(socket, id)`: writes a `relay` header line (forwards `GIT_PROTOCOL` if set), then pipes ([pipe.rs:30](../../crates/dat/src/worker/pipe.rs#L30)).
- `start_daemon`: `setsid <exe> --root R worker daemon`, output appended to `data/worker/daemon.log` ([pipe.rs:41](../../crates/dat/src/worker/pipe.rs#L41)). Two pipes may race; the second daemon finds the lock taken and exits. Under logind `KillUserProcesses=yes` the daemon needs `loginctl enable-linger`.
- `pipe_stdio`: stdin→socket on a thread, socket→stdout flushed per read ([pipe.rs:71](../../crates/dat/src/worker/pipe.rs#L71)).

### daemon.rs

Owns all work on a worker. Every value from a laptop is checked here before the executor sees it.

- Constants ([daemon.rs:31](../../crates/dat/src/worker/daemon.rs#L31)–[daemon.rs:111](../../crates/dat/src/worker/daemon.rs#L111)): `OUT_CAP` 256, `HELLO_TIMEOUT` 30 s, `MAX_FOLLOWS` 64 per connection, `TUNNEL_STALL` 15 s, `FILES_WAIT` 60 s, `FILES_DEADLINE` 120 s, `FILES_AT_ONCE` 4, `STATUS_AT_ONCE` 2, `STAGED_STALE` 1 h, `FILES_ORPHANED` 24 h, `BLOB_DEADLINE` 600 s per upload, `BLOBS_AT_ONCE` 4 worker-wide ([daemon.rs:101](../../crates/dat/src/worker/daemon.rs#L101), [daemon.rs:103](../../crates/dat/src/worker/daemon.rs#L103)); `LEFTOVER_GATES_LIMIT` 60 s ([daemon.rs:397](../../crates/dat/src/worker/daemon.rs#L397)).
- `socket_path` = `data/worker/daemon.sock` ([daemon.rs:37](../../crates/dat/src/worker/daemon.rs#L37)).
- `Session` (id, client, outgoing queue, follow and status semaphores) ([daemon.rs:43](../../crates/dat/src/worker/daemon.rs#L43)); `Live` (watch of next seq, task handle) ([daemon.rs:63](../../crates/dat/src/worker/daemon.rs#L63)); `Tunnel` ([daemon.rs:70](../../crates/dat/src/worker/daemon.rs#L70)); `Daemon` ([daemon.rs:133](../../crates/dat/src/worker/daemon.rs#L133)).
- `run(root)`: takes `daemon.lock`, builds `LocalExecutor { boxes: worker_boxes(root), owned_only: true }`, writes `daemon.pid`, `serve`, then an hourly loop: thaw, `ops.cleanup` + `abandon`, `drop_orphaned_files`, `blobs::sweep` ([daemon.rs:286](../../crates/dat/src/worker/daemon.rs#L286), [daemon.rs:310](../../crates/dat/src/worker/daemon.rs#L310)).
- `serve`: dir 0700, `OpStore`, `fail_running`, with host docker: `thaw`, `remove_stale_with`, `stop_crashed_shells`; then `boxshell::reap_leftovers`, `files::sweep_incoming`, `blobs::drop_parts`, `images::sweep_contexts`; bind socket 0600; accept loop ([daemon.rs:216](../../crates/dat/src/worker/daemon.rs#L216), [daemon.rs:240](../../crates/dat/src/worker/daemon.rs#L240)).
- `lock_root` ([daemon.rs:273](../../crates/dat/src/worker/daemon.rs#L273)); `remove_stale_with` removes this root's `dat.job` containers, lost jobs' proxy allowlists, leftover gates ([daemon.rs:345](../../crates/dat/src/worker/daemon.rs#L345)).
- `worker_boxes` / `worker_jobs_max`: the owner's `boxes:` and `jobs_max` in `<root>/config/local/worker/profile.yaml` ([daemon.rs:401](../../crates/dat/src/worker/daemon.rs#L401), [daemon.rs:417](../../crates/dat/src/worker/daemon.rs#L417)). `jobs_max` is only reported.
- `session`: first line must be `hello` (or `relay`) within `HELLO_TIMEOUT`; replies `ok` with its version even on mismatch, then closes ([daemon.rs:558](../../crates/dat/src/worker/daemon.rs#L558)).
- `rpc_loop`: reader dispatches, separate writer drains the queue ([daemon.rs:591](../../crates/dat/src/worker/daemon.rs#L591)); `handle` ([daemon.rs:638](../../crates/dat/src/worker/daemon.rs#L638)).
- `start`: creates the op unless the id exists (idempotent); for `agent_job` the daemon picks the `proxy_key` and claims the job id ([daemon.rs:671](../../crates/dat/src/worker/daemon.rs#L671)). Ops run in `CatchPanic` so a panic becomes a failed op without the payload ([daemon.rs:500](../../crates/dat/src/worker/daemon.rs#L500)). An `Ok` result goes through `spill` first ([daemon.rs:710](../../crates/dat/src/worker/daemon.rs#L710)).
- `spill`: a result over `BLOB_INLINE_MAX` of JSON is written to the op's `result.blob` (refused over 256 MiB) and the op's result becomes `{"$blob": …}` ([daemon.rs:729](../../crates/dat/src/worker/daemon.rs#L729)).
- `emit` appends an event and wakes followers ([daemon.rs:755](../../crates/dat/src/worker/daemon.rs#L755)); `box_sink` wraps stack events as `{"box": kind, "data": …}` ([daemon.rs:772](../../crates/dat/src/worker/daemon.rs#L772)).
- `own_worktree`: path must be a real dir directly in `data/worktrees`, named by a valid key, not `chat`, and claimable by this client ([daemon.rs:780](../../crates/dat/src/worker/daemon.rs#L780)). `turn(key)` ([daemon.rs:794](../../crates/dat/src/worker/daemon.rs#L794)).
- Ownership: `claim` ([daemon.rs:880](../../crates/dat/src/worker/daemon.rs#L880)), `release` ([daemon.rs:895](../../crates/dat/src/worker/daemon.rs#L895)), `claim_job` ([daemon.rs:907](../../crates/dat/src/worker/daemon.rs#L907)), `owners` ([daemon.rs:920](../../crates/dat/src/worker/daemon.rs#L920)).
- `status` (refuse if one in flight on this connection or 2 worker-wide) / `answer_status` ([daemon.rs:947](../../crates/dat/src/worker/daemon.rs#L947), [daemon.rs:971](../../crates/dat/src/worker/daemon.rs#L971)).
- `run_op`: op name dispatch ([daemon.rs:985](../../crates/dat/src/worker/daemon.rs#L985)); see [Daemon request dispatch](#daemon-request-dispatch). `agent_job` with `input_blob` takes the blob (owner and digest checked, then deleted) into `input`; both set is refused ([daemon.rs:991](../../crates/dat/src/worker/daemon.rs#L991)). `git` checks `ChangedFiles { base }` as a commit id ([daemon.rs:1011](../../crates/dat/src/worker/daemon.rs#L1011)). `prepare_worktree` with `detached` wants an empty branch and a commit id ([daemon.rs:1025](../../crates/dat/src/worker/daemon.rs#L1025)).
- `blob_put`: `BlobRef::check`, a `BLOBS_AT_ONCE` slot (60 s wait), `blobs::Incoming`, chunks streamed to disk via `receive_chunks`, `finish` off the runtime; result `{"blob": id}` ([daemon.rs:1093](../../crates/dat/src/worker/daemon.rs#L1093)). `blob_get`: streams op `<op>`'s `result.blob` back with `tunnel::pump_out` on this op's tunnel id; any session may read it by the random op id ([daemon.rs:1106](../../crates/dat/src/worker/daemon.rs#L1106)).
- `check_gate`: key, file manifest, own worktree, drops `repo.source`, refuses `setup_host`, checks `stack.files` vs shipped files, preload image entries, repo image, base sha ([daemon.rs:1124](../../crates/dat/src/worker/daemon.rs#L1124)). `check_shell` for a job's box shell ([daemon.rs:1158](../../crates/dat/src/worker/daemon.rs#L1158)).
- `agent_job`: validates ids, token var, image; refuses laptop `/refs` paths and mounts its own copies (`ref_mounts`, max 256); emits `refs_missing`; redacts the token from lines, error and result ([daemon.rs:1172](../../crates/dat/src/worker/daemon.rs#L1172), [daemon.rs:1206](../../crates/dat/src/worker/daemon.rs#L1206)).
- Tunnels: `relay_session` ([daemon.rs:1222](../../crates/dat/src/worker/daemon.rs#L1222)), `drop_tunnel` ([daemon.rs:1237](../../crates/dat/src/worker/daemon.rs#L1237)), `chunk_in` ([daemon.rs:1251](../../crates/dat/src/worker/daemon.rs#L1251)).
- `sync` (laptop→worker git), `upload_pack` (worker→laptop), `box_files` (takes a `FILES_AT_ONCE` slot, buffers in RAM), `receive_chunks` (shared by `box_files` and `blob_put`: sends the `ask` event, then hands each chunk to a sink; `FILES_WAIT` per chunk, a caller deadline overall, never more than the declared total) ([daemon.rs:1312](../../crates/dat/src/worker/daemon.rs#L1312), [daemon.rs:1361](../../crates/dat/src/worker/daemon.rs#L1361), [daemon.rs:1390](../../crates/dat/src/worker/daemon.rs#L1390), [daemon.rs:1422](../../crates/dat/src/worker/daemon.rs#L1422)).
- `follow` / `follow_inner`: stored events from `from_seq`, then live ones, then the result; touches `followed` ([daemon.rs:1462](../../crates/dat/src/worker/daemon.rs#L1462)).
- `cancel`, `abandon`, `stop` ([daemon.rs:1507](../../crates/dat/src/worker/daemon.rs#L1507)–[daemon.rs:1517](../../crates/dat/src/worker/daemon.rs#L1517)): abort the task (drops the executor future and its containers), write the verdict.

Invariants: op ids and job ids match `[A-Za-z0-9_-]{1,128}`; the daemon never builds images a laptop shipped a Dockerfile for outside `images::build` rules; another laptop's box keys and job ids are refused; tunnels never outlive their session.

### ops.rs

Durable op store `data/worker/ops/<id>/`: `meta.json`, `status`, `events.jsonl`, `result`, `followed`, and `result.blob` for a spilled result (`blob_path`, deleted with the op dir, [ops.rs:130](../../crates/dat/src/worker/ops.rs#L130)). Arguments are never stored.

- `ABANDON_AFTER_SECS` 24 h, `KEEP_SECS` 7 days ([ops.rs:14](../../crates/dat/src/worker/ops.rs#L14)).
- `Status` Running/Done/Failed/Cancelled/Abandoned ([ops.rs:21](../../crates/dat/src/worker/ops.rs#L21)); `Meta { op, created, job, proxy_key }` ([ops.rs:52](../../crates/dat/src/worker/ops.rs#L52)).
- `write_atomic` (tmp + fsync + rename) ([ops.rs:97](../../crates/dat/src/worker/ops.rs#L97)); `valid_id` ([ops.rs:108](../../crates/dat/src/worker/ops.rs#L108)).
- `create` builds `.tmp-<id>` then renames; returns false for a known id ([ops.rs:136](../../crates/dat/src/worker/ops.rs#L136)).
- `recover` cuts a torn last event line ([ops.rs:178](../../crates/dat/src/worker/ops.rs#L178)); `append` refuses after a verdict ([ops.rs:198](../../crates/dat/src/worker/ops.rs#L198)); `EventReader::read_new` waits on a half line ([ops.rs:79](../../crates/dat/src/worker/ops.rs#L79)).
- `finish` writes result then status under one lock; first verdict wins ([ops.rs:220](../../crates/dat/src/worker/ops.rs#L220)).
- `fail_running` at startup → `RESTARTED` ([ops.rs:270](../../crates/dat/src/worker/ops.rs#L270)); `cleanup` deletes old finished ops and their job dirs, returns unfollowed running ops ([ops.rs:286](../../crates/dat/src/worker/ops.rs#L286)).

### blobs.rs

Worker side of blob uploads: `data/worker/blobs/<id>` plus `<id>.meta` (`{owner, size, sha256}`), `<id>.part` while arriving. Spilled results live in the op dir instead (`OpStore::blob_path`).

- `STALE_SECS` 1 h ([blobs.rs:12](../../crates/dat/src/worker/blobs.rs#L12)); `dir` ([blobs.rs:14](../../crates/dat/src/worker/blobs.rs#L14)).
- `Incoming::create`: checks the ref, refuses an id already present, opens `<id>.part` 0600 with `create_new` ([blobs.rs:31](../../crates/dat/src/worker/blobs.rs#L31)); `write` counts and hashes, never past the declared size ([blobs.rs:47](../../crates/dat/src/worker/blobs.rs#L47)); `finish` checks size and digest, fsyncs, renames into place, then writes the meta ([blobs.rs:58](../../crates/dat/src/worker/blobs.rs#L58)). Dropped unfinished, the part is deleted ([blobs.rs:77](../../crates/dat/src/worker/blobs.rs#L77)).
- `take(root, ref, owner)`: meta must exist and name this owner, bytes re-checked, then blob and meta deleted (read once) ([blobs.rs:86](../../crates/dat/src/worker/blobs.rs#L86)).
- `sweep`: hourly, any file older than 1 h ([blobs.rs:105](../../crates/dat/src/worker/blobs.rs#L105)); `drop_parts`: at daemon start, only `.part` files ([blobs.rs:122](../../crates/dat/src/worker/blobs.rs#L122)).

Invariant: a blob is used only complete and digest-checked; ids are random and never carry credentials.

### remote.rs

Laptop side: `RemoteExecutor` implements `Executor` over one connection per worker.

- Timing constants ([remote.rs:31](../../crates/dat/src/worker/remote.rs#L31)–[remote.rs:54](../../crates/dat/src/worker/remote.rs#L54)): `PING_EVERY` 10 s, `SILENCE_LIMIT` 25 s, `WRITE_STALL` 25 s, `HELLO_TIMEOUT` 30 s, `TUNNEL_CAP` 64 chunks, `TUNNEL_BYTES_MAX` 64 MiB queued, `TUNNEL_TOTAL_MAX` 2 GiB per tunnel, `FOLLOWS` 48, `IMAGES_FRESH` 30 s (a status answer reused for image verdicts), `STATUS_RETRY` 1.5 s ([remote.rs:48](../../crates/dat/src/worker/remote.rs#L48), [remote.rs:50](../../crates/dat/src/worker/remote.rs#L50)), `FILES_CHUNK` 256 KiB (also the blob upload chunk).
- `Transport::Command(argv)` ([remote.rs:60](../../crates/dat/src/worker/remote.rs#L60)); `Timing` default 1 s doubling to 30 s, give up after 15 min ([remote.rs:71](../../crates/dat/src/worker/remote.rs#L71)).
- `Conn`: reader, writer (also sends pings), watchdog tasks; dead once any ends ([remote.rs:118](../../crates/dat/src/worker/remote.rs#L118), [remote.rs:138](../../crates/dat/src/worker/remote.rs#L138)). `route` never blocks ([remote.rs:219](../../crates/dat/src/worker/remote.rs#L219)); `tunnel_chunk` / `fail_tunnel` ([remote.rs:244](../../crates/dat/src/worker/remote.rs#L244), [remote.rs:273](../../crates/dat/src/worker/remote.rs#L273)); `kill` removes `rpc.pid` if it is still ours ([remote.rs:302](../../crates/dat/src/worker/remote.rs#L302)); `start_op` ([remote.rs:363](../../crates/dat/src/worker/remote.rs#L363)). `ask_status` sends `status` on the run's own connection and waits for the `capacity` with its id (`Conn.asks`); a busy daemon's refusal is `StatusRefused` ([remote.rs:345](../../crates/dat/src/worker/remote.rs#L345), [remote.rs:375](../../crates/dat/src/worker/remote.rs#L375)).
- `remote_error` maps `WorkerRestarted…` text to the typed error ([remote.rs:384](../../crates/dat/src/worker/remote.rs#L384)).
- `OpState { next, offset, result }` in `data/workers/ops/<op>.seq` ([remote.rs:402](../../crates/dat/src/worker/remote.rs#L402)).
- `CancelGuard`: cancels the op if the caller drops mid-call ([remote.rs:426](../../crates/dat/src/worker/remote.rs#L426)).
- `RemoteExecutor` ([remote.rs:442](../../crates/dat/src/worker/remote.rs#L442)): `jobs` semaphore = worker's `jobs:`; `refs_sent` cache.
- `open` spawns the transport, writes `data/workers/<name>/rpc.pid`, handshakes ([remote.rs:518](../../crates/dat/src/worker/remote.rs#L518)).
- `probe(limit)`: a live connection, or one `open` within `limit` (no backoff, no 15 min give-up clock); used by `WAITING_HOST` ([remote.rs:563](../../crates/dat/src/worker/remote.rs#L563)).
- `images_ready(limit, needed)`: `None` when ready, else the reason. Reuses a status answer younger than `IMAGES_FRESH`; asks once more after `STATUS_RETRY` when refused as busy, else keeps the last answer; saves a fresh verdict for `dat hosts`; only `needed` stale images count; an unknown verdict always blocks ([remote.rs:588](../../crates/dat/src/worker/remote.rs#L588)). `status_once` probes, then `ask_status` ([remote.rs:633](../../crates/dat/src/worker/remote.rs#L633)). `conn` reconnects with backoff, shares the give-up clock, resends pending cancels ([remote.rs:644](../../crates/dat/src/worker/remote.rs#L644)).
- Cancels: `cancel_or_defer` writes `data/workers/<name>/pending-cancels/<op>` and sends; `spawn_cancel` follows with `from_seq = u64::MAX` and clears the file on a result ([remote.rs:728](../../crates/dat/src/worker/remote.rs#L728), [remote.rs:696](../../crates/dat/src/worker/remote.rs#L696)).
- `call_on` (one attempt), `call_inner` (resumes across reconnects), `call`, `call_once` (one connection, `Transient` on drop), `simple` ([remote.rs:780](../../crates/dat/src/worker/remote.rs#L780)–[remote.rs:984](../../crates/dat/src/worker/remote.rs#L984)). Every verdict goes through `inline`, which fetches a `{"$blob": …}` result with `get_blob` ([remote.rs:897](../../crates/dat/src/worker/remote.rs#L897)).
- `put_blob`: up to 3 attempts, each a new blob id and `call_once` `blob_put`; on the `{"blob":"send"}` event a task sends 256 KiB chunks then eof ([remote.rs:905](../../crates/dat/src/worker/remote.rs#L905)). `get_blob`: up to 3 attempts of `blob_get` on a fresh tunnel id, collecting at most `size` bytes within 600 s, checks size and SHA-256 ([remote.rs:949](../../crates/dat/src/worker/remote.rs#L949)).
- `follow_job`: after the `jobs` permit, uploads a big input with `put_blob` and sets `input_blob` (`resume_job` passes none, so a resume never uploads); writes worker lines into `data/jobs/<job>/stream.jsonl`, truncating to the recorded offset on resume; keeps the result until `ack` ([remote.rs:996](../../crates/dat/src/worker/remote.rs#L996)). `agent_job` nulls `spec.input` when its JSON is over `BLOB_INLINE_MAX` ([remote.rs:1388](../../crates/dat/src/worker/remote.rs#L1388)).
- Fetch-back: `fetch_via`, `serve_fetch_back`, `fetch_once` ([remote.rs:1045](../../crates/dat/src/worker/remote.rs#L1045), [remote.rs:1076](../../crates/dat/src/worker/remote.rs#L1076), [remote.rs:1177](../../crates/dat/src/worker/remote.rs#L1177)).
- `ship_files`: 3 attempts, each a new `box_files` op ([remote.rs:1132](../../crates/dat/src/worker/remote.rs#L1132)).
- `forward_box`: only `stack::SINK_KINDS` become laptop events ([remote.rs:1216](../../crates/dat/src/worker/remote.rs#L1216)); `serve_upload_pack` ([remote.rs:1242](../../crates/dat/src/worker/remote.rs#L1242)).
- `impl Executor` ([remote.rs:1273](../../crates/dat/src/worker/remote.rs#L1273)): `sync_code` (3 attempts, per-attempt export refs), `fetch_commits` (3 attempts), `prepare_worktree`, `restart`, `forget`, `agent_job` (ships shell files first), `resume_job` (no args), `ack`, `cancel`, `gate` (ships files first), `git`, `sweep`, `teardown`, `reap`.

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
- `list` ([cli.rs:46](../../crates/dat/src/worker/cli.rs#L46)); `edit` / `edit_with` read-change-save with revision guard, `edit_with` adds `drop_cleanup` to the save ([cli.rs:65](../../crates/dat/src/worker/cli.rs#L65), [cli.rs:69](../../crates/dat/src/worker/cli.rs#L69)); `add`, `rm [--drop-cleanup]`, `drain` ([cli.rs:82](../../crates/dat/src/worker/cli.rs#L82), [cli.rs:92](../../crates/dat/src/worker/cli.rs#L92), [cli.rs:100](../../crates/dat/src/worker/cli.rs#L100)).
- `connection_fix` maps errors to fixes (`ssh-copy-id`, host key, PATH, `setup --restart`) ([cli.rs:108](../../crates/dat/src/worker/cli.rs#L108)).
- `check_rows` (runs `stale::judge` on the answer, so stale `Image` rows fail, [cli.rs:140](../../crates/dat/src/worker/cli.rs#L140)) / `check` / `status` ([cli.rs:127](../../crates/dat/src/worker/cli.rs#L127), [cli.rs:157](../../crates/dat/src/worker/cli.rs#L157), [cli.rs:173](../../crates/dat/src/worker/cli.rs#L173)).

### setup.rs

`dat worker setup <name>`, run on the laptop; also `ustar` and setup contexts.

- `ustar` reproducible tar ([setup.rs:26](../../crates/dat/src/worker/setup.rs#L26)); `proxy_binary` ([setup.rs:56](../../crates/dat/src/worker/setup.rs#L56)); `context_for(image)` from `images/` (`dat/agent-base` now also ships `dat-box`) ([setup.rs:64](../../crates/dat/src/worker/setup.rs#L64)).
- `Labels { docker, images }` and `labels_script`: `dat --root R worker setup-labels` on the worker prints Docker's version and each setup image's `dat.setup` label, read without the daemon ([setup.rs:123](../../crates/dat/src/worker/setup.rs#L123), [setup.rs:142](../../crates/dat/src/worker/setup.rs#L142)).
- `images` (step 3): per `SETUP_IMAGES`, build what is missing or not this laptop's digest (or warn with `--images check`); records the dat/proxy digest it judged by (`stale::record_proxy_digest`). Returns false when an image runs are judged by (`stale::expected`) could not be checked or built ([setup.rs:349](../../crates/dat/src/worker/setup.rs#L349)).
- `shell_quote`, `shell_path` ([setup.rs:84](../../crates/dat/src/worker/setup.rs#L84)).
- Timeouts: shell 60 s, copy 600 s, connect 120 s ([setup.rs:97](../../crates/dat/src/worker/setup.rs#L97)); build 35 min ([setup.rs:624](../../crates/dat/src/worker/setup.rs#L624)).
- `ImageMode { Build, Check }`, `Opts { restart, systemd, images }` ([setup.rs:104](../../crates/dat/src/worker/setup.rs#L104)).
- `probe_script` / `parse_probe` (8 lines) ([setup.rs:166](../../crates/dat/src/worker/setup.rs#L166), [setup.rs:176](../../crates/dat/src/worker/setup.rs#L176)).
- `plan_dat` → `UpToDate | Copy(dest) | Refuse` ([setup.rs:200](../../crates/dat/src/worker/setup.rs#L200)); `daemon_plan` → `Keep | Stop | Warn` ([setup.rs:244](../../crates/dat/src/worker/setup.rs#L244)).
- Scripts: `copy_script`, `stop_daemon_script`, `systemd_unit`, `systemd_script` ([setup.rs:258](../../crates/dat/src/worker/setup.rs#L258)–[setup.rs:276](../../crates/dat/src/worker/setup.rs#L276)). None runs `sudo`.
- `sh` runs a script in the worker's shell with redacted stderr tail ([setup.rs:285](../../crates/dat/src/worker/setup.rs#L285)).
- `run` (steps: shell, dat copy, images, daemon restart only if every judged image built, worker checks, systemd, summary) ([setup.rs:429](../../crates/dat/src/worker/setup.rs#L429)); `run_cli` (text or JSON lines ending `{"done":true,"ok":…}`) ([setup.rs:590](../../crates/dat/src/worker/setup.rs#L590)).
- `build_argv`, `build_on`, `build_with`: pipe a context tar to `dat --root R worker setup-image <image> <digest>` over the owner's shell ([setup.rs:632](../../crates/dat/src/worker/setup.rs#L632)–[setup.rs:650](../../crates/dat/src/worker/setup.rs#L650)).

### status.rs

Status questions and answers; worker doctor.

- Limits: `MAX_REPOS` 64, `MAX_PLAIN` 32, `MAX_AGENT_IMAGES` 16, `PROBE_LIMIT` 5 s, `GATHER_LIMIT` 8 s ([status.rs:32](../../crates/dat/src/worker/status.rs#L32)–[status.rs:43](../../crates/dat/src/worker/status.rs#L43)).
- `StatusArgs`, `RepoNeeds`, `StackNeeds` (all `deny_unknown_fields`) ([status.rs:47](../../crates/dat/src/worker/status.rs#L47)–[status.rs:72](../../crates/dat/src/worker/status.rs#L72)).
- `Capacity`, `BoxLoad`, `MyBox`, `Jobs`, `Runnable`, `Check` ([status.rs:84](../../crates/dat/src/worker/status.rs#L84)–[status.rs:155](../../crates/dat/src/worker/status.rs#L155)).
- `Facts` and `gather` (git, setsid, findmnt, docker version/info/images/ps/image inspect, bounded) ([status.rs:178](../../crates/dat/src/worker/status.rs#L178), [status.rs:277](../../crates/dat/src/worker/status.rs#L277)).
- `check_args` ([status.rs:209](../../crates/dat/src/worker/status.rs#L209)); `runnable` (first missing need) ([status.rs:346](../../crates/dat/src/worker/status.rs#L346)); `checks` doctor rows ([status.rs:394](../../crates/dat/src/worker/status.rs#L394)); `capacity` ([status.rs:433](../../crates/dat/src/worker/status.rs#L433)).
- `gather` returns no labels at all when `docker image inspect` fails, so the laptop reads "unknown", not "unlabelled" ([status.rs:333](../../crates/dat/src/worker/status.rs#L333)).
- Laptop side: `WorkerStatus` with `stale_images` ([status.rs:465](../../crates/dat/src/worker/status.rs#L465)), `judge_images` (applied in `status_all`; `summary` names stale images and the setup fix) ([status.rs:486](../../crates/dat/src/worker/status.rs#L486)), `laptop_needs` (repos with `setup_host` judged locally) ([status.rs:505](../../crates/dat/src/worker/status.rs#L505)), `probe` ([status.rs:565](../../crates/dat/src/worker/status.rs#L565)), `status_all` (parallel JoinSet) ([status.rs:599](../../crates/dat/src/worker/status.rs#L599)), `doctor_rows`, `ls_lines`, `summary` ([status.rs:626](../../crates/dat/src/worker/status.rs#L626)–[status.rs:664](../../crates/dat/src/worker/status.rs#L664)).

Invariant: the answer holds no path outside the worker root and no raw Docker text; other laptops' boxes appear only as counts.

### stale.rs

Laptop side: are a worker's setup images the ones this laptop's `dat worker setup` builds? Each image's `dat.setup` label must equal this laptop's context digest.

- `Verdict { Fresh, Stale(images), Unknown(cause) }` ([stale.rs:22](../../crates/dat/src/worker/stale.rs#L22)).
- `proxy_digest`: `images/proxy/dat-proxy` in the root, else the digest setup last built this worker's dat/proxy from (`data/workers/<name>/dat-proxy.digest`), else the dat-proxy beside this dat ([stale.rs:37](../../crates/dat/src/worker/stale.rs#L37)); `record_proxy_digest` ([stale.rs:50](../../crates/dat/src/worker/stale.rs#L50)).
- `expected`: digest per setup image this laptop can build a context for; empty without `images/` ([stale.rs:59](../../crates/dat/src/worker/stale.rs#L59)).
- `verdict`: no Docker, a timed-out `docker images`, or a present image without labels → `Unknown`; dat/proxy judged only on the laptop's arch; otherwise images whose label differs are `Stale` ([stale.rs:71](../../crates/dat/src/worker/stale.rs#L71)).
- `needed(root, profile, repo)`: `dat/agent-base`, every agent image in `config/agents.yaml`, `dat/proxy`, and `dat/box` + `dat/egress` for a `stack:` repo (any repo when none given) ([stale.rs:95](../../crates/dat/src/worker/stale.rs#L95)); `only` filters a stale list to needed ([stale.rs:112](../../crates/dat/src/worker/stale.rs#L112)).
- `why` / `unknown_why`: the `HostUnavailable` reason text, naming `dat worker setup <name>` ([stale.rs:118](../../crates/dat/src/worker/stale.rs#L118), [stale.rs:124](../../crates/dat/src/worker/stale.rs#L124)).
- `mark` turns present `Image …` check rows of stale images into failures ([stale.rs:129](../../crates/dat/src/worker/stale.rs#L129)); `judge` = verdict + mark + save, used by `dat worker check` and `status` ([stale.rs:141](../../crates/dat/src/worker/stale.rs#L141)).
- `save` / `load`: last known verdict in `data/workers/<name>/images.json` (`Unknown` is never saved), read by `dat hosts` (`flow::hosts_json`) ([stale.rs:166](../../crates/dat/src/worker/stale.rs#L166), [stale.rs:181](../../crates/dat/src/worker/stale.rs#L181)).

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

Test-only doubles: `FakeExecutor` ([testing.rs:58](../../crates/dat/src/worker/testing.rs#L58)), `ScriptedExecutor` ([testing.rs:173](../../crates/dat/src/worker/testing.rs#L173)), raw protocol `Client` ([testing.rs:280](../../crates/dat/src/worker/testing.rs#L280)), `laptop_with_images`, `labelled_docker`, `set_labels` (a fake docker reporting chosen `dat.setup` labels, for stale tests) ([testing.rs:430](../../crates/dat/src/worker/testing.rs#L430)–[testing.rs:454](../../crates/dat/src/worker/testing.rs#L454)), `fake_job`, `shell_job`, `fake_docker_path`, `repo_with_commits`, `test_dat_exe`.

### Outside worker/: pinning and dispatch

Host choice itself (`HostChoice`, `run_on`, `dat move`, `WAITING_HOST` Inbox) is documented in [01-orchestrator.md](01-orchestrator.md); this list is the worker side.

- `Ctx.worker`, `Ctx.host`, `Ctx.host_choice`, `Ctx.host_wait`, `Ctx.remote_op`, `Ctx.synced_sha` ([flow.rs:138](../../crates/dat/src/flow.rs#L138)–[flow.rs:151](../../crates/dat/src/flow.rs#L151)); `RemoteOp` (records its `worker`) ([flow.rs:162](../../crates/dat/src/flow.rs#L162)).
- `host::set_host` (only writer of `ctx.worker`), `HostUnavailable`, `wait_cause` (`HostUnavailable` or `WorkerLost` → wait), `placed_event` ([host.rs:58](../../crates/dat/src/host.rs#L58), [host.rs:95](../../crates/dat/src/host.rs#L95), [host.rs:108](../../crates/dat/src/host.rs#L108), [host.rs:115](../../crates/dat/src/host.rs#L115)).
- `start_run` / `start_run_locked`: every enqueue path, under the settings lock and an IMMEDIATE transaction; an explicit worker is `check_worker`ed against a fresh profile read, the key `check_run_key`ed ([flow.rs:378](../../crates/dat/src/flow.rs#L378), [flow.rs:387](../../crates/dat/src/flow.rs#L387)). `move_run` does the same checks for `dat move` ([flow.rs:416](../../crates/dat/src/flow.rs#L416)).
- `check_worker` (unknown → error, draining → `HostUnavailable`) / `check_run_key` (≤ 64 chars, `valid_id`) ([flow.rs:460](../../crates/dat/src/flow.rs#L460), [flow.rs:476](../../crates/dat/src/flow.rs#L476)).
- `check_remote_repo` refuses `setup_host` ([flow.rs:486](../../crates/dat/src/flow.rs#L486)); MCP and prefetch roles refused on a worker, and each agent job checks its image with `images_ready` ([flow.rs:839](../../crates/dat/src/flow.rs#L839), [flow.rs:845](../../crates/dat/src/flow.rs#L845)).
- `resolve_host` places a `Default` run under the settings lock (`check_loaded_worker`: the worker must match what this serve loaded) ([flow.rs:1653](../../crates/dat/src/flow.rs#L1653)); `check_host` / `host_ready`: skipped in `worker_free` states, else `probe` (10 s) then `images_ready` unless an op is pending ([flow.rs:1702](../../crates/dat/src/flow.rs#L1702), [flow.rs:1712](../../crates/dat/src/flow.rs#L1712), [flow.rs:1737](../../crates/dat/src/flow.rs#L1737)); `waiting_host` ([flow.rs:1750](../../crates/dat/src/flow.rs#L1750)); `worker_free` states ([flow.rs:42](../../crates/dat/src/flow.rs#L42)); `probe_failed` (a `VersionMismatch` escalates, anything else waits) ([flow.rs:55](../../crates/dat/src/flow.rs#L55)).
- `executor(ctx)` and `remote(name)` (one `RemoteExecutor` per worker, cached) ([flow.rs:1927](../../crates/dat/src/flow.rs#L1927)).
- `settle_op`, `settle_remote`, `checkpoint`, `fetch_back`, `start_point`, `sync_refs`, `publish` ([flow.rs:2077](../../crates/dat/src/flow.rs#L2077)–[flow.rs:2298](../../crates/dat/src/flow.rs#L2298)).
- Reviews: `review_context` syncs `head`, `merge_base`, `since` to the worker, then `prepare_review_checkout` (detached) ([review.rs:418](../../crates/dat/src/review.rs#L418), [flow.rs:2107](../../crates/dat/src/flow.rs#L2107)); `self_review` reads head, diff and `changed_files` through the executor ([review.rs:262](../../crates/dat/src/review.rs#L262)).
- Cleanups: `cleanup_intent` (written with the `DONE` state), `finish_cleanups` (cancel op, `forget(key)`, drop pinned refs), `run_cleanups` every minute ([flow.rs:572](../../crates/dat/src/flow.rs#L572), [flow.rs:590](../../crates/dat/src/flow.rs#L590), [flow.rs:657](../../crates/dat/src/flow.rs#L657)).
- `box_keep` and the reaper's per-worker `reap` (60 s timeout) ([flow.rs:500](../../crates/dat/src/flow.rs#L500), [flow.rs:2823](../../crates/dat/src/flow.rs#L2823)).
- `hosts_json` for `dat hosts`: a worker with a saved stale verdict for the needed images gets `unavailable` ([flow.rs:444](../../crates/dat/src/flow.rs#L444)).
- `settings::workers_read` / `workers_save` ([settings.rs:210](../../crates/dat/src/settings.rs#L210), [settings.rs:309](../../crates/dat/src/settings.rs#L309)).
- CLI wiring: `WorkerCmd` ([main.rs:259](../../crates/dat/src/main.rs#L259)); worker-side commands (`daemon`, `rpc`, `relay`, `setup-image`, `setup-labels`) skip bundle/DB and set git worker mode ([main.rs:435](../../crates/dat/src/main.rs#L435)).

### UI (brief)

[app/src/Workers.tsx](../../app/src/Workers.tsx) loads/saves via `settings_action` `workers` / `workers-save`, polls `worker_status` every 30 s while shown, and calls `worker_check` and `worker_setup` (streamed). Commands live in [crates/api/src/cli.rs:107](../../crates/api/src/cli.rs#L107) (see [06-desktop-app.md](06-desktop-app.md)). [app/src/workers.ts](../../app/src/workers.ts) mirrors `Worker::check` and `parse_ssh`; both sides share `crates/dat/tests/fixtures/workers/cases.json`.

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

Only the `workers:` block of `config/local/<profile>/profile.yaml` is rewritten; cleanup rows are dropped after the file write, under the settings lock. Refs: [cli.rs:82](../../crates/dat/src/worker/cli.rs#L82), [settings.rs:309](../../crates/dat/src/settings.rs#L309), [profile.rs:417](../../crates/dat/src/profile.rs#L417).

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
  S12 -->|same| R1["record dat/proxy digest"]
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

Each step emits `{"step","state","detail"}`; build output is `{"log"}`. Images are never built over the RPC: a laptop limited to `dat worker rpc` could otherwise plant `dat/egress`, which runs with host networking. `dat/proxy` is built only for the same arch as the laptop. Images come before the daemon restart, and a failed image keeps the old daemon: a new daemon must never run jobs in old images. Labels are read with `setup-labels` over the shell, not from the daemon that may be about to restart. Refs: [setup.rs:349](../../crates/dat/src/worker/setup.rs#L349), [setup.rs:429](../../crates/dat/src/worker/setup.rs#L429), [images.rs:331](../../crates/dat/src/worker/images.rs#L331).

### RPC framing: handshake, start, follow

```mermaid
sequenceDiagram
  participant L as RemoteExecutor
  participant P as ssh + dat worker rpc
  participant D as daemon
  L->>P: spawn transport
  P->>D: connect daemon.sock (start daemon if absent)
  L->>D: {"op":"hello","version":2,"client":"host:root"}
  D-->>L: {"ok":{"version":2,"worker":"name"}}
  L->>D: {"start":{"id":"a1","op":"git","args":{}}}
  D-->>L: {"started":{"id":"a1","status":"running","seq":0}}
  L->>D: {"follow":{"id":"a1","from_seq":0}}
  D-->>L: {"event":{"id":"a1","seq":0,"data":{}}}
  D-->>L: {"result":{"id":"a1","ok":{}}}
  L->>D: {"ping":7}
  D-->>L: {"pong":7}
```

One JSON object per line, at most `LINE_MAX` (4 MiB). An over-long line ends only that session or connection. A `start` with a known id returns the existing op's state. Refs: [proto.rs:64](../../crates/dat/src/worker/proto.rs#L64), [daemon.rs:558](../../crates/dat/src/worker/daemon.rs#L558), [remote.rs:518](../../crates/dat/src/worker/remote.rs#L518).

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
  R --> A1["agent_job: input_blob taken, ids, token var, image, refs, own_worktree, turn, check_shell, claim_job"]
  R --> A2["gate: check_gate, turn"]
  R --> A3["git / restart: own_worktree, commit ids (ChangedFiles too), turn"]
  R --> A4["prepare_worktree: key, branch or detached commit id, claim, source dropped"]
  R --> A9["blob_put: BlobRef check, slot of 4, Incoming via receive_chunks"]
  R --> A10["blob_get: pump result.blob of the named op"]
  R --> A5["forget / sweep / teardown: claim, drop staged, release"]
  R --> A6["reap: keep plus other laptops keys, drop staged, release"]
  R --> A7["sync_code / upload_pack / box_files: tunnels"]
  R --> A8["unknown op: error"]
```

Op results go through `spill` (over 1 MiB → `result.blob`), then `ops.finish` (Done or Failed), then followers wake. Refs: [daemon.rs:638](../../crates/dat/src/worker/daemon.rs#L638), [daemon.rs:671](../../crates/dat/src/worker/daemon.rs#L671), [daemon.rs:985](../../crates/dat/src/worker/daemon.rs#L985).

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

Wants land as `refs/dat-sync/<sha>` in `data/repos/<repo>` bare repo. A `/refs` sync (`branches` set) goes to the repo's refs copy at depth 1 and sets `refs/remotes/origin/*`; `refs_sent` skips unchanged maps. 3 attempts, each a new op and export id. Refs: [remote.rs:1278](../../crates/dat/src/worker/remote.rs#L1278), [daemon.rs:1312](../../crates/dat/src/worker/daemon.rs#L1312), [flow.rs:2239](../../crates/dat/src/flow.rs#L2239), [flow.rs:2266](../../crates/dat/src/flow.rs#L2266).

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

The laptop caps a tunnel at 64 MiB queued and 2 GiB total. `publish` refuses a sha that does not contain `ctx.base_sha`. Refs: [remote.rs:1045](../../crates/dat/src/worker/remote.rs#L1045), [remote.rs:1177](../../crates/dat/src/worker/remote.rs#L1177), [daemon.rs:1361](../../crates/dat/src/worker/daemon.rs#L1361), [flow.rs:2298](../../crates/dat/src/flow.rs#L2298).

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

Files go only laptop to worker; nothing comes back. Contents never enter op args, events, results or logs. Staged files are dropped on teardown, forget, reap, after 1 h stale without a box, and after 24 h orphaned. Refs: [remote.rs:1132](../../crates/dat/src/worker/remote.rs#L1132), [daemon.rs:1390](../../crates/dat/src/worker/daemon.rs#L1390), [files.rs:165](../../crates/dat/src/worker/files.rs#L165), stack.rs `mount_files` (see [03-stacks-and-boxes.md](03-stacks-and-boxes.md)).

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
  P->>D: call_once blob_put BlobRef (random id, size, sha256)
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

A drop or a bad chunk makes the upload `Transient`; `put_blob` retries up to 3 times with a new id. A dropped `Incoming` deletes its part, a daemon start drops every part, and the hourly sweep drops blobs nobody took within 1 h. A resumed job (`resume_job`) never uploads again. Refs: [remote.rs:1388](../../crates/dat/src/worker/remote.rs#L1388), [remote.rs:905](../../crates/dat/src/worker/remote.rs#L905), [daemon.rs:1093](../../crates/dat/src/worker/daemon.rs#L1093), [daemon.rs:991](../../crates/dat/src/worker/daemon.rs#L991), [blobs.rs:58](../../crates/dat/src/worker/blobs.rs#L58), [blobs.rs:86](../../crates/dat/src/worker/blobs.rs#L86).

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

The blob lives as long as op A (deleted with its dir after 7 days). `get_blob` retries up to 3 times; a worker error is not retried. Refs: [daemon.rs:729](../../crates/dat/src/worker/daemon.rs#L729), [daemon.rs:1106](../../crates/dat/src/worker/daemon.rs#L1106), [remote.rs:897](../../crates/dat/src/worker/remote.rs#L897), [remote.rs:949](../../crates/dat/src/worker/remote.rs#L949).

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

Plain preload images (no context) must already exist on the worker as `<image>:latest`. A context the branch changed is built in the box instead. Refs: [setup.rs:64](../../crates/dat/src/worker/setup.rs#L64), [images.rs:331](../../crates/dat/src/worker/images.rs#L331), [images.rs:393](../../crates/dat/src/worker/images.rs#L393), [stack.rs:566](../../crates/dat/src/stack.rs#L566).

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

A tunnel belongs to the session that started its op; chunks from other sessions are ignored. A stalled or bad chunk fails only that tunnel (`tunnel_error` event, laptop sends `cancel`). Ends with the session. Refs: [daemon.rs:1251](../../crates/dat/src/worker/daemon.rs#L1251), [remote.rs:244](../../crates/dat/src/worker/remote.rs#L244), [tunnel.rs:193](../../crates/dat/src/worker/tunnel.rs#L193).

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

`dat worker status` runs all workers in parallel. Any connect via `dat worker rpc` starts a stopped daemon. `doctor_rows` and `ls_lines` format for `dat doctor` and `dat stack ls`. Refs: [status.rs:565](../../crates/dat/src/worker/status.rs#L565), [daemon.rs:947](../../crates/dat/src/worker/daemon.rs#L947), [cli.rs:127](../../crates/dat/src/worker/cli.rs#L127).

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

`check_worker` returns `HostUnavailable` for a draining worker: an explicit `--on` start fails, a `Default` placement or a step waits in `WAITING_HOST`; runs already placed there continue. `workers_save` refuses to remove a worker that a `run_on` (local profile or repos layer) names. Removing it, or changing its `root`, is refused while any run with `ctx.worker` or `ctx.remote_op.worker` = name is not `DONE`, and while `cleanup` rows have it as `host` or `op_worker`. `--drop-cleanup` (remove only) deletes its cleanup rows, clears ops recorded on it for rows on other hosts, and logs `cleanup_dropped`; the checkouts stay on the worker. `start_run` and `resolve_host` hold the settings lock so a worker cannot be removed between check and placement. Refs: [cli.rs:92](../../crates/dat/src/worker/cli.rs#L92), [cli.rs:100](../../crates/dat/src/worker/cli.rs#L100), [flow.rs:460](../../crates/dat/src/flow.rs#L460), [settings.rs:331](../../crates/dat/src/settings.rs#L331), [settings.rs:337](../../crates/dat/src/settings.rs#L337), [settings.rs:341](../../crates/dat/src/settings.rs#L341), [settings.rs:366](../../crates/dat/src/settings.rs#L366).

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
  F->>F: refuse MCP or prefetch roles
  F->>R: images_ready(needed + role image), stale means HostUnavailable
  F->>R: sync_refs (if workspace)
  F->>F: save ctx.remote_op (op, job, role, input digest, worker)
  F->>R: agent_job(spec, op)
  R->>R: ship shell files first (if any)
  R->>R: input over 1 MiB becomes a blob
  R->>R: jobs semaphore, put_blob if any, open stream.jsonl at offset
  R->>D: start agent_job, follow from OpState.next
  D->>D: take input_blob, proxy_key, checks, turn, claim_job
  D->>X: exec.agent_job
  X-->>D: stream lines (token redacted) as events
  D-->>R: event line / box / refs_missing
  R->>R: append to data/jobs/JOB/stream.jsonl, save seq and offset
  D-->>R: result Outcome
  R->>R: keep result in .seq until ack
  R-->>F: Outcome
  F->>R: ack(op), checkpoint: commit_all + fetch_back
```

Before a job, `start_point` syncs the branch start and base; worktrees are made by `prepare_worktree` with `source = None` on the worker. Roles with MCP or prefetch are refused. The image check runs before the op is recorded, so a stale worker leaves no op behind; an op already recorded is followed whatever the images are now. Refs: [flow.rs:795](../../crates/dat/src/flow.rs#L795), [flow.rs:845](../../crates/dat/src/flow.rs#L845), [flow.rs:884](../../crates/dat/src/flow.rs#L884), [remote.rs:1376](../../crates/dat/src/worker/remote.rs#L1376), [remote.rs:996](../../crates/dat/src/worker/remote.rs#L996), [daemon.rs:1172](../../crates/dat/src/worker/daemon.rs#L1172).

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

`call_once` ops (`sync_code`, `box_files`, `upload_pack`, `blob_put`) never resume: a drop is `Transient` and the caller retries with a new op (3 attempts). A dropped caller arms `CancelGuard`, which records a pending cancel. After a `dat serve` restart, `settle_remote` follows an unfinished op via `resume_job` (args `null`, no token), or discards uncommitted work. Daemon restart fails running ops, removes this root's stale containers and allowlists, thaws frozen boxes and stops leftover gates. Refs: [remote.rs:644](../../crates/dat/src/worker/remote.rs#L644), [remote.rs:827](../../crates/dat/src/worker/remote.rs#L827), [flow.rs:2077](../../crates/dat/src/flow.rs#L2077), [flow.rs:2168](../../crates/dat/src/flow.rs#L2168), [daemon.rs:216](../../crates/dat/src/worker/daemon.rs#L216).

### Reaping boxes on workers

`box_keep` groups runs by worker; for each worker with a run not `DONE` or finished within 24 h, the laptop reaper calls `reap(keep)` (60 s timeout). The daemon adds every other laptop's owned keys to `keep`, so a laptop reaps only its own boxes, then drops their staged files and releases ownership. Refs: [flow.rs:500](../../crates/dat/src/flow.rs#L500), [flow.rs:2823](../../crates/dat/src/flow.rs#L2823), [daemon.rs:1068](../../crates/dat/src/worker/daemon.rs#L1068).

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

A draining default leaves the host unset and waits. `WorkerLost` from a call also waits (`wait_cause`). The probe is a single handshake without the 15 min reconnect clock, so the two waits never add up. Refs: [flow.rs:1653](../../crates/dat/src/flow.rs#L1653), [flow.rs:1712](../../crates/dat/src/flow.rs#L1712), [flow.rs:1750](../../crates/dat/src/flow.rs#L1750), [host.rs:108](../../crates/dat/src/host.rs#L108), [remote.rs:563](../../crates/dat/src/worker/remote.rs#L563).

### Stale image check

```mermaid
sequenceDiagram
  participant F as flow.rs images_ready
  participant R as RemoteExecutor.images_ready
  participant S as stale.rs
  participant D as daemon status
  F->>S: needed(root, profile, repo) plus job image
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

`dat worker check` and `status` judge the same way (`stale::judge`, with stale `Image` rows marked failed); `dat hosts` reads `images.json` without contacting the worker. `dat worker setup` rebuilds the images and records the dat/proxy digest, so the next probe finds the worker ready. Refs: [flow.rs:1737](../../crates/dat/src/flow.rs#L1737), [remote.rs:588](../../crates/dat/src/worker/remote.rs#L588), [stale.rs:71](../../crates/dat/src/worker/stale.rs#L71), [stale.rs:95](../../crates/dat/src/worker/stale.rs#L95), [flow.rs:444](../../crates/dat/src/flow.rs#L444).

### PR review on a worker

```mermaid
sequenceDiagram
  participant V as review.rs review_context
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

Diffs for reviewers, posting and the app's Code review pane come from `review_snapshot` on the laptop's pinned commits, so posting and the pane never need the worker. Issue-run `self_review` on a worker reads `head`, `diff` and `changed_files` (`GitOp::ChangedFiles`) through the executor; a big diff comes back as a blob. Refs: [review.rs:418](../../crates/dat/src/review.rs#L418), [flow.rs:2107](../../crates/dat/src/flow.rs#L2107), [daemon.rs:1025](../../crates/dat/src/worker/daemon.rs#L1025), [review.rs:262](../../crates/dat/src/review.rs#L262).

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

A new run of a reused review key finishes its cleanups on the host first (waiting for the turn, without the 60 s cut), so an old `forget` cannot remove the new checkout. Issue runs keep their worktree at `DONE`. Refs: [flow.rs:572](../../crates/dat/src/flow.rs#L572), [flow.rs:590](../../crates/dat/src/flow.rs#L590), [flow.rs:657](../../crates/dat/src/flow.rs#L657).

## Protocol

All variants of `proto::Msg` ([proto.rs:64](../../crates/dat/src/worker/proto.rs#L64)). Direction: L = laptop, W = worker daemon.

| Message | Dir | Wire shape | Notes |
|---|---|---|---|
| `Hello` | L→W | `{"op":"hello","version":2,"client":"<id>"}` | First line; encoded by hand. |
| `Ok` | W→L | `{"ok":{"version":N,"worker":"<name>"}}` | Handshake reply; mismatch closes after it. |
| `Error` | both | `{"error":"…"}` | Undecodable or unexpected message, failed cancel, line too long. |
| `Start` | L→W | `{"start":{"id","op","args"}}` | Known id is not started twice. |
| `Started` | W→L | `{"started":{"id","status","seq"}}` | `running`/`done`/`failed`/`cancelled`/`abandoned` or `error: …`. |
| `Follow` | L→W | `{"follow":{"id","from_seq"}}` | Max 64 per connection; refusal comes as `result` with `err: "follow refused…"`. |
| `Event` | W→L | `{"event":{"id","seq","data"}}` | `data` kinds: `line`, `box`, `refs_missing`, `tunnel`, `tunnel_error`, `files:"send"`, `blob:"send"`. |
| `Result` | W→L | `{"result":{"id","ok"}}` or `{"result":{"id","err"}}` | Terminal. An `ok` over 1 MiB is `{"$blob":{"id","size","sha256"}}`, fetched with `blob_get`. |
| `Cancel` | L→W | `{"cancel":{"id"}}` | Idempotent. |
| `Ping` / `Pong` | L→W / W→L | `{"ping":n}` / `{"pong":n}` | Laptop pings every 10 s. |
| `Chunk` | both | `{"chunk":{"id","seq","b64","eof"}}` | ≤ 1 MiB decoded; `eof` closes the receiver's input. |
| `Relay` | relay→W, relay→L | `{"relay":{"id","git_protocol"}}` | First line of a relay socket connection. |
| `Status` | L→W | `{"status":{"id",…StatusArgs}}` | Not an op; nothing stored. Sent by `ToolConn` and, for image verdicts, on a `RemoteExecutor` connection. |
| `Capacity` | W→L | `{"capacity":{…Capacity}}` | Echoes `id`; `error` set when refused. |

Ops accepted by `run_op` ([daemon.rs:985](../../crates/dat/src/worker/daemon.rs#L985)): `agent_job`, `gate`, `git`, `prepare_worktree`, `restart`, `forget`, `sweep`, `teardown`, `reap`, `sync_code`, `upload_pack`, `box_files`, `blob_put` (args `BlobRef`, bytes as chunks of this op id, result `{"blob": id}`), `blob_get` (args `{"op"}`, bytes as chunks of this op id, result `{"size"}`).

No `Msg` variant was added in protocol 2; blobs reuse `start`, `event`, `chunk` and `result`.

## Data

Laptop (dat root):

| Path / entry | Written by | Content |
|---|---|---|
| `config/local/<profile>/profile.yaml` `workers:` | `settings::workers_save` | Worker entries. Never in team profiles. |
| `data/workers/<name>/rpc.pid` | `RemoteExecutor::open` | Transport pid. |
| `data/workers/<name>/pending-cancels/<op>` | `cancel_or_defer` | Empty marker until the worker reports the op ended. |
| `data/workers/ops/<op>.seq` | `save_state` | `OpState` JSON: next seq, transcript offset, kept result. |
| `data/workers/<name>/images.json` | `stale::save` | Last known image verdict `{checked_at, stale}`, read by `dat hosts`. |
| `data/workers/<name>/dat-proxy.digest` | `stale::record_proxy_digest` (setup) | dat/proxy context digest the worker was built from. |
| `data/jobs/<job>/stream.jsonl` | `follow_job` | Worker agent lines, as for local jobs. |
| source repo `refs/dat-export/<id>/<sha>` | `tunnel::export` | Temporary, per sync attempt. |
| source repo `refs/dat-incoming/<key>`, `refs/dat/run/<key>` | `fetch_once` | Fetched run branch. |
| source repo `refs/dat/<key>/<gen>/{head,base,since}` | `git::fetch_pr` | Pinned PR review pass; dropped by the review cleanup. |
| DB `issues.ctx` `host`, `host_choice`, `worker`, `host_wait`, `worktree_intent`, `remote_op` (with `worker`), `synced_sha` | `host::set_host`, flow | Placement, wait and resume state. |
| DB `cleanup` `(key, gen, host, root, source, op, op_worker, tries, next_at, error)` | `cleanup_intent` | Pending removal of a finished review's checkout. |
| DB `move_requests` | `move_run` | `dat move` requests, applied between steps. |
| DB events `placed` (`machine`, `reason`), `synced`, `refs_skipped`, `job_lost`, `box_down` (with `worker`), `cleanup_dropped` | flow, settings | |

Worker (worker root):

| Path | Content |
|---|---|
| `data/worker/` (0700) | daemon dir. |
| `data/worker/daemon.sock` (0600), `daemon.lock`, `daemon.pid`, `daemon.log` | daemon process. |
| `data/worker/ops/<id>/{meta.json,status,events.jsonl,result,followed,result.blob}` | op store; `result.blob` only for a spilled result. |
| `data/worker/blobs/<id>`, `<id>.meta`, `<id>.part` | uploaded blobs (0600), taken once, swept after 1 h. |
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

- Protocol version must match exactly (`VERSION = 2`); a mismatch is reported as "update dat on <worker>", never retried, and escalates a run at once instead of waiting.
- `dat` is copied only for the same arch and only to `~/.local/bin/dat` or under the worker root. Worker must be Linux.
- A worker unreachable for 15 min yields `WorkerLost`; the op stays, the run waits in `WAITING_HOST` and follows the op once a probe succeeds. A probe is one handshake within 10 s, once a minute; after `host_wait` (default 15 min) the Inbox asks.
- Daemon restart fails every running op (`WorkerRestarted`); flow redoes the job from the checkpoint up to its transient budget (3).
- Ops unfollowed for 24 h are abandoned; finished ops deleted after 7 days.
- Run keys on workers: ≤ 64 chars, `[A-Za-z0-9_-]` (no dots).
- Repos with `setup_host` and roles using MCP or prefetch cannot run on a worker.
- Blobs: 1 MiB inline limit, 256 MiB per blob either way, 4 uploads at once worker-wide (60 s wait for a slot), 600 s per upload; an untaken blob is swept after 1 h. A worker on protocol 1 cannot take blobs.
- Images: a worker whose needed setup images are stale, or whose images cannot be judged (no Docker answer, `docker image inspect` failed), takes no run and no new job. A laptop without `images/` judges nothing. dat/proxy is judged only when the worker has the laptop's arch. Status answers are reused for 30 s.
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

- Unit tests per module (`#[cfg(test)]`): protocol wire format and caps ([proto.rs:251](../../crates/dat/src/worker/proto.rs#L251)); op store durability ([ops.rs:343](../../crates/dat/src/worker/ops.rs#L343)); daemon trust boundary, ownership, tunnels, files, status ([daemon.rs:1552](../../crates/dat/src/worker/daemon.rs#L1552)–[daemon.rs:2904](../../crates/dat/src/worker/daemon.rs#L2904)); reconnect, cancel, resume, code sync, fetch-back, files ([remote.rs:1687](../../crates/dat/src/worker/remote.rs#L1687)–[remote.rs:2655](../../crates/dat/src/worker/remote.rs#L2655)); ToolConn ([client.rs:342](../../crates/dat/src/worker/client.rs#L342)); setup planning and scripts ([setup.rs:704](../../crates/dat/src/worker/setup.rs#L704)); status and doctor ([status.rs:702](../../crates/dat/src/worker/status.rs#L702)); files ([files.rs:259](../../crates/dat/src/worker/files.rs#L259)); images ([images.rs:455](../../crates/dat/src/worker/images.rs#L455)); tunnel ([tunnel.rs:240](../../crates/dat/src/worker/tunnel.rs#L240)); blobs: take once, digest, sweep, restart ([blobs.rs:132](../../crates/dat/src/worker/blobs.rs#L132)), `blob_put` digest and dropped session ([daemon.rs:2415](../../crates/dat/src/worker/daemon.rs#L2415)), detached prepare ([daemon.rs:1594](../../crates/dat/src/worker/daemon.rs#L1594)), big job input and big git result as blobs ([remote.rs:1617](../../crates/dat/src/worker/remote.rs#L1617), [remote.rs:1652](../../crates/dat/src/worker/remote.rs#L1652)); stale images: verdict, unknown, needed, proxy digest, kept verdict ([stale.rs:188](../../crates/dat/src/worker/stale.rs#L188)), `images_ready` against a labelled fake docker and a busy worker ([remote.rs:1510](../../crates/dat/src/worker/remote.rs#L1510)). Most use an in-process daemon (`daemon::spawn`) with `FakeExecutor`.
- Flow-level worker tests in `flow.rs` (`WorkerRun`, e.g. `a_lost_worker_keeps_the_op_and_the_retry_follows_it`, [flow.rs:5075](../../crates/dat/src/flow.rs#L5075)); an unreachable worker makes the run wait and resume ([flow.rs:5188](../../crates/dat/src/flow.rs#L5188)), old images make it wait until setup ([flow.rs:5224](../../crates/dat/src/flow.rs#L5224)), a job checks its own image ([flow.rs:5274](../../crates/dat/src/flow.rs#L5274)); review passes and cleanups (`a_review_pass_is_pinned_then_checked_out_detached_then_activated` [flow.rs:3142](../../crates/dat/src/flow.rs#L3142), `a_key_reused_after_a_stop_finishes_the_old_cleanup_before_its_checkout` [flow.rs:5558](../../crates/dat/src/flow.rs#L5558)).
- Process tests: [crates/dat/tests/worker_cli.rs](../../crates/dat/tests/worker_cli.rs) runs the real binary with a fake `docker` on PATH: rpc starts and reuses the daemon, second daemon exits, status/check/setup against a loopback worker, add/drain/rm, `setup-image` from stdin, `setup_builds_images_before_it_restarts_the_daemon` ([worker_cli.rs:361](../../crates/dat/tests/worker_cli.rs#L361)), `images_not_built_from_this_laptop_are_stale_and_the_worker_unavailable` ([worker_cli.rs:501](../../crates/dat/tests/worker_cli.rs#L501)).
- Scripts (opt-in, cost agent jobs or real hosts): [scripts/worker-loopback-e2e.sh](../../scripts/worker-loopback-e2e.sh) (loopback run, pipe and daemon kills), [scripts/worker-review-loopback-e2e.sh](../../scripts/worker-review-loopback-e2e.sh) (`DAT_WORKER_REVIEW_E2E=1`: a PR review on a loopback worker, posting and watch with the daemon killed, incremental second pass, cleanup after merge), [scripts/worker-setup-acceptance.sh](../../scripts/worker-setup-acceptance.sh) (`DAT_WORKER_SETUP=1`), [scripts/worker-aym-acceptance.sh](../../scripts/worker-aym-acceptance.sh) (`DAT_WORKER_AYM=1`), [scripts/worker-aym-shell-acceptance.sh](../../scripts/worker-aym-shell-acceptance.sh) (`DAT_WORKER_AYM_SHELL=1`).
- App validation parity: `crates/dat/tests/fixtures/workers/cases.json`, run by `app/scripts/workers-check.mjs` and a Rust test.

## Doc drift

- `docs/features/workers.md` flowchart says "start run with --worker or ctx.worker"; the flag is `--on <worker|local>` on `dat start`, `dat start-chat` and `dat review`, and without it `run_on` decides ([main.rs:146](../../crates/dat/src/main.rs#L146), [flow.rs:378](../../crates/dat/src/flow.rs#L378)). The page also has no `run_on`, `WAITING_HOST`, reviews on workers or stale images, and its "rm: refused while unfinished runs use it" misses the `run_on` and pending-cleanup refusals ([settings.rs:331](../../crates/dat/src/settings.rs#L331), [settings.rs:341](../../crates/dat/src/settings.rs#L341)).
- `docs/MANUAL.md` commands table: `dat worker rm` is also refused while a `run_on` names the worker, and changing a worker's `root` is refused while unfinished runs use it, not only for pending cleanups ([settings.rs:331](../../crates/dat/src/settings.rs#L331), [settings.rs:337](../../crates/dat/src/settings.rs#L337)).
- `docs/MANUAL.md` says "Large reviews' inputs and results travel as blobs"; any agent job input or op result over 1 MiB does, issue runs included ([remote.rs:1388](../../crates/dat/src/worker/remote.rs#L1388), [daemon.rs:729](../../crates/dat/src/worker/daemon.rs#L729)).
- `worker/mod.rs` doc on `WorkerLost` says Plan 3 turns it into `WAITING_WORKER` and that the run escalates; the run now waits in `WAITING_HOST` via `host::wait_cause` ([mod.rs:49](../../crates/dat/src/worker/mod.rs#L49), [host.rs:108](../../crates/dat/src/host.rs#L108)).
- `profile::Worker::drain` doc says placement honours it in Plan 3; `check_worker` already applies it at enqueue, `dat move` and default placement ([profile.rs:359](../../crates/dat/src/profile.rs#L359), [flow.rs:460](../../crates/dat/src/flow.rs#L460)).
