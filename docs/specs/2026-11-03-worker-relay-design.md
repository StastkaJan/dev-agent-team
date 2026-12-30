# Worker relay: paired workers reached from anywhere

Status: draft for review, 2026-11-03. Tracking: #26 (continues #6). Spec A of two; spec
B (org store for workflow packages and skills) is separate. Both use one hosted org service,
`dat-org`; **this spec owns its contract** (§7.5: tokens, scopes, format, storage, CLI, relay
admission), and spec B §5 adds only the store endpoints on top of it. Both specs also share the
worker protocol version registry in §10.4.

Builds on LAN workers (`2026-10-27-lan-workers-design.md`, "the workers spec"), the Android
remote (`2026-10-31-android-remote-design.md`, "the phone spec") and run host selection
(`2026-11-02-run-host-selection-design.md`, "the host spec"). Written against `main` af3c47e,
with the grilling decisions D1-D8 and D17-D23 (2026-11-03) as binding input. §13 maps the
design-review findings to the sections that address them.

## 1. Goal

A worker that the laptop can't reach over SSH (no LAN, no VPN, NAT on both ends, no inbound
ports) runs Flow runs exactly like a LAN worker does today. Both machines only dial out:
the worker keeps a connection to a relay, and the laptop dials the worker through it, or
directly when it can.

- **Transport:** the existing worker RPC (JSON lines, `worker/proto.rs`) runs inside an
  end-to-end Noise channel between the laptop and a new worker-side **connector**. It's
  the same Noise stack as the phone (`crates/remote`), but not the phone's API.
- **Identity:** the worker is paired once with a one-time code, as a phone is. Every operation
  is authorized against the laptop's authenticated static key, never against what the laptop
  says about itself.
- **Relay:** a relay we host is the default. Access is by an org token, and quotas are per org
  and per token. Self-hosting `dat-relay` stays fully supported.
- **Upgrades:** the worker updates itself from signed dat releases. The laptop can ask it to,
  but never sends it code.

**Non-goals for v1:**
- SSH over the relay, a remote shell, or remote setup of a worker. The worker's owner sets
  it up locally (D7).
- Workers owned by third parties, or one worker shared by several mutually distrusting
  orgs (D5).
- More than one controller (laptop root) per worker root, and more than one worker root per
  Unix user on the worker (§5.4). Several laptops on one PC need one Unix user each.
- Rotating a laptop's key in place. Re-pairing (owner on the worker) replaces it (§5.6).
- Rotating a relay token in place. An admin mints a new one and the owner swaps it (§7.5).
- Enforcing monthly byte caps per org. v1 records usage and enforces rooms, splices and rates
  (§7.3).
- `dat remote` (the phone) on the hosted relay. Hosted rooms are for worker connectors, whose
  machine tokens are the only relay credentials (D17). Phones keep using a self-hosted relay.
- Any change to LAN SSH workers (D6). Today's `ssh:`/`command:` entries (both may be set, and
  `command` wins, `profile.rs:421-426`, `:486-488`) stay valid as they are; `paired:` is a third
  kind and excludes both.
- Moving a run between machines, capacity-based placement, and MCP on workers. MCP and
  prefetch roles refuse workers today (`flow.rs:837-840`) and still do. A path change
  (direct ↔ relay) never changes the run's host.
- Agent terminals or chat on workers.
- Email accounts, public sign-up, billing (D3).
- HTTP proxies (`HTTPS_PROXY`/CONNECT) for the relay dial. Outbound WSS on 443 must be allowed.
- Self-update for anything but the `linux-x86_64` tarball install. Release CI builds only
  x86_64 (the tarball, a deb and an rpm, `.github/workflows/release.yml:17-18`, `:60-69`), and
  only the tarball self-updates; deb/rpm installs belong to the package manager.

## 2. Baseline

| Area | Implemented today (af3c47e) | Proposed here | Excluded |
|---|---|---|---|
| Relay | `dat-relay` splices opaque binary WS messages. A room is owned by whoever holds its secret (`/v1/host`), and dialers use `/v1/phone/<room>` (`crates/relay/src/lib.rs:1-16`). It supports an allow-list, a 64 KiB message cap (`MAX_NOISE + 1`, `:39`, `:345-348`) and socket and room caps. | Role-neutral path aliases, token admission (hosted), per-room and per-token byte and rate quotas, active drop on revocation (§7). | Parsing or storing payloads. |
| Phone remote | Noise IK and XXpsk3 pairing, pinned host key, `devices.json`, newest-wins, encrypted ping (`crates/remote/src/noise.rs:300-411`, phone spec §4.4). | The crypto, wire, WS and endpoint code is reused. A purpose prologue separates worker channels from phone channels (§5.1). | The phone's command allowlist or terminals for workers. |
| Worker transport | `ssh … dat worker rpc` pipes stdio to `data/worker/daemon.sock` (`worker/pipe.rs:15-25`). `command:` is any stdio process (`profile.rs:362-365`). | A third kind: `paired:`, an in-process Noise transport (`worker/paired.rs`), beside `Transport::Command` (`worker/remote.rs:60-68`). | Changing `ssh:` and `command:`. |
| Worker identity | `hello.client` is `hostname:root`, which the laptop declares itself (`worker/mod.rs:94-97`). Owners are compared as strings (`worker/daemon.rs:872-915`). Follow, cancel and `blob_get` work by op id from any session (`:1104-1105`). | A principal per session: `key:<id>` (full key hash, §5.1) for paired sessions, set by the connector. Ops, blobs, boxes and jobs are owned by the principal (§5.3). SSH owners keep today's on-disk strings. | Changing the behaviour between SSH sessions. |
| Daemon start | Started by `dat worker rpc` over SSH (`setsid`), or by a systemd user unit from `dat worker setup --systemd`. | The connector unit keeps the worker online without any laptop (§4.1). | Starting it from the laptop. |
| Setup and upgrade | `dat worker setup <name>` runs over the owner's shell. It copies the laptop's `dat` and builds images (`worker/setup.rs:1-6`, `:287`). | `dat worker setup --local` on the worker, and self-update from signed releases (§9). | Setup or upgrade pushed by the laptop over the relay. |
| Reconnect | Durable op ids, `follow` from a seq, pending cancels replayed, git tunnels never resumed (`worker/remote.rs:642-686`, `:864-871`, `:1043`). `WAITING_HOST` (host spec §3.5). | Unchanged. New refusal reasons map onto wait or escalate, and none of them settles an op (§6.5, §8). | Resuming a git or blob transfer from its middle byte. |
| Stop | A user stop saves the run `DONE` at once (`flow.rs:1174`). A worker op's cancel that can't be delivered waits in the pending-cancel file for the next connection (`worker/remote.rs:425-436`, `:686`). | Unchanged; the UI says so (§8). | A "stopping…" state confirmed by the worker. |
| Naming | `dat worker relay` is the git `ext::` pipe (`main.rs:263-270`, `worker/tunnel.rs:1-6`). | It is renamed `dat worker git-pipe` (§10.4). | |

## 3. Decisions

| Topic | Decision |
|---|---|
| Split | Spec A (this) and spec B (store) are independent, except the org service (§7.5) and the worker protocol registry (§10.4) (D1, D17). |
| Who runs the relay | Our hosted relay by default. Self-hosted `dat-relay` keeps working with an allow-list and no tokens (D2). |
| Relay admission | An org token is needed to **own a room** on the hosted relay. Dialing a room needs no token. Admission never grants authority on a worker (D3, D4). |
| Transport | WS, then Noise IK, then the worker RPC byte stream. It is not SSH and not the phone API (D6). |
| Pairing | `dat worker pair` on the worker shows a one-time code. `dat worker add <name> --pair <code>` on the laptop runs XXpsk3, pins the worker's key, and the worker stores the laptop's key (D6). |
| Authorization | Per session, from the authenticated key. Every op, follow, cancel, blob and tunnel is checked against the op's owner principal (D6). |
| Controllers | Exactly one controller key per worker root, and one worker root per Unix user, in v1. Replacing it needs the owner, on the worker (§5.4). |
| Path | Direct first (3 s), then the relay, as the phone does (D6). |
| Who starts what | Two user units: `dat-worker.service` runs the daemon, `dat-worker-connector.service` registers outbound. systemd orders them; the connector never spawns the daemon. The laptop never starts anything there (D8). |
| Framing | One plaintext part kind, `0x03` stream bytes, at most 65 518 bytes per Noise message. The RPC's 4 MiB lines are chunked by the sender as a byte stream (§6.1). |
| Laptop transport | In-process (`Transport::Paired`), not a helper process, so refusals arrive as typed errors (§6.5). |
| Upgrades | The worker pulls signed releases, on by default (D21). The laptop can only name a version it wants. Images are built before the drain, under staging tags. An update drains: no new jobs, applied when idle, and no path kills a running job, the owner's included (D20, D23). Automatic downgrades only to the retained previous release, and only when the current release allows it; a failed update rolls back (D7, §9). |
| Version skew | Judged by protocol **and** setup-image contexts, not by release name. It waits in `WAITING_HOST` while the worker drains and updates ("updating, waiting for N jobs"). An update that can't happen escalates with the exact fix (D7, §9.2, §9.6). |
| Name clash | The git pipe is renamed `git-pipe`. "relay" means only the network relay from now on (D8). |
| Org service | One service, `dat-org` (`crates/org`), run by us, shared with spec B. This spec owns its contract: token record and format, scopes, client storage, CLI and the relay's admission snapshot (§7.5). Laptops hold member tokens (`store`, optionally plus `admin` for an org admin's laptop, D10), workers `relay` machine tokens only; no token holds both (D17). |

## 4. Architecture

```
laptop                                    relay (hosted or own)            worker (owner's PC)
dat serve ─ RemoteExecutor                                                   dat-worker-connector.service
  └ Transport::Paired ──WS──▶ /v1/dial/<room> ═ splice ═ /v1/room/<id> ◀──WS── dat worker connector
      Noise IK (prologue dat-worker/1) ═══════════ end to end ═══════════▶   │ authenticate key
      worker RPC bytes in 0x03 parts                                         │ preamble {"via":…}
                                                                             ▼ connector.sock
  (direct path: ws://<listen>/v1/worker, same Noise, no relay)        dat-worker.service
                                                                      dat worker daemon (daemon.sock, connector.sock)
```

### 4.1 Processes on the worker
- **`dat worker daemon`:** unchanged in role. It owns ops, boxes and tunnels, and runs as
  `dat-worker.service` (the unit `dat worker setup --systemd` already writes).
  It gains a second socket, `data/worker/connector.sock` (0600), the only place it accepts the
  `via` preamble and `admin` (§5.3). `dat worker rpc` (the SSH path) keeps `daemon.sock`.
- **`dat worker connector serve`** (new, `worker/connector.rs`), run as
  `dat-worker-connector.service` with `Wants=` and `After=dat-worker.service`:
  - holds the relay control socket and, optionally, direct listeners;
  - runs the Noise handshakes and checks keys against `data/worker/controllers.json`;
  - opens one `connector.sock` connection per admitted laptop connection and pipes bytes;
  - runs pairing (§5.2), revocation (§5.5) and self-update (§9);
  - serves its own local control socket, `connector-ctl.sock`, for the owner's CLI (§4.3);
  - is a separate process so that it can restart (new token, new relay URL, crash) without
    failing ops. A daemon restart fails running ops (`WorkerRestarted`, workers spec §4.3).
    A connector restart only drops connections, which the laptop resumes.
- **The connector never starts the daemon.** `start_daemon`'s `setsid` doesn't leave the
  caller's cgroup (`worker/pipe.rs:37-40`), so a daemon spawned by the connector would die with
  every `systemctl --user restart dat-worker-connector`, and `dat-worker.service`
  (`Restart=on-failure`, `worker/setup.rs:271-272`) would loop on the taken lock. The connector
  waits for `connector.sock` instead; `Wants=` starts the daemon with it and `After=` orders
  them, and a daemon restart only makes the connector wait again. Run by hand without systemd
  (`connector serve` in a terminal, tests), it also only waits, and the owner starts the
  daemon.
- **One worker root per Unix user** in v1: the unit names (`dat-worker.service`,
  `dat-worker-connector.service`, `dat-worker-update`) and the install layout (§9.3) are per
  user, and `systemd_script` refuses a differing unit (`worker/setup.rs:275-280`).
  `setup --local` refuses a second root for the same user and names the first.
- **Boot:** both are user units, so they start at boot only with `loginctl enable-linger`.
  `dat worker setup --local` checks linger and prints the command; `dat doctor` repeats it.
  The workers spec §4.1 noted the same issue for `setsid` (`worker/pipe.rs:37-40`).

### 4.2 Connection sequence

Worker online (once, then kept up):
1. The connector loads `data/worker/connector.key` (X25519, created 0600; a key of its own,
   never `data/remote/host.key`), `controllers.json` and `relay.json`.
2. It waits until `connector.sock` answers (the daemon is up; it never starts it, §4.1).
3. It binds its direct listeners, if `connector.listen` is set (§10.2).
4. It dials `GET /v1/room` on the relay with `X-Dat-Relay-Secret: <worker room secret>` and,
   on the hosted relay, `Authorization: Bearer <relay token>`. It reconnects with backoff
   (1 s to 30 s) and logs only when the state changes. This is the phone host's
   `relay_loop` (`crates/remote/src/server/mod.rs:637-766`), moved into a reusable
   `crates/remote/src/room.rs` that both `dat remote serve` and the connector use.

Laptop connection (each executor connection and each short `ToolConn`):
1. **Direct:** if the entry has `direct` and it hasn't failed in the last 5 minutes, the laptop
   dials `ws://<direct>/v1/worker` with a 3 s limit for the connect and the handshake together.
2. **Relay:** otherwise, or on failure, it dials `GET /v1/dial/<room>`. The relay sends
   `{"incoming":"<id>"}` on the connector's control socket. The connector dials
   `/v1/room/<id>` with the same headers, and the relay splices the two. The laptop's Noise
   msg1 (under 200 bytes) waits in the relay's early buffer (`MAX_EARLY_MSGS` 4 / 16 KiB,
   `crates/relay/src/lib.rs:62-63`).
3. **Noise IK** with the prologue `dat-worker/1`:
   - msg1 is `[MODE_DEVICE]` plus the laptop's static key and its handshake stamp;
   - the connector's pre-auth gate admits at most 8 handshakes per room and 8 per IP on direct
     listeners;
   - the connector checks the key against `controllers.json` and the stamp against its replay
     window (§5.6);
   - IK msg1 needs no relay token: a dialer gets nothing but a failed handshake unless paired
     (§7.2);
   - an unknown key is closed with 4401 `unknown controller`;
   - msg2 completes the handshake. If the relay spliced the laptop to another machine, msg2
     doesn't decrypt under the pinned key, and the laptop fails with "worker key mismatch"
     (§8).
4. **Connector hello** (JSON part inside Noise):
   - the laptop sends `{"hello":{"proto":4,"release":"0.1.0-alpha.6","images":{"dat/agent-base":"sha256:…",…}}}`.
     `images` is what the laptop already computes to judge a worker: the `dat.setup` digest of
     each setup image it can build a context for (`stale::expected`, `worker/stale.rs:59-69`);
   - the connector compares `proto`, and each named image's digest against the contexts of its
     own current asset root (§9.3), computed the same way (`setup::context_for`,
     `worker/setup.rs:64-80`). `dat/proxy` is judged only when the laptop's arch equals the
     worker's, as `stale::verdict` does (`worker/stale.rs:75-77`);
   - it also reads the `dat.setup` label of each judged **live** tag. If one doesn't match its
     asset root (pruned images, or retagged by another Unix user's worker on the same Docker,
     §5.4), it answers `refuse {kind: images_missing}`: "desk-pc's images don't match its dat
     release; its owner runs `dat worker setup --local` there". So a compatible hello is never
     followed by "images out of date". For a paired entry, `stale::why` (`worker/stale.rs:117-120`)
     names that same command on the worker, not `dat worker setup <name>`, which refuses paired
     workers (§10.1);
   - it answers `{"welcome":{"worker":"desk-pc","release":"…","proto":4,"update":{…}}}` only
     when both match, or else `{"refuse":{"kind":…,"detail":…}}` and closes (§9.2, §9.6);
   - this layer has its own version (`dat-worker/1`), stable across RPC versions, so an old
     worker and a new laptop can always tell each other what's wrong.
5. **Splice into the daemon:**
   - the connector opens `connector.sock` and writes the preamble line
     `{"via":{"principal":"key:<id>","controller":"<name>"}}`, where `<id>` is the SHA-256 hex
     of the laptop's full static public key (§5.1);
   - after that it copies bytes both ways: Noise `0x03` parts ↔ socket bytes;
   - the laptop's `RemoteExecutor` then speaks the RPC exactly as over SSH (`hello`, `start`,
     `follow` …).
6. **Liveness:**
   - encrypted `{"ping":n}`/`{"pong":n}` run between the laptop and the connector every 30 s,
     as JSON parts beside the byte stream;
   - the RPC's own 10 s ping continues inside the stream;
   - relay WS pings are per hop and prove nothing (phone spec §4.4).

### 4.3 Local control: the owner's CLI and the connector
Two local sockets, two servers:
- **`connector.sock`** is the **daemon's** (§4.1). The connector is its client. The owner's CLI
  may also open it for `admin` (§5.3).
- **`data/worker/connector-ctl.sock`** (0600) is the **connector's**. Only the owner's CLI uses
  it. JSON lines, one request per session:

| Request | Sent by | The connector |
|---|---|---|
| `pair_wait {replace}` | `dat worker pair` (after writing `pairing.json`) | Keeps the session open. On a laptop's `pair` it sends `pair_pending {controller, fingerprint}` and waits for `pair_confirm {yes}`. A `no`, or the session closing, refuses that attempt (§5.2 step 4). A laptop's `pair` that arrives while no `pair_wait` session is open is refused ("nobody is confirming on desk-pc"), even with a valid `pairing.json`. |
| `controllers_changed` | `dat worker controllers rm` | Re-reads `controllers.json` and closes, with 4401, every connection whose key is no longer listed (§5.5). |
| `update {to?, allow_downgrade, now}` | `dat worker update` | Starts or supersedes an attempt (§9.4). Answers `{attempt}` or the refusal. |

- **What the CLI does itself:** it edits `controllers.json` and `pairing.json` under the store's
  lock. `dat worker pair` deletes `pairing.json` when it exits, Ctrl-C included, so a code
  never outlives its confirming session. `dat worker update status` and `dat worker
  controllers` only read `update/state.json` and `controllers.json`.
- **Who sends `admin {"cancel_principal": "key:<id>"}`** to the daemon on `connector.sock`
  (skipped with `--keep-ops`): the CLI for `controllers rm`, and for `connector rekey` before it
  restarts the connector; the connector, on its own admin session, for a `pair --replace`
  commit and a laptop's `unpair` (§5.4, §5.5).
- **Changes that need a connector restart:** `connector relay token`, `relay init --force` and
  `connector rekey` write their file, then restart `dat-worker-connector.service` (run by hand,
  they print "restart the connector"). Laptops see a reconnect, and an open update attempt
  resumes (§9.4).
- **Settings the connector re-reads:** the `update:` block of the worker profile (§10.2), at
  each hello and before each update step. No socket message is needed for `update.auto`.
- **Connector not running:** `pair` and `update` fail with "the connector isn't running;
  `systemctl --user start dat-worker-connector`". `controllers rm` still edits the file and
  cancels the ops; the connector reads the file when it starts.

## 5. Identity and authorization

### 5.1 Keys
| Key | Where | Purpose |
|---|---|---|
| Worker static | `<worker root>/data/worker/connector.key` (0600) | Pinned by the laptop at pairing. |
| Laptop (controller) static | `<laptop root>/data/worker/client.key` (0600). One per laptop root, shared by its profiles. | Admitted by the worker at pairing. Moving or renaming the root or machine keeps it. |
| Worker room secret | `<worker root>/data/worker/relay.json` (0600) | Owns the worker's room. Never shared with `dat remote`'s secret: a shared secret makes them replace each other (4409, `docs/relay.md:61-62`). |
| Relay token (hosted only) | `<worker root>/data/worker/relay.json` (0600) | Lets the connector own a room on the hosted relay. A machine token with `relay` scope only (§7.5). |

- **Key identity.** Authorization uses `key:<SHA-256 hex of the full 32-byte public key>`. The
  short `noise::fingerprint` (first 8 bytes, `crates/remote/src/noise.rs:135-145`) is for display
  and the pairing confirmation only, never for a match.

- **Purpose binding.** Several things keep a phone and a worker from being confused:
  - the Noise prologue (`dat-worker/1` for workers; the phone keeps the empty prologue, so
    deployed phones are unaffected);
  - separate key files;
  - a separate code prefix (`dat-worker-pair:v1:`).

  So a phone's pairing code, key or device record never reaches a worker, and a worker
  controller key has no phone or terminal rights on a `dat remote` host.
- **The change in `crates/remote`:** `noise::builder` takes a `Purpose` (phone | worker) that
  sets the prologue. `connect_ik`, `connect_pair` and `accept` thread it through.

### 5.2 Pairing
1. **On the worker, its owner runs `dat worker pair`.** The connector must be running, since
   pairing happens over the network.
   - It writes `data/worker/pairing.json`: a 32-byte secret with a 5-minute expiry. Only one
     pairing is pending at a time.
   - It prints a QR and the text `dat-worker-pair:v1:<base64 {worker_pubkey, secret, exp,
     relay?, room?, direct?, name}>`.
   - It's refused if a controller exists, unless `--replace` (§5.4).
   - It holds a `pair_wait` session on the connector's control socket (§4.3) and stays in the
     foreground until a pairing commits or the code expires. Refusing one attempt (step 4)
     doesn't end it. When it exits (commit, expiry, Ctrl-C) it deletes `pairing.json`, and the
     connector refuses any `pair` while no `pair_wait` session is open (§4.3).
2. **On the laptop, run `dat worker add <name> --pair <code>`**, or paste the code in
   Settings → Workers.
   - Path: direct first, then the relay, with an XXpsk3 handshake (`MODE_PAIR`) and the
     worker prologue.
   - The laptop checks the worker's static key against the code before it sends msg3
     (`noise.rs:341-345`, unchanged).
3. **The laptop sends `{"pair":{"controller":"<hostname>"}}`** and shows "confirm on the
   worker: `<laptop key fingerprint>`".
4. **The owner confirms on the worker.** `dat worker pair` prints the controller name and the
   laptop key's short fingerprint and asks `y/N`. The code travels between two people (Slack,
   email), so whoever redeems it first must not win silently: the owner compares the
   fingerprint with the one the laptop shows. `n`, or no answer before the code expires,
   refuses this attempt; the code stays usable, and the command keeps waiting, until it
   expires.
5. **Commit, on `y`:** the worker stores `{name, pubkey, paired_at, last_seen, last_hs}` in
   `controllers.json`, records the code's secret as used **by that key**, and deletes
   `pairing.json`, all under the store's lock with atomic writes (as
   `crates/remote/src/server/store.rs:58-98`). It replies
   `{"paired":{"worker":"desk-pc","root":"/home/o/dat-worker","release":"…","proto":4}}`, and
   the laptop writes the `paired:` entry into its local layer (§10.1).
- **When the code is consumed:** only at the commit. A handshake that fails (wrong PSK, wrong
  key) consumes nothing; the pre-auth caps (§4.2) and the 5-minute expiry bound guessing.
- **A lost `paired` reply:** the laptop retries with the same code and the same key. Until the
  code expires, the worker answers a retry from the key that used it with the same `paired`
  reply, without asking again. Any other key gets "code used".

`crates/remote/src/server/store.rs` (devices, pairing) becomes generic over the directory and
the record name. `controllers.json` reuses `Device` under that name.

### 5.3 The principal and per-op authorization
- **The principal comes from the connector.** It writes the preamble, and it's the only
  process that writes `via` lines.
  - The daemon accepts `via` only on `connector.sock`, and only as the **first** line of a
    session. After it, the second line must be `hello`. On `daemon.sock` a `via` line is
    refused, so an SSH session piped through `dat worker rpc` (`worker/pipe.rs:15-25`) can't
    claim a `key:` principal.
  - A laptop can't forge it: its bytes start after the preamble. Today the daemon accepts a
    first line of `hello` or the git pipe's `{"relay":…}` and refuses anything else with
    "expected hello" (`worker/daemon.rs:574-583`). From v4, a session that began with a
    preamble accepts only `hello` as its second line, so a `via`, `admin` or `relay` line
    there is refused (new rule).
  - Sessions on `daemon.sock` (`dat worker rpc` over SSH, loopback tests) get an SSH
    principal, written `ssh:<hello.client>` in this spec. It is today's behaviour.
- **On disk, SSH owners stay as they are.** Box owners, job `.owner` files and blob owners
  (`daemon.rs:868-915`, `blobs.rs:86-92`) keep today's raw `hello.client` string for SSH
  principals, so records written by a v2 daemon still match their laptop after the upgrade, and
  a rollback reads what v4 wrote. Paired principals are written `key:<64 hex>`. A `daemon.sock`
  hello whose whole `client` is exactly `key:` followed by 64 lowercase hex digits is refused
  (`forbidden:`), so an SSH session can't name a paired principal's records. Nothing else is
  reserved: an SSH client is `<hostname>:<root>` (`worker/mod.rs:95-97`), so a laptop whose
  hostname is `key` sends `key:/home/alice/dat` and is served as today.
- **Paired sessions ignore `hello.client`.** It is logged and nothing else. `Session.client`
  becomes `key:<id>` (§5.1), so the same records hold the key, not a name.
- **Op records** gain `owner` in `ops/<id>/meta.json` (`worker/ops.rs:51-61`, not
  `deny_unknown_fields`, so the change is additive): `key:<id>` for paired sessions, absent for
  SSH sessions. An op without `owner` (every op a v2 daemon wrote) is an SSH op.

| Message | Today | Rule from v4 |
|---|---|---|
| `start` | Deduplicated by id, any session (`daemon.rs:690-696`). | Between two SSH principals, today's rule stays. An id that exists under a different principal where either side is `key:` is refused with `forbidden`. Otherwise deduplicated as today. |
| `follow`, `cancel`, `blob_get` | Any session, by op id (`daemon.rs:1104-1105`). | Only the op's owner. Between two `ssh:` principals, today's rule stays, so LAN workers are unchanged. A `key:` principal on either side needs an exact match. |
| `blob_put` | Owner is `client`. | Owner is the principal. |
| `chunk` (tunnels) | Bound to the session that opened the tunnel (`daemon.rs:549-556`). | Unchanged, plus the tunnel's op must belong to the principal. |
| `status` | Counts for `client` and the total (`daemon.rs:926-940`). | Counts for the principal. Other principals appear only in totals. |
| Box, worktree and job claims, `reap` | By `client` string. | By principal. |
| MCP routes | None: MCP and prefetch roles never run on workers (`flow.rs:837-840`). | Unchanged. If host spec §6.2 adds them, they are bound to the connection and its principal. |
| `admin` (new, local only) | — | Accepted only as the first line of a `connector.sock` session **without** a preamble: the connector's own control session (`drain`, §9.4, and `cancel_principal` for `pair --replace` and `unpair`), or the owner's CLI (`cancel_principal` for `controllers rm` and `connector rekey`, §4.3, §5.5; `drain {if_idle}` for `setup --local`, §9.3). A drain lasts only as long as the session that set it (§9.4). A paired laptop can never send it, and neither can an SSH session on `daemon.sock`. |
| `pipe` (was `relay`, the git `ext::` end) | First line, local. | Unchanged: local only. The connector never forwards a first line. |
| `start` while the daemon is drained (§9.4) | — (no `start` is refused for capacity today: `jobs_max` is only reported, `worker/status.rs:133`) | Refused with `updating: <version>, waiting for <N> jobs` **before** the op is created, so a retry with the same id is safe. New in v4, for every session kind. |

Refusals carry stable error prefixes. `forbidden:` is an escalation, never a retry. `updating:`
maps to `WorkerUpdating`, a wait (§6.5, §8).

### 5.4 One controller per worker root
- **v1 admits exactly one controller key per worker root, and one worker root per Unix user**
  (§4.1). `controllers.json` is a list, so allowing more controllers later is a policy change,
  not a format change.
- **Why one:**
  - The update request (§9.2) and the worker's box budget need one owner to be unambiguous.
  - The workers spec admits that laptops sharing a worker only "cooperate" (§11a). Per-key
    ownership (§5.3) closes the impersonation part of that, but not fairness, cache volumes
    shared per repo, or `network` choices.
- **Several laptops on one PC:** one Unix user per laptop, each with its own worker root,
  units, connector key and room. They share Docker as the workers spec's §11a already
  describes, and so share image tags: while the two users' workers run different releases,
  each update retags the other's live images (§9.4 step 4), and one of them refuses with
  `images_missing` (§4.2) until both are on the same release. One user's commit can also
  delete `:dat-<version>` tags the other user's worker retains (§9.4 step 6), so that worker's
  automatic rollback finds no images and reports `update_failed` with "manual repair". That is
  a stated limit. Several roots under
  one user (per-root unit names, install pointers and update coordination) is a follow-up
  (§14).
- **Replacing a controller** (a new laptop, a lost one): the owner runs
  `dat worker pair --replace` on the worker. The old controller stays valid until the new
  pairing commits (§5.2 step 5). Then, in the same locked step, the old key is revoked as in
  §5.5 (its connections closed, its ops cancelled). If the new key equals the old one (the
  same laptop re-pairing), nothing is revoked and its ops keep running.
- **Changing the worker's endpoints** (a new room, relay URL or direct address) is not a
  re-pairing. `dat worker pair --endpoints` prints a code without a secret,
  `dat-worker-pair:v1:<base64 {worker_pubkey, relay?, room?, direct?, name}>`, and is allowed
  while a controller exists. `dat worker add <name> --update-endpoints <code>` on the laptop
  checks that `worker_pubkey` equals its pin (else refuses), connects with Noise IK under its
  existing key, and saves the new endpoints only after that succeeds. Nothing on the worker
  changes, and no op is touched.

### 5.5 Revocation
- **On the worker:** `dat worker controllers` lists `{name, fingerprint, paired_at,
  last_seen}`, and `dat worker controllers rm <name>` removes one.
  - The CLI tells the connector (`controllers_changed`, §4.3), which closes that key's
    connections with 4401.
  - The CLI then has the daemon cancel that principal's running ops (`admin
    cancel_principal`), since they hold that laptop's tokens and nobody else may follow them.
    `--keep-ops` leaves them to the 24 h abandonment (`worker/ops.rs:13-14`).
- **On the laptop:** `dat worker rm <name>` (refused while runs use it, as today) also sends a
  best-effort `{"unpair":{}}` over a live connection. The connector removes the key and cancels
  its ops as above.
  Offline, the worker keeps the key until its owner removes it, and `dat worker controllers`
  shows `last_seen`.
- **The relay plays no part.** Revoking a relay token (§7.5) takes a worker offline, but never
  changes who is authorized on it.

### 5.6 Key rotation and replay
- **Laptop key: no in-place rotation in v1.** `client.key` is one per laptop root and shared
  by every paired worker (§5.1), so rotating it on one worker would lock the laptop out of the
  others, and moving op ownership under live sessions has no safe overlap. A suspected
  laptop-key leak is handled on each worker with `dat worker controllers rm` (§5.5); a new key
  is paired with `dat worker pair --replace`. Per-worker keys or a coordinated rotation are a
  follow-up (§14).
- **Worker key: `dat worker connector rekey`** on the worker makes a new key and removes all
  controllers through the §5.5 path, so their ops are cancelled exactly as on
  `controllers rm` (`--keep-ops` applies too). Every laptop re-pairs. That is the only safe
  way, since the laptop's pin is the trust anchor.
- **Room secret: `dat worker connector relay init --force`** gives a new room. The owner then
  prints `dat worker pair --endpoints`, and the laptop runs `dat worker add <name>
  --update-endpoints <code>` (§5.4). No controller changes.
- **Relay token:** `dat worker connector relay token --token-file <f>` replaces the token and
  keeps the room and its secret, so laptops see only a reconnect (§7.5).
- **Replay:**
  - the phone's rule is "stamp strictly newer than the last, newest wins"
    (`server/mod.rs:385-405`);
  - that rule would kill the executor's connection every time a status probe connects, so
    workers don't use it;
  - instead the connector refuses a stamp it has already seen (remembered for 20 minutes), and
    any stamp more than 10 minutes away from the **worker's own clock**. A laptop whose clock
    once jumped ahead isn't locked out after it is corrected; one whose clock is off by more
    than 10 minutes gets "clock skew" (escalate; the fix is NTP);
  - parallel connections from one laptop are allowed.

## 6. Transport details

### 6.1 Framing and fragmentation
- **The relay's cap stays.** Messages and frames are at most `MAX_NOISE + 1` = 65 536 bytes
  (`crates/relay/src/lib.rs:39`, `:345-348`), and the phone's limits don't change.
- **A Noise transport message** is at most 65 535 bytes, so its plaintext is at most
  65 519 (`wire::MAX_PLAIN`). A new part kind joins `crates/remote/src/wire.rs`:

  | Kind | Meaning |
  |---|---|
  | `0x00`/`0x01` | JSON fragment / last fragment, unchanged. Used for the connector layer: hello, ping, pair, unpair. |
  | `0x02` | Terminal data, unchanged. Never accepted by the connector. |
  | `0x03` | Raw bytes of the worker RPC stream, 1 to 65 518 bytes, in order. EOF is a JSON `{"eof":true}`, and the half-close is passed on as `shutdown(Write)`. |

- **The RPC is a byte stream, not messages.** A 4 MiB `LINE_MAX` line
  (`worker/proto.rs:21`) simply spans about 64 parts. Nothing reassembles lines below the
  RPC: the existing `read_line_capped` does it, with its cap. A 64 KiB git pump chunk
  (`tunnel.rs:17`) is about 87 KiB as base64 plus its envelope, so it takes two parts.
- **Memory is bounded per connection:**
  - one Noise message buffer each way;
  - the connector's queue toward the daemon (8 MiB, §6.2);
  - the laptop's duplex buffer (1 MiB);
  - JSON fragments are capped by `wire::MAX_JSON` (16 MiB), but the connector layer refuses any
    JSON message over 64 KiB.
- **The connector layer's JSON messages** are `hello`/`welcome`/`refuse`, `ping`/`pong`, `eof`,
  `pair`/`paired` and `unpair`. There is no `rekey` (§5.6).

### 6.2 Bandwidth, backpressure and timeouts
- **Backpressure is end to end through TCP.** Each side reads a Noise message only after
  writing the previous one onward. A slow daemon slows the relay leg, which slows the laptop.
- **The relay's 10 s write timeout** (`WRITE_TIMEOUT`, `lib.rs:58`) ends a pair whose reader
  stalls. To keep short daemon stalls (a tunnel queue full, `remote.rs:39`) from tripping it,
  the connector queues up to 8 MiB per session toward the daemon before it stops reading the
  relay leg. Past that the pair closes, and the normal reconnect resumes (§8).
- **Laptop write deadline:**
  - `WRITE_STALL` (25 s, `remote.rs:35`) assumes a LAN;
  - over a paired transport, one line's deadline is `max(25 s, len / 64 KiB/s)`;
  - with `BLOB_INLINE_MAX` at 1 MiB, ordinary lines stay under 25 s down to about 400 kbit/s.
- **Absolute transfer deadlines scale with size on paired sessions.** Today three deadlines
  are fixed for a LAN: the daemon's `BLOB_DEADLINE` (600 s for a whole blob upload,
  `worker/daemon.rs:101`, `:1100`), its `FILES_DEADLINE` (120 s for a `files:` shipment
  including the wait for its key's turn, `:96`, `:1400-1405`), and the laptop's 600 s blob
  collector (`worker/remote.rs:969`). At the 1 Mbit/s floor a 256 MiB blob, sent as about
  341 MiB of base64, takes about 48 minutes. On a `key:` principal (the daemon knows it from
  the preamble) and on a paired transport (the laptop knows it), each becomes
  `max(today's value, encoded_bytes / 64 KiB/s)`, where `encoded_bytes` is the base64 size
  (4/3 of the raw size) and 64 KiB/s is half the floor. The turn wait in `FILES_DEADLINE` keeps
  its own 120 s. A 256 MiB blob gets about 91 minutes. SSH sessions keep today's constants.
- **Retries stay as today.** The laptop's uploaders try again (at most 3 attempts) only on a
  `Transient` error, a dropped connection or tunnel (`worker/remote.rs:935-942`, `:1161-1166`).
  A worker refusal, a missed deadline and a slot timeout are final for that transfer
  (`worker/daemon.rs:1097-1100`, `:1441-1444`), and the op fails explicitly. So a transfer that
  the worker ends with its receive deadline or a slot timeout fails on that first failure. A
  slow link can also drop the connection or stall a write, which stays `Transient` and may use
  all three attempts; v1 promises no single-attempt failure below the floor.
- **Slot waits scale too.** A scaled upload holds its `BLOBS_AT_ONCE` or `FILES_AT_ONCE` slot
  for up to the deadline above, while a further upload waits only `FILES_WAIT` (60 s,
  `worker/daemon.rs:93`, `:1097`, `:1397`) for a slot. A slot is held past the receive: a blob
  holder still finishes the file (`:1101`), and a `box_files` holder then waits up to 120 s for
  its key's turn and stages to disk with the slot held (`:1404-1414`). On `key:` sessions a
  waiting upload therefore waits until the latest **slot lifetime** among the holders: each
  holder's receive deadline, plus 120 s for a `box_files` holder's turn, plus 60 s for local
  finishing or staging (at least 60 s in all). Parallel runs on a slow link queue instead of
  failing with "try again later". **Stated limit:** finishing and staging are local disk work
  with no timer of their own; a holder still in them past that bound makes the waiter fail
  "try again later", as today.
- **Liveness counts bytes, not lines.**
  - `SILENCE_LIMIT` (25 s, `remote.rs:33`) counts complete lines. One 1 MiB line on a slow
    link could exceed that while bytes keep arriving.
  - So on a paired transport the watchdog reads `Secure::last_decrypted()`
    (`noise.rs:207`): any authenticated message from the far end proves it is alive.
  - A relay that answers WS pings can't fake that.
- **Fairness:**
  - one connection is one ordered byte stream, so a tunnel's queued chunks
    (`TUNNEL_CAP` 64 × 64 KiB) can delay an RPC `pong` by seconds on a slow link. The byte
    liveness above makes that harmless.
  - Short-lived `ToolConn`s (status, check, probes) keep their own connections (`worker/client.rs:1-5`).
    Over the relay they are separate splices and TCP flows, so a bulk transfer can't starve
    them.
  - That is deliberate. v1 doesn't multiplex probes onto the executor connection.
  - **Accepted limit:** separate splices still share the room's token bucket (§7.3) and the
    worker's uplink, so on a saturated link a probe can wait behind a bulk transfer. v1
    promises no probe latency bound; the byte liveness keeps that from looking like an
    outage.
- **Connection budget per laptop and worker:** one executor connection plus at most three
  `ToolConn`s at once (status poll, probe, check). That is at most 4 splices per room, under
  the relay's 8 pending per room. The laptop holds 4 sockets per worker against the relay's
  per-IP cap of 32, so up to 8 relay workers per laptop NAT. Room owners on the hosted relay
  are counted per token, not per IP (§7.3).
- **Supported envelope.** These numbers are published in `docs/features/workers.md`, and
  anything beyond them fails explicitly.
  - **Floor:** 1 Mbit/s each way and 300 ms RTT.
  - **First code sync:** up to about 500 MiB of pack at 5 Mbit/s or more, inside the 30 min
    `FETCH_TIMEOUT` (`tunnel.rs:18`).
  - **Blobs:** up to `BLOB_MAX`, 256 MiB, with the size-scaled deadlines above.
  - **Tunnel cap:** 2 GiB per tunnel (`remote.rs:45`), unchanged.
  - **First sync on a slow link:** the run's history depth (`stack.history_depth`, default 20)
    is the knob.

### 6.3 Direct first, relay fallback
- **The direct path** is the connector's own listener: the same WS, Noise and prologue, on
  `connector.listen` (LAN or tailnet address). It is never SSH. An entry with `ssh:` stays an
  SSH worker.
- **Per connection:**
  - direct first, with 3 s for the connect and handshake (`endpoint::DIRECT_TIMEOUT`);
  - then the relay, also when direct connects but the handshake fails (another machine at that
    address);
  - a failed direct attempt is skipped for 5 minutes, so the frequent reconnects and probes of
    a laptop away from home don't each pay 3 s;
  - this reuses `crates/remote/src/endpoint.rs::connect`.
- **No migration mid-connection.** A connection stays on its path until it drops. The next one
  may take the other path. Ops resume on the new path by op id and seq. The run's host never
  changes.
- **`via` and RTT** are reported in `dat worker status` and in Settings → Workers.

### 6.4 Relay path naming
`dat-relay` gains role-neutral aliases. The old phone paths stay forever, and both families
reach the same code:

| New | Old (kept) | Who |
|---|---|---|
| `GET /v1/room` | `GET /v1/host` | room owner's control socket (worker connector, or `dat remote serve`) |
| `GET /v1/room/<id>` | `GET /v1/host/<id>` | room owner's data socket |
| `GET /v1/dial/<room>` | `GET /v1/phone/<room>` | dialer (laptop, or phone) |

- **Purpose-blind:** the relay doesn't know or care whether a room is a phone host or a
  worker.
- **New code uses the new paths.** `docs/relay.md` is rewritten in owner and dialer terms.

### 6.5 Laptop side in code
- **`worker/paired.rs`:** `open(name, &Paired, &Keypair) -> Result<(BoxRead, BoxWrite,
  Via)>`.
  - It dials, handshakes and exchanges the connector hello.
  - It spawns a pump task between a `tokio::io::duplex` and the `Secure` link, and returns
    the duplex halves.
  - Dropping them ends the pump and closes the WS.
- **`Transport::Paired(Paired)`** in `worker/remote.rs:60` gives `RemoteExecutor` its halves
  from `open`. `ToolConn::connect` (`client.rs:137`) uses `ToolConn::over` (`:196`) for
  paired entries. There's no child process and no pid file.
- **Typed errors and the op they leave behind.** Today two functions decide what an error
  means: `RemoteExecutor::conn` retries every opening error until `give_up` and then returns
  `WorkerLost`, except `VersionMismatch`, which it returns at once (`worker/remote.rs:644-680`);
  and `settled_err` (`worker/mod.rs:100-104`) calls every error except `WorkerLost` and
  `VersionMismatch` a verdict, after which Flow records it and forgets `ctx.remote_op`
  (`flow.rs:938-957`). None of the new errors is a verdict about an op, so each joins
  `settled_err`'s exclusions:

  | Error | Raised by | `conn()` | `ctx.remote_op` | Flow (`host::wait_cause`, `host.rs:107-113`) |
  |---|---|---|---|---|
  | `WorkerOffline` (dial failure, 4404, 4429) | opening | retried, then `WorkerLost` | kept | wait |
  | `WorkerUpdating` (`refuse {kind: updating}`) | opening | retried, then `WorkerLost` carrying "updating dat to X, waiting for N jobs" | kept | wait |
  | `WorkerUpdating` (`updating:` on `start`, §5.3) | `start`, before admission | not involved: the connection is up and stays up (below) | forgotten; no op was created | wait |
  | `KeyMismatch`, `Unpaired` (4401), `ClockSkew`, `WorkerRefused {kind, detail}` (every other `refuse` kind of §8, carrying its §8 text) | opening | returned at once, like `VersionMismatch` | kept | escalate |
  | `Forbidden` (`forbidden:`) | any call | returned at once | kept | escalate |

  - So a run that resumes a running op while the worker drains keeps that op, waits, and
    follows it after the update; it never starts the stage again.
  - **An `updating:` refusal on `start` is a wait, not a reconnect.** Today a `Started` status
    `error: …` is a verdict (`worker/remote.rs:788`), and a call that ends without one kills the
    shared connection and reopens it after 1 s (`:855-858`, `Timing.base` at `:79`). Neither
    fits: the draining worker admits this laptop, so a reopen succeeds at once, resets
    `lost_since` (`:656`) and never reaches `WorkerLost`, and each kill tears down the follows of
    the very op the drain waits on. So `call_on` turns a status `error: updating: …` into
    `WorkerUpdating` (carrying the worker's "updating dat to X, waiting for N jobs"), and
    `call_inner` and `call_once` disarm their `CancelGuard` (`:834`, `:875`; no cancel is
    queued for an op that was never created) and return it **without** `conn.kill()`, sleep or
    retry. The connection and every other op's follow stay up. `host::wait_cause`
    (`host.rs:107-113`) maps `WorkerUpdating` to a wait with that text, so Flow parks the run in
    `WAITING_HOST` (`flow.rs:1249-1254`). Because no op was created, Flow **forgets
    `ctx.remote_op`** for a start-time `WorkerUpdating`. It records no `job_lost` and runs no
    `discard_work`. Keeping it would route the resume through `settle_op`/`resume_job`, which
    sends a `start` with no arguments (`flow.rs:812`, `remote.rs:1397-1400`) and fails the op
    once the worker is back. The 1-minute probe (`flow.rs:1747-1790`) then resumes the state,
    which runs the stage from the top and sends a fresh `start`. If that is refused again, the
    run parks again; if admitted, it runs. Each refusal opens a new wait, so the `host_wait` Inbox item never
    fires during a drain; the drain is bounded by the running jobs it waits on.
  - The relay refuses a dialer only with 4404 (no room) or 4429 (busy, §7.3); both are
    `WorkerOffline`. Quota (4402) and admission (4411, 4412) closes reach only the room owner,
    so the laptop has no separate quota or admission error: it sees "worker offline" (§8).

## 7. The relay: hosted and self-hosted

### 7.1 Trust
The relay is trusted for **availability only**. Confidentiality and integrity come from Noise
IK end to end, with keys pinned at pairing.

**What any relay operator sees:**
- both ends' IP addresses;
- room ids and connection ids;
- the room secret (`X-Dat-Relay-Secret`) and, on the hosted relay, the token;
- when connections open and close, and byte counts and rates per splice;
- the size and timing of every message, which correlate with repo size and job activity.

Payloads are never visible.

**What it can do:**
- refuse, delay or drop any connection;
- use the relay token it sees to register rooms and spend that token's quota (it is a
  machine token with `relay` scope only, §7.5, so it gains nothing in the store);
- register a room with a secret it has seen, and so black-hole that worker;
- splice a laptop to some other endpoint. The handshake then fails with a key mismatch (§8),
  so this only denies service;
- answer WS pings for an absent peer, which the byte liveness ignores (§6.2).

**What anyone who knows a room id can do** (room ids are in pairing codes, laptop config and
proxy logs): dial it without a token and hold its pending slots and the connector's 8 pre-auth
handshakes, so the real laptop waits on 4429. The hosted relay bounds this with a per-room,
per-IP dial rate (§7.3).

**What it can't do:**
- read or change RPC traffic, credentials, `files:` or code;
- make a worker run anything;
- impersonate a laptop or a worker.

**Separate trust boundary: the worker itself.** It sees code and job credentials, because it
must run them. Workers are machines the user or org owns (D5).

### 7.2 Hosted vs self-hosted

| | Hosted (default) | Self-hosted `dat-relay` |
|---|---|---|
| URL | `wss://relay.<our domain>` (§15 Q1) | yours, behind a TLS proxy (`docs/relay.md`) |
| Owning a room | Machine token with `relay` scope (§7.5), plus the room secret | Room on `--allow-room`/`--allow-rooms-file`, plus the secret |
| Dialing | No token, room only | No token, room only |
| Quotas | Per org and per token (§7.3), from the admission snapshot | `--room-rate`, `--room-bytes-per-day` (new, off by default) |
| Revocation | Token revoked or expired → its rooms closed with 4411 at the first admission snapshot that shows it (within 60 s while the org service is reachable; the outage bound is §7.4) | Room removed from the file + `SIGHUP` → its sockets closed at once (new; today it needs a restart, `docs/relay.md:35-36`) |
| Logs | One line per room event, no payloads; 14 days | Yours |
| Metering | Bytes per token per day, reported to the org service (§7.4); recorded, not capped, in v1 | Counters in the log only |

**Why dialers need no token:**
- A laptop or phone gets nothing from a room except a Noise handshake that fails unless it was
  paired.
- Its pre-auth traffic is bounded by the per-room pending cap and the early buffer.
- Bulk traffic needs a cooperating room owner, and that owner pays for it.
- It keeps the laptop free of any relay credential: laptops hold member tokens (`store`,
  optionally `admin`), never `relay` (D17).
- The cost is the room-id flood in §7.1, bounded by the dial rate in §7.3.

### 7.3 Quotas and limits
These are initial values, set per org in the org service. The relay enforces them from its
admission snapshot.

| Limit | Default | Over it |
|---|---|---|
| Rooms per token | 2 (a re-initialised secret can overlap the old room) | new control socket closed 4402 `quota` |
| Rooms per org | 20 | 4402 |
| Spliced pairs per room | 16 (pending stays 8) | dialer closed 4429 `busy` |
| Rate per room | 8 MiB/s sustained, 64 MiB burst (token bucket) | not a refusal: the relay reads the faster leg more slowly, and TCP pushes back |
| Dials per room per source IP | 30 a minute, at most 4 pending | dialer closed 4429 `busy` |

- **Byte volume is recorded, not capped, in v1.** Monthly per-org byte caps need durable,
  idempotent accounting across relay restarts and instances; v1 records usage (§7.4) so the
  operator can see and act on abuse (revoke the token), and the per-room rate bounds what one
  token can move. Caps are a follow-up (§14).

- **Socket caps:** the per-IP cap (32) and upgrade caps stay for unauthenticated sockets.
  Sockets of an authenticated room owner count against its token instead, so several workers
  behind one office NAT don't exhaust the IP cap.
- **How the laptop sees it:** quota closes (4402) go to the room owner's connector, which logs
  them; the laptop sees "worker offline" (§8). A dialer over the splice or dial-rate limits gets
  4429 `busy`, also a wait. Dialers hold no token, so no quota refusal is addressed to them.
- **New close codes** (the relay's 44xx space, `lib.rs:41-48`):
  - 4402 `quota exceeded`;
  - 4411 `token invalid, expired or revoked`;
  - 4412 `admission unavailable`: the relay can't check tokens (§7.4). Not the owner's fault;
    the connector retries every 60 s.

  4401 stays the end-to-end code for an unknown device or controller (`ws.rs:20`). The relay
  never sends it.

### 7.4 Admission in the relay
- **`Limits::allow`** becomes `Admission`:
  - `Open`, as today;
  - `Rooms(AllowList)`, as today, plus active drop on reload;
  - `Tokens(Snapshot)`.
- **Hosted mode:** `dat-relay serve --admission-url <org>/v1/relay/admission
  --admission-key-file <path>`.
  - Every 60 s the relay fetches the snapshot `{issued_at, tokens: [{hash, id, org, quotas,
    expires_at}]}`. It holds only live tokens with `relay` scope; a revoked or expired token
    is simply absent.
  - The relay writes each good snapshot to disk (`admission.json`, 0600, hashes only) with
    its fetch time, so a relay restart during a short org outage doesn't refuse everyone.
  - **Org service unreachable (D18):** the relay keeps admitting tokens from the last good
    snapshot for at most **10 minutes** after its fetch time. After that it refuses new room
    registrations with 4412 `admission unavailable`. Rooms already open stay open.
  - **Expiry is enforced locally:** a token past its `expires_at` is refused and its rooms
    closed even if the snapshot is stale.
  - **Revocation latency, stated once:** a revocation reaches the relay with the next
    snapshot, so within 60 s while the relay can reach the org service. While it can't, a
    revoked token can still register rooms for at most 10 minutes after the last good
    snapshot, and a room it already holds stays open until the relay fetches a snapshot
    again. Relay admission is availability only (D4): the worst case is relay bytes, never
    authority on a worker.
  - Tokens are compared by SHA-256, and the relay never stores them.
  - **One hosted relay instance in v1,** so quota counters (rooms, splices, rates) have one
    enforcer. Several instances are a follow-up.
- **Usage:** every 60 s the relay posts `{relay_id, day, counters: [{token_id, room_prefix,
  bytes_in, bytes_out, splices}]}` to `POST <org>/v1/relay/usage`. Counters are **cumulative
  for that relay and UTC day**, and the service stores the maximum it has seen per
  `(relay_id, token_id, room_prefix, day)`, so a lost reply, a retry or a duplicate post never
  double counts, and a token's two rooms (§7.3) are summed, not maxed. The relay persists its day's counters with the snapshot, so a restart continues
  them. Only the 6-character room prefix leaves the relay.
- **Payloads stay opaque.** The relay never parses binary frames. Everything above is about
  sockets and byte counts.

### 7.5 The org service (`dat-org`): the shared contract
This section is the one definition of the org service for both specs (D17). Spec B §5 adds the
store's endpoints, publication records and store quotas on top, and references this section for
everything below. There are no emails, passwords or sign-up (D3).

**Service:** the binary `dat-org`, crate `crates/org` (axum + SQLite, plus spec B's blob
directory), run by us at `https://org.<our domain>` behind a TLS proxy, as `dat-relay` is. It
has no web UI in v1; the CLI and the app are its clients. R3 builds it with the token,
admission and usage parts; spec B's plan B3 adds the store endpoints to the same binary.

**Orgs:** we create an org by invite, as the operator: `dat-org admin create-org <name>`
prints its first admin token once, which we hand over out of band. Deleting an org removes its
data within 30 days, backups included.

**Token record** (one table for every use):
`{id, org, handle, kind: member|machine, scopes[], hash, created_by, created_at, expires_at?,
last_used_at, revoked_at}`.

**Token format:** `dat_org_<org id>_<base32 of 32 random bytes>`. It is shown once at creation;
the service stores only its SHA-256, which is enough for a 256-bit random secret. The org id in
the prefix lets a client refuse a token for another org before any call.

**Kinds and scopes:**

| Kind | Who holds it | Scopes | Handle |
|---|---|---|---|
| member | a person's laptop (one token per laptop) | `store`, optionally plus `admin` (an org admin acts from their laptop, D10) | the person's, for example `alice` |
| machine | one worker connector | `relay` only | `machine-<name>` |

- `store`: read and install everything in the org's store, publish under the token's own
  handle, and yank its own releases (spec B §5).
- `admin`: mint, list and revoke tokens, mark releases verified, yank or purge any release,
  read usage and the audit log. Admin tokens are member tokens, so they also have `store` and
  can fetch what they verify.
- `relay`: own rooms on the hosted relay (§7.2). Nothing else.
- **No token holds both `relay` and `store`.** A leaked laptop token can't register rooms or
  spend relay quota, and the credential a relay operator sees in a connector's header can't
  read the store. Laptops get member tokens (`store`, optionally `admin`); workers get `relay`
  only (D17).

**Handles** belong to the org, not to a token: a `handles` row `{org, handle, kind,
created_at, recovered: [{at, by}]}` is created with the handle's first token.
- Admins mint the **first** token of a new handle (`POST /v1/tokens {handle, kind, admin?,
  expires_at?}`), never a further token for a member handle that has a live token.
- A person adds a token for another laptop, or a successor before an expiry, with
  `POST /v1/tokens/self {expires_at?}`, using a live token of the handle. Its scopes are at most
  the caller's. A planned replacement is "mint the successor, then revoke the old one", which a
  member does alone: `GET /v1/tokens` lists the caller's own handle's tokens, and a plain
  `DELETE /v1/tokens/{id}` of one of them is allowed (below).
- **Scopes of an existing handle don't change in v1.** There is no promotion to admin or
  demotion. To promote Alice, an admin revokes her tokens and recovers the handle with
  `--admin` (below); to demote, recovers it without.
- **Recovery** of a member handle with **no live token** (its last token lost, expired or
  revoked): an admin runs `dat org token recover --handle alice` (`POST
  /v1/handles/{handle}/recover {admin?, expires_at?}`), which mints one token for that handle.
  Its scopes are what the recovering admin chooses (`store`, plus `admin` with `--admin`),
  never inherited from the revoked tokens. It is refused while
  any live token holds the handle (the refusal lists those tokens' ids, `created_by` and
  `last_used_at`), it is written to the audit log, and every release published
  under the handle after a recovery carries "publisher recovered on <date> by <admin>" in its
  release record, shown on the review and diff screens (spec B §8.4, §11.5). Admins already
  issue tokens and verify (D10); the alternative, losing `alice/*` for good (users would move to
  another ID, which breaks update checks and package pins), is worse. An admin can't do it
  quietly while Alice still has a working token: they must revoke it first, which she notices
  and the audit log records.
- **Machine handles** (`machine-<name>`) publish nothing, so an admin may mint a new token for an
  existing machine handle at any time: replacing a worker's token keeps its handle.
- So an admin can't mint a token that publishes as `alice` while Alice holds one, and a name
  never changes owner (spec B §7.1).

**Expiry:** optional `expires_at`, set at minting, with no default. An expired token fails
exactly like a revoked one, in the store and at the relay (§7.4).

**Rotation:** no in-place rotation in v1 (no overlapping secrets). Replacing a token is mint +
revoke:
- on a worker, an admin mints a new token for the same machine handle, and
  `dat worker connector relay token --token-file <f>` swaps it and keeps the room (§5.6);
- on a laptop, `dat org token self` on a live token, `dat org login` with the new one, then
  `dat org token list` and `dat org token revoke <old id>`, which a member may do for its own
  handle; with no live token left, the recovery above.

**Revocation:**
- `DELETE /v1/tokens/{id}`, by an admin for any token, or by a member for a token of its own
  handle (a plain revoke only). The store checks the table on every call, so it takes effect
  there at once. The relay's latency is in §7.4 (D18).
- `?compromised=true` is admin-only. On a **member** token it revokes **every live token of
  that handle**, since a stolen token can mint successors with `tokens/self`; the CLI lists them
  and asks `y/N` first. It clears every `verified` mark any of them set (spec B §5) and lists their actions
  from the audit log, including tokens they minted for other handles (an admin token can), which
  the admin revokes by id the same way. The person then gets a new token through recovery. On
  a machine token it revokes that token only. It is also accepted on an already-revoked
  token, so marks can be cleared after the fact.
- The cleared marks include ones the handle's untouched tokens set legitimately: the thief's
  can't be told apart safely, so those releases turn unverified for the whole org. The audit
  event lists every cleared mark (item, release, the token that set it), and `dat org audit`
  shows them, so an admin re-verifies the ones they trust.
- A plain revoke of the org's last live admin token is refused, also when an admin revokes
  their own.
- **A compromised revoke may leave no admin.** When the handle holds the org's only admin
  tokens (a one-admin org whose admin laptop was stolen), the cascade still revokes them all:
  a thief keeping `admin` is worse than an org without one. The CLI's `y/N` list says so
  ("this leaves <org> with no admin token"), and the response and the CLI then print "ask the
  operator for `dat-org admin reset-admins <org>`". Break glass (below) mints the new admin,
  who recovers the handle with `--admin`.
- **Break glass:** if an admin token leaks and the attacker revokes the other admins, the
  operator runs `dat-org admin reset-admins <org>`, after confirming the org's identity out of
  band. It revokes every admin token and prints one new admin token under a fresh handle,
  `admin-reset-<yyyymmdd>-<n>`, where `<n>` is the next free number for that date, allocated in
  the same transaction and recorded in the reset's audit event; the handle owns no items. The
  new admin then runs `revoke <id> --compromised` on the leaked token (the audit log shows which
  token revoked the others), and the real admins get their own handles back through recovery
  with `--admin`. It also serves an org left with no admin by a compromised revoke (above);
  there it has nothing to revoke and only mints.

**API** (bearer token in `Authorization`; JSON; errors `{error: {code, message}}`):

| Endpoint | Who | Does |
|---|---|---|
| `GET /v1/whoami` | any | org id and name, handle, kind, scopes, expiry, quotas used |
| `POST /v1/tokens` `{handle, kind, admin?, expires_at?}` | admin | Mint the first token of a new handle, or a new token for a machine handle. Returns `{id, token}` once. |
| `POST /v1/handles/{handle}/recover` `{admin?, expires_at?}` | admin | Mint a token for a member handle with no live token (recovery, above), with the scopes the admin chooses. |
| `POST /v1/tokens/self` `{expires_at?}` | member | Another token for the caller's own handle. |
| `GET /v1/tokens` | admin: all; member: its own handle's | List `{id, handle, kind, scopes, created_at, expires_at, last_used_at, revoked_at}`. |
| `DELETE /v1/tokens/{id}` | admin, or a member for its own handle | Plain revoke (above). |
| `DELETE /v1/tokens/{id}?compromised=true` | admin | Revokes every live token of a member handle, even the org's last admin tokens (above). |
| `GET /v1/usage?from&to` | admin | Relay bytes and splices per token per day. |
| `GET /v1/audit?since=` | admin | Token, recovery, publish, verify, yank and purge events. |
| `GET /v1/relay/admission` | relay service key | Admission snapshot (§7.4). |
| `POST /v1/relay/usage` | relay service key | Usage counters (§7.4). |
| store endpoints | `store` / `admin` | Spec B §5.3. |

**Client storage, one place for both specs:**
- **Laptop:** `dat org login --url <u> --token-file <f>` (or Settings → Organization) calls
  `whoami`, then writes `data/org/org.json` `{url, org_id, org_name, handle}` and
  `data/org/token` (0600). Never in profile YAML, `.env` or `config/`. A token for another org
  than the one in `org.json` is refused with "this install is linked to org X".
- **Logout keeps the org binding.** `dat org logout` deletes `data/org/token` only; `org.json`
  stays, because installed store items and resumable runs name that org's IDs (spec B §5.1).
  `dat org logout --forget` also drops `org.json`, and is refused while any installed item comes
  from that org's store or a resumable run pins one; the message lists them and the
  `dat store remove` that clears each. One org per dat install in v1 (spec B §5.1 says why).
- **Worker:** the machine token lives only in `data/worker/relay.json` (0600), written by
  `dat worker connector relay init|token --token-file <f>`. A worker needs no `dat org login`.

**CLI (one set, used by both specs):**
- `dat org login --url <u> --token-file <f>`, `dat org logout [--forget]`, `dat org whoami`;
- `dat org token create --handle <h> [--admin | --machine] [--expires <date>]`,
  `dat org token self [--expires <date>]`,
  `dat org token recover --handle <h> [--admin] [--expires <date>]`,
  `dat org token list` (a member sees its own handle's tokens),
  `dat org token revoke <id> [--compromised]` (a member: its own handle's, without
  `--compromised`);
- `dat org usage`, `dat org audit [--since <date>]`;
- `dat org verify|unverify <id>@sha256:<d>` (spec B).

**Quotas:** counted per org and per token in this service for both uses: the relay's (§7.3)
and the store's (spec B §5.6).

**Data kept:** org name, token metadata, daily relay usage per token (13 months), relay logs
(14 days, IPs included), the audit log (1 year) and spec B's access log (30 days). It is
personal data by IP only, and a privacy note in the docs says so.

## 8. Failure matrix

"Wait" means a recoverable connection error: reconnect inside the call (`remote.rs:642`),
then `WAITING_HOST` after `host_wait` (host spec §3.5). "Escalate" means an Inbox item now,
with the reason.

| Failure | What happens | Laptop sees | Class |
|---|---|---|---|
| Relay down or unreachable | Connector retries 1 s to 30 s; laptop retries direct, then relay | "worker offline (relay unreachable)" | wait |
| Relay restarts mid-splice | Both legs close. Connector re-registers, laptop reconnects, `follow` from last seq (workers spec §4.3). No duplicate `stream.jsonl` lines (seq gate). | brief reconnect | wait |
| Connector restarts | Same as above. Daemon and ops keep running. | brief reconnect | wait |
| Daemon restarts (crash) | Running ops fail `WorkerRestarted` (`worker/mod.rs:20-33`). Laptop redoes from checkpoint. An update restarts it only once idle (§9.4), so it fails no op. | job retried | existing |
| Worker reboots | Units start (with linger), same as connector and daemon restart | offline, then resume or redo | wait |
| Worker asleep or off | No control socket. Dialer gets 4404 `host offline`. | "worker offline" | wait |
| Laptop sleeps or restarts | Ops run on. `ctx.remote_op` resumes follow (workers spec §4.3). An op nobody follows is abandoned after 24 h. | — | existing |
| Lost `start` reply | Retry with the same op id; deduplicated (`daemon.rs`, Start) | — | existing |
| Lost `cancel` reply / stop during outage | Today's behaviour, unchanged: the run is saved `DONE` at once (`flow.rs:1174`), and the cancel stays in the pending-cancel file and is replayed on the next connection to that worker (`remote.rs:425-436`, `:686`). The job may run on until then (an op nobody follows is abandoned after 24 h). | "Stopped here; cancel pending on desk-pc" until the cancel is delivered | existing |
| Git transfer interrupted | Tunnel dies with its session (`daemon.rs:549-556`). The fetch fails, and the next attempt renegotiates. No byte resume. Bounded: 3 attempts per sync step, then the op fails. | sync retried | wait, then escalate |
| Blob upload interrupted | Partial blob deleted (`blobs.rs`). Re-uploaded before launch, never after (host spec §4). | — | existing |
| Room taken over (4409 to connector) | Connector logs "another connector took this room over" and retries at 30 s. Two workers sharing a secret alternate. | intermittent offline | wait, `dat doctor` flags |
| Relay token invalid, expired or revoked (4411) | Connector logs a configuration error and retries every 5 min. The relay forgets the room, so a dialer just gets 4404. | "worker offline" (the laptop can't tell this from a powered-off worker; the connector's log and `dat worker connector relay show` on the worker name the cause) | wait (the owner must fix) |
| Relay can't check tokens (4412) | The org service has been unreachable for over 10 min (§7.4). Open rooms stay; a connector that reconnects is refused and retries every 60 s. | "worker offline" | wait |
| Quota exceeded (4402) | The connector's room registration is refused (rooms per token or org); it logs the cause and retries at 30 s | "worker offline" | wait (the owner or an admin must act) |
| Relay busy (4429) | Too many splices or dials for the room (§7.3) | "worker offline (relay busy)" | wait |
| Room not allowed (4403, self-hosted) | As today for hosts: one hint in the log, slowest retry | "worker offline" | wait |
| Laptop key unknown (4401) | Controller removed, or never paired | "desk-pc no longer accepts this laptop: pair again" | escalate |
| Worker key mismatch | msg2 fails under the pinned key | "desk-pc's key changed or the relay connected another machine; re-pair if the worker was re-keyed" | escalate |
| Direct address answers, wrong machine | Handshake fails, falls back to the relay | — | none |
| `forbidden:` from the daemon | An op of another principal | escalate (a bug or an attack) | escalate |
| Clock skew over 10 min | Connector refuses the stamp (§5.6) | "this laptop's clock is off from desk-pc's by more than 10 min" | escalate |
| Worker draining for an update | An incompatible laptop gets `refuse {kind: updating, to, waiting_for: N}`; a compatible one is admitted, follows and cancels its ops, and, once the daemon's drain flag is set, gets the daemon's `updating:` refusal for a new `start` (§5.3), which parks that run in `WAITING_HOST` without dropping the connection (§6.5). While the new release is applied, every hello gets `updating` (§9.4 states) | "desk-pc is updating dat to X, waiting for N jobs" | wait |
| Worker downloading the release or building its images for an update | Both happen before the drain; images are built under staging tags (§9.4), so a compatible laptop keeps running jobs meanwhile. An incompatible laptop (the one that asked) gets `refuse {kind: updating, to, fetching: true}` while downloading and `{…, building: true}` while building | "desk-pc is updating dat to X (downloading)" or "(building images)" | wait |
| Update image build failed transiently (registry, apt mirror) | Retried with backoff for up to 6 h, undrained, while the worker stays on the old release with its live images untouched (§9.4) | "desk-pc is updating dat to X (retrying image build)" | wait |
| Update download failed (GitHub or the mirror unreachable from the worker) | Step 1 retried with backoff for up to 6 h, like a transient build failure; then the attempt fails. A bad signature or hash fails it at once (§9.4) | "desk-pc is updating dat to X (retrying download)", then `update_failed` | wait, then escalate |
| Release needs a manual install (`auto: false`, or a `min_updater` above the worker's release) | `refuse {kind: manual_update, version}` | "desk-pc's owner must install X by hand there: `dat worker update --to X`, or `dat worker setup --local` from X's tarball when its updater is too old" | escalate |
| Live images don't match the worker's release (pruned, or retagged by another user's worker, §5.4) | `refuse {kind: images_missing}` (§4.2) | "desk-pc's images don't match its dat release; its owner runs `dat worker setup --local` there" | escalate |
| Update failed: download, build, or a health check that rolled back (§9.4) | `refuse {kind: update_failed, version, why}` | "desk-pc couldn't update to X: <why>; its owner must run `dat worker update --to X` there to retry" | escalate |
| Update failed, no rollback allowed (`repair`, §9.4 step 5) | `refuse {kind: update_failed, version, why: "manual repair"}` | "desk-pc needs a manual repair after updating to X; its owner must run `dat worker setup --local` from X's release tarball there" | escalate |
| Laptop older than the worker (a lower `proto`, or the same `proto` with other image contexts) | The worker goes back to its retained previous release automatically only if that release matches the laptop and the current release's manifest allows it (§9.2). Otherwise `refuse {kind: laptop_older}`. | "update dat on this laptop to Y, or desk-pc's owner runs `dat worker update --to <this laptop's release> --allow-downgrade`" | escalate |
| Laptop on a dev build, worker on another protocol or other image contexts | `refuse {kind: no_release}` | "this laptop runs a development build; install the same build on desk-pc by hand (with this laptop's `dat-proxy` when both share an arch, §9.2)" | escalate |
| Worker without an updater (installed from a checkout, §9.3) and incompatible | `refuse {kind: no_updater}` | "desk-pc runs dat from a checkout without self-update; its owner must update it there" | escalate |
| Owner disabled auto-update | `refuse {kind: auto_update_off}` | "desk-pc's owner must run `dat worker update`" | escalate |
| Corporate firewall blocks WSS | Connector or laptop can't dial | "relay unreachable" | wait; documented limit |

Each refusal row above fires for either failed compatibility check (§9.2), so a same-protocol
image change gets the same typed answer as a protocol change, never an endless "images out of
date". These rows are the one list of refusal kinds; other sections name kinds and point here.

The laptop learns why a worker is unreachable only through the connector layer (`refuse`), so
causes that stop the connector from registering a room (a revoked token, a stopped unit, a full
quota on the owner's side) all look like "worker offline" from the laptop. The relay keeps no
per-room tombstones: they would tell any room-id holder why a worker is down.

## 9. Worker self-update

### 9.1 Signed releases
- **Signing scheme:** minisign (Ed25519) signatures, verified in Rust with `minisign-verify`.
- **Release CI** (`release.yml`) gains two assets beside the tarball:
  - `dat-release.json` `{version, released_at, proto, min_updater, auto, rollback_to_previous,
    assets: [{name, target, size, sha256}]}`:
    - `proto`: the worker protocol this release speaks (§10.4);
    - `min_updater`: the oldest dat release whose updater may install it. An older updater
      refuses it with "update by hand";
    - `auto: false` marks a release that must never be installed automatically (an on-disk
      format change, a migration);
    - `rollback_to_previous: false` means the previous release can't read what this one
      writes, so a failed health check can't roll back automatically and the update is
      manual. The previous fields are machine-readable and signed, so an old updater obeys
      them; release notes are not the mechanism;
  - `dat-release.json.minisig`.
- **A separate `sign` job** downloads the built artifacts, writes the manifest and signs it.
  Only that job sees the key, as only the Android `Sign` step sees the keystore
  (`release.yml:112-118`).
- **Key custody:** the secret key is password-protected, kept in the GitHub secrets
  `DAT_RELEASE_SIGNING_KEY` and `…_PASSWORD`, with an offline backup held by the
  maintainer.
- **Public keys** are compiled into dat (`crates/dat/src/update/keys.rs`), with two slots:
  current and next. Rotation:
  1. release N ships both keys;
  2. N+1 signs with the next key;
  3. a later release drops the old one.
- **Verification:**
  - the signature checks under a compiled-in key;
  - `version` equals the requested tag, so an old manifest can't be served as new;
  - the asset's size and SHA-256 match.
- **Download source:** `update.source`, by default the GitHub releases of
  `StastkaJan/dev-agent-team`. A mirror is allowed, because trust comes from the signature,
  not the host.

### 9.2 What triggers an update
- **Compatibility is two checks** in the connector hello (§4.2): the same `proto`, and the same
  setup-image contexts for every image the laptop names. A release that changes an image (a
  pinned CLI bump or `python3` in `dat/agent-base`, spec B §10.2, §10.8) is as incompatible as a
  protocol change even when `proto` is equal: the laptop would otherwise wait on "images out of
  date" (`worker/stale.rs:118-120`) for a setup it can't run on a paired worker (§10.1). A laptop
  on another release that passes both checks is served as is.
- **In practice almost every release pair is incompatible** when the laptop and the worker
  share an arch: the dat/proxy context holds the `dat-proxy` binary (`worker/setup.rs:72-75`),
  which changes in nearly every release, as today's SSH check already reports ("this laptop's
  dat-proxy changed", `worker/stale.rs:119`). So a laptop upgrade normally needs an immediate
  drain, which D20 allows since the drain starts only after the images are built (§9.4), and
  "served as is" is mostly a different-arch or same-release case.
- **`update.auto` gates everything automatic.** With it off, no hello starts an attempt,
  forward or back, and only the owner's `dat worker update` moves the worker. It is on by
  default (D21).
- **The controller's request, forward.** The hello carries the laptop's `release`. A release
  build embeds its tag (`DAT_RELEASE`, set in CI); a dev build has none.
  - If the laptop's release is newer than the worker's, the worker fetches exactly that
    version, unless its signed manifest says `auto: false` or a `min_updater` above this
    worker's release.
  - A compatible laptop keeps working meanwhile, and the update is **optional**. An
    incompatible laptop gets `refuse {kind: updating}`, and the update is **needed**, since that
    laptop can't start anything until it's done. The two drain modes are in §9.4.
  - If the worker can't move forward (`update.auto` off, `auto: false`, `min_updater`, a version
    marked failed, or no updater, §9.3), an incompatible laptop gets the §8 refusal that names
    the cause, whether or not `proto` differs. A compatible laptop is served and the worker
    stays where it is.
  - The laptop names a version and nothing else. The worker chooses to pull a signed artifact
    of that version.
- **Going back:** a laptop on an older release that fails the checks. The worker returns to its
  retained `previous` release automatically (the same drain and swap, §9.4; its retained
  `:dat-<previous>` images are reused, not rebuilt, while their labels still match) only when all
  three hold:
  - `update.auto` is on;
  - `previous` passes both checks for this laptop (its contexts are computed from its retained
    asset root);
  - the **current** release's signed manifest says `rollback_to_previous: true`. A release that
    changed an on-disk format says `false` (§9.4), and `previous` couldn't read what it wrote.

  This covers "maintainers shipped a bad N+1, users went back to N". Otherwise the laptop gets
  `laptop_older`. Any other downgrade is the owner's: `dat worker update --to <v>
  --allow-downgrade`, which warns and asks `y/N` when the current release's manifest says
  `rollback_to_previous: false`.
- **The owner, locally:** `dat worker update [--to <v>] [--allow-downgrade] [--now]`, handed to
  the connector (§4.3). Without `--to` it takes the release the controller last asked for, and
  asks for `--to` when there is none (the worker never lists a mirror). It starts an optional
  attempt; `--now` makes it needed (§9.4, drain modes). `--to <v>` also clears a `failed` mark
  for `v`. **No path kills a running job for an update, the owner's included** (D23).
- **Never automatically:**
  - a downgrade other than to the retained `previous`, or to `previous` when the current
    release's manifest says `rollback_to_previous: false`;
  - a release whose manifest says `auto: false`, or needs a newer updater;
  - a version marked failed on this worker (§9.4);
  - a newer version than the controller asked for. The worker never runs ahead of its
    laptop and breaks it.

### 9.3 Install layout: state root and asset root
Two directories with different lives:
- **State root:** the worker root the owner chose, for example `~/dat-worker`. It holds
  `data/` (ops, blobs, controllers, keys, `relay.json`, spec B's content) and `config/local/`.
  It never changes on an update. Units pass it as `--root`, which worker commands require
  (`main.rs:453-460`).
- **Asset root:** one unpacked release, read-only after unpack:
  ```
  ~/.local/share/dat-worker/
    releases/<version>/dev-agent-team/…      # the release tarball, unpacked as published
    current -> releases/<version>            # atomic symlink swap (rename)
    update/state.json                        # {current, previous, attempt?, failed: {version: why}, repair?}
  ```
- **Units:** both run `~/.local/share/dat-worker/current/dev-agent-team/target/release/dat
  --root <state root> worker …`.
- **Installed into this layout from the first release.** `dat worker setup --local` run from an
  unpacked release tarball copies that release into `releases/<v>`, points `current` at it,
  builds its images (§9.4 step 2's tags) and writes units that run `current`. So every relay
  worker installed from a release can self-update from its first install, and no connector
  release ships without the updater (R1 and R2 ship together, §14). Run from a checkout,
  `setup --local` writes units that run the checkout's binary, and that worker has no updater:
  an incompatible laptop gets `no_updater` (§8).
- **Re-running `setup --local`** (a newer tarball, the `images_missing` fix, `repair`, or moving
  a checkout or v2 install into the layout) never changes `current`, live image tags, units or
  processes under a running job, and leaves no drain behind on any exit. It runs from the new
  tarball's binary, so the running release's updater (and its `min_updater`) plays no part:
  1. **Exclusion.** It takes `update/state.lock`, the lock under which the connector starts and
     moves attempts (§9.4), and holds it for its whole run. It is refused if `state.json` has
     an open attempt ("an update to X is in progress: `dat worker update status`"). While it
     holds the lock, no hello starts an attempt; the connector answers an incompatible hello
     `updating {}` (§9.4 states).
  2. **Which daemon.** It tells whether a daemon of this root runs by
     `data/worker/daemon.lock` (`worker/daemon.rs:273-280`) and, when held, by the daemon's
     hello. A daemon without `admin` (a v2 or v3 daemon from before this change, whether installed
     from a checkout or by `dat worker setup` over SSH: its first line must be `hello` or the
     git pipe, `daemon.rs:574-583`, and `worker/proto.rs:13` is 2) can't be drained, so
     `setup --local` is refused, nothing changed, with the one supported conversion
     procedure (the older daemon answers a v4 hello with its version before closing,
     `daemon.rs:576-579`): "a dat worker daemon without self-update runs here. On each laptop that uses desk-pc run `dat worker drain desk-pc`;
     when no run there uses desk-pc and `dat worker status desk-pc` shows no running job, stop
     it here (`systemctl --user stop dat-worker`, or end the `dat worker daemon` process) and
     run this again." **Stated limit:** a job that starts between that check and the stop
     fails `WorkerRestarted` and is redone from its checkpoint (§8), as on any daemon restart
     today.
  3. **Build first.** It copies the release into `releases/<v>` (through `.partial`) and builds
     the images under staging tags, as §9.4 step 2 does, with nothing drained; a tarball of the
     current release (the `images_missing` fix) stages only the images whose label is missing
     or wrong. A failed build removes its staging tags and changes nothing else.
  4. **Quiesce.** With no daemon running (a first install; `repair`, whose daemon is stopped;
     or the conversion above), it takes `daemon.lock`. With a v4 daemon, it sends
     `admin {"drain": {"if_idle": true}}` on its own admin session (§5.3). If an op is running
     it stops with "desk-pc has N running jobs; run this again when they end", removes its
     staging tags and changes nothing. Granted, it stops `dat-worker-connector.service` and
     `dat-worker.service` and takes `daemon.lock`; the drain ends with that daemon. Holding
     `daemon.lock` keeps any daemon from starting meanwhile (one that an SSH `dat worker rpc`
     spawns exits at once, `daemon.rs:284-287`, and that laptop waits).
  5. **Install.** It retags the staged images live and as `:dat-<v>`, points `current` at the
     release (the old `current` becomes `previous` when they differ; an older release needs
     `--allow-downgrade`, as `dat worker update --to` does), clears `repair` and `failed[v]`
     for that version, writes the units, then releases both locks and restarts both units (the
     connector may still run, as in `repair`). For a checkout install it shows the differing
     unit (which `systemd_script` refuses to overwrite today, `worker/setup.rs:275-280`) and
     replaces it after `y`.

  **Every exit path:** a drain is held only by the CLI's admin session, so a failure, a Ctrl-C
  or a crash before step 4 ends lifts it with the session (§9.4 step 3), and both locks die with
  the process. A half-copied release stays `.partial`, and `current` and the live tags change
  only in step 5. **Stated limit:** a crash after step 4 stopped the units leaves the worker
  stopped (and, mid step 5, possibly answering `images_missing`) until `setup --local` runs
  again or its owner starts the units. There is no health check or rollback on this path: the
  owner is at the console and sees the result.
- **Where image contexts come from:** today `setup::context_for` reads `images/…` under the
  laptop's checkout root (`worker/setup.rs:64-76`), and dat/proxy needs a prebuilt `dat-proxy`
  binary (`:55-59`). On the worker, `setup --local` and the updater read contexts from the
  **asset root** (found from the running binary, as a release install finds its files,
  `release.yml:53-54`), never from `--root`.
- **The release tarball must carry `dat-proxy`.** Today it holds only `dat` and `dat-app`
  (`release.yml:60`). R2 adds `target/release/dat-proxy`, and the self-update tests run
  against an actual published tarball, not a checkout with extra local binaries.
- **Retention:** `current` and `previous`, exactly. `previous` is the release that was current
  before the last successful update, never just "the second newest".
- **Not managed here:** a deb/rpm or checkout install isn't under this layout, so self-update
  refuses it with `no_updater`.

### 9.4 Applying an update: build, drain, swap, health, rollback
Every step is recorded in `update/state.json` under an **attempt id**, so a crash or reboot at
any step resumes or rolls back (below). Starting, superseding or moving an attempt happens
under `update/state.lock` (flock), which `setup --local` also takes (§9.3). The live image tags
(`dat/agent-base` and the rest, which jobs and the laptop's check use) change only inside
step 4, together with the binary, so binary and images form one recoverable transaction.
`<image>` below is a full name from `SETUP_IMAGES`, so `<image>:staging-<attempt>` is, for
example, `dat/box:staging-<attempt>`.

**Steps:**
1. **Download and verify** into `releases/<v>.partial/`, then rename. The worker stays fully
   usable meanwhile. An unreachable source is retried with backoff for up to 6 h, as a
   transient build failure is; a bad signature, version or hash fails the attempt at once (§8).
   A return to the retained `previous` skips this step.
2. **Build every setup image under a staging tag, before any drain:** all of `SETUP_IMAGES`
   (`dat/box`, `dat/egress`, `dat/proxy`, `dat/agent-base`, `dat/agent-playwright`,
   `worker/status.rs:30`), and `dat/mcp` once host spec §6.2 lands, from the new asset root.
   Each is tagged `<image>:staging-<attempt>` instead of the live tag. Today setup tags the
   live image directly (`-t <image>`, `worker/images.rs:253-258`); the staging tag is only a
   different `-t`, with the same `dat.setup` label. The worker keeps running jobs on its live
   images meanwhile.
   - Staging tags are per attempt, and the attempt records in `state.json` the tags it created.
     It never writes a retained tag (below) before step 4, and an abandon or cleanup deletes only
     the tags it created.
   - Every release's images keep their `<image>:dat-<version>` tags while that release is
     `current` or `previous`, so a rollback only retags. Step 4 gives the staged images their
     `:dat-<version>` tag. `setup --local` gives the release it installs both tags (§9.3).
   - A return to the retained `previous` builds nothing when every `:dat-<previous>` image still
     carries the expected `dat.setup` label; only a missing or mismatched one is staged.
   - A transient failure (registry rate limit, apt mirror) is retried with backoff for up to
     6 h. Nothing is drained meanwhile. Then the attempt is abandoned and recorded as failed;
     the abandon removes the attempt's staging tags, and no live or retained tag ever changed.
   - A deterministic failure (the Dockerfile fails the same way twice) fails the attempt at
     once, with the same cleanup.
   - The laptop judges images by its own build-context digests (`worker/stale.rs:1-4`, §4.2). A
     laptop on a dev build matches a worker's release images only if its contexts happen to
     equal the release's; otherwise it gets `no_release`, a stated limit (§8).
3. **Drain (D20, D23).** The attempt records its drain mode (below) when it starts. On entering
   this step the connector sends `admin {"drain": …}` in that mode on its admin session. With
   the flag set, the daemon refuses new `start`s with `updating:` (§5.3). Step 4 begins once the
   flag is set and no op runs.
   - **The daemon reports the count.** While a drain request is open on an admin session, the
     daemon pushes `{"running": N}` on that session at each change. An `if_idle` request that
     finds an op running stays pending and is granted (`{"drained": true}`), atomically under
     the ops lock, the moment N reaches 0. So the connector learns "idle" without polling, and
     `waiting_for: N` comes from that count.
   - **The drain flag lives only in the daemon's memory, and only as long as the admin session
     that set it.** A restart of `dat-worker.service` (steps 4 and 5, or a crash) clears it, so
     rollback needs no explicit lift; a connector that dies (or a CLI, §9.3) lifts its drain with
     its session, so no drain outlives its owner. Whenever the connector opens its admin session
     again (its own restart, or the daemon's), it re-sends the drain only for an attempt
     recorded in `draining` (crash recovery, below), and before it admits any laptop
     connection. `setup --local` holds its own drain the same way (§9.3).
   - **The `applying` gate is on disk, not in a session.** A daemon restarted in step 4 has no
     drain, and SSH clients reach `daemon.sock` without the connector. So for every `start`,
     from any client, the daemon reads `update/state.json` inside `ops.create`'s critical
     section. While it shows an attempt in `applying`, the `start` is refused `updating:` and no
     op is created. Step 5 ends the attempt before its restart, and step 6 clears it, so the
     gate lifts exactly when the rolled-back or committed daemon may run jobs. No job can be
     admitted between the step-4 restart and a rollback restart, so none can be killed by it
     (D23).
   - **A running job is never killed, by any path** (D23). The worker waits for every running op
     to end, however long. Their results stay in `ops/` (formats change only additively, below),
     and the laptop follows them after the update. The only bound is today's 24 h abandonment
     of an op nobody follows (`worker/ops.rs:13-14`), which a job never reaches within its own
     timeout. Steps 4 to 6 take seconds once the worker is idle.
4. **Apply** in a transient unit, `systemd-run --user --unit dat-worker-update dat worker
   update apply <attempt>`, run from the **old** binary, so it survives the restarts. It:
   - tags each staged image `<image>:dat-<v>`, then points each live tag at the new
     release's image (`docker tag <image>:dat-<v> <image>`), which is instant and needs
     no network;
   - swaps `current`;
   - restarts `dat-worker.service`, then `dat-worker-connector.service`;
   - waits up to 120 s for `update/healthy-<attempt>`, which the new connector writes once the
     new daemon answers `hello` on its socket with the new release, and the connector's own
     loops are up (direct listeners bound if configured, the relay dial loop started). The
     daemon's hello reply, today `{version, worker}` (`worker/daemon.rs:575-576`), gains
     `release` for this; `version` stays the protocol number. **Relay registration is not
     required:** a relay or org outage says nothing about the release. The marker names the
     attempt, so a marker from an earlier try never counts.
5. **Rollback,** when there's no marker and the manifest allows it
   (`rollback_to_previous`): point the live tags back at `:dat-<old version>`, swap `current`
   back, record `failed[v] = why` (the last 20 lines of each unit's journal) and end the
   attempt in `state.json` (its staging tags removed), and only then restart both units, so the
   rolled-back connector starts with no attempt. Nothing is rebuilt. The laptop gets
   `update_failed` (§8). A failed version is not retried automatically; the owner's `dat worker
   update --to <v>` clears the mark.
   - **Without `rollback_to_previous`** the attempt ends in the terminal state `repair`: the apply
     unit records `failed[v]` and `repair: {version, why}` and ends the attempt, then stops
     `dat-worker.service` and leaves the worker on the new release. What the worker answers
     then is in the state table below. When the new release's connector can't run at all, the
     laptop sees "worker offline", a stated limit.
6. **Commit:** `previous` = the old `current`, the attempt is cleared, its staging tags are
   removed, older releases and their `:dat-<version>` image tags are deleted, and the drain is
   lifted.

**Drain modes:**

| Mode | Used for | The daemon | Step 4 begins |
|---|---|---|---|
| optional, `drain {if_idle: true}` | a compatible laptop's request; the owner's plain `dat worker update`; `setup --local` on a running worker (§9.3, not an attempt) | sets its flag only when no op is running, atomically under its ops lock, so no `start` slips in between the check and the restart. When busy, it holds the request and grants it the moment the running count reaches 0 (above). `setup --local` stops instead of waiting (§9.3) | as soon as the flag is set |
| needed, `drain {}` | an incompatible laptop's request; the owner's `--now` | sets the flag at once; running ops go on | when the running count reaches 0 |

- An optional attempt becomes needed when a hello needs its version (an incompatible laptop),
  or when the owner runs `dat worker update --now` for the same target.
- An optional attempt may wait indefinitely on a worker that a compatible laptop keeps busy.
  That is accepted, since that laptop works meanwhile; `dat worker update status` shows
  "waiting for an idle moment".

**Attempt states.** `state.json` holds at most one attempt. The connector re-reads it on each
hello.

| State | Steps | Daemon | Hello answer | Leaves to |
|---|---|---|---|---|
| none | — | normal | §4.2 rules: `welcome`, or a §8 refusal. While `setup --local` holds `state.lock` (§9.3), an incompatible laptop gets `updating {}` without a version ("desk-pc's owner is installing dat there") | `fetching`, when a hello (§9.2) or the owner starts an attempt; `building` for a return to `previous` (step 1 skipped), which passes on at once when no image needs staging |
| `fetching` | 1 | normal | Superseding is checked first (below). Then: a compatible laptop gets `welcome`; an incompatible laptop that needs this attempt's version gets `updating {to, fetching: true}` and makes the drain needed; any other laptop gets the usual answer, with this attempt's `to` when that answer is `updating` | `building`; failed (bad signature, version or hash at once, unreachable source after 6 h); superseded |
| `building` | 2 | normal | as `fetching`, with `building: true` | `draining`; failed (deterministic failure at once, transient after 6 h); superseded |
| `draining` | 3 | needed mode: drained at once. Optional mode: normal until the daemon grants the drain when idle, then drained | as `fetching`, with `waiting_for: N`. A compatible laptop is admitted: it follows and cancels its ops; a `start` is refused `updating:` only once the flag is set (needed mode: from the step's start; optional mode: from the grant, after which step 4 follows at once) | `applying`, once drained and idle; superseded |
| `applying` | 4 | restarting; refuses every `start`, SSH included, with `updating:` (the on-disk gate above) | `updating {to}` to every hello, before the live-label check of §4.2, so a hello between the retag and the restart, or during a re-run `update apply`, never gets `images_missing`. Nothing supersedes | none (step 6); none with `failed[v]` (rollback, step 5); `repair` |
| `repair` | after 5 (no attempt is open) | stopped | `update_failed {version, why: "manual repair"}`. `dat worker update` reads `state.json` first and is refused with "run `dat worker setup --local` from a release tarball", whether or not the connector runs | none, only through `setup --local` from a release tarball on its no-daemon path (§9.3), which clears `repair` and `failed[v]` for the version it installs |

- **Failed** ends the attempt: its staging tags are removed, `failed[v]` is recorded, and any
  drain is lifted.
- **Superseded** (abandoned) ends the attempt without a `failed` mark: only its own staging tags
  are deleted, any drain is lifted, and the request that superseded it starts its own attempt.
- **Stated limit, stops during a drain:** an incompatible laptop is refused before it reaches the
  daemon, so a stop of a run whose job the drain waits on stays a pending cancel (§8) until
  the update has applied. The job runs to its own end first.

**Superseding** applies only in `fetching`, `building` and `draining`, and is decided under
`state.lock`. The attempt records its `started_at` and who started it; the 6 h transient bound
(steps 1 and 2) counts from `started_at`, so restarts and reboots don't reset it. A request
supersedes only when its target differs from the attempt's:

| Attempt started by | Superseded by |
|---|---|
| the controller (a hello) | a hello that would itself start an attempt under §9.2 (a newer release allowed automatically, or a qualifying return to `previous`); the owner's `dat worker update`; `update.auto` turned off (seen at the next hello or step, §4.3), which starts no new attempt |
| the owner | only the owner's later `dat worker update` (`setup --local` is refused while an attempt is open, §9.3) |

Every hello names the laptop's release, but one that can't start an attempt (a compatible
laptop is served as is) supersedes nothing.

**Crash recovery:** at start, the connector reads `state.json`.
- An attempt in `fetching`, `building` or `draining` is **resumed**, not abandoned, by a
  restarted connector (a crash, a reboot, or a `relay token` swap, §4.3). In `fetching` and
  `building` it restores the attempt and its recorded mode and sends **no** drain (images are
  built before any drain): it restarts a `.partial` download and reuses staging images whose
  `dat.setup` label matches, and compatible laptops keep starting jobs. Only an attempt in
  `draining` gets its drain re-sent, before any laptop is admitted. The live tags and
  `current` were never touched.
- An attempt in `applying` is finished by re-running `update apply <attempt>`, whose retag and
  swap are idempotent, and which checks the health marker or rolls back. It is re-run only when
  the `dat-worker-update` unit isn't active: the connector that step 4 itself restarts finds
  the attempt in `applying` while the original apply still waits for the marker, and leaves it
  to that unit.
- A crash or restart never marks a version failed; only a build or download failure (above)
  or a failed health check does.

**Data compatibility:** on-disk worker formats (ops, controllers, owners, blobs, spec B's
content) change only additively between releases, so a rollback can read what the new
version wrote. A release that can't keep this rule sets `auto: false` and
`rollback_to_previous: false` in its signed manifest (§9.1), so no updater installs it
unattended, and no laptop can move the worker back from it automatically (§9.2).

### 9.5 What the laptop is allowed to cause
The laptop can cause:
- a download of a published, signed dat whose manifest allows automatic install, and a build
  of its images under staging tags;
- a restart once every running op has finished;
- a return to the worker's retained previous release, when that release passes the laptop's
  protocol and image checks and the current release's manifest allows it (§9.2).

It can't cause:
- any other downgrade;
- an unsigned binary;
- arbitrary code;
- a running job to be killed;
- an update when the owner turned updates off.

The workers spec's guarantee "no host code execution" by a laptop (§11a) still holds: the
only code that runs is a release the maintainers signed.

### 9.6 Version skew from the laptop's side
- **Connector hello outcomes:**
  - **compatible** (same `proto` and the same contexts for every image the laptop names, §9.2):
    proceed;
  - **updating:** wait, showing "updating, waiting for N jobs";
  - **anything else:** escalate with the exact command (§8 rows).
- **The probe:** `WAITING_HOST`'s 1-minute probe (host spec §3.5) runs the connector hello
  too, so a run resumes as soon as the worker comes back on the new version.

## 10. Configuration and CLI

### 10.1 Laptop (local layer only, as all workers)
```yaml
# config/local/<profile>/profile.yaml
workers:
  desk-pc:
    paired:
      key: "base64 worker static key"          # the pin
      relay: wss://relay.example                # from the pairing code
      room: "AAAAAAAAAAAAAAAAAAAAAA"
      direct: 192.168.1.20:7790                 # optional
    root: /home/owner/dat-worker                # from the pairing reply; display and cleanup only
    jobs: 3
    drain: false
```
- **`Worker::check`** (`profile.rs:417`) refuses `paired` together with `ssh` or `command`.
  Entries without `paired` are checked exactly as today, so an entry with both `ssh` and
  `command` stays valid (`profile.rs:421-426`). `paired.key` must be 32 bytes, the relay URL
  must pass `check_relay_url`, and the room must be valid.
- **Not editable by hand:** `root` and `paired` come from pairing. The app's form shows them
  read-only (§11).
- **Nothing secret here.** The laptop's key is `data/worker/client.key`.
- **No shell for setup:** `shell_argv` and `worker_dat` return `None` for `paired`
  (`profile.rs:453-485`). `dat worker setup <name>` answers "desk-pc is a paired worker: set
  it up on that machine with `dat worker setup --local`".

### 10.2 Worker (its own root)
```yaml
# <worker root>/config/local/worker/profile.yaml   (already holds boxes: and jobs_max)
connector:
  listen: ["192.168.1.20:7790"]   # optional direct path; empty: relay only
update:
  auto: true                      # the default (D21)
  source: https://github.com/StastkaJan/dev-agent-team/releases/download
```
The relay URL, room secret and token have one home, `data/worker/relay.json` (0600), written by
`dat worker connector relay init <url>` and `relay token`; the profile doesn't repeat the URL.
There is no grace period: an update waits for running jobs however long they take (D20,
§9.4).
`listen` follows the phone rule: `0.0.0.0` needs an explicit entry (phone spec §3.2).

### 10.3 Commands

| Command | Where | Does |
|---|---|---|
| `dat worker setup --local [--systemd] [--images build\|check]` | worker | The checks of `dat worker setup` on this machine. From an unpacked release it installs that release into the asset root (§9.3); builds the images, installs both units, and checks linger. On an installed worker, only when idle (§9.3). Never sudo. |
| `dat worker connector serve` | worker (the unit) | Runs the connector. |
| `dat worker connector --systemd` | worker | Installs and starts `dat-worker-connector.service`. |
| `dat worker connector relay init <url> [--token-file <f>] [--force]` | worker | Makes the room secret and stores the token. Prints the room (and the `--allow-room` line for a self-hosted relay). `--force` makes a new room (§5.6). |
| `dat worker connector relay token --token-file <f>` | worker | Replaces the machine token; keeps the room and its secret, and restarts the connector (§4.3, §5.6, §7.5). |
| `dat worker connector relay show` | worker | URL, room, the token's id and expiry, and the last relay close code. Never the secret or token. |
| `dat worker connector rekey` | worker | New worker key; removes all controllers as `controllers rm` does (§5.6). |
| `dat worker pair [--replace] [--json]` | worker | 5-minute code (QR and text), then waits for the owner's `y` (§5.2). |
| `dat worker pair --endpoints` | worker | A code without a secret, carrying only the worker key and endpoints (§5.4). |
| `dat worker controllers [rm <name> [--keep-ops]]` | worker | List or revoke (§5.5). |
| `dat worker update [--to <v>] [--allow-downgrade] [--now]`, `update status` | worker | Self-update (§9.2); `--now` is the needed drain mode (§9.4). |
| `dat worker add <name> --pair <code> [--jobs N]` | laptop | Pair and save the entry (§5.2). |
| `dat worker add <name> --update-endpoints <code>` | laptop | New endpoints for the same pinned worker (§5.4). |
| `dat worker check / status / rm / drain` | laptop | Unchanged; for paired entries they go through `Transport::Paired` and report `via` and RTT. |
| `dat org …` | laptop (admins: any) | §7.5. |

### 10.4 The name clash, and the worker protocol registry
- **The rename:** the git `ext::` helper `dat worker relay --socket --id` (`main.rs:263-270`)
  becomes `dat worker git-pipe`, still hidden.
  - `pipe.rs::relay` becomes `pipe::git_pipe`.
  - `Msg::Relay` becomes `Msg::Pipe` in Rust, but **its wire spelling stays `{"relay":…}`**
    (`#[serde(rename = "relay", alias = "pipe")]`). The line only ever goes from the `ext::`
    helper to its local daemon (`worker/pipe.rs:30-33`, `daemon.rs:582`), and old and new meet
    in both directions: setup leaves a busy old daemon running after it replaces the binary
    (`worker/setup.rs:240-253`), so a new helper talks to an old daemon, and during a
    self-update an old helper can still talk to a new daemon. Keeping the written spelling
    works both ways with no protocol bump; the JSON key is invisible to users, so renaming it
    buys nothing.
  - `daemon.rs`'s `relays`/`relay_session` become `pipes`/`pipe_session`.
- **The old name** `relay` stays as a hidden alias of `git-pipe` for one release, because an
  `ext::` URL built by a running process names the binary's subcommand (`tunnel.rs:36-39`).
- **From now on,** "relay" in code, CLI and docs means only `dat-relay`, except that one JSON
  key.

**Worker protocol registry (both specs).** `worker/proto.rs` holds the protocol `VERSION`
(6 since peer repos, PR #37; 4 since R1a; 3 went to MCP on LAN workers, PR #29, released first), and since ADR 0017 the handshake agrees on the highest version in both sides' ranges (`MIN_VERSION`..`VERSION`, `check_hello_reply`); a peer from before ranges sends `version` only and speaks exactly that one. `JobSpec` isn't
`deny_unknown_fields` (`executor.rs:34-63`), so two builds that claim the same number but
differ in fields would silently drop data. Each version is therefore allocated here, once:

| `VERSION` | State | Plan | Adds |
|---|---|---|---|
| 2 | implemented | today | blobs, `ChangedFiles`, detached `prepare_worktree` |
| 3 | implemented | MCP on LAN workers (PR #29) | `mcp_call`, `mcp_reply`, `blob_get` of a stored blob, `mcp_probe` |
| 4 | implemented | spec A R1 | the `via` principal, op `owner`, `forbidden:`, `updating:`, `admin` |
| 5 | reserved | spec B B2b | `content_have`, `content_put`, `JobSpec.skills`, `content_missing:` (spec B §10.5); spec B takes the next free row after 6 |
| 6 | implemented | peer repos (PR #37) | `prepare_peer_worktrees` (`PeerCheckout.branch`, `reset`), `refresh_peer`, peer files, `GateSpec.target`, `SyncSpec.extra`, dat-box cwd |

- A plan that changes the wire takes the next free row in this table in the same change, and
  marks its row `implemented` when it sets `VERSION`. A unit test mirrors the table: the rows'
  versions are unique, and `VERSION` (`worker/proto.rs:13`) equals the highest `implemented`
  row, so two branches can't both ship "4" and a reserved row doesn't fail an earlier plan.
- **Delivery order:** R1 (the connector) and R2 (self-update) ship in the **same release**, so
  every relay worker installed from a release has an updater (§9.3); a checkout install gets
  `no_updater`. B2b (v5) is the first bump after
  that, and relay workers take it by self-update. SSH workers keep `dat worker setup` as today.

## 11. App touchpoints

- **Settings → Workers** (`app/src/Workers.tsx`):
  - **Add worker** offers *SSH* (today's form) or *Pair code*: a paste field, a name and jobs,
    which runs `dat worker add --pair` and shows the laptop key's fingerprint to read out to
    the worker's owner (§5.2).
  - **Paired rows** show transport `paired`, `via: direct|relay`, RTT, the worker's dat
    version, its update state, and the relay token's expiry warning when the connector
    reports one.
  - **Read-only fields:** `root` and endpoints.
  - **Set up** is disabled, with a hint that shows the `dat worker setup --local` line to run
    on the worker.
  - **Unpair** is `rm`, with the same refusals as today.
  - **Update endpoints** takes an `--endpoints` code (§5.4).
- **Inbox / `WAITING_HOST` card:** it shows the typed reason from §8 ("updating dat to X,
  waiting for N jobs", "worker offline", "no longer accepts this laptop: pair again"). For escalations it
  adds the one command that fixes it.
- **Run detail:** the machine line adds `via relay`, so a slow run is explainable. A run
  stopped while its worker was unreachable shows "cancel pending on desk-pc" until the cancel
  is delivered (§8).
- **`Workflows.tsx` legend:** the `WAITING_HOST` text (`app/src/Workflows.tsx:114`) becomes
  "its worker isn't answering or is updating".
- **Not in the app in v1:**
  - **Org token administration** (`dat org …`, CLI only, until spec B adds Settings →
    Organization).
  - **The worker-side screens**: pair code, controllers, update. They are CLI only in v1.
    Showing them in the app on the worker's own machine is a follow-up (§14).

## 12. Testing and acceptance

**Unit:**
- wire `0x03` parts: split at 65 518 bytes, order, EOF, `0x02` refused by the connector, JSON
  over 64 KiB refused;
- `Purpose` prologue: a phone-purpose initiator can't complete a handshake with a worker
  responder, and the reverse;
- the worker pairing code: prefix, decode, expiry, `--replace`, the `--endpoints` code (no
  secret; refused for a different pinned key), and consumption only at commit;
- the replay window: a duplicate stamp is refused, out-of-order parallel stamps are
  accepted, and a stamp 11 minutes off the worker's clock is refused while one that was once
  ahead is accepted after correction;
- the preamble: accepted only first and only on `connector.sock`; `via` on `daemon.sock`
  refused; after a preamble, a second line of `via`, `admin` or `relay` refused;
- principals use the full key hash: two keys sharing the 8-byte display fingerprint are
  different principals;
- the per-op table (§5.3): every row, for `key:` vs `key:`, `key:` vs `ssh:`, and `ssh:` vs
  `ssh:` (unchanged, `start` included);
- SSH compatibility (§5.3):
  - box owner, job `.owner`, blob owner and op fixtures written by a v2 daemon (raw
    `hello.client`, ops without `owner`) still match that laptop's SSH session under v4;
  - a `key:` principal can't follow, cancel or reuse those ops;
  - a `daemon.sock` hello whose `client` is exactly `key:<64 hex>` is refused, and an SSH
    fixture from a laptop whose hostname is `key` (`key:/home/alice/dat`) is served;
- `Worker::check`: `paired` with `ssh` or `command` refused, a legacy entry with both `ssh` and
  `command` still accepted, and `shell_argv` `None` for `paired`;
- relay `Admission`: snapshot parse, a revoked token closing rooms, an expired token refused
  with a stale snapshot, the 10-minute fail-open then 4412, a restart with a persisted
  snapshot, quotas (rooms, splices, per-IP dial rate), the token bucket;
- usage reporting: a duplicated and a lost post count once (cumulative per relay and day), and
  a token's two rooms are summed;
- the update manifest: bad signature, wrong version, wrong hash, a downgrade refused,
  `auto: false` and `min_updater` refused by an old updater, a key-slot rotation;
- the protocol registry: versions unique, `VERSION` equals the highest `implemented` row of
  §10.4's table; `Msg::Pipe` serialises as `{"relay":…}` and `{"relay":…}` and `{"pipe":…}`
  both parse;
- the hello compatibility check: same `proto` with one differing image context is
  incompatible; an image the laptop doesn't name isn't judged;
- the error contract (§6.5): `settled_err` is false for every new error type; escalation
  kinds leave `conn()` at once; opening wait kinds are retried and end as `WorkerLost`;
- the `updating:` refusal: a `start` while drained creates no op dir, returns `WorkerUpdating`
  without `conn.kill()` and with no pending cancel queued; Flow clears `ctx.remote_op`,
  records no `job_lost` and runs no `discard_work`, and the stage's fresh `start` after the
  update runs exactly once;
- a needed drain with one running op and a second stage's `start`: exactly one `WAITING_HOST`
  per refusal, the running op's follow never interrupted (one connection throughout), and the
  stage runs once after the update;
- slot waits: on a `key:` session a waiting upload waits for the latest holder's slot lifetime
  (receive deadline, plus the turn wait for `box_files`, plus the finishing margin); on `ssh:`
  it stays 60 s;
- org handles (§7.5):
  - an admin can't mint a second token for a live member handle; a machine handle gets a new
    token at any time;
  - a store-only member mints a successor with `tokens/self`, lists its own handle's tokens,
    and revokes the old one with a plain revoke; it can't list or revoke another handle's
    tokens, nor use `--compromised`;
  - recovery is refused while a live token holds the handle, and the refusal lists the live
    tokens; it succeeds after the last token is revoked or expired, is audited, and marks
    later releases;
  - a recovery without `--admin` gives a `store`-only token;
  - `revoke --compromised` on a token whose holder had minted a successor with `tokens/self`
    revokes the successor too, after which recovery succeeds;
  - `--compromised` on an already-revoked token clears its marks, and its audit event lists
    them, including marks set by the handle's other tokens;
  - a sole-admin handle with two tokens, both live: a compromised revoke of either revokes
    both and answers with the `reset-admins` hint;
  - the same handle, separately: a plain revoke of the first succeeds, and a plain revoke of
    the second is refused as the last admin;
  - `reset-admins` mints under a fresh handle, two resets on one day give two distinct
    handles, and the minted admin recovers the handle with `--admin`;
- `logout --forget` is refused while store items from that org are installed.

**Integration (in-process, `worker/testing.rs` style, plus a real `dat-relay` on loopback):**
- pair (with the owner's `y` over `connector-ctl.sock`) → IK → `hello` → a full op through the
  relay;
- pairing faults:
  - the `paired` reply lost: the retry gets the same reply;
  - a crash between the worker's commit and the laptop's save;
  - a second key redeeming the code first: the owner says `n`, `dat worker pair` keeps
    waiting, and the right laptop then pairs with the same code;
  - `--replace` while the old controller has a running op;
  - a laptop's `pair` with a valid `pairing.json` but no `pair_wait` session: refused; Ctrl-C
    of `dat worker pair` deletes `pairing.json`;
- the same through the direct listener, and the fallback when direct points to the wrong
  machine;
- an unpaired laptop refused before any RPC byte reaches the daemon (the daemon log shows no
  session);
- a relay that splices to another connector: "worker key mismatch", and no RPC byte sent;
- revocation mid-op with `controllers rm`: the connection closes with 4401 and the op is
  cancelled; with `--keep-ops` the op runs on; with the connector stopped, the op is still
  cancelled and the key is refused once the connector starts;
- an SSH session on `daemon.sock` sending `via` or `admin`: refused;
- the git pipe across versions: an old helper against a new daemon, and a new helper against
  a busy old daemon left running by setup, both complete a fetch;
- largest legal lines: a 4 MiB line, a 64 KiB git chunk, a 300 MiB blob (refused at 256 MiB),
  and a stalled daemon reader (the 8 MiB queue, then the pair closes and resumes);
- a throttled link (tc netem or an in-process shaper, 1 Mbit/s, 300 ms):
  - a 1 MiB line survives the scaled write deadline;
  - liveness holds during a large transfer;
  - a 200 MiB blob both up and down and an 8 MiB `files:` shipment finish under the
    size-scaled deadlines (§6.2);
  - four large uploads hold the blob slots while a fifth, small one waits and then finishes;
  - four `files:` shipments that finished receiving and wait for busy keys hold the file slots
    while a fifth, small one waits and then finishes;
- a phone and a worker on one relay at once, each in its own room, with neither disturbed;
- 6 connectors behind one IP on the hosted admission mode: no per-IP refusals.

**Fault injection (extends workers spec §10):**
- kill the relay mid-agent-job and mid-git-fetch: one job, no duplicate `stream.jsonl` lines,
  and the fetch retried;
- kill the connector, and kill the daemon;
- `systemctl --user restart dat-worker-connector` during an agent job: the job keeps running,
  and the laptop follows it after the reconnect;
- a stop during an outage: the run is `DONE` and shows "cancel pending", and the cancel is
  delivered on the next connection;
- a saved running op, then a needed drain: the laptop's reconnect gets `updating`, `dat serve`
  restarts, and after the update the run picks up that op's result, with no second job;
- a relay that drops every connection every N seconds during a full sandbox run
  (`dat-sandbox-e2e`, issue track and PR review track on the paired worker): both reach their
  end state.

**Self-update (VM or container with systemd --user).** Each case names the §9.4 state it
exercises.
- Happy path: an actual published-layout tarball (with `dat-proxy`), signed with a test key in
  a test slot: update, all five setup images built under staging tags, retagged at the swap,
  health, then use.
- Rollback and `repair`:
  - a release whose connector exits at once: rolled back, live tags pointing at the previous
    release's images again with no rebuild, `update_failed` reported, and not retried;
  - after that rollback no attempt is left, and the next incompatible hello gets
    `update_failed`, not `updating`;
  - an image-only update (same protocol) whose health check fails late: an SSH client that
    matches the new images sends `start` to the restarted daemon during `applying` and is
    refused `updating:` with no op dir. After the rollback restart the same `start` is admitted
    and runs once, and no job is killed;
  - a release with `rollback_to_previous: false` that fails health ends in `repair`; a running
    connector answers `update_failed` with "manual repair"; `dat worker update` is refused;
    `setup --local` from a tarball clears it.
- `fetching` and `building`:
  - an image build that fails deterministically after two images built: the attempt fails, no
    live tag changed, the staging tags are gone, and jobs ran throughout (no drain);
  - an image build failing transiently, then succeeding: one update, no `failed` mark, and no
    drain while it retried;
  - an attempt whose build keeps retrying while the connector restarts twice: still abandoned
    6 h after its `started_at`;
  - a connector restart while fetching, and another while a build retries, on an idle worker
    with a needed and with an optional attempt: no drain is sent, and a compatible laptop
    starts a job right after;
  - the download source unreachable: retried, then failed after 6 h, and the laptop gets
    `update_failed`;
  - a release with `auto: false` or a too-high `min_updater`: an incompatible laptop gets
    `manual_update`.
- `draining`:
  - a protocol-changing update with a running op: new starts are refused `updating:`, the
    laptop shows "waiting for 1 job", the op finishes, then the update applies and the laptop
    picks the result up;
  - `dat worker update --now` with a running op and a compatible laptop: that laptop stays
    connected, follows and cancels its op, and has new starts refused `updating:`; the op
    finishes, then the update applies; the op is never failed;
  - a protocol-unchanged update racing a `start`: either the start runs and the update waits,
    or the start is refused `updating:`; never a start killed by the restart;
  - an optional attempt on a busy worker: `update status` shows "waiting for an idle moment",
    and a compatible laptop keeps starting jobs until the daemon grants the drain at an idle
    moment; then step 4 follows at once;
  - a daemon restart, and separately a connector restart, during a drain that waits on a
    running job: the drain is re-sent before any laptop is admitted; killing the connector
    lifts its drain with its session.
- `applying`:
  - a hello sent between the retag and the connector restart, and again during a re-run
    `update apply` after a crash: both get `updating`, never `images_missing`;
  - `update apply`'s own connector restart at step 4: the new connector doesn't start a second
    apply while the unit is active, and answers hellos normally once the attempt commits;
  - the relay down during the health window: the update still commits;
  - a crash (kill -9 of the apply unit) at each step of §9.4: the next start resumes or rolls
    back.
- Crash before the swap: with every image built, the attempt resumes without rebuilding, with
  live tags and `current` unchanged until step 4 and no `failed` mark.
- Superseding:
  - before step 4, including during a drain, a hello that would itself start an attempt for
    another version abandons a controller-started attempt (its staging tags gone, any drain
    lifted, no `failed` mark) and starts one for that version;
  - an owner's `dat worker update --to X`, with a compatible laptop on the worker's current
    release, keeps its attempt through that laptop's hellos and probes; only the owner's later
    `--to Y` supersedes it;
  - turning `update.auto` off abandons a controller-started attempt at the next hello.
- Going back:
  - a laptop that went back from N+1 to N: the worker returns to its retained N; the same with
    an equal `proto` and only an `agent-base` change;
  - refused with `laptop_older` when N+1's manifest says `rollback_to_previous: false`, and
    with `auto_update_off` when `update.auto` is off;
  - a return to the retained N whose build fails or is interrupted: every `:dat-N` and
    `:dat-<N+1>` tag still points at its original image afterwards; with intact `:dat-N`
    images the return builds nothing.
- Refusals: live images pruned on a worker whose asset root matches the laptop gets
  `images_missing`, never "images out of date"; a laptop on N+1 with an equal `proto` and
  changed images, on a worker with `update.auto: false`, gets `auto_update_off`.
- `setup --local` on an installed worker:
  - against an actual v2 daemon (built from the baseline commit) running jobs: refused with the
    conversion procedure; after the laptop's `dat worker drain` and a stop, the re-run converts
    it, units replaced after `y`, and the next update is automatic;
  - from a release on a worker installed from a v4 checkout: idle, it drains and converts, units
    replaced after `y`, and the next update is automatic;
  - with a running op: refused after its build, nothing live changed, its staging tags gone,
    no drain left, and the op finishes;
  - a failed image build, and a Ctrl-C during the build: no drain remains, live tags and
    `current` unchanged, and the next `start` runs;
  - a Ctrl-C or kill of the CLI after the drain is granted and before the stop: the drain is
    lifted with its session;
  - an incompatible hello during the install: answered `updating`, and no attempt starts;
  - while an update attempt is open: refused.

**Acceptance (manual, real network):**
1. A worker on a home network behind NAT, with no inbound ports and no SSH from the laptop.
   Its owner runs `loginctl enable-linger`, sets `connector.listen` to its LAN address
   (§10.2), runs `dat worker setup --local --systemd` (linger reported as on), then
   `dat worker connector relay init <hosted> --token-file …`, then `dat worker pair`, so the
   code carries both the relay and the direct endpoint.
2. A laptop on another network pairs with `dat worker add desk-pc --pair <code>`. The worker
   appears healthy in Settings → Workers with `via: relay`.
3. A full atlas issue run reaches PR_DRAFT on that worker, and a PR review run posts its
   drafts. A packet capture on the relay host shows only TLS. The relay log shows only room
   events and byte counts.
4. On the same LAN, the next connection reports `via: direct`.
5. Rebooting the worker brings it back without anyone logging in (linger), and the run
   resumes or redoes from checkpoint.
6. Releasing a new protocol version and updating the laptop while a job runs on the worker:
   the run waits in `WAITING_HOST` with "updating dat, waiting for 1 job", the job is not
   killed, and the run continues on its own once the worker has updated.
7. `dat org token revoke` on the worker's machine token: within 60 s the worker is offline
   ("worker offline" on the laptop; the connector log on the worker says the token was
   revoked). `dat worker connector relay token --token-file <new>` brings it back on the same
   room. The pairing is untouched.
8. LAN SSH workers and the phone over the relay still pass their existing tests unchanged.

## 13. Design-review findings and where they are addressed

| Finding | Resolution |
|---|---|
| Claude C1 / Codex C1: no identity, admission ≠ authority | Resolved: §5. Noise IK with pinned keys and per-principal authorization. Relay tokens never authorize (§7.1). |
| Claude C2 / Codex I4: setup and upgrade need a shell | Resolved: local setup (§10.3) and signed self-update (§9). No shell over the relay. |
| Claude C3 / Codex I3: nothing dials out, bootstrap | Resolved: the connector unit, linger and the sequence (§4). Corporate blocking of WSS and HTTP proxies: accepted limit (§1). |
| Claude I1: role inversion, relay limits | Resolved: path aliases (§6.4), the connection budget (§6.2) and per-token socket counting (§7.3). Probe multiplexing: deliberately not done (§6.2). |
| Claude I2 / Codex I5: 64 KiB frames vs 4 MiB lines | Resolved: byte-stream parts (§6.1), with the relay cap unchanged. |
| Claude I2 / Codex I6: bandwidth, backpressure, timeouts | Resolved: §6.2 and quotas (§7.3). Published envelope; priority within one stream: accepted limit. |
| Claude I3: why not ProxyJump + autossh | Answered by D6/D7. The target is a worker its owner sets up once, with no SSH key exchange, no VPS of their own (the hosted relay) and no shell access. `ProxyJump` stays possible with `ssh:` today and is documented in `docs/features/workers.md`. |
| Claude I4 / Codex I9: relay trust and metadata | Resolved: §7.1, with log retention in §7.2 and §7.5. |
| Claude I5 / Codex I8: accounts and hosted service | Resolved by D2/D3/D17: invite tokens, no email, one org service whose contract this spec owns (§7.5). Machine tokens (`relay`) and member tokens (`store`) never overlap; neither is worker authority. |
| Codex I2: phone protocol is not worker RPC | Resolved: purpose prologue, separate keys and codes, and the connector never dispatches phone calls (§5.1). |
| Codex I7: failure contract | Resolved: §8. |
| Claude M1: `dat worker relay` name | Resolved: §10.4. |
| Claude M2: reconnect semantics | Resolved: §8, with the fault injection through a real relay (§12). |
| Claude M3: direct address for a relay worker | Resolved: §6.3 (the connector's own listener, not SSH). |
| Claude M4: allow-list removal needs a restart | Resolved: active drop on reload; token revocation within 60 s while the org service is reachable, and the outage bound stated in §7.4 (D18). |
| Claude M7: via and RTT in status | Resolved: §6.3, §11. |
| Codex M1: baseline drift between specs | Resolved: §2 (stop semantics, legacy `ssh`+`command` entries, MCP refused on workers, app paths). |
| Codex M3: "like Orca" is not testable | Resolved: concrete journeys and acceptance (§12). |
| Claude I6-I8, M5, M6; Codex C2, I1, I10-I12, M2 | Deferred to spec B (store, skills, pinning, licensing). |
| Owner's CLI to connector control | §4.3. |
| SSH owners and ops from before v4 | §5.3 (on-disk strings unchanged, ownerless ops are SSH ops). |
| Which errors settle an op | §6.5 error table. |
| Member token replacement without an admin | §7.5 (self-listing and plain self-revoke). |
| Update attempt states, hellos during a drain, `setup --local` on a busy worker | §9.3, §9.4. |

## 14. Delivery

| Plan | Contents |
|---|---|
| R0 | §10.4 rename (`git-pipe`, `Msg::Pipe`, whose wire spelling stays `relay`; no version bump). `crates/remote`: `Purpose` prologue, `0x03` parts, generic `room.rs` and store. Relay path aliases and active drop on reload. No behaviour change for users. |
| R1 | Connector, `connector.sock` and `connector-ctl.sock`, pairing with confirmation, controllers, preamble and principal (SSH records unchanged), per-op authorization, the `updating:` refusal and the §6.5 error contract, protocol v4, `Transport::Paired`, size-scaled deadlines and slot waits, direct listener, typed errors and `WAITING_HOST` reasons, Settings → Workers pairing. Usable with a self-hosted relay. |
| R2 | Signed release manifest and `dat-proxy` in the tarball, the state/asset layout and `dat worker setup --local` installing into it (idle-only on an installed worker), the hello's image check, `dat worker update`, staged image builds, drain, automatic update on request, rollback and crash recovery. |
| R3 | `dat-org` with the §7.5 contract (tokens, kinds, scopes, usage, admission), relay `Admission::Tokens` with the persisted snapshot, quotas and usage reporting, `dat org`, hosted deployment. |

- **Ordering:**
  - R1 and R2 may merge separately, but **ship to users in the same release**: a relay worker
    installed without the updater would need its owner for every later bump, and would need a
    layout migration (§9.3, §10.4). Until R2 merges, R1 is tested with a self-hosted relay
    only;
  - spec B's B2b (v5, §10.4) comes after that release, and relay workers take it by
    self-update;
  - R3 can run in parallel with R2. Spec B's B3 adds the store endpoints to R3's service.
- **Follow-ups:**
  - the app panel on the worker machine;
  - more than one controller per worker, and several worker roots per Unix user;
  - laptop key rotation (per-worker keys or a coordinated rotation);
  - in-place relay token rotation;
  - monthly byte caps and several hosted relay instances (durable shared accounting);
  - `dat remote` (phones) on the hosted relay;
  - HTTP proxy support for the relay dial;
  - aarch64 release builds (and so self-update there).

## 15. Open questions for the author

1. **Hosted domain and region.** `relay.<domain>` and `org.<domain>`: which domain, and one
   region at first? Latency matters for workers far from it.
2. **Quota numbers** (§7.3) are guesses. Do 8 MiB/s per room and 20 rooms per org match what
   you are willing to pay for per invited org, given that v1 records but doesn't cap monthly
   bytes?
3. **The signing key's custody** (§9.1): GitHub secret plus an offline backup, or a hardware
   key and manual signing per release (safer, slower)?
4. ~~`update.auto` on by default~~: decided, on (D21).
5. **Is `crates/org` open source in this repo** (the spec assumes yes, MIT), or private?
