# Android remote: a thin phone client for the host

Status: draft for review, 2026-10-31.

## 1. Goal

A Tauri Android app controls the main host PC. The host keeps controlling the workers, so
the phone is a thin client. It holds no DB, no repos and no credentials, only its own key
and the paired host.

On the phone you can:
- work the **Inbox** (answer questions, approve or correct plans, start the code review
  before a PR);
- browse **Reviews** and **Workflows**, and drill into IssueDetail, JobView and
  ReviewView (verdict and comments);
- open, attach to and close **terminals on the host**. Sessions persist and are shared with
  the desktop app (like Orca, but only for the main host).

Non-goals for v1:
- Tickets, Chat, Usage, Creds, Settings, workers setup and package authoring on the phone
  (they stay desktop-only);
- terminals on workers (run `ssh <worker>` inside a host terminal yourself);
- the relay and push notifications while the app is killed (phase 5);
- iOS and the Play Store (signed APK installed by hand).

## 2. Decisions

| Topic | Decision |
|---|---|
| Host server | New `dat remote serve`, its own long-lived process, separate from `dat serve`. |
| Code sharing | The app's host-side command logic moves into a new `crates/api`. Desktop commands and the remote server both call it. |
| Phone side | The same `app/` crate built for Android. Its Tauri commands keep the desktop names and forward each call to the host, so the frontend's `invoke()` and `listen()` stay unchanged. |
| Network | Direct over a tailnet or VPN (or LAN) to configured listen addresses. A relay comes later as a dumb forwarder. |
| Security | Noise IK over WebSocket (`snow`, `Noise_IK_25519_ChaChaPoly_BLAKE2s`). Paired once with a QR code (XXpsk with a one-time secret). Unknown keys are rejected. Devices can be revoked. |
| Authorization | The host enforces an allowlist of remote commands. A paired device has full shell access as the host user through terminals. |
| Terminals | tmux on a private socket (`tmux -L dat`) holds the sessions. Each attach runs `tmux attach` in a PTY (`portable-pty`). |
| Desktop terminals | A new shared Terminals tab, connected over the unix socket `data/remote/local.sock` (mode 0600, no Noise). |
| UI | One React codebase. `VITE_MOBILE` selects the mobile tab set and layout. Terminals use xterm.js. |

## 3. Architecture

```
phone (Tauri Android)                         host PC
┌─────────────────────────┐                   ┌──────────────────────────────────────────┐
│ React UI (same codebase)│                   │ dat remote serve                         │
│  invoke("inbox") ...    │                   │  ├─ api: crates/api (same fns as desktop)│
│ Rust: remote client     │ ══ WS + Noise ══▶ │  ├─ events: inbox-changed, ...           │
│  forwards every command │                   │  ├─ terminals: tmux -L dat  + PTY attach │
│  re-emits host events   │                   │  └─ pairing, devices.json                │
└─────────────────────────┘                   │ dat serve (unchanged), data/dat.db       │
                                              │ desktop app ── local.sock ──▶ terminals  │
                                              └──────────────────────────────────────────┘
```

### 3.1 `crates/api`
This is a pure move of the host-side logic from `app/src-tauri/src/main.rs`. Signatures and
types stay as they are (serde types shared with the frontend's `types.ts`).

- Reads: `inbox`, `issues`, `issue_detail`, `job`, `review`, `findings`, `review_requests`,
  `app_packages`, `packages`.
- Actions: `answer`, `submit_review`, `start_review`, `start_ticket`, `stop_action`.
  `start_ticket` stays desktop-only: it isn't in the remote allowlist (§4.3).
- Inbox watching: `InboxWatch::poll(&Host) -> InboxPoll { open, new, first, changed }`
  replaces the `watch_inbox` loop. The desktop notifies from it, and `dat remote` will
  broadcast from it to its connected clients.
- Everything host-side moved, including settings, usage, creds, chat and workers. The remote
  allowlist (§4.3) decides what's remote.
- Streaming commands (`worker_setup`, `chat`) take an `impl Fn(Value) + Send + 'static`
  callback.
- Helpers moved along: `root`, `db_path`, `open`, `dat_bin`, `dat`, `dat_input`, transcript
  parsing (`entries`, `tool_title`, `clip`) and the existing unit tests.

The desktop keeps only the Tauri-specific commands (open_url, open_config, notifications,
tray) in `app/src-tauri`.

### 3.2 `dat remote serve`
- New `remote` module in `crates/dat` with subcommands `serve`, `pair`, `devices` and
  `devices rm <name>`.
- Config lives in the local layer: `remote: { listen: ["100.x.y.z:7777"], max_terminals: 8 }`.
  If `listen` is empty, only the local socket is served. Binding to `0.0.0.0` needs an
  explicit entry.
- Files under `data/remote/`: `host.key` (mode 0600), `devices.json`, `pairing.json` (the
  pending one-time secret and its expiry), `local.sock`, `tmux.conf` and `remote.log`.
- Runs as a systemd user unit (`dat remote serve --systemd` installs it, like the worker
  setup does). Restarting `dat serve` doesn't touch it.

### 3.3 Phone side (`app/src-tauri`, `cfg(target_os = "android")`)
- A `remote` module owns a single connection task: WS → Noise IK → frames. It reconnects
  with backoff (1 s up to 30 s).
- A macro generates the forwarding commands: `inbox(args) → remote.call("inbox", args)`.
  Streamed calls take a `tauri::ipc::Channel` and forward the chunks into it. Host events are
  re-emitted with `app.emit(name, payload)`.
- Extra phone-only commands: `remote_status`, `remote_pair(qr_payload)`, `remote_forget`.
- The phone's key and the paired host are kept in the app's private storage.
- Not compiled for Android: rusqlite, tray, autostart, opener-for-config and `dat_bin`.

## 4. Protocol

### 4.1 Transport and handshake
- `ws://<addr>/v1`, binary messages only. Every message after the handshake is exactly one
  Noise transport frame (≤ 65535 bytes, so larger payloads are chunked by the sender).
- Wire envelope: the first byte of every plaintext part is `0x00` (a JSON fragment, more to
  follow), `0x01` (the last JSON fragment; a single `0x01` part is valid) or `0x02` (terminal
  data, `[0x02][session u32 BE][bytes]`). A plaintext part is at most 65519 bytes.
- Protocol and client: `crates/remote` (dat-remote); the server is its `server` feature.
- Normal connection: Noise IK. The phone knows `host_pubkey` from pairing. The host accepts
  the connection only if the phone's static key is in `devices.json`, and updates its
  `last_seen`.
- Pairing connection: Noise `XXpsk3` with the one-time secret as the PSK. After the
  handshake, the phone checks that the host's static key equals `host_pubkey` from the QR
  code (if not, it aborts), then sends `{"pair":{"device_name":"…"}}`. The host checks that the secret
  is unused and not expired, saves the device, deletes `pairing.json` and replies
  `{"paired":{"host_name":"…"}}`.

### 4.2 Pairing
- `dat remote pair` (or Pair device in desktop Settings → Remote) writes `pairing.json` with a
  32-byte random secret and a 5-minute expiry. It shows a QR code and a text form of
  `dat-pair:v1:<base64 {addr, host_pubkey, secret, exp}>`. Only one pairing can be pending at
  a time, and running pair again replaces it.
- `dat remote devices` lists `{name, pubkey fingerprint, paired_at, last_seen}`. `rm` revokes
  a device and drops its live connections.

### 4.3 Messages
JSON inside the frames, except for terminal data.

| Direction | Shape |
|---|---|
| call | `{"id":7,"call":"inbox","args":{}}` |
| result | `{"id":7,"ok":<value>}` or `{"id":7,"err":"<message>"}` |
| stream chunk | (not used in v1: no allowlisted command streams) |
| event | `{"event":"inbox-changed","payload":<value>}` |
| terminal data | binary part `0x02 [session u32 BE][bytes]` (output from host, input from phone) |

- The allowlist is `REMOTE_COMMANDS` in `crates/remote/src/lib.rs`: `inbox`, `answer`, `issues`,
  `creds`, `issue_detail`, `job`, `review`, `submit_review`, `findings`, `review_requests`,
  `start_review`, `stop_action`, `packages`, `app_packages`, `cached`, `log_ui_error` (plus the
  terminal commands in §5 once they land). `start_ticket` is desktop-only. Every other call gets
  `err: "not allowed remotely"`.
- On disconnect, calls still waiting fail on the phone with `err: "disconnected"`. Calls
  aren't replayed, because actions aren't idempotent, so the UI shows the error and the user
  retries. Terminal attachments are restored after reconnecting.
- Version: the `/v1` path. The host rejects unknown major versions with a WS close reason
  the phone shows ("update the app").

### 4.4 Relay
`dat-relay` (`crates/relay`) is a WS forwarder that only sees Noise ciphertext. It receives
the host's relay secret on the host's sockets, which is what owns a room. It still can't read
traffic or impersonate either side, because the IK handshake, replay check, newest-wins and revocation all happen end to end between the
phone and the host. It serves plain WS; TLS comes from a reverse proxy (see `docs/relay.md`).

- **Host secret and room ID:** the secret is 32 random bytes, base64url without padding
  (43 chars), made by `dat remote relay init <url>` and stored in the profile as
  `remote.relay: {url, secret}`. The room ID is `base64url(SHA-256(secret)[..16])`, 22
  chars, which the relay derives. The pairing payload gains optional `relay` and `room`
  fields (the room, never the secret); old codes still decode. Every paired or revoked
  phone knows the room, so the room alone must not give control: only the secret does.
- **Endpoints:**
  - `GET /v1/host` with the header `X-Dat-Relay-Secret: <secret>`: the host's control
    socket. One per room. A newer one replaces the older, which is closed with 4409
    `replaced`.
  - `GET /v1/phone/<room>`: a phone. The relay picks a random connection ID (16 bytes,
    base64url) and sends `{"incoming":"<id>"}` as a text frame on the control socket. What the
    phone sends meanwhile (a few small messages) is held and passed to the host first. It
    waits up to the splice timeout (10 s) for the host. With no control socket the phone
    is closed with 4404 `host offline`; if the host doesn't dial in, with 4408.
  - `GET /v1/host/<id>` (same header): the host's data socket for that phone. The relay splices
    binary messages both ways, as is, until either side closes or one leg is silent for
    the idle time (180 s). A close frame from one side is passed on to the other, so
    a 4401 `unknown device` from the host reaches the phone. WS pings and pongs are per hop
    and never passed on: the relay pings each leg every idle/3 and answers pings itself. A
    text frame on a data socket closes the pair with 1003.
- **Liveness is end to end:** a relay or proxy can answer WS pings, so they prove nothing
  about the far end. Keepalive and probe are encrypted messages inside Noise,
  `{"ping": n}` answered by `{"pong": n}`; either side answers a ping at once. The host sends
  one every 30 s (with a WS ping for the hop) and closes a phone nothing decrypted from for
  90 s. The phone closes after 75 s with nothing decrypted, and `kick()` while connected sends
  a ping and drops the link if its pong isn't back within 3 s.
- **Host:** `Server::relay(url, secret)` keeps the control socket up with backoff (1 s to
  30 s). On `incoming` it dials the data socket and runs the same accept path as a direct
  connection: pre-auth gate (a per-room cap of 8 stands in for the per-IP cap), Noise
  handshake, pairing or device branch, device loop.
- **Phone:** tries the direct address first (3 s for the connect and the Noise handshake),
  then the relay: also when the direct path connects but the handshake fails (another machine
  at that address). When both fail the error names both. The
  status says `via: "direct"|"relay"`.
- **Limits** (over a limit: close 4429 `busy`): 1000 rooms, 8 pending phones per room, 32
  sockets per client IP, messages and frames at most `MAX_NOISE + 1` bytes. The relay logs
  one line per room event to stderr, with a 6-character room prefix, and never a payload.
  A client counts as its IPv4 address, or its /64 for IPv6. Before the upgrade, at most 4
  upgrades are in progress per TCP peer (256 in all); behind a proxy (`--trust-forwarded`)
  that per-peer cap is off and the per-IP socket cap is taken after the upgrade. Pre-upgrade
  refusals (the per-IP and upgrade-slot limits) drop the TCP connection without a close
  code. A phone that closes while waiting gets the close reply.
- **Allow-list:** `--allow-room <room>` (repeatable) and `--allow-rooms-file <path>` (one
  room per line, `#` comments, re-read on SIGHUP). With one, a control socket for an
  unlisted room is closed with 4403 `room not allowed` and a phone for it gets 4404; the
  host takes 4403 as a configuration error (one hint in the log, retry at the slowest pace).
  Without one the relay is open and says so once at start.
- **Close codes:** 4400 missing or bad secret header, or bad room (a room given as the
  secret too), 4403 room not allowed, 4404 offline or unknown, 4408 timeout or idle, 4409 replaced, 4429 busy.

## 5. Terminals

- tmux server: `tmux -L dat -f data/remote/tmux.conf`. The conf sets `status off`,
  `prefix None`, `history-limit 20000`, `window-size latest` and `mouse on`. The server
  outlives `dat remote serve`.
- Session ID: the tmux session name `dat-<n>`. Title, cwd and created time are stored as
  tmux user options (`@title`, `@cwd`, `@created`), so `term_list` needs no state file of
  its own.
- Commands:
  - `term_list` returns `[{id, title, cwd, created, attached}]`.
  - `term_new {cwd, command?, title?}` returns `{id}`. `cwd` must canonicalize to a path
    inside an allowed root: `$HOME`, the repo checkouts in `repos.yaml`, or `data/worktrees/*`.
    It must exist. With no `command`, the login shell runs. Presets in the UI: shell,
    `claude`, `codex`, `dat status`. The allowlist is where a terminal starts, not a
    security boundary: a paired phone has a full user shell. Pairing and the 0600 local
    socket are the boundary.
  - A `command` whose first word is `claude` or `codex` does not run on the host: the session
    runs `dat agent-term --cwd <dir> -- <command>`, which starts the agent in its container
    with an implementer job's image, hardening and egress allowlist (via `dat-proxy`), a dat
    credential (the one picked in New terminal from `term_creds` = `dat agent-term --list`;
    Automatic: reserved-for-human ones first, then the pool; never the host's ~/.claude or ~/.codex), and
    the folder at /work (a worktree's git dir read-only). The folder must be in a repo checkout
    or `data/worktrees`, and must not hold the dat root. The session ends with the agent, and
    closing it removes the container (label `dat.term`, not `dat.job`, so a restarted serve
    leaves it alone). Without the launcher such terminals are refused, never run on the host.
    `claude` typed into a Shell terminal is still the host's.
  - `term_attach {id, cols, rows}`: the server spawns `tmux -L dat attach -t <id>` in a PTY
    of that size and streams the PTY output as terminal data frames. There is one PTY per
    attachment.
  - `term_resize {session, cols, rows}` and `term_detach {session}` act on an attachment;
    `term_kill {id}` ends the tmux session.
  - Input arrives as terminal data frames and is written to that attachment's PTY.
- Limits: `max_terminals` sessions in total. Output is read in chunks of at most 32 KiB per
  frame. Output applies backpressure: when 64 chunks are unsent, the server stops reading that
  attachment's PTY until it catches up. tmux copes with a slow client (it stops writing to it
  and redraws later), so a flood over a slow link just slows down instead of detaching. Input
  past 64 unwritten chunks drops the attachment with `term-detached {reason: "lagging"}`.
- If tmux is missing, `term_*` returns `err: "tmux is not installed on the host"` and
  `dat doctor` reports it.

## 6. UI

- **`VITE_MOBILE=1`:** the phone build shows the tabs Inbox · Reviews · Workflows ·
  Terminals in a bottom tab bar with a single-column layout. Drill-downs work as on the
  desktop.
- **ReviewView on narrow screens:** unified diff only, and comments open as a bottom sheet.
- **Connection screen** (phone only, shown until paired and whenever disconnected for
  longer than 3 s):
  - Scan QR (barcode-scanner plugin), or paste the `dat-pair:` text;
  - host name and address, status (connected / reconnecting / unpaired);
  - Forget host.
- **`Terminals.tsx` (shared):**
  - session tabs, and New terminal (cwd picker from the allowed roots, presets);
  - xterm.js with the fit and web-links addons;
  - on the phone, an extra key row above the keyboard: Esc, Tab, Ctrl (sticky until the
    next key), arrows, `|` and `~`.
- **Desktop app:** a Terminals tab over `local.sock`, plus Settings → Remote with Pair device
  (QR) and the device list with revoke. It doesn't edit the listen addresses: it shows a note
  that they live in `remote.listen` and an Open config button.
- **Notifications:** while the app is alive, `inbox-changed` → an Android local notification
  through `tauri-plugin-notification`.

## 7. Android build

- Toolchain: Android SDK (`~/Android/Sdk`, already present), the NDK, Rust targets
  `aarch64-linux-android` and `x86_64-linux-android`, and `ANDROID_HOME` / `NDK_HOME`.
- `pnpm tauri android init` generates `app/src-tauri/gen/android` (committed).
  `pnpm tauri android dev` runs on a device over adb, and `pnpm tauri android build --apk`
  builds an APK signed with a local keystore (kept out of the repo).
- CSP: the phone webview talks only to Tauri IPC. The WS connection is opened from Rust, so
  the CSP stays the same.
- Desktop-only crates and plugins are gated with `cfg(not(target_os = "android"))` in
  `Cargo.toml` (`[target.'cfg(...)'.dependencies]`).

## 8. Phases

Each phase can ship on its own.

1. **Shared commands:** create `crates/api` and move the code into it. The desktop wraps it.
   No behavior change, and existing tests pass.
2. **Remote server:** `dat remote serve` with Noise, pairing, devices, the allowlist, calls,
   events and streams, and the systemd unit.
3. **Host terminals:** tmux + PTY attach, `local.sock`, the desktop Terminals tab and
   Settings → Remote.
4. **Android app:** forwarding commands, the connection and pairing screen, the mobile
   layout, terminals with the extra key row, and local notifications.
5. *(later)* Relay; push notifications through FCM.

## 9. Testing

- **Unit tests:**
  - frame chunking and the 65535-byte limit;
  - message encoding;
  - the allowlist;
  - pairing: expiry, single use, replacing a pending pairing;
  - the device revoke check;
  - cwd allowlist canonicalization (`..`, symlinks out of the root);
  - the tmux.conf content.
- **Integration tests** (`crates/dat`): start a real `dat remote serve` on a temp root with a
  test Rust Noise client.
  - Pairing: pair → IK connect → `inbox` → `answer`. A key that isn't paired is rejected, and
    a revoked device is cut off.
  - Terminal: `term_new` → attach → send `echo hi\n` → read `hi`. Drop the socket,
    reconnect, reattach, and the session still has the output. `term_kill` removes it.
    Skipped if tmux is missing.
- **UI:** screenshots at phone width (≈390×844) through the dat-ui-screenshot skill for
  Inbox, ReviewView and Terminals.
- **Manual acceptance on a real phone:**
  - pair over the tailnet;
  - answer an inbox item;
  - run `claude` in a terminal, switch Wi-Fi to LTE in the middle, and confirm it reattaches;
  - the desktop sees and attaches to the same session;
  - revoking the phone disconnects it.

## 10. Risks

- **A paired phone is a full shell.** A lost phone means revoking it from the desktop or the
  CLI. The key is held in app-private storage, and v1 has no extra biometric lock (we could
  add one later through a plugin).
- **Android kills background connections.** Expected. The app reconnects on resume, and
  sessions live on the host.
- **tmux version differences.** We rely only on long-stable features (user options,
  `window-size latest` needs tmux ≥ 2.9). `dat doctor` checks the version.
