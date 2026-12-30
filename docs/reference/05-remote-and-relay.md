# Remote access: phone app, Noise channel, relay

How the Android app, the desktop's terminal panel and the optional `dat-relay` reach a dat host: the `dat-remote` crate (protocol, client, host server), the `dat-relay` crate, `dat remote` CLI and the phone side of the Tauri app.

## High level

A dat host runs `dat remote serve`. It listens on the addresses in profile `remote.listen` for WebSocket connections from paired phones, speaks Noise over them, and maps an allowlisted set of calls onto `dat-api` (inbox, answers, reviews, tmux terminals). It also opens a plaintext unix socket (`data/remote/local.sock`) that the desktop app on the same machine uses for host terminals.

A phone pairs once with a short-lived code (QR or text). Pairing exchanges static X25519 keys; afterwards every connection is a Noise IK handshake that the host admits only for keys in `data/remote/devices.json`. When the phone cannot reach the host directly (no tailnet or LAN path), it can go through `dat-relay`, a WebSocket forwarder on a VPS that splices the phone's socket to a socket the host dials out. The relay only ever sees Noise ciphertext.

The phone keeps one connection up with backoff (`Remote`), tries the direct address first and the relay second, and shows whether it is connected "direct" or "via relay".

```mermaid
flowchart LR
    Phone["Android app (phone_core)"]
    Desk["Desktop app (Tauri)"]
    subgraph Host["dat host"]
        Serve["dat remote serve (Server)"]
        Api["dat-api Host"]
        Tmux["tmux server -L dat"]
    end
    Relay["dat-relay on a VPS"]
    Phone -- "LAN or tailnet: ws://addr/v1, Noise" --> Serve
    Phone -- "internet: wss://relay/v1/phone/room" --> Relay
    Serve -- "outbound: /v1/host control + /v1/host/id data" --> Relay
    Desk -- "unix socket local.sock, plaintext" --> Serve
    Serve --> Api
    Serve --> Tmux
```

## Concepts

- **Host key**: the host's static X25519 keypair, `data/remote/host.key` (JSON, base64, 0600). Loaded or created by `Keypair::load_or_create` ([noise/mod.rs:60](../../crates/remote/src/noise/mod.rs#L60)).
- **Phone key**: the phone's static keypair, `phone.key` in the Android app data dir ([phone_core.rs:25](../../app/src-tauri/src/phone_core.rs#L25)). Its public half identifies the device on the host.
- **Device**: an entry in `data/remote/devices.json`: name, base64 pubkey, `paired_at`, `last_seen`, `last_hs` ([store.rs:13](../../crates/remote/src/server/store.rs#L13)).
- **Fingerprint**: first 8 bytes of a public key as hex, `ab12-cd34-...` ([noise/mod.rs:137](../../crates/remote/src/noise/mod.rs#L137)).
- **Pairing code**: `dat-pair:v1:` + base64(JSON `{addr, host_pubkey, secret, exp, relay?, room?}`) ([pair.rs:6](../../crates/remote/src/pair.rs#L6)). Valid 300 s, single use.
- **Pairing secret**: 32 random bytes; the Noise PSK of the pairing handshake. Pending copy in `data/remote/pairing.json`.
- **Noise patterns**: `Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s` for pairing, `Noise_IK_25519_ChaChaPoly_BLAKE2s` for every later connection ([noise/mod.rs:9](../../crates/remote/src/noise/mod.rs#L9)). The first handshake byte selects the mode: `P` pairing, `I` device.
- **Stamp**: 12 bytes, unix seconds (u64 BE) + nanos (u32 BE), sent as the IK msg1 payload. Byte order is time order; the host refuses a stamp not newer than the last accepted one for that key (replay guard) ([noise/mod.rs:17](../../crates/remote/src/noise/mod.rs#L17)).
- **Link**: one binary message pipe (WebSocket or length-prefixed unix stream) ([noise/mod.rs:156](../../crates/remote/src/noise/mod.rs#L156)).
- **Secure**: a `Link` in Noise transport mode plus frame reassembly ([noise/mod.rs:174](../../crates/remote/src/noise/mod.rs#L174)).
- **Frame**: `Json(Value)` or `Term{session, data}`; split into plaintext parts that each fit one Noise message ([wire.rs:16](../../crates/remote/src/wire.rs#L16)).
- **Msg**: untagged JSON message inside a JSON frame: `Call`, `Ok`, `Err`, `Event`, `Pair`, `Paired`, `Ping`, `Pong` ([msg.rs:7](../../crates/remote/src/msg.rs#L7)).
- **Endpoints**: a host's direct `host:port` and/or `(relay_url, room)` ([endpoint.rs:12](../../crates/remote/src/endpoint.rs#L12)). `Via` says which one the live connection uses.
- **Relay secret**: 32 random bytes, base64url (43 chars), in `config/local/<profile>/profile.yaml` under `remote.relay.secret`. Sent only in the `X-Dat-Relay-Secret` header.
- **Room**: `base64url(SHA-256(secret)[..16])`, 22 chars ([relay upgrade.rs:21](../../crates/relay/src/upgrade.rs#L21)). Phones know only the room.
- **Control socket**: the host's `GET /v1/host` socket on the relay; carries only `{"incoming":"<id>"}` text messages and pings.
- **Data socket**: `GET /v1/host/<id>`, which the host dials per announced phone; the relay splices it to the waiting phone.
- **Generation**: per device, the newest admitted stamp; an older connection of the same key is closed ("newest wins").
- **Session**: a server-wide u32 number for one PTY attachment of a tmux terminal on one connection.

## Components

```mermaid
flowchart TB
    subgraph app["app/src-tauri (Android)"]
        PhoneRs["phone.rs (commands, events, notify)"]
        PhoneCore["phone_core.rs (PhoneCore, PairedHost)"]
        UI["Mobile.tsx / Connect.tsx"]
    end
    subgraph remote["crates/remote (client side)"]
        RemoteRs["remote.rs (Remote supervisor)"]
        Client["client.rs (Client, pair)"]
        Endpoint["endpoint.rs (direct then relay)"]
        Noise["noise/ (IK, XXpsk3, Secure)"]
        Frames["frames.rs (FrameIo, Plain)"]
        Wire["wire.rs (Frame parts)"]
        Ws["ws.rs (WsLink, close codes)"]
        Local["local.rs (UnixLink)"]
        Msg["msg.rs / pair.rs"]
    end
    subgraph server["crates/remote/src/server (feature server)"]
        Mod["mod.rs (Server, listeners, device loop)"]
        Dispatch["dispatch.rs (allowlist onto dat-api)"]
        Store["store.rs (devices.json, pairing.json)"]
        Term["term/ (tmux, roots, agent terminals)"]
        Pty["pty.rs (Attachment)"]
    end
    subgraph relay["crates/relay"]
        RelayLib["lib.rs (route, control, phone, splice)"]
        RelayMain["main.rs (dat-relay serve)"]
    end
    subgraph cli["crates/dat"]
        RemoteCli["remote_cli.rs (dat remote ...)"]
    end
    UI --> PhoneRs --> PhoneCore --> RemoteRs --> Client
    Client --> Endpoint --> Ws
    Client --> Noise --> Wire
    Client --> Frames
    Local --> Frames
    RemoteCli --> Mod
    RemoteCli --> Store
    Mod --> Noise
    Mod --> Dispatch
    Mod --> Store
    Mod --> Term
    Mod --> Pty
    Mod -- "dials" --> RelayLib
    RelayMain --> RelayLib
```

The `server` cargo feature gates `dat-api` and `portable-pty` ([Cargo.toml](../../crates/remote/Cargo.toml)); the Android build uses the crate without it, and `scripts/android-check.sh` fails if `dat-remote feature "server"`, `dat-api` or `portable-pty` reach the Android dependency tree.

## Module reference

### crates/remote/src/lib.rs

Crate root and protocol constants.

- `PROTOCOL_PATH = "/v1"`: WebSocket path; `v1` is the protocol major version ([lib.rs:20](../../crates/remote/src/lib.rs#L20)).
- `RELAY_SECRET_HEADER = "X-Dat-Relay-Secret"` ([lib.rs:24](../../crates/remote/src/lib.rs#L24)).
- `MAX_UI_ERROR = 4000` chars per `log_ui_error` report ([lib.rs:28](../../crates/remote/src/lib.rs#L28)).
- `REMOTE_COMMANDS`: inbox, answer, issues, creds, issue_detail, job, review, submit_review, findings, review_requests, start_review, stop_action, packages, app_packages, cached, log_ui_error ([lib.rs:31](../../crates/remote/src/lib.rs#L31)).
- `TERM_COMMANDS`: term_roots, term_list, term_creds, term_new, term_kill, term_attach, term_resize, term_detach ([lib.rs:55](../../crates/remote/src/lib.rs#L55)).
- `allowed(call)` ([lib.rs:67](../../crates/remote/src/lib.rs#L67)): union of both lists. Only tests call it; the server enforces the allowlist by routing (`TERM_COMMANDS` to `Terminals`, everything else to `dispatch`, whose fallback is "not allowed remotely").

### crates/remote/src/noise/

Keys, the two handshakes, the encrypted transport.

- `IK`, `XX_PSK`, `MODE_DEVICE = b'I'`, `MODE_PAIR = b'P'` ([noise/mod.rs:10](../../crates/remote/src/noise/mod.rs#L10)).
- `Stamp`, `stamp_now()` ([noise/mod.rs:17](../../crates/remote/src/noise/mod.rs#L17), [noise/mod.rs:20](../../crates/remote/src/noise/mod.rs#L20)).
- `Keypair` ([noise/mod.rs:32](../../crates/remote/src/noise/mod.rs#L32)): `Debug` prints only the fingerprint. `load_or_create` ([noise/mod.rs:60](../../crates/remote/src/noise/mod.rs#L60)) writes a 0600 temp file then `hard_link`s it into place (first writer wins); on Android, where SELinux denies `link`, it falls back to `rename` if the target is absent. It refuses a file whose public key does not derive from the private key ("host.key is inconsistent").
- `fingerprint`, `random32` ([noise/mod.rs:137](../../crates/remote/src/noise/mod.rs#L137)).
- `Link` trait ([noise/mod.rs:156](../../crates/remote/src/noise/mod.rs#L156)): `send`, `recv` (None = closed), `refuse(reason)`, `last_heard`, `ping`.
- `Secure<L>` ([noise/mod.rs:175](../../crates/remote/src/noise/mod.rs#L175)): `send` encodes a `Frame` into parts and encrypts each into one link message ([noise/mod.rs:222](../../crates/remote/src/noise/mod.rs#L222)); not cancel-safe. `recv` ([noise/mod.rs:237](../../crates/remote/src/noise/mod.rs#L237)) is cancel-safe between parts; any error marks the channel dead and every later call fails with "secure channel is closed after an error". `last_decrypted` is the time of the last message that decrypted.
- `connect_ik` / `connect_ik_at` ([noise/mod.rs:440](../../crates/remote/src/noise/mod.rs#L440)): initiator; msg1 = `I` + Noise msg carrying the stamp.
- `connect_pair` ([noise/mod.rs:474](../../crates/remote/src/noise/mod.rs#L474)): XXpsk3 initiator with the code's secret as PSK at position 3; after msg2 it checks the responder's static key equals the code's `host_pubkey` before sending msg3 (which reveals the phone key).
- `Accepted::{Device(Secure, Stamp), Pairing(Secure)}` and `accept` ([noise/mod.rs:506](../../crates/remote/src/noise/mod.rs#L506), [noise/mod.rs:515](../../crates/remote/src/noise/mod.rs#L515)): host side. For `I`, reads msg1, calls `check(key, stamp)` before answering; on refusal calls `link.refuse(reason)`. For `P`, calls `psk()`; None yields "no pairing open".

### crates/remote/src/wire.rs

Plaintext framing below Noise.

- `MAX_NOISE = 65535`, `MAX_PLAIN = MAX_NOISE - 16`, `MAX_JSON = 16 MiB` ([wire.rs:7](../../crates/remote/src/wire.rs#L7)).
- `Frame::{Json, Term}` ([wire.rs:15](../../crates/remote/src/wire.rs#L15)).
- `encode` ([wire.rs:23](../../crates/remote/src/wire.rs#L23)): JSON is serialized and cut into chunks of `MAX_PLAIN - 1`, each prefixed `0x00` (more follows) or `0x01` (last). Terminal data becomes parts `0x02` + session (u32 BE) + up to `MAX_PLAIN - 5` bytes; empty data is one 5-byte part.
- `Reassembler::push` ([wire.rs:89](../../crates/remote/src/wire.rs#L89)): joins JSON fragments; terminal parts pass straight through even between JSON fragments. Errors: empty part, unknown kind, short terminal part, JSON over `MAX_JSON`, invalid JSON.

### crates/remote/src/frames.rs

- `FrameIo` trait ([frames.rs:9](../../crates/remote/src/frames.rs#L9)): framed channel used by `Client` and the server loop. `last_heard` over Noise is the last decrypted message, not WS activity ([frames.rs:32](../../crates/remote/src/frames.rs#L32)), so a relay answering pings cannot keep a dead peer alive.
- `Plain<L>` ([frames.rs:42](../../crates/remote/src/frames.rs#L42)): unencrypted frames for the local socket; a failed send or receive kills the channel.

### crates/remote/src/msg.rs

- `Msg` ([msg.rs:7](../../crates/remote/src/msg.rs#L7)), untagged; the key set picks the variant: `{id,call,args}`, `{id,ok}`, `{id,err}`, `{event,payload}`, `{pair:{device_name}}`, `{paired:{host_name,device_name}}`, `{ping}`, `{pong}`. `args` defaults to null; `PairedReply.device_name` defaults to empty (older hosts).

### crates/remote/src/pair.rs

- `PairCode` ([pair.rs:6](../../crates/remote/src/pair.rs#L6)); `Debug` redacts `secret` and `room`.
- `encode` / `decode` ([pair.rs:44](../../crates/remote/src/pair.rs#L44), [pair.rs:52](../../crates/remote/src/pair.rs#L52)): prefix `dat-pair:v1:`; decode trims whitespace, requires both keys to be 32 bytes, and either a non-empty `addr` with no relay fields, or a valid relay URL plus a 22-char room. Codes without `relay`/`room` (pre-relay) still decode.
- `endpoints()` ([pair.rs:73](../../crates/remote/src/pair.rs#L73)).

### crates/remote/src/endpoint.rs

- `DIRECT_TIMEOUT = 3 s` ([endpoint.rs:8](../../crates/remote/src/endpoint.rs#L8)): applies to dial plus handshake on the direct path only when a relay exists to fall back on.
- `Endpoints`, `Via::{Direct, Relay}` ([endpoint.rs:12](../../crates/remote/src/endpoint.rs#L12), [endpoint.rs:41](../../crates/remote/src/endpoint.rs#L41)).
- `check_relay_url` ([endpoint.rs:56](../../crates/remote/src/endpoint.rs#L56)): `ws://` or `wss://`, a host, no query, fragment or whitespace. `valid_room` ([endpoint.rs:72](../../crates/remote/src/endpoint.rs#L72)). `phone_url` = `<relay>/v1/phone/<room>` ([endpoint.rs:89](../../crates/remote/src/endpoint.rs#L89)).
- `connect(eps, path, handshake)` ([endpoint.rs:100](../../crates/remote/src/endpoint.rs#L100)): direct first, then relay. A 426 on the direct path is returned at once (same host, other protocol). If both fail and only the direct path was a host refusal (4401), that refusal is the error shown; otherwise the error names both.

### crates/remote/src/ws.rs

- `WsLink<S>` ([ws.rs:12](../../crates/remote/src/ws.rs#L12)): one Noise message per binary WS message. `client` links ([ws.rs:74](../../crates/remote/src/ws.rs#L74)) map relay close codes to `RelayClosed`.
- `CLOSE_UNKNOWN_DEVICE = 4401` and `Refused(reason)` ([ws.rs:20](../../crates/remote/src/ws.rs#L20)); `refuse` sends that close within 2 s ([ws.rs:100](../../crates/remote/src/ws.rs#L100)).
- `relay_close` ([ws.rs:48](../../crates/remote/src/ws.rs#L48)): 4404 "host offline", 4408 "relay timed out", 4429 "relay busy".
- `config()` ([ws.rs:58](../../crates/remote/src/ws.rs#L58)): max message and frame `MAX_NOISE + 1` (one Noise message plus the mode byte).
- `recv` ([ws.rs:105](../../crates/remote/src/ws.rs#L105)): any received WS message updates `heard`; Ping/Pong are activity only; a Text message is an error.
- `dial`, `dial_path`, `dial_link`, `dial_url` ([ws.rs:211](../../crates/remote/src/ws.rs#L211)-[ws.rs:257](../../crates/remote/src/ws.rs#L257)); `tls()` ([ws.rs:280](../../crates/remote/src/ws.rs#L280)) builds one rustls `ClientConfig` with the ring provider and webpki roots (explicit, because the workspace also enables aws-lc-rs).

### crates/remote/src/local.rs

- `UnixLink` ([local.rs:17](../../crates/remote/src/local.rs#L17)): 4-byte BE length + bytes, at most `MAX_NOISE`; partial reads stay buffered so `recv` is cancel-safe.
- `Client::connect_local(path)` ([local.rs:77](../../crates/remote/src/local.rs#L77)): 5 s connect timeout, no key; `Plain` frames. Used by the desktop app's `LocalConn` (see 06-desktop-app.md).

### crates/remote/src/client.rs

The connection task for one established channel.

- `CONNECT_TIMEOUT = 15 s`, `IDLE_TICK = 5 s` ([client.rs:18](../../crates/remote/src/client.rs#L18)).
- `ClientOptions` ([client.rs:24](../../crates/remote/src/client.rs#L24)): `idle` 75 s (no decrypted message from the host), `call_timeout` 60 s, `path` `/v1`.
- `Client::connect_with` ([client.rs:102](../../crates/remote/src/client.rs#L102)) direct only; `connect_endpoints` ([client.rs:118](../../crates/remote/src/client.rs#L118)) through `endpoint::connect`.
- `Client::start` ([client.rs:133](../../crates/remote/src/client.rs#L133)) spawns `run` ([client.rs:279](../../crates/remote/src/client.rs#L279)), which owns the `FrameIo` and multiplexes: idle tick, incoming frames, outgoing `Out` commands.
- `call` ([client.rs:165](../../crates/remote/src/client.rs#L165)): ids from an `AtomicU64`; pending replies in a map that becomes `None` when the connection ends ("disconnected"). Calls are never replayed.
- `term_attach` ([client.rs:171](../../crates/remote/src/client.rs#L171)): the output stream is registered by the connection task when the `{session}` answer arrives, so no output after it is lost. A timed-out attach becomes `Reply::Abandoned` and is detached if it later succeeds.
- `term_input`, `term_resize`, `term_detach` check `holds(session)` ([client.rs:204](../../crates/remote/src/client.rs#L204)): only sessions of this connection; an old number is "disconnected".
- Incoming `Term` for a stream whose receiver was dropped triggers a `term_detach` from the task itself. `term-detached` events end the matching stream.
- `probe(within)` ([client.rs:250](../../crates/remote/src/client.rs#L250)): sends `Msg::Ping`, true if the matching `Pong` arrives.
- `pair(code, me, device_name)` ([client.rs:466](../../crates/remote/src/client.rs#L466)): XXpsk3 over `endpoint::connect`, sends `Msg::Pair`, expects `Msg::Paired`, then the connection is dropped.

### crates/remote/src/remote.rs

The self-healing connection the phone uses.

- `Backoff` default 1 s doubling to 30 s ([remote.rs:12](../../crates/remote/src/remote.rs#L12)); `DRAIN = 200 ms`, `PROBE = 3 s` ([remote.rs:27](../../crates/remote/src/remote.rs#L27)).
- `Status::{Connecting, Connected(Via), Reconnecting{attempt, why}, Refused(String), Incompatible(String)}` ([remote.rs:32](../../crates/remote/src/remote.rs#L32)).
- `Remote::start` / `start_with` ([remote.rs:70](../../crates/remote/src/remote.rs#L70)) spawn `supervise` ([remote.rs:209](../../crates/remote/src/remote.rs#L209)). `call`, `term_*` forward to the current `Client` or fail "disconnected".
- `kick()` ([remote.rs:165](../../crates/remote/src/remote.rs#L165)): while connecting, restart the attempt; while connected, probe the link and drop it if no `Pong` in 3 s; while waiting, retry now.
- `lasting` ([remote.rs:184](../../crates/remote/src/remote.rs#L184)): a 4401 refusal or a 426 is a lasting status, retried at `backoff.max`. `refusal` ([remote.rs:201](../../crates/remote/src/remote.rs#L201)) maps the host's reason onto a fixed set ("unknown device", "replayed handshake", else "refused"). `relay_said` carries a relay close reason into `Reconnecting.why`.
- Dropping a `Remote` stops the supervisor.

### crates/remote/src/testlink.rs

`pipe()`: an in-memory `Link` pair for unit tests ([testlink.rs:20](../../crates/remote/src/testlink.rs#L20)).

### crates/remote/src/server/mod.rs

Host listeners, relay client, per-connection loop.

Constants ([mod.rs:41](../../crates/remote/src/server/mod.rs#L41)-[mod.rs:71](../../crates/remote/src/server/mod.rs#L71)):

| name | value | meaning |
|---|---|---|
| `HANDSHAKE_TIMEOUT` | 10 s | upgrade + Noise handshake (+ pairing request) |
| `MAX_HANDSHAKES` | 64 | unauthenticated handshakes at once |
| `MAX_HANDSHAKES_PER_IP` | 8 | per peer IP |
| `MAX_HANDSHAKES_PER_ROOM` | 8 | through the relay (all relayed phones share one origin) |
| `RELAY_DIAL_TIMEOUT` | 10 s | dialing the relay |
| `RELAY_BACKOFF_FIRST/MAX` | 1 s / 30 s | control socket reconnect |
| `MAX_INFLIGHT` | 32 | concurrent calls per connection, then "busy" |
| `REFUSALS_PER_WINDOW` | 20 per 60 s | rate limit for "refused" log lines |
| `TERM_BURST` / `EVENT_BURST` | 16 / 16 | fairness per loop pass |
| `MAX_TERM_FRAME` | 64 KiB | coalesced terminal output per frame |
| `ATTACH_TIMEOUT` | 10 s | `tmux attach` start |

Tuning defaults in `Server::bind` ([mod.rs:135](../../crates/remote/src/server/mod.rs#L135)): inbox/devices poll 3 s, write timeout 15 s, ping every 30 s, idle after 90 s.

- `remote_dir(root)` = `root/data/remote` ([mod.rs:74](../../crates/remote/src/server/mod.rs#L74)); `host_name()` from `/proc/sys/kernel/hostname`, else "dat host" ([mod.rs:79](../../crates/remote/src/server/mod.rs#L79)).
- `Server` builder ([mod.rs:95](../../crates/remote/src/server/mod.rs#L95)): `bind` (TCP listeners, `SO_REUSEADDR`, host key), `bind_local` ([mod.rs:192](../../crates/remote/src/server/mod.rs#L192); stale socket replaced, a live one is an error, socket 0600, dir 0700), `terminals(TermConfig)` ([mod.rs:219](../../crates/remote/src/server/mod.rs#L219)), `relay(url, secret)` ([mod.rs:227](../../crates/remote/src/server/mod.rs#L227)), `poll_every`, `write_timeout`, `keepalive`.
- `Server::run` ([mod.rs:255](../../crates/remote/src/server/mod.rs#L255)): loads allowed keys and stored stamps, builds `Ctx`, spawns `accept_loop` per listener, `relay_loop`, `local_accept_loop`, `inbox_loop`, `devices_loop`, then spawns one task per arrival.
- `Ctx` ([mod.rs:327](../../crates/remote/src/server/mod.rs#L327)): allowed key set (watch), event broadcast, handshake semaphore, per-origin counts, `stamps`, `generations`, global `sessions` counter.
- `Ctx::check` ([mod.rs:400](../../crates/remote/src/server/mod.rs#L400)): key must be allowed; stamp must be newer than the stored one; records the stamp and bumps the device's generation under one lock.
- `Ctx::admit` ([mod.rs:428](../../crates/remote/src/server/mod.rs#L428)) returns a `Gate` (semaphore permit + per-origin count, released on drop) ([mod.rs:376](../../crates/remote/src/server/mod.rs#L376)).
- `inbox_loop` ([listen.rs:55](../../crates/remote/src/server/listen.rs#L55)): polls `dat_api::InboxWatch`; on change broadcasts event `inbox-changed` with the open count.
- `devices_loop` ([listen.rs:73](../../crates/remote/src/server/listen.rs#L73)): reloads `devices.json` into the allowed set every poll (separate from the inbox poll so a slow `dat` cannot delay revocation).
- `relay_loop` ([listen.rs:141](../../crates/remote/src/server/listen.rs#L141)), `Owner::run` ([room.rs:123](../../crates/remote/src/room.rs#L123)), `offer` ([listen.rs:149](../../crates/remote/src/server/listen.rs#L149)), `relayed` ([connection.rs:86](../../crates/remote/src/server/connection.rs#L86)): see the relay flows.
- `check_path` ([connection.rs:6](../../crates/remote/src/server/connection.rs#L6)): any path but `/v1` gets HTTP 426 "update the app".
- `connection` ([connection.rs:66](../../crates/remote/src/server/connection.rs#L66)) direct; `serve_ws` ([connection.rs:108](../../crates/remote/src/server/connection.rs#L108)) shared by direct and relayed phones; `local` ([connection.rs:159](../../crates/remote/src/server/connection.rs#L159)) for the unix socket; `pairing` ([connection.rs:165](../../crates/remote/src/server/connection.rs#L165)).
- `Terminals` ([attachments.rs:44](../../crates/remote/src/server/attachments.rs#L44)): per-connection attachments and their output channel; `call`, `attach`, `output`, `input`.
- `device` ([connection.rs:212](../../crates/remote/src/server/connection.rs#L212)): the call loop, see the dispatch flow.
- `log` ([mod.rs:517](../../crates/remote/src/server/mod.rs#L517)): appends a timestamped line to `data/remote/remote.log` (0600).

### crates/remote/src/server/dispatch.rs

- `dispatch(host, call, args)` ([dispatch.rs:30](../../crates/remote/src/server/dispatch.rs#L30)): one arm per `REMOTE_COMMANDS` entry onto `dat_api::Host`; sync methods run in `spawn_blocking`. `log_ui_error` truncates to `MAX_UI_ERROR` chars, replaces CR/LF with a marker and prefixes `[remote] `. Anything else: "not allowed remotely" ([dispatch.rs:68](../../crates/remote/src/server/dispatch.rs#L68)). The desktop app calls the same function in-process (06-desktop-app.md).

### crates/remote/src/server/store.rs

Files under `data/remote/`. All mutations hold an exclusive `flock` on `store.lock` ([store.rs:60](../../crates/remote/src/server/store.rs#L60)) and write via temp file + rename, mode 0600 ([store.rs:74](../../crates/remote/src/server/store.rs#L74)); `ensure_dir` makes the dir 0700 ([store.rs:48](../../crates/remote/src/server/store.rs#L48)).

- `PAIRING_TTL = 300` ([store.rs:10](../../crates/remote/src/server/store.rs#L10)).
- `devices`, `add_device`, `remove_device`, `touch_device` ([store.rs:132](../../crates/remote/src/server/store.rs#L132)-[store.rs:307](../../crates/remote/src/server/store.rs#L307)). Re-pairing a key keeps its `last_hs` (replay floor). `touch_device` sets `last_seen` and raises `last_hs`.
- `sanitize_name` ([store.rs:165](../../crates/remote/src/server/store.rs#L165)): common Czech/Western diacritics to ASCII, other chars outside `[A-Za-z0-9 ._-]` to `-`, max 64 chars, empty becomes `phone`; `unique_name` adds ` 2`, ` 3` for a name another key holds.
- `open_pairing` ([store.rs:312](../../crates/remote/src/server/store.rs#L312)) replaces any pending pairing; `pending_secret` ([store.rs:337](../../crates/remote/src/server/store.rs#L337)); `close_pairing`; `consume_pairing` ([store.rs:360](../../crates/remote/src/server/store.rs#L360)) checks the secret is still the pending unexpired one, adds the device and deletes `pairing.json` under one lock.

### crates/remote/src/server/term/

tmux-backed terminals.

- tmux runs as `tmux -L <socket> -f <dir>/tmux.conf` without `TMUX`/`TMUX_PANE`; `CONF` turns off status, prefix and all key bindings, history 20000, mouse on ([term/mod.rs:15](../../crates/remote/src/server/term/mod.rs#L15)). `cmd` puts the running dat binary's dir first on `PATH` ([term/mod.rs:166](../../crates/remote/src/server/term/mod.rs#L166)).
- Ids must match `dat-<digits>` ([term/mod.rs:39](../../crates/remote/src/server/term/mod.rs#L39)); targets use `=id` for exact match.
- `Tmux::available` needs tmux >= 2.9 ([term/mod.rs:145](../../crates/remote/src/server/term/mod.rs#L145)). `list` reads `@title`, `@cwd`, `@created` user options ([term/mod.rs:199](../../crates/remote/src/server/term/mod.rs#L199)). `create`/`create_raw` ([term/mod.rs:252](../../crates/remote/src/server/term/mod.rs#L252), [term/mod.rs:265](../../crates/remote/src/server/term/mod.rs#L265)) allocate the next id (5 tries), run a command through a login shell and then `exec` the user's shell (`command_line`, [term/mod.rs:86](../../crates/remote/src/server/term/mod.rs#L86)). `tmux_arg`/`tmux_fmt` escape a trailing `;` and `#`.
- `TermRoots::check` ([term/mod.rs:409](../../crates/remote/src/server/term/mod.rs#L409)): canonicalized cwd must be under a root.
- `TermConfig{socket, roots, max, agent}` ([term/mod.rs:418](../../crates/remote/src/server/term/mod.rs#L418)).
- Agent terminals: a command whose first word is `claude` or `codex` ([term/mod.rs:428](../../crates/remote/src/server/term/mod.rs#L428)) runs `exec <agent argv> --cwd <dir> [--credential <id>] -- <command>` ([term/mod.rs:437](../../crates/remote/src/server/term/mod.rs#L437)), after the launcher's `--check` succeeds within 20 s ([term/mod.rs:455](../../crates/remote/src/server/term/mod.rs#L455)). `term_creds` runs the launcher's `--list` ([term/mod.rs:502](../../crates/remote/src/server/term/mod.rs#L502)). The launcher is `dat agent-term` (02-agent-runtime.md).
- `Terms::call` ([term/mod.rs:564](../../crates/remote/src/server/term/mod.rs#L564)): term_roots, term_list, term_creds, term_new (serialized by `creating`; `max` sessions), term_kill. `max_attached = 2 * max` per connection ([term/mod.rs:555](../../crates/remote/src/server/term/mod.rs#L555)). `dims` clamps cols/rows to 1..=1000 ([term/mod.rs:532](../../crates/remote/src/server/term/mod.rs#L532)).

### crates/remote/src/server/pty.rs

- `Attachment::spawn` ([pty.rs:55](../../crates/remote/src/server/pty.rs#L55)): `tmux attach-session` on a new pty, `TERM=xterm-256color`. A reader thread reads `CHUNK = 32 KiB` and sends `TermOut::Data`; it stalls while `MAX_QUEUED = 64` chunks are unsent ([pty.rs:13](../../crates/remote/src/server/pty.rs#L13)); `sent_one` releases it ([pty.rs:140](../../crates/remote/src/server/pty.rs#L140)). EOF sends `TermOut::Ended(session, "exited")`.
- `write` ([pty.rs:127](../../crates/remote/src/server/pty.rs#L127)): non-blocking into a 64-slot queue for a writer thread; full is "lagging", gone is "exited". `resize`. `Drop` kills and waits for the tmux client (the tmux session stays) ([pty.rs:148](../../crates/remote/src/server/pty.rs#L148)); the server drops attachments off the async runtime.

### crates/relay/src/lib.rs

- Endpoints and rules in the module doc ([lib.rs:1](../../crates/relay/src/lib.rs#L1)).
- Close codes ([lib.rs:82](../../crates/relay/src/lib.rs#L82)): 1003 unsupported (text), 1008 policy, 4400 bad room/secret, 4403 room not allowed, 4404 offline / unknown connection, 4408 timeout or idle, 4409 replaced, 4429 busy.
- Constants: `UPGRADE_TIMEOUT` 10 s, `MAX_UPGRADES` 256, `MAX_UPGRADES_PER_IP` 4, `WRITE_TIMEOUT` 10 s, `MAX_EARLY_MSGS` 4 / `MAX_EARLY_BYTES` 16 KiB, `CONTROL_QUEUE` 16 ([lib.rs:98](../../crates/relay/src/lib.rs#L98)-[lib.rs:112](../../crates/relay/src/lib.rs#L112)).
- `Limits` ([lib.rs:115](../../crates/relay/src/lib.rs#L115)), defaults max_rooms 1000, max_pending 8, max_per_ip 32, splice_timeout 10 s, idle 180 s.
- `AllowList` ([admission.rs:31](../../crates/relay/src/admission.rs#L31)) shared, replaceable; `parse_rooms` ([admission.rs:79](../../crates/relay/src/admission.rs#L79)).
- `State`, `Room{gen, control, pending}`, `IpGuard` ([state.rs:25](../../crates/relay/src/state.rs#L25)-[state.rs:107](../../crates/relay/src/state.rs#L107)).
- `room_of_secret` ([upgrade.rs:21](../../crates/relay/src/upgrade.rs#L21)), `route` ([upgrade.rs:36](../../crates/relay/src/upgrade.rs#L36)), `forwarded_ip` (last `X-Forwarded-For` entry, [upgrade.rs:58](../../crates/relay/src/upgrade.rs#L58)), `ip_key` (IPv4-mapped to IPv4, IPv6 to its /64, [upgrade.rs:64](../../crates/relay/src/upgrade.rs#L64)).
- `connection` ([upgrade.rs:94](../../crates/relay/src/upgrade.rs#L94)), `control` ([control.rs:3](../../crates/relay/src/control.rs#L3)), `phone` ([dial.rs:19](../../crates/relay/src/dial.rs#L19)), `pump` ([splice.rs:66](../../crates/relay/src/splice.rs#L66)), `splice` ([splice.rs:166](../../crates/relay/src/splice.rs#L166)).
- `log` prints only a 6-char room prefix ([upgrade.rs:84](../../crates/relay/src/upgrade.rs#L84)); payloads are never parsed or logged.

### crates/relay/src/main.rs

`dat-relay serve` ([main.rs:27](../../crates/relay/src/main.rs#L27)): `--listen` (required, repeatable), `--max-rooms`, `--max-pending`, `--max-per-ip`, `--splice-timeout`, `--idle`, `--trust-forwarded`, `--allow-room`, `--allow-rooms-file`. With a rooms file, SIGHUP re-reads it; a file that fails to parse keeps the old list ([main.rs:153](../../crates/relay/src/main.rs#L153)).

### crates/dat/src/remote_cli.rs

- `relay_of` ([remote_cli.rs:11](../../crates/dat/src/remote_cli.rs#L11)): checks `remote.relay.url` and derives the room from the secret.
- `relay_init` ([remote_cli.rs:21](../../crates/dat/src/remote_cli.rs#L21)): writes a fresh base64url secret to `config/local/<profile>/profile.yaml` under the settings lock (atomic, private); refuses to replace an existing relay without `--force`. Prints URL, room and the `--allow-room` line, never the secret.
- `relay_show` ([remote_cli.rs:58](../../crates/dat/src/remote_cli.rs#L58)).
- `term_roots` ([remote_cli.rs:72](../../crates/dat/src/remote_cli.rs#L72)): HOME, repo sources, `remote.agent_terminal_dirs`, `data/worktrees`; drops `/`, and folders that are HOME's ancestors.
- `serve` ([remote_cli.rs:103](../../crates/dat/src/remote_cli.rs#L103)): builds the `Server` from profile `remote` (listen, max_terminals, agent dirs, relay), the local socket, tmux socket `dat`, agent launcher `<dat> --root <root> agent-term`.
- `systemd_unit` / `install_unit` ([remote_cli.rs:148](../../crates/dat/src/remote_cli.rs#L148), [remote_cli.rs:166](../../crates/dat/src/remote_cli.rs#L166)): `~/.config/systemd/user/dat-remote.service`, `KillMode=process` so tmux sessions survive a restart.
- `pair_code` / `pair` / `pair_json` ([remote_cli.rs:193](../../crates/dat/src/remote_cli.rs#L193)-[remote_cli.rs:231](../../crates/dat/src/remote_cli.rs#L231)): address from `--addr`, the first non-wildcard `remote.listen`, or the tailnet IP on a wildcard entry's port ([tailscale.rs](../../crates/dat/src/tailscale.rs), `tailscale ip -4`, 2 s limit); a wildcard address is no address; relay-only codes have an empty `addr`. QR as unicode text or SVG.
- `devices` ([remote_cli.rs:257](../../crates/dat/src/remote_cli.rs#L257)): list or `rm <name>`.

### app/src-tauri/src/phone_core.rs

Compiled on all targets (tested on desktop), used only on Android.

- `PairedHost` ([phone_core.rs:30](../../app/src-tauri/src/phone_core.rs#L30)): one saved host (addr, host_pubkey, host_name, device_name, relay, room); `host_pubkey` is its id.
- `Hosts` ([phone_core.rs:53](../../app/src-tauri/src/phone_core.rs#L53)): what `hosts.json` holds, `{"active": id|null, "hosts": [PairedHost...]}` in pairing order. One host is connected at a time, the active one.
- `SavedHost` ([phone_core.rs:80](../../app/src-tauri/src/phone_core.rs#L80)): a host as the UI lists it (`id`, `host_name`, `device_name`, `active`); `hosts()` ([phone_core.rs:391](../../app/src-tauri/src/phone_core.rs#L391)) is a watch of the list, sent on every change of the list or the active host.
- `PhoneStatus` ([phone_core.rs:90](../../app/src-tauri/src/phone_core.rs#L90)): `state` (unpaired, connecting, connected, reconnecting, refused, incompatible), `detail`, `host_name`, `host_id` (the active host), `via`, and `seq`, raised on every status sent (by `set_status`) so the UI keeps the newest of an event and a command's answer.
- `PhoneCore::open` ([phone_core.rs:155](../../app/src-tauri/src/phone_core.rs#L155)): loads or creates `phone.key`; an unreadable key is renamed `phone.key.bad` together with `hosts.json` (and a legacy `host.json`) -> `*.bad`, and the phone starts unpaired. A legacy single-host `host.json` becomes the active host of a new `hosts.json` and is removed (if that save fails, the hosts are used from memory and `host.json` stays for the next launch). An unparseable host list is set aside likewise. An active host that can't be connected to stops being active; the list stays and the phone starts unpaired. Saving never fails the open.
- `connect` ([phone_core.rs:245](../../app/src-tauri/src/phone_core.rs#L245)): starts a `Remote`, replaces any old one, bumps `generation` so the old forwarders stop.
- `pair` ([phone_core.rs:312](../../app/src-tauri/src/phone_core.rs#L312)), `select` ([phone_core.rs:342](../../app/src-tauri/src/phone_core.rs#L342)), `forget` ([phone_core.rs:359](../../app/src-tauri/src/phone_core.rs#L359)): serialized by the `pairing` mutex. `pair` adds the host (or replaces the entry with the same key) and makes it active; `select` switches the active host ("unknown host" otherwise; a no-op only when already connected to it); `forget` removes a host and, if it was active, connects to the first one left (none is active if that fails) or goes unpaired. The key stays. `pair` and `select` go through `switch` ([phone_core.rs:297](../../app/src-tauri/src/phone_core.rs#L297)), which puts the old list back if the new host can't be connected to.
- `subscribe_events` ([phone_core.rs:406](../../app/src-tauri/src/phone_core.rs#L406)) and `forward_status` ([phone_core.rs:461](../../app/src-tauri/src/phone_core.rs#L461)): a synthetic `inbox-changed` (null payload) on every transition to connected. Events are tagged with the `generation` of their Remote (sent under the `remote` lock); `CoreEvents` ([phone_core.rs:434](../../app/src-tauri/src/phone_core.rs#L434)) drops those of a replaced Remote, and `recv_tagged` hands out the tag.
- `should_notify` ([phone_core.rs:508](../../app/src-tauri/src/phone_core.rs#L508)): notify only when the count rises within one generation; another generation starts over. `clip_ui_error` ([phone_core.rs:517](../../app/src-tauri/src/phone_core.rs#L517)).
- `RemoteConn` ([phone_core.rs:550](../../app/src-tauri/src/phone_core.rs#L550)): `TermConn` for the shared terminal UI code.

### app/src-tauri/src/phone.rs

Android entry point ([phone.rs:142](../../app/src-tauri/src/phone.rs#L142)): plugins (notification, opener, barcode scanner), `PhoneCore::open` in the app data dir, shared command handler plus `log_ui_error`, `open_url`, `remote_status`, `remote_hosts`, `remote_pair`, `remote_select`, `remote_forget` (by host id) and the `term_*` commands. `forward` ([phone.rs:98](../../app/src-tauri/src/phone.rs#L98)) re-emits host events under their own names, status as `remote-status` and the saved hosts as `remote-hosts`, and posts "N item(s) waiting for you" notifications (the count seen last starts over with each new link, by the events' generation). `RunEvent::Resumed` calls `kick()` ([phone.rs:181](../../app/src-tauri/src/phone.rs#L181)). `open_url` refuses `local://` links ("open this link on the host").

### app/src/Mobile.tsx, Connect.tsx, RemoteSettings.tsx

- `Mobile.tsx`: the phone UI. Shows `Connect` while unpaired, refused, incompatible, or after `GRACE_MS = 3000` without a connection ([Mobile.tsx:12](../../app/src/Mobile.tsx#L12)); otherwise tabs Inbox, Reviews, Workflows, Terminals. The header shows "via relay" when `via === "relay"`.
- `Connect.tsx`: `useRemoteStatus` (`remote_status` + `remote-status` event, and command answers through `offer`, keeping the highest `seq`), `useSavedHosts` (`remote_hosts` + `remote-hosts` event), one card per saved host (the active one with its live status, the others with Connect via `remote_select`, all with Forget via `remote_forget`), "Pair another host", and `PairForm` (QR scan through `@tauri-apps/plugin-barcode-scanner`, or pasted text; default device name "Android phone").
- `RemoteSettings.tsx`: desktop Settings -> Remote. Lists devices (`remote_devices`, which runs `dat remote devices --json` and adds fingerprints), opens a pairing (`remote_pair` -> `dat remote pair --json`), shows the SVG QR as a data-URL `<img>` with a countdown, polls devices every 3 s while the code is valid, revokes (`remote_revoke` -> `dat remote devices rm -- <name>`).

### scripts/android-*.sh

- `android-env.sh`: `ANDROID_HOME` (default `~/Android/Sdk`), `NDK_HOME` (NDK 30.0.16248370), pnpm, Rust target `aarch64-linux-android`, NDK clang for ring, `need_jdk` (JDK 21+ with javac).
- `android-build.sh [debug|release|unsigned]`: `pnpm tauri android build --apk`; arm64 unless `DAT_ANDROID_TARGETS` adds x86_64; release signs with `$DAT_ANDROID_KEYSTORE` or `~/.config/dat/android/release.jks` and `DAT_ANDROID_KEYSTORE_PASSWORD`; debug strips DWARF. Prints `android-build: <apk> (<size>)`.
- `android-install.sh [debug|release]`: builds for the ABIs of the connected `adb` devices, `adb install -r` (never uninstalls, so pairing survives), starts `io.github.stastkajan.dat`.
- `android-check.sh`: `cargo check` and `clippy -D warnings` for aarch64-linux-android, and fails if desktop-only crates or the `server` feature leak into the tree.

## Flows

### Encoding layers

```mermaid
flowchart TB
    A["Msg (Call / Ok / Err / Event / Ping ...)"] --> B["serde_json Value = Frame::Json"]
    T["terminal bytes = Frame::Term(session)"] --> C
    B --> C["wire::encode: parts of at most MAX_PLAIN (65519) bytes"]
    C --> D["kind byte 0x00 / 0x01 JSON, 0x02 + u32 session for Term"]
    D --> E["Noise transport encrypt: one part = one Noise message (max 65535)"]
    E --> F{"transport"}
    F -->|phone| G["WebSocket binary message (cap 65536)"]
    F -->|"desktop local.sock"| H["Plain: no Noise, 4-byte BE length prefix"]
    G --> I["TCP direct, or TLS wss via relay"]
```

Over the relay the WS message is forwarded byte for byte; the relay never decodes it ([relay splice.rs:66](../../crates/relay/src/splice.rs#L66)). The handshake's first message carries one extra mode byte, hence the `MAX_NOISE + 1` WS cap ([ws.rs:60](../../crates/remote/src/ws.rs#L60)). On the local socket `Plain` sends the same parts without encryption ([frames.rs:71](../../crates/remote/src/frames.rs#L71)).

### Pairing

```mermaid
sequenceDiagram
    participant U as User
    participant CLI as dat remote pair
    participant FS as data/remote
    participant P as Phone (PhoneCore)
    participant S as Server (serve_ws)
    U->>CLI: dat remote pair (or Settings, Pair a phone)
    CLI->>FS: open_pairing writes pairing.json {secret, exp = now+300}
    CLI-->>U: QR and dat-pair:v1 text (addr, host_pubkey, secret, exp, relay, room)
    U->>P: scan QR or paste text, device name
    P->>P: PairCode::decode
    P->>S: XXpsk3 msg1 with mode byte P (direct, else relay)
    S->>FS: pending_secret(now) as PSK
    S->>P: msg2 (host static key)
    P->>P: host static key equals code host_pubkey?
    P->>S: msg3 (phone static key)
    P->>S: Msg Pair {device_name}
    S->>FS: consume_pairing: same secret, unexpired, add device, delete pairing.json
    S->>S: refresh allowed set
    S-->>P: Msg Paired {host_name, stored device_name}
    P->>P: add to hosts.json (0600) as active, start Remote
```

The host only reads the pending secret during the handshake and consumes it after the `Pair` message, under the store lock, so two handshakes on one code pair one device ([connection.rs:186](../../crates/remote/src/server/connection.rs#L186), [store.rs:360](../../crates/remote/src/server/store.rs#L360)). A wrong secret fails msg3 decryption; no pending pairing is "no pairing open". The phone maps "refused the pairing" and closing-handshake errors to "this pairing code has expired or was already used" ([phone_core.rs:318](../../app/src-tauri/src/phone_core.rs#L318)). The phone does not check `exp` itself; the host decides.

### Noise IK device handshake

```mermaid
sequenceDiagram
    participant P as Phone
    participant S as Host (noise::accept)
    participant C as Ctx::check
    P->>S: I + IK msg1 (e, es, encrypted phone static, encrypted stamp)
    S->>S: read msg1, get phone static key and stamp
    S->>C: check(key, stamp)
    alt key not in devices.json
        C-->>S: unknown device
        S-->>P: WS close 4401 "unknown device"
    else stamp not newer than stored
        C-->>S: replayed handshake
        S-->>P: WS close 4401 "replayed handshake"
    else admitted
        C->>C: store stamp, set generation
        S-->>P: IK msg2
        Note over P,S: transport mode, Secure on both sides
    end
```

The phone already knows the host key (from the pairing code), so IK finishes in one round trip and the host answers nothing to an unknown key ([noise/mod.rs:515](../../crates/remote/src/noise/mod.rs#L515), [mod.rs:400](../../crates/remote/src/server/mod.rs#L400)). A device whose clock went back is refused until its clock passes the stored stamp. The whole WS upgrade plus handshake must fit in `HANDSHAKE_TIMEOUT` while holding a `Gate`.

### Request dispatch on the server

```mermaid
flowchart TB
    R["device loop: s.recv()"] --> J{"frame"}
    J -->|"Json Call"| K{"calls in flight >= 32 and not term_resize/term_detach?"}
    K -->|yes| Busy["Err busy"]
    K -->|no| L{"call in TERM_COMMANDS?"}
    L -->|yes| TC["Terminals::call: attach/resize/detach inline, others in JoinSet via spawn_blocking"]
    L -->|no| DS["JoinSet: dispatch::dispatch onto dat-api (catch_unwind)"]
    DS --> NA["unknown call: not allowed remotely"]
    J -->|"Json Ping"| Pong["send Pong"]
    J -->|"Json with id, not a Msg"| Bad["Err bad message"]
    J -->|"Term"| In["Terminals::input, lagging or exited sends term-detached"]
    J -->|"None (closed)"| End["return"]
    DS --> Done["calls.join_next: send Ok or Err"]
    TC --> Done
```

The loop ([connection.rs:212](../../crates/remote/src/server/connection.rs#L212)) is a biased `select!` over: allowed-set changes (revocation), generation changes (newest wins), incoming frames, terminal output, finished calls, broadcast events, the ping tick. Sends happen only in arm bodies (a send is not cancel-safe), each within the 15 s write timeout. After each wake, lower arms get a bounded non-blocking turn (terminal output burst, up to 32 finished calls, 16 events, a due ping), so no source starves the others. Calls answer out of order, matched by `id`.

### Terminal / PTY streaming

```mermaid
sequenceDiagram
    participant UI as Terminal UI
    participant C as Client (phone or desktop)
    participant L as device loop
    participant T as Terms (tmux)
    participant A as Attachment (pty threads)
    UI->>C: term_new {cwd, command?, title?, credential?}
    C->>L: Call term_new
    L->>T: roots.check, count < max, create dat-N
    L-->>C: Ok {id}
    UI->>C: term_attach(id, cols, rows)
    C->>L: Call term_attach
    L->>A: spawn tmux attach-session -t =id on a pty (10 s limit)
    L-->>C: Ok {session}
    C->>C: register output stream for session
    A->>L: TermOut Data chunks (32 KiB, stall at 64 queued)
    L->>C: Frame Term(session, up to 64 KiB coalesced)
    L->>A: sent_one per chunk
    UI->>C: term_input bytes
    C->>L: Frame Term(session, keys)
    L->>A: write (queue 64, else lagging)
    A->>L: TermOut Ended exited
    L-->>C: Event term-detached {session, reason}
    C->>C: end stream
```

Session numbers come from a server-wide counter (never 0) so a stale number from an older connection maps to nothing ([attachments.rs:119](../../crates/remote/src/server/attachments.rs#L119)). Attachments belong to one connection and are dropped with it; the tmux sessions live on in the tmux server (and survive `systemctl --user restart dat-remote` via `KillMode=process`). Detaching via `term_detach` ends the client stream without a `term-detached` event ([client.rs:180](../../crates/remote/src/client.rs#L180)). An agent command (`claude`, `codex`) is checked by `dat agent-term --check` first and then runs in the agent container ([term/mod.rs:584](../../crates/remote/src/server/term/mod.rs#L584)).

### Relay: host registration (control socket)

```mermaid
sequenceDiagram
    participant H as Host relay_loop
    participant R as dat-relay
    H->>R: GET /v1/host, header X-Dat-Relay-Secret
    R->>R: room = b64url(sha256(secret)[..16])
    alt secret missing or malformed
        R-->>H: close 4400
    else room not on allow-list
        R-->>H: close 4403
    else max_rooms reached (new room)
        R-->>H: close 4429
    else
        R->>R: insert Room, drop old control sender
        R-->>H: Ping (room live)
        Note over R: older control socket of same room gets 4409
        loop every idle/3
            R-->>H: Ping
            H-->>R: Pong
        end
    end
```

The host treats the first relay Ping as "registered" ([room.rs:217](../../crates/remote/src/room.rs#L217)). Backoff 1 s doubling to 30 s; it resets only after a session that registered and lasted one ping period. 4409, 4400 and 4403 set the pause to 30 s and log one hint ([mod.rs:126](../../crates/remote/src/server/mod.rs#L126)). `RelayState` logs a line only when the state text changes. The host also pings the relay every 30 s and leaves after 90 s of silence. Text from the host on the control socket makes the relay close it with 1008 ([relay control.rs:141](../../crates/relay/src/control.rs#L141)).

### Relay: rendezvous and forwarding

```mermaid
sequenceDiagram
    participant P as Phone
    participant R as dat-relay
    participant H as Host
    P->>R: GET /v1/phone/room
    alt no room, or room not allowed
        R-->>P: close 4404 host offline
    else pending >= max_pending or control queue full
        R-->>P: close 4429 busy
    else
        R->>R: id = 16 random bytes b64url, pending[id]
        R->>H: text {"incoming":"id"} on control socket
        P->>R: Noise msg1 (kept, max 4 msgs, 16 KiB)
        H->>H: offer: admit Origin::Relay (8 per room), deadline 10 s
        H->>R: GET /v1/host/id with secret header
        R->>R: take pending[id], hand data socket to phone task
        R->>H: early messages first
        Note over P,H: splice: binary messages copied both ways
        H-->>P: Noise msg2 via relay
    end
```

If the host does not dial in within `splice_timeout` the phone gets 4408 ([relay dial.rs:202](../../crates/relay/src/dial.rs#L202)). If the host leaves, waiting phones get 4404. A data socket for an unknown id gets 4404. During the splice ([relay upgrade.rs:205](../../crates/relay/src/upgrade.rs#L205)) Ping/Pong are per hop and not forwarded; the relay pings each leg every `idle/3`, closes both with 4408 "idle" when either leg is silent for `idle`, 4408 "peer stalled" toward the healthy side when a write stalls 10 s, 1003 on a text frame, 1009 for an oversize message; a normal close code is passed to the other side. On the host the relayed socket goes through the same `serve_ws` as a direct one ([connection.rs:86](../../crates/remote/src/server/connection.rs#L86)).

### LAN discovery vs relay fallback

There is no discovery protocol: the direct address is whatever the pairing code carried (`--addr`, the first non-wildcard `remote.listen`, or the tailnet IP when the listener is a wildcard).

```mermaid
flowchart TB
    S["endpoint::connect(eps)"] --> D{"direct addr?"}
    D -->|no| RL["dial relay phone_url, handshake"]
    D -->|yes| HR{"relay too?"}
    HR -->|no| DO["dial ws://addr/v1, handshake (overall 15 s)"]
    HR -->|yes| DT["dial direct + handshake within 3 s"]
    DT -->|ok| VD["Via Direct"]
    DT -->|"HTTP 426"| E426["error: incompatible, relay not tried"]
    DT -->|"fail or timeout"| RL
    RL -->|ok| VR["Via Relay"]
    RL -->|fail| EB["error: if only direct was a 4401 refusal show it, else name both"]
    DO --> VD
```

A direct address that is another machine (handshake fails) also falls back to the relay ([endpoint.rs:100](../../crates/remote/src/endpoint.rs#L100)). `Via` is fixed for the life of a connection; the next reconnect tries direct again. Pairing uses the same function with the XXpsk3 handshake ([client.rs:466](../../crates/remote/src/client.rs#L466)).

### Reconnect and liveness

```mermaid
stateDiagram-v2
    [*] --> Connecting
    Connecting --> Connected: connect_endpoints ok
    Connecting --> Reconnecting: lost link, relay 4404/4408/4429
    Connecting --> Refused: host close 4401
    Connecting --> Incompatible: HTTP 426
    Connected --> Reconnecting: client closed (idle 75 s, error), retry after 1 s
    Connected --> Reconnecting: kick probe got no Pong in 3 s, retry now
    Reconnecting --> Connected: attempt ok
    Reconnecting --> Reconnecting: fail, delay 1 s doubling to 30 s
    Refused --> Connected: retry every 30 s succeeds
    Incompatible --> Connected: retry every 30 s succeeds
```

`supervise` ([remote.rs:209](../../crates/remote/src/remote.rs#L209)) owns this loop; a kick skips the wait. Liveness is end to end: the host sends a WS ping plus an encrypted `Msg::Ping` every 30 s and closes a phone it has decrypted nothing from for 90 s ([connection.rs:43](../../crates/remote/src/server/connection.rs#L43)); the phone answers with `Pong` and closes after 75 s without a decrypted message ([client.rs:37](../../crates/remote/src/client.rs#L37)). WS pongs from a relay do not count. Calls in flight at a drop fail "disconnected" and are not replayed; terminal streams end and the UI reattaches after `Connected`. "Session store" on the host is per device only: `last_seen` and `last_hs` in `devices.json`; there is no resumable session.

Newest wins: each admitted IK handshake bumps the device's generation; an older connection of the same key sees the change and closes with "replaced by a newer connection" ([connection.rs:264](../../crates/remote/src/server/connection.rs#L264)).

### Auth and revocation

```mermaid
sequenceDiagram
    participant U as User
    participant CLI as dat remote devices rm
    participant FS as devices.json
    participant DL as devices_loop (3 s)
    participant L as device loop
    participant P as Phone
    U->>CLI: rm name (or Settings, Revoke)
    CLI->>FS: remove_device under store.lock
    DL->>FS: reload allowed key set
    DL->>L: watch changed
    L->>L: key not in set
    L-->>P: connection dropped, remote.log "revoked fp: closed"
    P->>L: reconnect IK
    L-->>P: close 4401 unknown device
    P->>P: Status Refused, Connect screen shows pair again
```

Revocation takes effect within one poll period without restarting the server ([listen.rs:73](../../crates/remote/src/server/listen.rs#L73), [connection.rs:255](../../crates/remote/src/server/connection.rs#L255)). The local socket connection has no key and is never revoked; its access check is the 0600 socket in the 0700 directory.

### dat remote CLI

```mermaid
flowchart LR
    C["dat remote"] --> S["serve"]
    C --> SS["serve --systemd"]
    C --> P["pair [--addr] [--json]"]
    C --> D["devices [--json]"]
    C --> DR["devices rm name"]
    C --> RI["relay init url [--force]"]
    C --> RS["relay show [--show-secret]"]
    S --> S1["Server::bind remote.listen + local.sock + terminals + relay, run"]
    SS --> S2["write dat-remote.service, systemctl --user enable --now"]
    P --> P1["open_pairing, print QR + code (or JSON with svg)"]
    D --> D1["list devices.json with fingerprint"]
    DR --> D2["remove_device"]
    RI --> R1["secret into config/local profile.yaml, print room"]
    RS --> R2["url, room, allow-room hint"]
```

Commands are defined in `RemoteCmd` ([cli/mod.rs:646](../../crates/dat/src/cli/mod.rs#L646)) and routed at [main.rs:218](../../crates/dat/src/main.rs#L218) for the active profile. `serve` with neither `remote.listen` nor a relay still runs device management and the local socket. The desktop app runs `pair --json`, `devices --json` and `devices rm` through `dat-api` (06-desktop-app.md).

## Security model

- **Phone to host confidentiality and integrity**: Noise ChaChaPoly over every message, direct or relayed. The relay and any proxy see only ciphertext and WS framing.
- **Host authentication**: the phone pins the host static key from the pairing code. IK fails against any other key; pairing checks the XX responder key against the code before revealing the phone key ([noise/mod.rs:474](../../crates/remote/src/noise/mod.rs#L474)).
- **Device authentication**: IK with the phone's static key; the host admits only keys in `devices.json` and answers nothing (beyond a 4401 close) to others.
- **Pairing secret**: one-time, 300 s, PSK in XXpsk3, consumed atomically. Anyone holding a valid unused code within its window can pair. The pairing code text is redacted in `Debug`.
- **Replay**: the IK msg1 carries an encrypted stamp; a stamp not newer than the stored `last_hs` is refused. Re-pairing keeps the floor.
- **Authorization**: phones can call only `REMOTE_COMMANDS` and `TERM_COMMANDS`. Terminal `cwd` must canonicalize under `TermRoots`; ids are `dat-<n>`; user strings are quoted for sh and tmux. `log_ui_error` is clipped and single-line. A paired phone can run host shells: it is as powerful as an SSH key.
- **Relay ownership**: the relay secret (header only, never path) owns the room; the room id is shared with phones and only lets someone queue as a phone. A newer control socket with the same secret replaces the old (4409). An allow-list restricts which rooms register; without it the relay is open.
- **What a relay can do**: drop, delay or refuse connections; send forged close codes. The phone maps relay closes to a fixed text and host refusal reasons to a fixed set, so peer text is never shown verbatim ([remote.rs:201](../../crates/remote/src/remote.rs#L201)). Liveness counts only decrypted messages.
- **DoS limits on the host**: 64 pre-auth handshakes, 8 per IP, 8 through the relay, 10 s handshake deadline, 32 calls in flight, 15 s write timeout, 16 MiB JSON cap, accept-error backoff, rate-limited refusal logging.
- **DoS limits on the relay**: per-IP open sockets and upgrades, global upgrades, per-room pending phones, room count, early-message caps, write and idle timeouts, message cap `MAX_NOISE + 1`. Only room prefixes are logged.
- **Local socket**: plaintext, trusted by file mode (socket 0600, dir 0700). Any process of the same user can use it.
- **Secrets at rest**: `host.key`, `devices.json`, `pairing.json`, `remote.log` 0600 in a 0700 dir; `phone.key` and `hosts.json` 0600 in the app's data dir; relay secret in `config/local/<profile>/profile.yaml` (written private, `Debug` redacted).
- Not covered by the code: forward secrecy beyond Noise ephemerals, rotation of the host key, rate limits per device on calls beyond the in-flight cap.

## Data

| Where | File / key | Written by | Content |
|---|---|---|---|
| host `data/remote/` (0700) | `host.key` | `Keypair::load_or_create` | `{"private","public"}` base64 |
| | `devices.json` | store | `[{name, pubkey, paired_at, last_seen, last_hs}]` |
| | `pairing.json` | `open_pairing` / `consume_pairing` | `{secret, exp}` |
| | `store.lock` | store | flock file |
| | `remote.log` | `log` | timestamped events (paired, refused, revoked, relay state, closed) |
| | `local.sock` | `bind_local` | desktop unix socket |
| | `tmux.conf` | `Tmux::new` | fixed tmux config |
| host `data/worktrees/` | | | always a terminal root |
| host `config/local/<p>/profile.yaml` | `remote.listen`, `remote.max_terminals` (default 8), `remote.agent_terminal_dirs`, `remote.relay.{url,secret}` | user, `relay init` | see 07-config-chat-mcp.md |
| host `~/.config/systemd/user/dat-remote.service` | | `install_unit` | user unit |
| tmux server `-L dat` | session options `@title`, `@cwd`, `@created` | `Tmux::create_raw` | terminal metadata |
| phone app data dir | `phone.key` | `PhoneCore::open` | phone keypair |
| | `hosts.json` | `PhoneCore::pair`, `select`, `forget` | `Hosts`: the saved hosts and the active one |
| | `host.json` | older apps | one `PairedHost`; moved into `hosts.json` by `PhoneCore::open` |
| | `phone.key.bad`, `hosts.json.bad`, `host.json.bad` | `PhoneCore::open` | set aside unreadable files |
| relay | `--allow-rooms-file` | operator | one room per line, `#` comments |

The relay keeps all state in memory.

## Limits and failure modes

- A phone's clock running behind the stored stamp is refused as "replayed handshake" until it catches up.
- `pair` without `--addr` fails when `remote.listen` is empty, or a wildcard with Tailscale down, and no relay is set ("pass --addr ...").
- A pairing code is invalid after 300 s or one use; opening a new code replaces the old one.
- Changing the relay (`relay init --force`) changes the room: every phone must re-pair. Existing codes and saved hosts keep the old relay/room.
- New `agent_terminal_dirs` outside HOME need a serve restart (read at start). tmux missing or < 2.9 turns terminals off ("terminals are not enabled on this host" or "tmux is not installed on the host").
- Terminal limits: `max_terminals` sessions per host, `2 * max` attachments per connection, input queue of 64 chunks (beyond: attachment dropped, "lagging").
- Over 32 concurrent calls: "busy". A host not reading for 15 s, or silent 90 s, is dropped; the phone drops after 75 s without decrypted traffic.
- Wrong protocol path: HTTP 426 "update the app", shown as Incompatible and retried every 30 s.
- A relay that is down costs one log line per state change; the host retries up to every 30 s. A relay registration that drops at once does not reset the backoff.
- Allow-list changes do not evict an already registered host until it reconnects.
- The relay waits `splice_timeout` (10 s) for the host; the host has its own 10 s deadline for dial plus handshake.
- Behind a reverse proxy without `--trust-forwarded`, all clients share the proxy's per-IP budget; with it and no proxy, clients can pick their own IP.
- A second `dat remote serve` on the same root fails to bind `local.sock` with a warning but still serves phones on its listeners (if they bind).
- `Secure::send` is not cancel-safe; callers never put it in a `select!` arm.

## Tests

- Unit tests in each module: `noise/` (both handshakes, refusals, replay, tamper kills the channel, key file races and consistency), `wire.rs` (boundaries, interleaving, caps), `frames.rs`, `msg.rs`, `pair.rs` (old codes, relay codes, redaction), `endpoint.rs` (URLs, wss TLS stack present), `ws.rs`, `local.rs`, `client.rs` (detach semantics, foreign sessions), `remote.rs` (fixed refusal set, 426 pacing), `server/mod.rs` (event fairness, generation order, refusal rate limit), `dispatch.rs` (every `REMOTE_COMMANDS` entry has an arm), `store.rs`, `term/`, `pty.rs` (echo, resize, backpressure, drop), `remote_cli.rs` (unit, pairing address, QR, roots, relay init/show, codes never carry the secret), `phone_core.rs`.
- [crates/remote/tests/remote/](../../crates/remote/tests/remote/) (feature `server`): end to end over real sockets with `dat-api` testing hosts: pairing and calls, revocation, expired code and wrong path, write-timeout and idle drops, two handshakes on one code, restart recovery, replay refusal, newest wins, unknown messages, local socket (no key, stale socket, live socket), busy at 33 calls, terminals (attach, reattach, shared output, kill, limits, roots, flooding fairness, abandoned attach, old session numbers).
- [crates/remote/tests/relay/](../../crates/remote/tests/relay/): host plus in-process `dat-relay`: pair/call/events via relay, refusal and revocation via relay, relay restart, per-room cap, terminals via relay, backoff behaviour for refused room/secret/allow-list, direct-to-relay fallback (unreachable, hanging 3 s, wrong machine, both failing), relay-only codes, relay close statuses, frozen host leg detection and kick probe.
- [crates/relay/tests/relay/](../../crates/relay/tests/relay/): splice ordering, early messages, close-code forwarding, every close code (4400/4403/4404/4408/4409/4429/1003/1008/1009), idle and per-hop pings, per-IP and upgrade caps, forwarded IPs, allow-list including runtime change.
- `scripts/android-check.sh` guards the Android dependency tree.

## Doc drift

- `docs/relay.md` says "the host and phone ping each other end to end (encrypted, every 30 s)". In code only the host pings every 30 s ([connection.rs:327](../../crates/remote/src/server/connection.rs#L327)); the phone sends an encrypted `Ping` only when kicked (`Remote::kick` probe, e.g. app resumed) and otherwise just answers.
- `docs/MANUAL.md` §9 describes reaching the host via `remote.listen` and the relay; the desktop Settings -> Remote panel (`RemoteSettings.tsx`) mentions only `remote.listen` and has no relay setup or status; relay setup is CLI only (`dat remote relay init/show`).
- `dat_remote::allowed()` is documented as the gate for "a call a remote peer may make", but the server never calls it; the allowlist is enforced by `dispatch` and the `TERM_COMMANDS` routing.
- The doc comment on `Server::relay` says the URL is `ws://host:port`; `wss://` works as well (`check_relay_url`, `ws::dial_url` with TLS).
