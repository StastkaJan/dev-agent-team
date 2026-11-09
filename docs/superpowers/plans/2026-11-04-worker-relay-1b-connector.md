# Worker relay, Plan R1b: the worker connector

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A worker that keeps itself reachable without SSH. `dat worker connector serve` runs beside the daemon, owns a room on a self-hosted `dat-relay` and, optionally, direct listeners, and admits only paired laptops:
- Noise IK with the worker prologue, keys checked against `data/worker/controllers.json`, a replay window, and pre-auth caps;
- the connector hello (`proto` checked; R2 adds the image check), then the `via` preamble into `connector.sock` and a byte pump;
- pairing with the owner's `y` (`dat worker pair`, `connector-ctl.sock`), a lost-reply retry, `--replace` and `--endpoints` codes;
- revocation (`dat worker controllers rm`, a laptop's `unpair`), `connector rekey`, `connector relay init|show`, and the systemd units.

**Architecture:**
- **Two processes, two sockets** (spec §4.1, §4.3). The daemon (Plan R1a) serves `connector.sock`; the connector is its client and never starts it. The connector serves `connector-ctl.sock` for the owner's CLI.
- **Code layout.** A module tree `crates/dat/src/worker/connector/` (`mod.rs` serve and admission, `files.rs` the worker's files, `ctl.rs` the control socket and the pairing session, `cli.rs` the owner's commands), plus two modules both ends share:
  - `worker/link.rs`: the connector layer's JSON messages, the hello, and both ends' byte pumps;
  - `worker/paircode.rs`: the `dat-worker-pair:v1:` codes.
- **The laptop end is in here too, as a library.** `link::open_client` and `link::pair_client` dial, handshake and pump. This plan's tests use them as the laptop, and Plan R1c wraps them with the profile entry, typed errors and the CLI.
- `crates/remote` gets four small, additive changes (Task 1).

**Tech Stack:** Rust 2021, tokio, tokio-tungstenite 0.30 (through `dat-remote`), snow 0.10, serde, clap, qrcode.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R1b covers the connector half of §14's R1 row:

| Section | Covers |
|---|---|
| §4.1, §4.2, §4.3 | processes, the connection sequence, `connector-ctl.sock` |
| §5.1, §5.2, §5.4, §5.5, §5.6 | keys, pairing with confirmation, one controller, `--endpoints`, revocation, rekey, replay |
| §6.1 | `0x03` parts, the 64 KiB JSON cap, `0x02` refused, the 8 MiB queue |
| §6.3 | the direct listener (`/v1/worker`) |
| §7.2 self-hosted column | `--allow-room`, slow retries on 4400/4403/4409 |
| §8 rows | relay down, connector restart, room taken over, unknown laptop (4401), key mismatch, clock skew |
| §10.2, §10.3 | `connector.listen`, `relay.json`, the worker commands but `setup --local` and `update` |
| §12 | the pairing-code, replay-window and preamble-adjacent units; the connector's integration and pairing-fault rows |

**Depends on:** R0 (merged), and Plan R1a: this plan's Task 4 needs R1a's Tasks 2 and 3 (`connector.sock`, `via`, op owners); Tasks 5 and 6 need R1a's Task 4 (`admin cancel_principal`). Plan R1c builds on `link::open_client`, `link::pair_client` and `link::unpair_client`.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | The connector and the pairing code live in `crates/dat`, not `dat-remote`. | Both are worker-specific and need `worker::proto`, the daemon's sockets and the worker profile. `dat-remote` stays the phone's and the shared crypto. |
| 2 | A worker-purpose IK msg1 that doesn't decrypt is closed 4401 `key mismatch`, and a laptop whose msg2 fails to decrypt gets a typed `noise::KeyMismatch`. | Today the responder just drops the link, so a laptop spliced to another worker sees "closed during handshake", which can't be told from a crash. Spec §8 wants "worker key mismatch". Phones keep today's behaviour. Because a stale direct address can reach **another** worker, the laptop's dial (`endpoint::connect_legs`) never lets a direct-leg refusal decide when a relay exists: only a key mismatch through the worker's own room escalates (review I5). |
| 3 | Every pre-auth refusal is a 4401 close with a reason: `unknown controller`, `clock skew`, `replayed handshake`, `key mismatch`. | `ws::Refused` already carries the reason, and 4401 is "the end, not the relay" (spec §7.3). R1c maps the reasons to typed errors. |
| 4 | A used code is remembered in `data/worker/pairing-used.json` `{secret_sha256, key, exp, reply}` until it expires, and the handshake's PSK is the pending pairing's secret, else the newest unexpired used one. | §5.2 wants a retry after a lost `paired` reply answered without asking again, but `pairing.json` is deleted at the commit. A pending pairing wins over a used one (stated limit: a retry while a new code is pending fails the handshake). |
| 5 | With a valid `pairing.json` but no `pair_wait` session, the connector completes the handshake and answers `{"refused":{"why":"nobody is confirming on <worker>"}}`. | A PSK refused in the handshake reaches the laptop only as a dropped link; spec §4.3 wants that refusal worded. |
| 6 | In R1 the connector hello compares `proto` only, and a mismatch answers `refuse {kind: no_updater}`. | No worker has an updater before R2, so §9.2's decision table always ends there (spec §8's "Worker without an updater" row). R2 replaces `judge`. |
| 7 | The replay window is in memory only. | A replayed IK msg1 can't finish a handshake without the laptop's private key; it only costs a pre-auth slot. A restart forgetting it costs nothing. |
| 8 | The connector opens a short admin session on `connector.sock` per `cancel_principal`. | R2 introduces the long-lived admin session that holds drains; in R1 there's nothing to hold. |
| 9 | `dat worker connector --systemd` also installs `dat-worker.service` when it's missing (the text `setup::systemd_unit` writes today). | R1 has no `setup --local` (R2), and a worker without SSH has no other way to get the daemon unit. R2's `setup --local` takes this over. |
| 10 | `dat worker pair --direct <ip:port>` sets the direct endpoint in the code; by default it's the first `connector.listen` entry that isn't a wildcard. | As `dat remote pair --addr` does (`remote_cli.rs:192-209`): a wildcard listen address is no address a laptop can dial. |
| 11 | `dat worker connector rekey` refuses to run without `--yes` and prints what it would remove. | It removes every controller and cancels their ops (§5.6); an accidental run locks out every laptop. |
| 12 | The connector writes `data/worker/connector-state.json` `{relay: {event, at}}` on each change of the relay state. | `connector relay show` must print "the last relay close code" (§10.3) from another process. |
| 13 | `relay.json` has an optional `token`, sent as `Authorization: Bearer <token>` when present. The commands that write it (`relay init --token-file`, `relay token`) are R3's. | R3 then needs no connector change; a self-hosted relay ignores the header. |
| 14 | Confirmation is a `y`/`N` line on the CLI's stdin; with `--json` the CLI prints JSON lines and reads `y`/`n` lines. | The spec says "asks `y/N`"; the JSON mode keeps a later app panel (§14 follow-up) possible. |
| 15 | `crates/remote` gains `ws::accept_path(stream, path)` (server upgrade with a 426 for other paths). | `dat` has no direct tokio-tungstenite dependency, and the phone server's `check_path` (`server/mod.rs:683-692`) is private. |
| 16 | Spec §8's "room taken over → `dat doctor` flags" is reported on the worker instead: the connector's log line ("another connector took this room over") and `dat worker connector relay show`'s last relay event. | `dat doctor` runs on the laptop, and only the room owner ever receives the relay's 4409; the laptop just sees an intermittently offline worker. |

## Left to later plans

- **R1c:** the laptop's `paired:` entry, `Transport::Paired`, typed errors, `dat worker add --pair|--update-endpoints`, `dat worker rm`'s `unpair`.
- **R2:** the hello's image and release checks and every `refuse` kind but `no_updater`; the long-lived admin session and drains; `update` on `connector-ctl.sock`; `setup --local`; `healthy-<attempt>` markers.
- **R3:** `relay init --token-file`, `relay token`, the token's id and expiry in `relay show`, close codes 4402/4411/4412 as slow codes.

## Global Constraints

- **Purpose and prologue:** every worker handshake uses `noise::Purpose::Worker` (`dat-worker/1`). Phones, `dat remote serve` and their files are untouched.
- **Relay paths:** the connector uses `room::ROOM_PATHS` (`/v1/room`, `/v1/room/<id>`), laptops dial `/v1/dial/<room>`. Direct listeners serve only `/v1/worker`.
- **Files** (all 0600, in `<worker root>/data/worker`, a 0700 dir): `connector.key` (X25519, never `data/remote/host.key`), `controllers.json` (`store::Records`), `pairing.json`, `pairing-used.json`, `relay.json`, `connector-state.json`, and the socket `connector-ctl.sock`. Every read-modify-write takes `store::lock(<dir>)`, the same `store.lock` file `Records` uses.
- **Limits** (spec §4.2, §6.1, §6.2): 8 pre-auth handshakes per room and per IP, 64 in all; 10 s for dial, handshake and hello together; JSON messages ≤ 64 KiB; 8 MiB queued toward the daemon per connection; encrypted ping every 30 s.
- **Logs** are lines on stderr (the journal). A refusal line is rate-limited like the phone server's (`server/mod.rs:464-498`, 20 per minute). The room secret and token are never logged.
- **dat-remote stays fully clean:** `cargo clippy -p dat-remote --all-targets --all-features -- -D warnings`, and `cargo check -p dat-app` after Task 1 (it consumes `dat-remote`).
- **Clippy for `dat`:** only changed lines must be clean. Record a baseline before Task 1: `cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r1b-clippy-base.txt`; after each task, write the same into `/tmp/r1b-clippy-now.txt` and `diff` them. Added lines are yours.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; write the message to a file with the Write tool and run `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Test commands** (one filter each; `dat` has no lib target):
  - `cargo test -p dat-remote --all-features noise::` (or `wire::`, `endpoint::`, `store::`, `ws::`);
  - `cargo test -p dat --bin dat worker::connector`, `worker::link`, `worker::paircode`.

  A "fails" step means a compile error or failure in the new test, never a cargo argument error.
- **Integration tests** run a real `dat_relay::run` on `127.0.0.1:0` (`dat` already depends on `dat-relay`), an in-process daemon (`daemon::spawn`) and an in-process connector. Every await has a timeout; every spawned task is aborted **and awaited** at the end.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat (worker|relay)'` show nothing you started.

---

### Task 1: what the connector needs from `crates/remote`

**Files:**
- Modify: `crates/remote/src/wire.rs` (`Reassembler` :64-106)
- Modify: `crates/remote/src/noise.rs` (`Secure` :174-262, `connect_ik_at` :330-347, `connect_pair_keys` :359-380, `accept` :391-438)
- Modify: `crates/remote/src/endpoint.rs` (`phone_url` :80-86, `connect` :95-127, `relayed` :130-137)
- Modify: `crates/remote/src/ws.rs` (beside `dial_path` :155-160)
- Modify: `crates/remote/src/server/store.rs` (`Records` impl :207-275)

**Interfaces:**
- Produces:

  ```rust
  // wire
  impl Reassembler { pub fn with_json_cap(cap: usize) -> Reassembler; }
  // noise
  impl<L: Link> Secure<L> {
      /// Refuse JSON messages over `cap` bytes from now on (the worker layer's 64 KiB).
      pub fn cap_json(&mut self, cap: usize);
  }
  impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Secure<WsLink<S>> {
      /// Two halves that never wait on each other: the Noise state sits behind a mutex held
      /// only while one message is encrypted or decrypted (each direction has its own nonce
      /// inside `TransportState`), and the WebSocket is split into its sink and stream.
      pub fn split(self) -> (SecureTx<S>, SecureRx<S>);
  }
  impl<S> SecureTx<S> {
      /// Not cancel-safe, as `Secure::send`.
      pub async fn send(&mut self, f: &Frame) -> Result<()>;
      /// A 4401 close with `reason`.
      pub async fn refuse(&mut self, reason: &str);
  }
  impl<S> SecureRx<S> {
      /// Cancel-safe between parts, as `Secure::recv`.
      pub async fn recv(&mut self) -> Result<Option<Frame>>;
      pub fn last_decrypted(&self) -> std::time::Instant;
  }
  /// The peer isn't the key this side pinned: msg2 didn't decrypt, or a pairing's key differs.
  #[derive(Debug)]
  pub struct KeyMismatch(pub &'static str);
  // endpoint
  /// `<relay>/<prefix><room>`: `/v1/phone/` for phones, `/v1/dial/` for workers.
  pub fn relay_url(relay: &str, prefix: &str, room: &str) -> Result<String>;
  /// `connect` with the dialer's relay prefix.
  pub async fn connect_via<T, F, Fut>(eps: &Endpoints, path: &str, dial_prefix: &str, handshake: F) -> Result<(T, Via)>;
  /// What a dial with both legs did, for a worker's laptop.
  pub struct Legs<T> {
      pub result: Result<(T, Via)>,
      /// The direct leg was tried and failed (timed out, refused, or another machine there).
      pub direct_failed: bool,
  }
  /// Workers' dial: direct first (3 s with a relay to fall back on), then the relay. With a
  /// relay, a failure is **always the relay leg's** error (the direct one only as context text):
  /// a wrong machine at the direct address is "fall back, none" (spec §8), never the verdict.
  pub async fn connect_legs<T, F, Fut>(eps: &Endpoints, path: &str, dial_prefix: &str, handshake: F) -> Legs<T>;
  /// Was 426 the answer to the upgrade (another protocol)? Now `pub`.
  pub fn upgrade_required(e: &anyhow::Error) -> bool;
  // ws
  /// Server side of one WebSocket on `stream`: `path` only, anything else gets 426.
  pub async fn accept_path<S: AsyncRead + AsyncWrite + Unpin>(stream: S, path: &'static str) -> Result<WsLink<S>>;
  // server::store
  impl Records<'_> {
      pub fn remove_key(&self, pubkey: &[u8]) -> Result<bool>;        // takes the lock
      pub fn remove_key_locked(&self, pubkey: &[u8]) -> Result<bool>; // caller holds lock(dir)
  }
  ```

- Changed behaviour, worker purpose only: in `accept`, an IK msg1 that fails to decrypt calls `link.refuse("key mismatch")` before the error, and a `MODE_PAIR` handshake with no secret (`psk()` is `None`) calls `link.refuse("no pairing open")`, so a laptop with an expired or unknown code hears why (review M7). `connect_ik_at` returns `KeyMismatch("the host's reply didn't decrypt under its pinned key")` when msg2 fails; `connect_pair_keys` returns `KeyMismatch("host key differs from the pairing code")` (the same text as today).
- `phone_url` and `connect` keep their signatures and behaviour: they call `relay_url(…, "/v1/phone/", …)` and `connect_via(…, "/v1/phone/", …)`.

- [ ] **Step 1: Write the failing tests.**
  - `wire.rs`:

    ```rust
    #[test]
    fn a_json_cap_refuses_bigger_messages_and_keeps_smaller_ones() {
        let mut r = Reassembler::with_json_cap(16);
        assert_eq!(r.push(&[0x01, b'{', b'}']).unwrap(), Some(Frame::Json(serde_json::json!({}))));
        let mut big = vec![0x00];
        big.extend(br#"{"a":"xxxxxxxxxxx"#); // 17 bytes: one over the cap of 16
        assert!(r.push(&big).is_err(), "over the cap while still in fragments");
        assert_eq!(r.push(&[0x01, b'1']).unwrap(), Some(Frame::Json(serde_json::json!(1))), "the buffer was cleared");
    }
    ```

  - `noise.rs` tests. A link that records `refuse`:

    ```rust
    struct Telling(Mem, std::sync::Arc<std::sync::Mutex<Option<String>>>);
    impl Link for Telling {
        async fn send(&mut self, m: Vec<u8>) -> Result<()> { self.0.send(m).await }
        async fn recv(&mut self) -> Result<Option<Vec<u8>>> { self.0.recv().await }
        async fn refuse(&mut self, reason: &str) { *self.1.lock().unwrap() = Some(reason.into()) }
    }

    #[tokio::test]
    async fn a_worker_says_key_mismatch_to_a_laptop_that_pinned_another_key() {
        for (purpose, told) in [(Purpose::Worker, Some("key mismatch".to_string())), (Purpose::Phone, None)] {
            let (host, other, laptop) = (Keypair::generate(), Keypair::generate(), Keypair::generate());
            let (c, s) = pipe();
            let said = std::sync::Arc::new(std::sync::Mutex::new(None));
            let srv = tokio::spawn({
                let (host, said) = (host.clone(), said.clone());
                async move { accept(Telling(s, said), &host, purpose, |_, _| Ok(()), || None).await.is_err() }
            });
            let cl = tokio::time::timeout(T, connect_ik(c, &laptop, &other.public, purpose)).await.unwrap();
            assert!(cl.is_err());
            assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
            assert_eq!(*said.lock().unwrap(), told, "{purpose:?}");
        }
    }

    #[tokio::test]
    async fn a_reply_that_does_not_decrypt_is_a_key_mismatch() {
        // A responder that answers msg1 with garbage stands in for "another machine".
        let (laptop, pinned) = (Keypair::generate(), Keypair::generate());
        let (c, mut s) = pipe();
        let srv = tokio::spawn(async move {
            let _ = s.recv().await;
            s.send(vec![7; 96]).await.unwrap();
        });
        let e = tokio::time::timeout(T, connect_ik(c, &laptop, &pinned.public, Purpose::Worker)).await.unwrap().unwrap_err();
        assert!(e.downcast_ref::<KeyMismatch>().is_some(), "{e:#}");
        srv.await.unwrap();
        let secret = random32();
        let (host, wrong) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let srv = tokio::spawn({ let host = host.clone(); async move { let _ = accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await; } });
        let key: [u8; 32] = wrong.public.clone().try_into().unwrap();
        let e = connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker).await.unwrap_err();
        assert!(e.downcast_ref::<KeyMismatch>().is_some() && e.to_string() == "host key differs from the pairing code");
        srv.abort();
        let _ = srv.await;
    }

    #[tokio::test]
    async fn a_capped_secure_channel_refuses_a_big_json_message() {
        let (host, laptop) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = laptop.public.clone();
        let srv = tokio::spawn({ let host = host.clone(); async move { accept(s, &host, Purpose::Worker, only(pk), || None).await } });
        let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker).await.unwrap();
        let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else { panic!("device") };
        sv.cap_json(64 << 10);
        cl.send(&Frame::Json(json!({"a": "x".repeat(70_000)}))).await.unwrap();
        assert!(sv.recv().await.is_err());
    }
    ```

  - `endpoint.rs` tests:

    ```rust
    #[test]
    fn relay_urls_take_the_dialers_prefix() {
        let room = "AAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(relay_url("wss://r.example/", "/v1/dial/", room).unwrap(), format!("wss://r.example/v1/dial/{room}"));
        assert_eq!(phone_url("wss://r.example", room).unwrap(), format!("wss://r.example/v1/phone/{room}"), "phones keep the old path");
        assert!(relay_url("wss://r.example", "/v1/dial/", "short").is_err());
    }
    ```

  - `ws.rs` tests:

    ```rust
    #[tokio::test]
    async fn a_server_link_takes_only_its_path() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let srv = tokio::spawn(async move {
            let mut ok = 0;
            for _ in 0..2 {
                let (s, _) = l.accept().await.unwrap();
                ok += usize::from(accept_path(s, "/v1/worker").await.is_ok());
            }
            ok
        });
        let e = dial_path(&addr, "/v1").await.err().expect("another path");
        assert!(crate::endpoint::upgrade_required(&e), "{e:#}");
        dial_path(&addr, "/v1/worker").await.unwrap();
        assert_eq!(srv.await.unwrap(), 1);
    }
    ```

  - `server/store.rs` tests:

    ```rust
    #[test]
    fn records_are_removed_by_key_too() {
        let d = tempfile::tempdir().unwrap();
        let ctl = Records { dir: d.path(), file: "controllers.json" };
        ctl.add("a", &[1; 32], 1).unwrap();
        ctl.add("b", &[2; 32], 1).unwrap();
        assert!(ctl.remove_key(&[1; 32]).unwrap());
        assert!(!ctl.remove_key(&[1; 32]).unwrap());
        assert_eq!(ctl.list().unwrap().iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["b"]);
    }
    ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run each: `cargo test -p dat-remote --all-features wire::`, `noise::`, `endpoint::`, `ws::`, `store::`.
Expected: compile errors naming `with_json_cap`, `cap_json`, `KeyMismatch`, `relay_url`, `accept_path`, `remove_key`.

- [ ] **Step 3: Implement.**
  - **`Reassembler`** gains a `cap: usize` field; `Default` sets `MAX_JSON`; `with_json_cap(cap)` sets `cap.min(MAX_JSON)`; `push` compares against `self.cap`. Write `Default` by hand.
  - **`Secure::cap_json(cap)`:** `self.re = Reassembler::with_json_cap(cap)`. Doc: call it before the first `recv`.
  - **`Secure::split`** (round-2 N3): `WsLink` gains `split(self) -> (WsSink<S>, WsStream<S>)` over `futures_util::StreamExt::split` of its `WebSocketStream`; `WsStream::recv` keeps `WsLink::recv`'s rules (binary only, 4401 → `Refused`, `heard`), `WsSink::send`/`refuse` keep `WsLink::send`/`refuse`'s. `SecureTx { noise: Arc<Mutex<snow::TransportState>>, sink }` encrypts each part under the lock, then sends with the lock released; `SecureRx { noise, stream, re, heard }` decrypts under the lock after `stream.recv()` returned. Tungstenite answers WS pings while the stream half is read, through the shared `BiLock`. A test in `noise.rs`: over a loopback WS, one task sends 32 MiB through `SecureTx` while the peer reads nothing until it has itself sent 32 MiB the other way; both complete within 10 s, which a single `Secure` can't do.
  - **`KeyMismatch`:** `Display` writes its text; `impl std::error::Error`.
  - **`connect_ik_at`:** `read_hs(&mut hs, &m2).map_err(|_| anyhow::Error::new(KeyMismatch("the host's reply didn't decrypt under its pinned key")))?`. **`connect_pair_keys`:** replace `bail!("host key differs from the pairing code")` with `return Err(KeyMismatch("host key differs from the pairing code").into())`.
  - **`accept`, `MODE_DEVICE`:** wrap `read_hs(&mut hs, m1)`: on `Err` and `purpose == Purpose::Worker`, `link.refuse("key mismatch").await` before returning the error. **`MODE_PAIR`:** when `psk()` is `None` and `purpose == Purpose::Worker`, `link.refuse("no pairing open").await` before the error. Extend `a_worker_says_key_mismatch_…` with a pairing attempt against `|| None` that records `"no pairing open"` for the worker purpose and nothing for the phone.
  - **`relay_url(relay, prefix, room)`:** `phone_url`'s body with `prefix`; `phone_url(r, room) = relay_url(r, "/v1/phone/", room)`.
  - **`connect_via`:** `connect`'s body; `relayed` takes the prefix. `connect(eps, path, h) = connect_via(eps, path, "/v1/phone/", h)`. The phone keeps its rule that a direct 4401 refusal wins over a relay failure (`endpoint.rs:118-124`).
  - **`connect_legs`:** the same dial order as `connect_via`, but:
    - with a relay, the relay leg's error is the result, with `context(format!("direct: {d:#}"))` as text only, so no typed error of the direct leg (`Refused`, `KeyMismatch`) survives into it. Only a 426 from the direct leg is still returned at once (the same host, another protocol);
    - `direct_failed` is true whenever a direct leg was tried and didn't succeed, whatever the relay leg did.

    Test it in `endpoint.rs` with two local servers: a direct server that refuses 4401 and a relay URL nobody listens on → `result` is an error with no `ws::Refused` in its chain, and `direct_failed` is true.
  - **`upgrade_required`:** `pub(crate)` → `pub` (R1b Task 4's tests call it from `dat`).
  - **`accept_path`:** `tokio_tungstenite::accept_hdr_async_with_config(stream, check, Some(config()))` where `check` is `check_path`'s logic for `path` (426, `Upgrade: websocket`, body "update dat"). Returns `WsLink::new(ws)`. The phone server keeps its own `check_path`.
  - **`remove_key_locked`:** `add_locked`'s pattern: list, retain where `pubkey != B64(key)`, save when the length changed; `remove_key` takes `lock(self.dir)` first.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`, then `cargo check -p dat-app`, then `cargo test -p dat --bin dat remote_cli`.
Expected: PASS; the phone tests are unchanged.

- [ ] **Step 5: Clippy, then commit**

Run `cargo clippy -p dat-remote --all-targets --all-features -- -D warnings`. Commit `feat(remote): key-mismatch errors, a JSON cap, dial prefixes and path-checked accepts for workers`.

---

### Task 2: the worker's files, pairing codes and replay window (spec §5.1, §5.2, §5.4, §5.6, §10.2)

**Files:**
- Create: `crates/dat/src/worker/paircode.rs`
- Create: `crates/dat/src/worker/connector/mod.rs` (module doc and `pub mod files; pub mod cli;` for now)
- Create: `crates/dat/src/worker/connector/files.rs`
- Create: `crates/dat/src/worker/connector/cli.rs` (`relay init|show` only in this task)
- Modify: `crates/dat/src/worker/mod.rs` (:4-19, add `pub mod connector; pub mod paircode;`)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd` :258-345, `on_worker` :436-438, the on-worker dispatch :472-503, the laptop dispatch's `unreachable!` arm :565)

**Interfaces:**
- Produces, `worker::paircode`:

  ```rust
  pub const PREFIX: &str = "dat-worker-pair:v1:";
  /// What a worker's code carries. A pairing code has `secret` and `exp`; an endpoints code (§5.4) has neither.
  #[derive(Clone, PartialEq, Serialize, Deserialize)]
  pub struct WorkerCode {
      pub worker_pubkey: String,                 // base64, 32 bytes
      #[serde(default, skip_serializing_if = "Option::is_none")] pub secret: Option<String>, // base64, 32 bytes
      #[serde(default, skip_serializing_if = "Option::is_none")] pub exp: Option<i64>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub relay: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub room: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub direct: Option<String>,
      pub name: String,
  }
  impl std::fmt::Debug for WorkerCode;  // the secret as <redacted>
  impl WorkerCode {
      pub fn encode(&self) -> String;
      /// Refuses other prefixes (a phone's `dat-pair:v1:` included), bad keys, a secret without
      /// an expiry or the reverse, a relay without a room or the reverse, no way to the worker, a bad name.
      pub fn decode(s: &str) -> Result<WorkerCode>;
      pub fn is_pairing(&self) -> bool;
      pub fn key(&self) -> [u8; 32];
      pub fn secret_bytes(&self) -> Option<[u8; 32]>;
      pub fn endpoints(&self) -> dat_remote::endpoint::Endpoints;
  }
  ```

- Produces, `worker::connector::files`:

  ```rust
  pub fn dir(root: &Path) -> PathBuf;                        // <root>/data/worker
  pub fn key_path(root: &Path) -> PathBuf;                   // connector.key
  pub fn ctl_path(root: &Path) -> PathBuf;                   // connector-ctl.sock
  pub const CONTROLLERS: &str = "controllers.json";
  pub fn controllers(dir: &Path) -> dat_remote::server::store::Records<'_>;
  #[derive(Clone, Serialize, Deserialize)]
  pub struct RelayCfg { pub url: String, pub secret: String, #[serde(default, skip_serializing_if = "Option::is_none")] pub token: Option<String> }
  impl RelayCfg { pub fn room(&self) -> Result<String>; }
  pub fn relay(root: &Path) -> Result<Option<RelayCfg>>;
  #[derive(Clone, Serialize, Deserialize)]
  pub struct Pending { pub secret: String, pub exp: i64, pub replace: bool }
  pub fn pending(root: &Path, now: i64) -> Option<Pending>;   // unexpired only
  pub fn write_pending(root: &Path, p: &Pending) -> Result<()>;
  pub fn remove_pending(root: &Path) -> Result<()>;
  #[derive(Clone, Serialize, Deserialize)]
  pub struct Used { pub secret_sha256: String, pub key: String, pub exp: i64, pub reply: serde_json::Value }
  pub fn used(root: &Path, now: i64) -> Vec<Used>;           // unexpired only
  pub fn record_used_locked(root: &Path, u: Used, now: i64) -> Result<()>; // drops expired ones
  /// `connector.listen` from <root>/config/local/worker/profile.yaml; none when unset.
  pub fn listen(root: &Path) -> Result<Vec<String>>;
  /// IK stamps seen in the last 20 min, and the ±10 min clock window (spec §5.6).
  pub struct Replay { /* … */ }
  impl Replay {
      pub fn new() -> Replay;
      pub fn check(&mut self, key: &[u8], stamp: &Stamp, now: std::time::SystemTime) -> Result<(), &'static str>;
  }
  ```

- Produces, `worker::connector::cli`: `relay_init(root, url, force) -> Result<String>`, `relay_show(root) -> Result<String>`.
- Produces, CLI: `dat worker connector relay init <url> [--force]`, `dat worker connector relay show`. They run on the worker: `--root` required, no bundle (`on_worker`).
- Consumes: `store::{Records, lock, write_atomic, ensure_dir}`, `dat_relay::room_of_secret`, `endpoint::{check_relay_url, valid_room}`.

- [ ] **Step 1: Write the failing tests.**
  - `paircode.rs` tests:

    ```rust
    use base64::{engine::general_purpose::STANDARD as B64, Engine};

    fn code(secret: bool) -> WorkerCode {
        WorkerCode {
            worker_pubkey: B64.encode([1u8; 32]), secret: secret.then(|| B64.encode([2u8; 32])), exp: secret.then_some(1_000),
            relay: Some("wss://relay.example".into()), room: Some("AAAAAAAAAAAAAAAAAAAAAA".into()), direct: Some("192.168.1.20:7790".into()),
            name: "desk-pc".into(),
        }
    }

    #[test]
    fn worker_codes_round_trip_with_their_own_prefix() {
        let c = code(true);
        let text = c.encode();
        assert!(text.starts_with("dat-worker-pair:v1:"));
        assert_eq!(WorkerCode::decode(&format!("  {text}\n")).unwrap(), c);
        assert!(c.is_pairing() && !code(false).is_pairing());
        assert_eq!(WorkerCode::decode(&code(false).encode()).unwrap().secret, None, "an endpoints code carries no secret");
        assert!(!format!("{c:?}").contains(&B64.encode([2u8; 32])), "Debug hides the secret");
    }

    #[test]
    fn bad_worker_codes_are_refused() {
        let phone = dat_remote::pair::PairCode { addr: "h:1".into(), host_pubkey: B64.encode([1u8; 32]), secret: B64.encode([2u8; 32]), exp: 1, relay: None, room: None };
        assert!(WorkerCode::decode(&phone.encode()).is_err(), "a phone's code is not a worker's");
        let bad = |f: &dyn Fn(&mut WorkerCode)| { let mut c = code(true); f(&mut c); WorkerCode::decode(&c.encode()).is_err() };
        assert!(bad(&|c| c.worker_pubkey = B64.encode([1u8; 31])));
        assert!(bad(&|c| c.exp = None), "a secret needs an expiry");
        assert!(bad(&|c| c.secret = None), "an expiry needs a secret");
        assert!(bad(&|c| c.room = None), "a relay needs its room");
        assert!(bad(&|c| c.relay = Some("https://x".into())));
        assert!(bad(&|c| { c.relay = None; c.room = None; c.direct = None }), "no way to the worker");
        assert!(bad(&|c| c.name = "a b".into()));
        assert!(WorkerCode::decode("dat-worker-pair:v1:!!!").is_err());
    }
    ```

  - `connector/files.rs` tests:

    ```rust
    fn stamp_at(secs: u64, nanos: u32) -> Stamp {
        let mut s = [0u8; 12];
        s[..8].copy_from_slice(&secs.to_be_bytes());
        s[8..].copy_from_slice(&nanos.to_be_bytes());
        s
    }

    #[test]
    fn the_replay_window_refuses_repeats_and_skew_but_not_order() {
        let now = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let mut r = Replay::new();
        let k = [1u8; 32];
        assert_eq!(r.check(&k, &stamp_at(1_000_000, 5), now), Ok(()));
        assert_eq!(r.check(&k, &stamp_at(1_000_000, 5), now), Err("replayed handshake"));
        assert_eq!(r.check(&k, &stamp_at(999_999, 1), now), Ok(()), "parallel connections arrive out of order");
        assert_eq!(r.check(&[2u8; 32], &stamp_at(1_000_000, 5), now), Ok(()), "the same stamp from another key");
        assert_eq!(r.check(&k, &stamp_at(1_000_000 - 11 * 60, 0), now), Err("clock skew"), "11 minutes behind");
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 11 * 60, 0), now), Err("clock skew"), "11 minutes ahead");
        // A laptop whose clock was once ahead is not locked out once it is corrected.
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 5 * 60, 0), now), Ok(()));
        assert_eq!(r.check(&k, &stamp_at(1_000_001, 0), now), Ok(()));
        // Seen stamps are forgotten after 20 minutes.
        let later = now + std::time::Duration::from_secs(21 * 60);
        assert_eq!(r.check(&k, &stamp_at(1_000_000 + 21 * 60, 0), later), Ok(()));
        assert_eq!(r.seen_len(), 1, "older entries were purged");
    }

    #[test]
    fn pending_and_used_pairings_expire() {
        let d = tempfile::tempdir().unwrap();
        write_pending(d.path(), &Pending { secret: "s".into(), exp: 100, replace: false }).unwrap();
        assert!(pending(d.path(), 99).is_some());
        assert!(pending(d.path(), 100).is_none());
        let _l = dat_remote::server::store::lock(&dir(d.path())).unwrap();
        record_used_locked(d.path(), Used { secret_sha256: "a".into(), key: "k".into(), exp: 50, reply: serde_json::json!({}) }, 10).unwrap();
        record_used_locked(d.path(), Used { secret_sha256: "b".into(), key: "k".into(), exp: 200, reply: serde_json::json!({}) }, 60).unwrap();
        assert_eq!(used(d.path(), 60).iter().map(|u| u.secret_sha256.as_str()).collect::<Vec<_>>(), ["b"], "the expired one was dropped");
        use std::os::unix::fs::PermissionsExt;
        for f in ["pairing.json", "pairing-used.json"] {
            assert_eq!(std::fs::metadata(dir(d.path()).join(f)).unwrap().permissions().mode() & 0o777, 0o600, "{f}");
        }
    }

    #[test]
    fn listen_comes_from_the_worker_profile() {
        let d = tempfile::tempdir().unwrap();
        assert!(listen(d.path()).unwrap().is_empty());
        let p = d.path().join("config/local/worker/profile.yaml");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "boxes: {}\nconnector:\n  listen: [\"192.168.1.20:7790\"]\n").unwrap();
        assert_eq!(listen(d.path()).unwrap(), ["192.168.1.20:7790"]);
        std::fs::write(&p, "connector:\n  listen: [\"not an address\"]\n").unwrap();
        assert!(listen(d.path()).is_err());
    }
    ```

  - `connector/cli.rs` tests:

    ```rust
    #[test]
    fn relay_init_makes_a_room_and_show_never_prints_the_secret() {
        let d = tempfile::tempdir().unwrap();
        let out = relay_init(d.path(), "wss://relay.example/", false).unwrap();
        let cfg = super::files::relay(d.path()).unwrap().unwrap();
        assert_eq!(cfg.url, "wss://relay.example");
        let room = cfg.room().unwrap();
        assert!(out.contains(&format!("--allow-room {room}")), "{out}");
        assert!(relay_init(d.path(), "wss://relay.example", false).unwrap_err().to_string().contains("--force"));
        let shown = relay_show(d.path()).unwrap();
        assert!(shown.contains(&room) && !shown.contains(&cfg.secret), "{shown}");
        let again = relay_init(d.path(), "wss://relay.example", true).unwrap();
        assert!(!again.contains(&room), "--force makes a new room");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.path().join("data/worker/relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
    }
    ```

  - In `main.rs` tests:

    ```rust
    #[test]
    fn connector_commands_run_on_the_worker() {
        use clap::Parser;
        for argv in [&["dat", "--root", "/w", "worker", "connector", "relay", "init", "wss://r"][..], &["dat", "--root", "/w", "worker", "connector", "relay", "show"]] {
            let cli = Cli::try_parse_from(argv).unwrap();
            let Cmd::Worker { action } = &cli.cmd else { panic!() };
            assert!(action.on_worker(), "{argv:?}");
        }
    }
    ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::paircode`
Expected: compile errors (the modules don't exist).

- [ ] **Step 3: Implement.**
  - **`paircode.rs`** follows `dat_remote::pair::PairCode` (`crates/remote/src/pair.rs:6-90`): base64 (standard) of the JSON after the prefix. `decode` checks, in order: prefix; base64 and JSON ("not a dat worker code" / "bad worker code"); a 32-byte key; `secret` and `exp` both or neither, a 32-byte secret; `relay` and `room` both or neither, `check_relay_url` and `valid_room`; at least `direct` or the relay; `direct` without whitespace or control characters; `name` passes `ops::valid_id`. `endpoints()` is `Endpoints::new(direct or "", relay, room)`.
  - **`files.rs`.**
    - `dir(root)` is `root.join("data/worker")`; every writer calls `store::ensure_dir(&dir)` (0700) first.
    - `relay(root)` reads `relay.json`; a missing file is `Ok(None)`. `RelayCfg::room()` is `dat_relay::room_of_secret(&self.secret)` with "relay.json's secret is malformed: run `dat worker connector relay init <url> --force`".
    - `write_pending` takes `store::lock(&dir)` and `store::write_atomic`; `remove_pending` too, ignoring NotFound. `pending(root, now)` returns `None` when missing, unreadable or `now >= exp`.
    - `used`/`record_used_locked`: a JSON list; `record_used_locked` keeps only unexpired entries plus the new one. Callers hold `store::lock(&dir)`.
    - `listen(root)`: parse `config/local/worker/profile.yaml` as `worker_boxes` does (`daemon.rs:401-413`), read `connector.listen` as `Vec<String>`, and check each entry parses as `std::net::SocketAddr` ("connector.listen: {a:?} is not ip:port"). `0.0.0.0:<port>` is allowed when written out (spec §10.2).
    - `Replay`: `seen: HashMap<(Vec<u8>, Stamp), SystemTime>`. `check`: decode the stamp's seconds (big-endian, first 8 bytes); `|stamp − now| > 600 s` → `Err("clock skew")`; then drop entries older than 20 min; a seen `(key, stamp)` → `Err("replayed handshake")`; else insert and `Ok(())`. Add `#[cfg(test)] fn seen_len(&self) -> usize`.
  - **`cli.rs`.**
    - `relay_init(root, url, force)`: `check_relay_url(url)`; trim the trailing `/`; refuse when `relay.json` exists and `!force` ("a relay is set already (room R); --force makes a new room, and every laptop then needs `dat worker add <name> --update-endpoints <code>` from `dat worker pair --endpoints`"). The secret is `URL_SAFE_NO_PAD` of `noise::random32()`, as `remote_cli::relay_init` does (`remote_cli.rs:21-55`). Keep an existing `token` across `--force`. Write under the lock. Return `relay <url>\nroom <room>\non the relay: --allow-room <room>\nrestart the connector (\`systemctl --user restart dat-worker-connector\`)`. Task 6 makes the restart automatic.
    - `relay_show(root)`: `url`, `room`, the `--allow-room` line, and `last relay event: <event> at <time>` from `connector-state.json` when present (Task 4 writes it). Never the secret or token.
  - **`main.rs`.**

    ```rust
    /// The worker's connector: relay room, direct listeners, pairing (on the worker).
    Connector {
        /// Install and start dat-worker-connector.service (and dat-worker.service if missing).
        #[arg(long)]
        systemd: bool,
        #[command(subcommand)]
        action: Option<ConnectorCmd>,
    },
    ```

    with `enum ConnectorCmd { Serve, Relay { #[command(subcommand)] action: ConnectorRelayCmd }, Rekey { … } }` and `enum ConnectorRelayCmd { Init { url: String, #[arg(long)] force: bool }, Show }`. Only `Relay` is wired in this task; `Serve` (Task 4), `Rekey` (Task 6) and `--systemd` (Task 7) answer `bail!("not yet")` until then. `on_worker` matches `WorkerCmd::Connector { .. }`; dispatch it in the on-worker block (:474-503).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`, then `cargo test -p dat --bin dat tests::connector_commands_run_on_the_worker`.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): connector files, worker pairing codes and the replay window`.

---

### Task 3: the connector layer: messages, hello and both pumps (spec §4.2 steps 4-6, §6.1, §6.2)

**Files:**
- Create: `crates/dat/src/worker/link.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod link;`)

**Interfaces:**
- Produces, `worker::link`:

  ```rust
  /// The connector layer's JSON messages beside the RPC bytes (spec §6.1). One object per message.
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  #[serde(rename_all = "snake_case")]
  pub enum Ctl {
      Hello(Hello), Welcome(Welcome), Refuse(Refuse),
      Ping(u64), Pong(u64), Eof(bool),
      Pair { controller: String }, Paired(Value), Refused { why: String },
      Unpair {}, Unpaired(bool),
  }
  #[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
  pub struct Hello { pub proto: u32, #[serde(default)] pub release: Option<String>, #[serde(default)] pub images: BTreeMap<String, String> }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Welcome { pub worker: String, #[serde(default)] pub release: Option<String>, pub proto: u32 }
  /// A refusal kind of spec §8 and its fields; `extra` keeps the kind's own (`to`, `waiting_for`, …).
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Refuse { pub kind: String, #[serde(default)] pub detail: String, #[serde(flatten)] pub extra: serde_json::Map<String, Value> }
  /// The worker refused the hello: R1c turns it into `WorkerUpdating` or `WorkerRefused`.
  #[derive(Debug)]
  pub struct Refusal(pub Refuse);
  pub const JSON_CAP: usize = 64 << 10;
  pub const PING_EVERY: Duration;     // 30 s (200 ms in tests)
  pub const QUEUE_MAX: usize = 8 << 20;
  pub const DUPLEX: usize = 1 << 20;
  pub const HELLO_LIMIT: Duration;    // 10 s
  /// This dat's release tag (`DAT_RELEASE` at build time), none for a dev build.
  pub fn release() -> Option<String>;
  pub async fn send_ctl<L: Link>(s: &mut Secure<L>, m: &Ctl) -> Result<()>;
  /// The next connector-layer message; stream bytes or a terminal frame here are an error.
  pub async fn recv_ctl<L: Link>(s: &mut Secure<L>) -> Result<Option<Ctl>>;
  /// Laptop: send `hello`, wait for `welcome` (or `Refusal`) within `HELLO_LIMIT`.
  pub async fn client_hello<L: Link>(s: &mut Secure<L>, hello: &Hello) -> Result<Welcome>;
  /// Why a worker pump ended.
  pub enum Ended<S> { Closed, Revoked, Unpair(SecureTx<S>) }
  /// Worker: Noise ⇄ connector.sock until either side ends, `revoked` fires, or the laptop sends `unpair`.
  /// Two independent directions (round-2 N3): neither a full queue toward the daemon nor a
  /// blocked send toward the laptop ever stops the other direction.
  pub async fn worker_pump<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(s: Secure<WsLink<S>>, sock: tokio::net::UnixStream, revoked: impl Future<Output = ()> + Send) -> Ended<S>;
  /// Laptop: Noise ⇄ the far half of a duplex; `heard` holds the ms (unix) of the last decrypted message.
  pub async fn client_pump<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(s: Secure<WsLink<S>>, near: tokio::io::DuplexStream, heard: Arc<AtomicU64>);
  ```

- Consumes: `noise::{Secure, Link}`, `wire::Frame`, `Secure::cap_json` (Task 1).

- [ ] **Step 1: Write the failing tests** in `link.rs`. A helper gives two connected `Secure`s over real loopback WebSockets:

  ```rust
  /// (laptop end, worker end) of one worker-purpose IK channel over a loopback WebSocket. The
  /// pumps take `Secure<WsLink<S>>`; `dat` doesn't depend on tokio-tungstenite, so the
  /// stream types stay `impl`.
  async fn secure_pair() -> (Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>,
                             Secure<WsLink<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>>) {
      let (worker, laptop) = (Keypair::generate(), Keypair::generate());
      let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
      let addr = l.local_addr().unwrap().to_string();
      let wk = worker.clone();
      let srv = tokio::spawn(async move {
          let (s, _) = l.accept().await.unwrap();
          let link = dat_remote::ws::accept_path(s, "/v1/worker").await.unwrap();
          match dat_remote::noise::accept(link, &wk, Purpose::Worker, |_, _| Ok(()), || None).await.unwrap() {
              dat_remote::noise::Accepted::Device(s, _) => s,
              _ => panic!("a device handshake"),
          }
      });
      let link = dat_remote::ws::dial_path(&addr, "/v1/worker").await.unwrap();
      let cl = dat_remote::noise::connect_ik(link, &laptop, &worker.public, Purpose::Worker).await.unwrap();
      (cl, srv.await.unwrap())
  }

  const T: Duration = Duration::from_secs(5);
  ```

  ```rust
  #[test]
  fn connector_messages_have_fixed_spellings() {
      let j = |m: &Ctl| serde_json::to_value(m).unwrap();
      assert_eq!(j(&Ctl::Hello(Hello { proto: 3, release: Some("0.1.0-alpha.6".into()), images: [("dat/agent-base".into(), "sha".into())].into() })),
          json!({"hello": {"proto": 3, "release": "0.1.0-alpha.6", "images": {"dat/agent-base": "sha"}}}));
      assert_eq!(j(&Ctl::Welcome(Welcome { worker: "desk-pc".into(), release: None, proto: 3 })), json!({"welcome": {"worker": "desk-pc", "release": null, "proto": 3}}));
      let r: Ctl = serde_json::from_value(json!({"refuse": {"kind": "updating", "detail": "", "to": "0.1.0-alpha.7", "waiting_for": 2}})).unwrap();
      let Ctl::Refuse(r) = r else { panic!() };
      assert_eq!((r.kind.as_str(), r.extra["waiting_for"].as_u64()), ("updating", Some(2)));
      assert_eq!(j(&Ctl::Eof(true)), json!({"eof": true}));
      assert_eq!(j(&Ctl::Pair { controller: "laptop".into() }), json!({"pair": {"controller": "laptop"}}));
      assert_eq!(j(&Ctl::Unpair {}), json!({"unpair": {}}));
      assert_eq!(j(&Ctl::Ping(4)), json!({"ping": 4}));
  }

  #[tokio::test]
  async fn bytes_cross_both_pumps_in_order_with_eof_both_ways() {
      let (laptop, worker) = secure_pair().await;
      let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
      let (near, far) = tokio::io::duplex(DUPLEX);
      let heard = Arc::new(AtomicU64::new(0));
      let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock_conn, std::future::pending()).await, Ended::Closed) });
      let cp = tokio::spawn(client_pump(laptop, far, heard.clone()));
      let (mut nr, mut nw) = tokio::io::split(near);
      let (mut dr, mut dw) = sock_daemon.into_split();
      let up: Vec<u8> = (0..(4u32 << 20) + 17).map(|i| (i % 251) as u8).collect(); // a 4 MiB RPC line spans ~64 parts
      let up2 = up.clone();
      let writer = tokio::spawn(async move { nw.write_all(&up2).await.unwrap(); nw.shutdown().await.unwrap(); });
      let mut got = vec![];
      tokio::time::timeout(T, dr.read_to_end(&mut got)).await.unwrap().unwrap();
      assert_eq!(got, up, "laptop → daemon, then the laptop's EOF as the socket's");
      dw.write_all(b"pong\n").await.unwrap();
      dw.shutdown().await.unwrap();
      let mut back = vec![];
      tokio::time::timeout(T, nr.read_to_end(&mut back)).await.unwrap().unwrap();
      assert_eq!(back, b"pong\n");
      writer.await.unwrap();
      assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
      tokio::time::timeout(T, cp).await.unwrap().unwrap();
      assert!(heard.load(Ordering::SeqCst) > 0, "decrypted messages were noted");
  }

  #[tokio::test]
  async fn the_worker_layer_refuses_terminal_frames_and_big_json() {
      for bad in [Frame::Term { session: 1, data: vec![1] }, Frame::Json(json!({"ping": "x".repeat(70_000)}))] {
          let (mut laptop, worker) = secure_pair().await;
          let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
          let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, std::future::pending()).await, Ended::Closed) });
          laptop.send(&bad).await.unwrap();
          assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap(), "{bad:?} ends the connection");
      }
  }

  #[tokio::test]
  async fn a_revoked_connection_is_closed_with_4401() {
      let (mut laptop, worker) = secure_pair().await;
      let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
      let (tx, rx) = tokio::sync::oneshot::channel::<()>();
      let wp = tokio::spawn(async move { matches!(worker_pump(worker, sock, async { let _ = rx.await; }).await, Ended::Revoked) });
      tx.send(()).unwrap();
      assert!(tokio::time::timeout(T, wp).await.unwrap().unwrap());
      let e = tokio::time::timeout(T, laptop.recv()).await.unwrap().unwrap_err();
      assert!(e.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller"), "{e:#}");
  }

  #[tokio::test]
  async fn pings_are_answered_beside_the_stream() {
      let (mut laptop, worker) = secure_pair().await;
      let (_d, sock) = tokio::net::UnixStream::pair().unwrap();
      let wp = tokio::spawn(worker_pump(worker, sock, std::future::pending()));
      send_ctl(&mut laptop, &Ctl::Ping(7)).await.unwrap();
      assert_eq!(tokio::time::timeout(T, recv_ctl(&mut laptop)).await.unwrap().unwrap(), Some(Ctl::Pong(7)));
      wp.abort();
      let _ = wp.await;
  }

  #[tokio::test]
  async fn the_queue_toward_the_daemon_is_bounded() {
      let q = ByteQueue::new(QUEUE_MAX);
      q.push(vec![0; QUEUE_MAX - 10]).await;
      let full = tokio::time::timeout(Duration::from_millis(200), q.push(vec![0; 11])).await;
      assert!(full.is_err(), "the pump stops reading the relay leg once 8 MiB wait");
      assert_eq!(q.pop().await.map(|b| b.len()), Some(QUEUE_MAX - 10));
      tokio::time::timeout(T, q.push(vec![0; 11])).await.unwrap();
  }

  /// A full queue toward a daemon that doesn't read must not stop the daemon → laptop direction.
  #[tokio::test]
  async fn a_full_up_queue_still_carries_bytes_down() {
      let (laptop, worker) = secure_pair().await;
      let (sock_daemon, sock_conn) = tokio::net::UnixStream::pair().unwrap();
      let (near, far) = tokio::io::duplex(DUPLEX);
      let wp = tokio::spawn(worker_pump(worker, sock_conn, std::future::pending()));
      let cp = tokio::spawn(client_pump(laptop, far, Arc::new(AtomicU64::new(0))));
      let (mut nr, mut nw) = tokio::io::split(near);
      let (_dr, mut dw) = sock_daemon.into_split(); // the "daemon" never reads up
      // Far more than the queue plus every socket and duplex buffer on the way can hold.
      let up = tokio::spawn(async move { let _ = nw.write_all(&vec![1u8; QUEUE_MAX + (64 << 20)]).await; nw });
      let down: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect();
      let d2 = down.clone();
      let writer = tokio::spawn(async move { dw.write_all(&d2).await.unwrap(); dw });
      let mut got = vec![0u8; down.len()];
      tokio::time::timeout(Duration::from_secs(10), nr.read_exact(&mut got)).await.expect("down bytes arrive while the up queue is full").unwrap();
      assert_eq!(got, down);
      for h in [wp.abort_handle(), cp.abort_handle(), up.abort_handle(), writer.abort_handle()] { h.abort() }
  }
  ```

  `ByteQueue` is the pump's internal queue toward the socket: `new(max)`, `push(bytes)` waits for room, `pop()` returns the next chunk or `None` once closed.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::link`
Expected: compile errors (the module is empty).

- [ ] **Step 3: Implement.**
  - **`send_ctl`/`recv_ctl`.** `send_ctl` sends `Frame::Json(serde_json::to_value(m))`. `recv_ctl` loops on `s.recv()`: `Json(v)` → `serde_json::from_value::<Ctl>(v)` (an unknown message is an error: "worker link: unexpected message"); `Stream`/`Term` → error; `None` → `Ok(None)`.
  - **`client_hello`.** `send_ctl(Hello)`, then `timeout(HELLO_LIMIT, recv_ctl)`: `Welcome(w)` → `Ok(w)`; `Refuse(r)` → `Err(Refusal(r).into())`; anything else or EOF → "the worker closed the connection during the connector hello". `Refusal` implements `Display` (`worker refused: <kind>: <detail>`) and `Error`.
  - **`ByteQueue`.** A `tokio::sync::Semaphore` with `max` permits counting bytes, plus an `mpsc::UnboundedSender<(Vec<u8>, OwnedSemaphorePermit)>`. `reserve(len)` acquires `len` permits (`acquire_many_owned(len as u32)`; cancel-safe, so it can be a `select!` arm), `send_reserved(bytes, permit)` queues them, and `push(bytes)` is the two in a row. `pop` returns the bytes and drops the permit. A chunk larger than `max` is a bug: parts are at most `MAX_STREAM`.
  - **`worker_pump(s, sock, revoked)`.** `s.cap_json(JSON_CAP)`, then `let (mut tx, mut rx) = s.split();` and split `sock`. Three tasks in a `JoinSet`, plus a small `mpsc` of control replies (`Pong(n)`, `Eof`) from the up task to the down task:
    - **up** (laptop → daemon): `rx.recv()` in a loop. `Stream(b)` → `queue.push(b).await` (waiting here stops reading the relay leg only: spec §6.2's backpressure). `Ping(n)` → `try_send(Pong(n))` to the down task's channel (bounded, 8), dropping the pong when it is full: the up task never waits on the down direction (the laptop's next ping is answered instead). `Eof(true)` → `queue.close()`. `Unpair {}` → end with `Unpair`. Anything else, or an error or EOF → end with `Closed`. It also updates a shared `AtomicU64` with `rx.last_decrypted()` after each message.
    - **writer**: pops the `ByteQueue` into the socket's write half; `shutdown()` when the queue is closed and empty.
    - **down** (daemon → laptop): `select!` over the socket read (cancel-safe) and the reply channel; each result is sent with `tx.send(...)` in the arm's body. Socket EOF → `Eof(true)`. This task is the only one that awaits `tx.send`, so a blocked send stops only the down direction, and the up task keeps reading the link (round-2 N3).
    - **The pump itself** `select!`s over `revoked` (→ `tx`'s owner sends `refuse("unknown controller")`; return `Revoked`), a silence check every `PING_EVERY` (close when nothing was decrypted for `WORKER_SILENCE`, but **not** while the up task waits in `queue.push`: that is our own backpressure, not the laptop's silence; round-2 N7), and the tasks' ends. `WORKER_SILENCE` is 90 s, 2 s under `cfg(test)`. The down task owns `tx` and ends only on its own EOF/error or on a control message: `Revoke` makes it call `tx.refuse("unknown controller")` and return, and `Stop` makes it return `tx`. On `revoked` the pump sends `Revoke` and awaits the down task (so a revoked laptop always gets the 4401 that R1c reads as `Unpaired`); on `Unpair` from the up task it sends `Stop` and returns `Ended::Unpair(tx)`. Control messages go on the same channel as pongs but with `send().await` (they are rare, and the pump itself, not the up task, sends them). Abort the other tasks when one ends with `Closed`.
  - **`client_pump(s, near, heard)`.** The mirror image over a `DuplexStream` (`tokio::io::split`): an up task (duplex read → `tx.send(Stream)`, plus `Ping(n)` every `PING_EVERY` from a `select!` arm) and a down task (`rx.recv()` → `write_all` into the duplex; `Eof(true)` → shut its write half; `Pong` ignored). The down task stores `rx.last_decrypted()` as unix ms in `heard` (`now_ms − last_decrypted.elapsed()`) after each message. A blocked duplex write stops reading the link, never the up direction.
  - **`release()`:** `option_env!("DAT_RELEASE").map(String::from)`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::link`
Expected: PASS. Loop it 10 times: `for i in $(seq 10); do cargo test -p dat --bin dat worker::link -q || break; done`.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): the connector layer: hello, control messages and byte pumps`.

---

### Task 4: `dat worker connector serve`: admission, relay room, direct listeners, splice (spec §4.1, §4.2, §6.3)

**Files:**
- Modify: `crates/dat/src/worker/connector/mod.rs` (the serve loop)
- Modify: `crates/dat/src/worker/link.rs` (add `open_client`, the laptop's dial)
- Modify: `crates/dat/src/worker/daemon.rs` (a counter of paired sessions, bumped in the `Door::Connector, Msg::Via` arm once the second line is a `hello`, and `#[cfg(test)] pub(crate) fn sessions_opened(&self) -> u64` reading it: the connector's own probe of `connector.sock` and its admin sessions never count)
- Modify: `crates/dat/src/worker/testing.rs` (the `PairedWorker` fixture)
- Modify: `crates/dat/src/main.rs` (`ConnectorCmd::Serve`)

**Interfaces:**
- Produces:

  ```rust
  // worker::connector
  #[derive(Clone, Copy, Debug)]
  pub struct Tuning { pub handshake: Duration, pub daemon_poll: Duration, pub relay_ping: Duration, pub relay_idle: Duration,
                      pub backoff_first: Duration, pub backoff_max: Duration }
  impl Default for Tuning;      // 10 s, 1 s, 30 s, 90 s, 1 s, 30 s
  /// Where the direct listeners come from: `connector.listen`, or listeners bound already
  /// (tests: no free-port race, review M8).
  pub enum Listen { FromProfile, Bound(Vec<tokio::net::TcpListener>) }
  /// The connector of `root` until it fails or is dropped. Every task it starts (accept loops,
  /// pumps, the room owner, the ctl socket) lives in a `JoinSet` it owns, so dropping the
  /// future stops them all and frees the ports and sockets (review M1).
  pub async fn serve(root: &Path, listen: Listen, tuning: Tuning) -> Result<()>;
  /// `dat worker connector serve`.
  pub async fn run(root: &Path) -> Result<()>;
  // worker::link (laptop side)
  pub struct Opened { pub r: BoxRead, pub w: BoxWrite, pub via: Via, pub welcome: Welcome, pub heard: Arc<AtomicU64>, pub direct_failed: bool }
  /// Direct first (3 s with a relay to fall back on), then `/v1/dial/<room>`; IK under the
  /// pinned `key`; the connector hello; then `client_pump` on a 1 MiB duplex.
  pub async fn open_client(eps: &Endpoints, key: &[u8; 32], me: &Keypair, hello: &Hello) -> Result<Opened>;
  // worker::testing
  pub(crate) struct PairedWorker { pub root: tempfile::TempDir, pub daemon: daemon::Handle, pub key: Keypair /* the worker's */,
                                   pub direct: String, pub relay: Option<(String, String)> /* url, room */, … }
  impl PairedWorker {
      /// Daemon, relay (when `relay`), connector on 127.0.0.1:0.
      pub async fn start(relay: bool) -> PairedWorker;
      /// Admits `laptop` as a controller named `name` (writes controllers.json, as a commit would).
      pub fn admit(&self, laptop: &Keypair, name: &str);
      pub fn endpoints(&self, direct: bool, relay: bool) -> Endpoints;
      pub async fn open(&self, laptop: &Keypair, eps: &Endpoints) -> Result<link::Opened>;
      pub async fn stop_connector(&mut self);
      pub async fn start_connector(&mut self);
      /// Aborts the relay and runs a new one on the same address; returns once the room is registered again.
      pub async fn restart_relay(&mut self);
  }
  ```

- Consumes: Task 1 (`accept_path`, `connect_via`, `KeyMismatch`), Task 2 (files, `Replay`, `listen`), Task 3 (pumps, `Ctl`), Plan R1a (`connector_socket_path`, `Msg::Via`, `proto::key_principal`), `room::{Owner, ROOM_PATHS, Event}`.

- [ ] **Step 1: Write the failing tests** in `connector/mod.rs`. Each test builds a `PairedWorker`, a laptop `Keypair`, and speaks the RPC through `link::Opened` with a small line client: `proto::write_msg(&mut o.w, …)`, `proto::read_line_capped(&mut BufReader::new(o.r), LINE_MAX)`. Write a helper `async fn rpc(o: Opened, laptop: &str) -> (impl … reader, writer)` that sends `Msg::Hello { version: proto::VERSION, client: laptop.into() }` and asserts `Msg::Ok`.

  ```rust
  #[tokio::test]
  async fn a_paired_laptop_runs_an_op_through_the_relay_and_the_daemon_knows_its_key() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let o = w.open(&laptop, &w.endpoints(false, true)).await.unwrap();
      assert_eq!(o.via, Via::Relay);
      assert_eq!(o.welcome.proto, proto::VERSION);
      let mut c = LineClient::hello(o, "laptop-a:/a").await;
      let out = c.run("op1", "agent_job", serde_json::to_value(fake_job(&["l0", "l1"], 0)).unwrap()).await.unwrap();
      assert_eq!(out["output"], json!({"status": "done"}));
      assert_eq!(w.daemon.daemon.ops.meta("op1").unwrap().owner, Some(proto::key_principal(&laptop.public)));
      let c = Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap();
      assert!(c[0].last_seen.is_some(), "the connection was recorded");
  }

  #[tokio::test]
  async fn the_direct_listener_takes_the_same_handshake_and_only_its_path() {
      let w = PairedWorker::start(false).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let o = w.open(&laptop, &w.endpoints(true, false)).await.unwrap();
      assert_eq!(o.via, Via::Direct);
      LineClient::hello(o, "x").await;
      let e = dat_remote::ws::dial_path(&w.direct, "/v1").await.err().unwrap();
      assert!(dat_remote::endpoint::upgrade_required(&e));
  }

  #[tokio::test]
  async fn a_wrong_machine_at_the_direct_address_falls_back_to_the_relay() {
      let w = PairedWorker::start(true).await;
      let other = PairedWorker::start(false).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let eps = Endpoints { direct: Some(other.direct.clone()), ..w.endpoints(false, true) };
      let o = w.open(&laptop, &eps).await.unwrap();
      assert_eq!(o.via, Via::Relay);
      assert_eq!(other.daemon.daemon.sessions_opened(), 0, "the other worker's daemon saw nothing");
  }

  #[tokio::test]
  async fn an_unpaired_laptop_is_refused_before_any_byte_reaches_the_daemon() {
      let w = PairedWorker::start(true).await;
      let stranger = Keypair::generate();
      let e = w.open(&stranger, &w.endpoints(false, true)).await.err().unwrap();
      assert!(e.chain().any(|c| c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")), "{e:#}");
      assert_eq!(w.daemon.daemon.sessions_opened(), 0);
  }

  #[tokio::test]
  async fn a_relay_that_splices_to_another_connector_is_a_key_mismatch() {
      let (a, b) = (PairedWorker::start(true).await, PairedWorker::start(true).await);
      let laptop = Keypair::generate();
      a.admit(&laptop, "laptop");
      b.admit(&laptop, "laptop");
      // a's pin, b's room: what a relay that connects the laptop to another machine does.
      let key: [u8; 32] = a.key.public.clone().try_into().unwrap();
      let e = link::open_client(&b.endpoints(false, true), &key, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.err().unwrap();
      let mismatch = e.chain().any(|c| c.downcast_ref::<dat_remote::noise::KeyMismatch>().is_some()
          || c.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "key mismatch"));
      assert!(mismatch, "{e:#}");
      assert_eq!(b.daemon.daemon.sessions_opened(), 0, "no RPC byte was sent");
  }

  #[tokio::test]
  async fn another_protocol_is_refused_at_the_connector_hello() {
      let w = PairedWorker::start(false).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let key: [u8; 32] = w.key.public.clone().try_into().unwrap();
      let e = link::open_client(&w.endpoints(true, false), &key, &laptop, &Hello { proto: 2, ..Default::default() }).await.err().unwrap();
      let r = e.downcast_ref::<link::Refusal>().expect("a typed refusal");
      assert_eq!(r.0.kind, "no_updater");
      assert_eq!(w.daemon.daemon.sessions_opened(), 0);
  }

  #[tokio::test]
  async fn a_connector_restart_drops_connections_but_not_ops() {
      let mut w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "long".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 30], 100)).unwrap() }).await;
      c.recv().await;
      w.stop_connector().await;
      assert!(c.recv_eventually_none().await, "the laptop's connection ended");
      w.start_connector().await;
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Follow { id: "long".into(), from_seq: 0 }).await;
      assert!(c.follow_to_end("long").await.1.is_ok(), "the op ran on and is followed again");
  }

  #[tokio::test]
  async fn large_lines_pass_both_ways() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      let mut job = fake_job(&["x"], 0);
      job.input["pad"] = json!("p".repeat(3_500_000)); // one start line of about 3.5 MiB, under LINE_MAX
      let out = c.run("big", "agent_job", serde_json::to_value(job).unwrap()).await.unwrap();
      assert_eq!(out["output"]["pad_len"], json!(3_500_000));
  }

  /// Only admission is bounded by `tuning.handshake` (2 s in the fixture): a connection lives on.
  #[tokio::test]
  async fn a_connection_outlives_the_handshake_limit() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      tokio::time::sleep(Duration::from_secs(3)).await;
      c.send(&Msg::Ping(9)).await;
      assert_eq!(c.recv().await, Some(Msg::Pong(9)));
  }

  /// Another worker at the direct address and no owner on the room: the relay leg decides, and
  /// nothing in the error says "key mismatch" or 4401 (spec §8: direct wrong machine → none).
  #[tokio::test]
  async fn a_wrong_direct_machine_never_decides_the_outcome() {
      let (w, other) = (PairedWorker::start(true).await, PairedWorker::start(false).await);
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let eps = Endpoints { direct: Some(other.direct.clone()), relay: Some((w.relay.clone().unwrap().0, "AAAAAAAAAAAAAAAAAAAAAA".into())) };
      let key: [u8; 32] = w.key.public.clone().try_into().unwrap();
      let e = link::open_client(&eps, &key, &laptop, &Hello { proto: proto::VERSION, ..Default::default() }).await.err().unwrap();
      assert!(!e.chain().any(|c| c.is::<dat_remote::ws::Refused>() || c.is::<dat_remote::noise::KeyMismatch>()), "{e:#}");
      // A context layer is found by downcasting the error itself, not its `chain()` items.
      assert!(e.downcast_ref::<link::DirectFailed>().is_some_and(|d| d.0), "the direct failure is reported");
  }
  ```

  `LineClient` is a small test type in this module mirroring `testing::Client` (`hello`, `send`, `recv`, `run`, `follow_to_end`) over `Opened`'s halves, plus `recv_eventually_none` (reads until EOF within 5 s, ignoring messages). The "stalled daemon reader" row of §12 is covered by Task 3's `the_queue_toward_the_daemon_is_bounded` and by R1c's fault tests.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `PairedWorker`, `open_client`, `serve`.

- [ ] **Step 3: Implement.**
  - **`link::open_client(eps, key, me, hello)`:**

    ```rust
    // connect_legs: with a relay, a failure is the relay leg's; a wrong machine at the
    // direct address never decides the outcome (spec §8 "falls back, none"; review I5).
    let legs = dat_remote::endpoint::connect_legs(eps, "/v1/worker", "/v1/dial/", |l| async move {
        dat_remote::noise::connect_ik(l, me, key, Purpose::Worker).await
    }).await;
    let direct_failed = legs.direct_failed;
    let (mut s, via) = legs.result.map_err(|e| e.context(DirectFailed(direct_failed)))?;
    s.cap_json(JSON_CAP);
    let welcome = client_hello(&mut s, hello).await?;
    let (near, far) = tokio::io::duplex(DUPLEX);
    let heard = Arc::new(AtomicU64::new(now_ms()));
    tokio::spawn(client_pump(s, far, heard.clone()));
    let (r, w) = tokio::io::split(near);
    Ok(Opened { r: Box::new(r), w: Box::new(w), via, welcome, heard, direct_failed })
    ```

    `Opened` gains `pub direct_failed: bool`, and a failed open carries `link::DirectFailed(bool)` as a context layer (a small `Display` + `Error` type), so R1c can remember a dead direct path whether the open then succeeded or not (R1c review M5).

    Dropping both halves ends the pump (its duplex read sees EOF, its write fails), which drops the `Secure` and so the WS.
  - **`serve(root, listen, tuning)`.**
    1. `let dir = files::dir(root); store::ensure_dir(&dir)?;` load `Keypair::load_or_create(&files::key_path(root))`, `files::relay(root)?`, and the listeners (`Listen::Bound` as given, or bind each `files::listen(root)?` entry). Neither a relay nor a listen address → `bail!("nothing to serve: run \`dat worker connector relay init <url>\`, or set connector.listen in config/local/worker/profile.yaml")`.
    2. **Wait for the daemon** (spec §4.1): until `UnixStream::connect(connector_socket_path(root))` succeeds, sleep `tuning.daemon_poll`; log `waiting for the daemon (dat-worker.service)` once. Close that probe connection at once: the daemon drops a connection without a first line after `HELLO_TIMEOUT`, which costs nothing. Never start the daemon.
    3. Build `Ctx`: root, key, `allowed: watch` of the controllers' keys (`Records::list`, base64-decoded), `replay: Mutex<Replay>`, `gates` (below), the refusal rate limiter, `tuning`.
    4. Bind each listen address (`TcpListener::bind`) and spawn an accept loop: per connection, `gates.admit(Origin::Ip(peer.ip()))` (else drop it and log "refused <peer>: too many handshakes"), then `timeout(handshake, ws::accept_path(stream, "/v1/worker"))` and `admit_link`.
    5. With a relay, build `room::Owner { url, headers: [(RELAY_SECRET_HEADER, secret)] + [("Authorization", "Bearer <token>")] when set, paths: ROOM_PATHS, ping_every: tuning.relay_ping, idle_after: tuning.relay_idle, write_timeout: 10 s, backoff_first, backoff_max, slow_codes: vec![4400, 4403, 4409] }` and run it: `incoming(id)` takes `gates.admit(Origin::Room)` (else log and drop: the relay times the dialer out) and spawns `timeout(handshake, owner.dial_data(&id))` → `WsLink::new(ws)` → `admit_link`. `event(e)` logs the state change once (as `server::RelayState::on` does, `server/mod.rs:604-657`, with "connector" wording: 4409 → "another connector took this room over") and writes `connector-state.json` `{relay: {event, at}}`.
    6. Run until a task fails. Every task above, and every per-connection task, is spawned into one `JoinSet` held by `serve`.
  - **`Gates`.** Copy the phone server's pre-auth gate (`server/mod.rs:344-460`): a global `Semaphore` of 64, per-origin counts with cap 8 for `Origin::Ip(_)` and `Origin::Room`, a `Gate` that frees its slot on drop. It is held from the dial or accept until the handshake and the hello end.
  - **`admit_link(ctx, link, gate, label)`.** Only the admission is under `timeout(tuning.handshake, …)`: the Noise accept, the connector hello, the `connector.sock` connect and the preamble write. The pump that follows has **no** deadline, and a pairing (Task 5) has its own: 30 s for the `pair` message, then the code's expiry for the owner (review I3). Steps:
    - `noise::accept(link, &key, Purpose::Worker, |k, stamp| ctx.check(k, stamp), || ctx.psk())`. `check` (in this order): key not in `allowed` → `Err("unknown controller")`; then `replay.check(k, stamp, SystemTime::now())`. `psk` returns `None` in this task (Task 5 adds pairing).
    - `Accepted::Device(s, stamp)`: `cap_json(JSON_CAP)`; `recv_ctl` must give `Hello` → `judge(&hello)`:
      - `proto == proto::VERSION` → `Ok(Welcome { worker: hostname(), release: link::release(), proto })`;
      - else `Err(Refuse { kind: "no_updater", detail: format!("{} speaks worker protocol {}, this laptop {}; it runs dat without self-update, so its owner must update it there", hostname(), proto::VERSION, hello.proto), .. })`.
    - A refusal: `send_ctl(Refuse)` and close. Compatible: `UnixStream::connect(connector_socket_path)`; if that fails, close without a welcome (the laptop retries; its daemon is restarting). Write the preamble line `proto::encode(&Msg::Via { principal: proto::key_principal(&key), controller: <the controller's name> })` + `\n`, then `send_ctl(Welcome)`, drop the gate, and run `worker_pump(s, sock, ctx.revoked(key))`.
    - `ctx.revoked(key)` resolves once `allowed` no longer holds the key (a `watch::Receiver` loop, as `relay::State::disallowed` does).
    - Touch the controller (`Records::touch(key, now, stamp)`) in `spawn_blocking` after the welcome.
    - `Ended::Unpair(_)` in this task: close (Task 6 handles it).
  - **`run(root)`:** `serve(root, Listen::FromProfile, Tuning::default())`; log `dat worker connector: <worker> on <addrs>; relay room <room> on <url>` at start. Wire `ConnectorCmd::Serve` to it in `main.rs`.
  - **`testing::PairedWorker`.** `start(relay)`: a worker tempdir; `daemon::spawn(root, "w", Arc::new(FakeExecutor), "/nonexistent/dat".into())`; when `relay`, a `dat_relay::run(vec![listener], Limits::default())` on `127.0.0.1:0` and `connector::cli::relay_init(root, &format!("ws://{addr}"), false)`; a direct listener bound on `127.0.0.1:0` and kept (passed as `Listen::Bound`, no free-port race); writes `connector: {listen: ["<its address>"]}` into `config/local/worker/profile.yaml` (so `make_code` puts it in codes); then spawns `connector::serve(root, Listen::Bound(vec![listener]), fast)`, where `fast` has a 50 ms daemon poll, 50 ms → 200 ms backoff and a 2 s `handshake` (short enough to test, long enough for a loaded machine). `stop_connector`/`start_connector` keep the listener's address: `start_connector` rebinds it with `TcpListener::bind` (mio sets `SO_REUSEADDR`). `restart_relay` does the same for the relay's listener. `start` returns once the relay registered the room (poll `connector-state.json` for `connected`, 5 s) and the direct port answers. `admit` calls `Records::add` and then wakes the connector: in this task by restarting it; Task 6 replaces that with `controllers_changed`. `Drop` aborts the tasks.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::connector`, then loop 10 times.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): the connector: admission, relay room, direct listeners and the splice`.

---

### Task 5: pairing with the owner's confirmation (spec §5.2, §5.4, §4.3)

**Files:**
- Create: `crates/dat/src/worker/connector/ctl.rs`
- Modify: `crates/dat/src/worker/connector/mod.rs` (`psk`, `Accepted::Pairing`, the ctl listener)
- Modify: `crates/dat/src/worker/connector/cli.rs` (`pair`)
- Modify: `crates/dat/src/worker/link.rs` (`pair_client`)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd::Pair`, `on_worker`)

**Interfaces:**
- Produces:

  ```rust
  // worker::connector::ctl — JSON lines on connector-ctl.sock, one request per session
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  #[serde(rename_all = "snake_case")]
  pub enum CtlMsg {
      PairWait { replace: bool },                            // CLI → connector
      Waiting(bool),                                         // connector → CLI
      PairPending { controller: String, fingerprint: String },
      PairConfirm { yes: bool },                             // CLI → connector
      Paired { controller: String },                         // connector → CLI: committed
      ControllersChanged {},                                 // CLI → connector (Task 6)
      Done(bool), Error(String),
  }
  /// The CLI's end of a `pair_wait` session.
  pub struct PairSession { /* … */ }
  impl PairSession {
      /// "the connector isn't running; `systemctl --user start dat-worker-connector`" when nobody answers.
      pub async fn open(root: &Path, replace: bool) -> Result<PairSession>;
      pub async fn next(&mut self) -> Result<Option<CtlMsg>>; // PairPending, Paired, or None when closed
      pub async fn confirm(&mut self, yes: bool) -> Result<()>;
  }
  // worker::connector::cli
  pub struct PairOpts { pub replace: bool, pub endpoints_only: bool, pub direct: Option<String>, pub json: bool }
  /// The code `dat worker pair` prints, its pending pairing written when it's a pairing code.
  pub fn make_code(root: &Path, o: &PairOpts, now: i64) -> Result<WorkerCode>;
  /// `dat worker pair`: the code, then the owner's y/N for each attempt; deletes pairing.json on every exit.
  pub async fn pair(root: &Path, o: PairOpts) -> Result<()>;
  // worker::link (laptop side)
  /// XXpsk3 under the code's key and secret, then `pair`; the worker's `paired` reply.
  pub async fn pair_client(code: &WorkerCode, me: &Keypair, controller: &str) -> Result<Value>;
  // worker::connector::cli (moved here from Task 6: the commit needs it)
  /// `admin cancel_principal` on a fresh connector.sock session: how many ops, or None when no daemon runs.
  pub async fn cancel_principal(root: &Path, principal: &str) -> Result<Option<u64>>;
  /// The worker refused this pairing attempt: why.
  #[derive(Debug)] pub struct PairRefused(pub String);
  ```

- The `paired` reply: `{"worker": <hostname>, "root": <worker root>, "release": <link::release()>, "proto": 3}` (spec §5.2 step 5). `root` is `std::fs::canonicalize(root)`, absolute; a root that can't be canonicalized refuses the commit (`Refused { why: "the worker's root can't be resolved" }`), so a laptop never saves a reply its own check refuses, and a lost-reply retry replays a good one (round-2 cd N4).
- Consumes: Tasks 1-4, `remote_cli::{qr_text, pair_json}` for printing (they are `pub` in `crates/dat/src/remote_cli.rs:230-293`).

- [ ] **Step 1: Write the failing tests** in `connector/mod.rs` tests. A helper drives the owner's side:

  ```rust
  /// The owner's `dat worker pair` without a terminal: answers each attempt with the next of `answers`.
  async fn owner(root: &Path, replace: bool, answers: Vec<bool>) -> (WorkerCode, tokio::task::JoinHandle<Vec<CtlMsg>>) {
      let mut s = ctl::PairSession::open(root, replace).await.unwrap();
      let code = cli::make_code(root, &cli::PairOpts { replace, endpoints_only: false, direct: None, json: true }, crate::db::now()).unwrap();
      let h = tokio::spawn(async move {
          let (mut seen, mut answers) = (vec![], answers.into_iter());
          while let Ok(Some(m)) = s.next().await {
              seen.push(m.clone());
              match m {
                  CtlMsg::PairPending { .. } => s.confirm(answers.next().unwrap_or(false)).await.unwrap(),
                  CtlMsg::Paired { .. } => break,
                  _ => {}
              }
          }
          seen
      });
      (code, h)
  }

  #[tokio::test]
  async fn pairing_needs_the_owners_yes_and_then_ik_works() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      let (code, owner) = owner(w.root.path(), false, vec![true]).await;
      let reply = link::pair_client(&code, &laptop, "my-laptop").await.unwrap();
      assert_eq!(reply["proto"], json!(proto::VERSION));
      assert_eq!(reply["root"], json!(w.root.path().display().to_string()));
      let seen = owner.await.unwrap();
      assert_eq!(seen[0], CtlMsg::PairPending { controller: "my-laptop".into(), fingerprint: dat_remote::noise::fingerprint(&laptop.public) });
      assert!(!files::dir(w.root.path()).join("pairing.json").exists(), "the code is consumed at the commit");
      w.open(&laptop, &w.endpoints(false, true)).await.expect("the laptop is a controller now");
  }

  #[tokio::test]
  async fn a_declined_attempt_leaves_the_code_for_the_right_laptop() {
      let w = PairedWorker::start(true).await;
      let (thief, laptop) = (Keypair::generate(), Keypair::generate());
      let (code, owner) = owner(w.root.path(), false, vec![false, true]).await;
      let e = link::pair_client(&code, &thief, "thief").await.unwrap_err();
      assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("declined")), "{e:#}");
      link::pair_client(&code, &laptop, "laptop").await.unwrap();
      assert_eq!(owner.await.unwrap().iter().filter(|m| matches!(m, CtlMsg::PairPending { .. })).count(), 2);
      assert!(w.open(&thief, &w.endpoints(false, true)).await.is_err());
  }

  #[tokio::test]
  async fn a_lost_reply_is_answered_again_for_the_same_key_only() {
      let w = PairedWorker::start(true).await;
      let (laptop, other) = (Keypair::generate(), Keypair::generate());
      let (code, owner) = owner(w.root.path(), false, vec![true]).await;
      let first = link::pair_client(&code, &laptop, "laptop").await.unwrap();
      owner.await.unwrap();
      // The reply was lost (or the laptop crashed before saving): the same code again, no prompt.
      assert_eq!(link::pair_client(&code, &laptop, "laptop").await.unwrap(), first);
      let e = link::pair_client(&code, &other, "other").await.unwrap_err();
      assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("code used")), "{e:#}");
  }

  #[tokio::test]
  async fn nobody_confirming_refuses_and_pair_deletes_its_file() {
      let w = PairedWorker::start(true).await;
      let code = cli::make_code(w.root.path(), &cli::PairOpts { replace: false, endpoints_only: false, direct: None, json: true }, crate::db::now()).unwrap();
      let e = link::pair_client(&code, &Keypair::generate(), "laptop").await.unwrap_err();
      assert!(e.downcast_ref::<link::PairRefused>().is_some_and(|r| r.0.contains("nobody is confirming")), "{e:#}");
      // `dat worker pair` ends (here: its code expires at once) and removes pairing.json.
      cli::pair_until(w.root.path(), cli::PairOpts { replace: false, endpoints_only: false, direct: None, json: true }, crate::db::now()).await.unwrap_err();
      assert!(!files::dir(w.root.path()).join("pairing.json").exists());
  }

  #[tokio::test]
  async fn a_second_controller_needs_replace_and_replace_revokes_the_old_one() {
      let w = PairedWorker::start(true).await;
      let (old, new) = (Keypair::generate(), Keypair::generate());
      w.admit(&old, "old");
      assert!(cli::make_code(w.root.path(), &cli::PairOpts { replace: false, endpoints_only: false, direct: None, json: true }, crate::db::now())
          .unwrap_err().to_string().contains("--replace"));
      let mut c = LineClient::hello(w.open(&old, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "o1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
      c.recv().await;
      let (code, owner) = owner(w.root.path(), true, vec![true]).await;
      link::pair_client(&code, &new, "new").await.unwrap();
      owner.await.unwrap();
      assert!(c.recv_eventually_none().await, "the old controller's connection was closed");
      eventually(|| w.daemon.daemon.ops.status("o1").unwrap() == Some(Status::Cancelled)).await;
      assert!(w.open(&old, &w.endpoints(false, true)).await.is_err());
      w.open(&new, &w.endpoints(false, true)).await.unwrap();
      // The same laptop re-pairing with --replace revokes nothing.
      let mut c = LineClient::hello(w.open(&new, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "n1".into(), op: "agent_job".into(), args: serde_json::to_value(JobSpec { id: "job-new".into(), ..fake_job(&["x"; 50], 100) }).unwrap() /* job-1 belongs to the old key */ }).await;
      c.recv().await;
      let (code, owner) = owner(w.root.path(), true, vec![true]).await;
      link::pair_client(&code, &new, "new").await.unwrap();
      owner.await.unwrap();
      assert_eq!(w.daemon.daemon.ops.status("n1").unwrap(), Some(Status::Running));
  }

  #[test]
  fn an_endpoints_code_has_no_secret_and_is_allowed_with_a_controller() {
      let d = tempfile::tempdir().unwrap();
      cli::relay_init(d.path(), "ws://127.0.0.1:9", false).unwrap();
      Records { dir: &files::dir(d.path()), file: files::CONTROLLERS }.add("old", &[1; 32], 1).unwrap();
      let c = cli::make_code(d.path(), &cli::PairOpts { replace: false, endpoints_only: true, direct: Some("10.0.0.2:7790".into()), json: true }, 0).unwrap();
      assert!(!c.is_pairing() && c.direct.as_deref() == Some("10.0.0.2:7790"));
      assert!(!files::dir(d.path()).join("pairing.json").exists(), "nothing on the worker changes");
  }
  ```

  `cli::pair_until(root, opts, until)` is `pair`'s loop with an explicit end time (the test passes `now`, so it ends at once); `pair` calls it with the code's `exp`. `eventually` polls a closure up to 5 s.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `ctl`, `make_code`, `pair_client`.

- [ ] **Step 3: Implement.**
  - **The ctl listener** (in `serve`): bind `files::ctl_path(root)` (remove a stale file first, mode 0600). Per connection, read one JSON line (`CtlMsg`, 64 KiB cap):
    - `PairWait { replace }` registers `ctx.waiter = Some(Waiter { tx, replace })` and answers `Waiting(true)`; a second `PairWait` while one is open answers `Error("another dat worker pair is waiting")`. The session lives until the CLI closes it; then `waiter` is cleared and a pending attempt is refused.
    - `ControllersChanged {}`: Task 6. Anything else: `Error("unknown request")`. (`update` arrives with R2.)
  - **`psk()`:** `files::pending(root, now)` → its secret; else the newest `files::used(root, now)` entry whose secret the connector still has in memory. Keep the secrets of commits this connector made in a `HashMap<sha256, [u8; 32]>` for their 5 minutes: a used record stores only the hash. After a connector restart, a lost-reply retry fails its handshake (stated limit).
  - **`Accepted::Pairing(s)`** (`pairing(ctx, s, secret)`), with `cap_json(JSON_CAP)`:
    1. `recv_ctl` within 30 s must be `Pair { controller }`. Sanitize the name with `store::sanitize_name`; an empty one becomes the key's fingerprint.
    2. **A used code:** `used.key == base64(remote key)` → send the stored `reply` as `Paired(reply)`. Another key → `Refused { why: "code used" }`.
    3. **A fresh code:** no waiter → `Refused { why: format!("nobody is confirming on {}: its owner runs \`dat worker pair\` there", hostname()) }`. A confirmation already pending → `Refused { why: "another laptop is being confirmed; try again in a minute" }`. Else send `PairPending { controller, fingerprint: noise::fingerprint(remote) }` to the waiter and wait for its `PairConfirm`, the code's expiry, or the laptop's link ending, whichever comes first. **Keep reading the link meanwhile** (`select!` over `s.recv()` and the answer): tungstenite answers the relay's pings only while the stream is polled. Any message from the laptop meanwhile cancels the attempt.
    4. `no`, expiry or a closed waiter → `Refused { why: "the worker's owner declined" }` (or "the code expired"). The code stays usable.
    5. `yes` → **commit** in `spawn_blocking`, under `store::lock(&dir)`:
       - `files::pending` must still hold this secret (else `Refused { why: "code used or expired" }`);
       - other controllers exist and not `replace` → `Refused { why: "<worker> has a controller already" }`;
       - with `replace`, collect the other controllers' keys and `remove_key_locked` each;
       - `controllers(dir).add_locked(&controller, remote, now)`;
       - `record_used_locked(Used { secret_sha256, key, exp, reply })`;
       - `remove_pending`.

       After the lock: refresh `allowed` (closing the removed keys' connections with 4401), then for each removed key call `cli::cancel_principal(root, &key_principal(k))` (decision 8; introduced here, reused by Task 6). Then `send_ctl(Paired(reply))` to the laptop and `Paired { controller }` to the waiter.
  - **`cli::cancel_principal(root, p)`:** connect `connector_socket_path(root)`; on failure `Ok(None)`. Send `Msg::Admin(json!({"cancel_principal": p}))`, read one line within 10 s: `Msg::Ok(v)` → `Ok(Some(v["cancelled"]))`, `Msg::Error(e)` → `bail!`. The commit above, and Task 6's `controllers rm`, `rekey` and `unpair`, use it.
  - **`link::pair_client(code, me, controller)`:** `ensure!(code.is_pairing())`; `connect_legs(&code.endpoints(), "/v1/worker", "/v1/dial/", |l| connect_pair_keys(l, me, &code.key(), &secret, Purpose::Worker))` (its `result`); `cap_json`; `send_ctl(Pair { controller })`; wait for `Paired(v)` → `Ok(v)` or `Refused { why }` → `Err(PairRefused(why))`, up to the code's expiry plus 30 s. A `ws::Refused("no pairing open")` in the handshake's error becomes `PairRefused("no pairing is open on the worker: the code expired, or its `dat worker pair` ended")`.
  - **`cli::make_code(root, o, now)`:**
    - load the worker key with `Keypair::load_or_create`;
    - the relay and room from `relay.json`;
    - `direct` from `o.direct`, else the first `files::listen` entry whose host isn't `0.0.0.0`, `::` or empty;
    - `name` = `worker::hostname()`.
    - `endpoints_only` → no secret. Otherwise refuse when a controller exists and `!o.replace`, naming the controller and `--replace`; then `write_pending(Pending { secret: random32 as base64, exp: now + 300, replace })`. A code with neither a relay nor a direct address → `bail!` naming both fixes.
  - **`cli::pair(root, o)`** = `pair_until(root, o, code.exp)`:
    - `PairSession::open` **before** writing the code, so a stopped connector fails fast;
    - print the QR (`remote_cli::qr_text`) and the text, or with `--json` one line `remote_cli::pair_json(text, exp)`;
    - then loop over `next()`, the end time and `tokio::signal::ctrl_c()`.
    - `PairPending`: print "pair <controller>, laptop key <fingerprint>? [y/N]" and read one stdin line in `spawn_blocking`, raced against the end time. `y`/`yes` (any case) → `confirm(true)`; anything else → `confirm(false)`.
    - `Paired`: print "paired <controller>" and return Ok. The end time or Ctrl-C → `bail!("no laptop paired before the code expired")` or `bail!("cancelled")`.
    - A guard struct removes `pairing.json` on every exit, Ctrl-C included (`files::remove_pending`).
    - With `endpoints_only`: print the code and return; no session, no file.
  - **`main.rs`:** `WorkerCmd::Pair { #[arg(long)] replace: bool, #[arg(long)] endpoints: bool, #[arg(long)] direct: Option<String>, #[arg(long)] json: bool }`, on the worker.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::connector`, then loop 10 times.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): dat worker pair with the owner's confirmation`.

---

### Task 6: controllers, revocation, `unpair` and `rekey` (spec §5.5, §5.6, §4.3)

**Files:**
- Modify: `crates/dat/src/worker/connector/ctl.rs` (`ControllersChanged`, a client `notify_changed`)
- Modify: `crates/dat/src/worker/connector/mod.rs` (`Ended::Unpair`, refresh on `ControllersChanged`)
- Modify: `crates/dat/src/worker/connector/cli.rs` (`controllers`, `controllers_rm`, `rekey`, `restart_connector`; `relay_init`'s restart)
- Modify: `crates/dat/src/worker/testing.rs` (`PairedWorker::admit` sends `controllers_changed` instead of restarting)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd::Controllers`, `ConnectorCmd::Rekey`)

**Interfaces:**
- Produces:

  ```rust
  // ctl
  /// Tell a running connector to re-read controllers.json; Ok(false) when none runs.
  pub async fn notify_changed(root: &Path) -> Result<bool>;
  // cli
  pub fn controllers(root: &Path, json: bool) -> Result<()>;           // name, fingerprint, paired_at, last_seen
  pub async fn controllers_rm(root: &Path, name: &str, keep_ops: bool) -> Result<String>;
  pub async fn rekey(root: &Path, keep_ops: bool, yes: bool) -> Result<String>;
  /// `systemctl --user restart dat-worker-connector.service` when that unit is active; else the line to print.
  pub fn restart_connector() -> String;
  ```

  CLI: `dat worker controllers [--json]`, `dat worker controllers rm <name> [--keep-ops]`, `dat worker connector rekey [--keep-ops] [--yes]`.
- Consumes: Tasks 2-5, R1a's `admin cancel_principal`.

- [ ] **Step 1: Write the failing tests** in `connector/mod.rs` tests.

  ```rust
  #[tokio::test]
  async fn controllers_rm_closes_the_connection_with_4401_and_cancels_the_op() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "r1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
      c.recv().await;
      let out = cli::controllers_rm(w.root.path(), "laptop", false).await.unwrap();
      assert!(out.contains("cancelled 1"), "{out}");
      assert!(c.recv_eventually_none().await);
      assert_eq!(w.daemon.daemon.ops.status("r1").unwrap(), Some(Status::Cancelled));
      let e = w.open(&laptop, &w.endpoints(false, true)).await.err().unwrap();
      assert!(e.chain().any(|x| x.downcast_ref::<dat_remote::ws::Refused>().is_some_and(|r| r.0 == "unknown controller")));
  }

  #[tokio::test]
  async fn keep_ops_leaves_the_op_running() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "r2".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
      c.recv().await;
      cli::controllers_rm(w.root.path(), "laptop", true).await.unwrap();
      assert!(c.recv_eventually_none().await);
      assert_eq!(w.daemon.daemon.ops.status("r2").unwrap(), Some(Status::Running));
  }

  #[tokio::test]
  async fn with_the_connector_stopped_rm_still_cancels_and_the_key_stays_out() {
      let mut w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "r3".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
      c.recv().await;
      w.stop_connector().await;
      let out = cli::controllers_rm(w.root.path(), "laptop", false).await.unwrap();
      assert!(out.contains("the connector isn't running"), "{out}");
      assert_eq!(w.daemon.daemon.ops.status("r3").unwrap(), Some(Status::Cancelled));
      w.start_connector().await;
      assert!(w.open(&laptop, &w.endpoints(false, true)).await.is_err());
  }

  #[tokio::test]
  async fn a_laptops_unpair_removes_it_and_cancels_its_ops() {
      let w = PairedWorker::start(true).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      let mut c = LineClient::hello(w.open(&laptop, &w.endpoints(false, true)).await.unwrap(), "x").await;
      c.send(&Msg::Start { id: "u1".into(), op: "agent_job".into(), args: serde_json::to_value(fake_job(&["x"; 50], 100)).unwrap() }).await;
      c.recv().await;
      let key: [u8; 32] = w.key.public.clone().try_into().unwrap();
      assert!(link::unpair_client(&w.endpoints(false, true), &key, &laptop).await.unwrap());
      assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
      eventually(|| w.daemon.daemon.ops.status("u1").unwrap() == Some(Status::Cancelled)).await;
  }

  #[tokio::test]
  async fn rekey_makes_a_new_key_and_removes_every_controller() {
      let w = PairedWorker::start(false).await;
      let laptop = Keypair::generate();
      w.admit(&laptop, "laptop");
      assert!(cli::rekey(w.root.path(), false, false).await.unwrap_err().to_string().contains("--yes"));
      let before = std::fs::read(files::key_path(w.root.path())).unwrap();
      let out = cli::rekey(w.root.path(), false, true).await.unwrap();
      assert!(out.contains("restart"), "{out}");
      assert_ne!(std::fs::read(files::key_path(w.root.path())).unwrap(), before);
      assert!(Records { dir: &files::dir(w.root.path()), file: files::CONTROLLERS }.list().unwrap().is_empty());
  }
  ```

  `link::unpair_client(eps, key, me) -> Result<bool>` is the laptop's best-effort `unpair` (IK, hello, `Unpair {}`, wait up to 5 s for `Unpaired(true)`). Add it to `link.rs` beside `pair_client`. `PairedWorker::start_connector` reloads the key file, so a rekeyed worker serves the new key.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `controllers_rm`, `rekey`, `unpair_client`.

- [ ] **Step 3: Implement.**
  - **`ControllersChanged`** on the ctl socket: `ctx.refresh()` reloads `allowed` from `controllers.json` (off the runtime) and answers `Done(true)`. Every pump whose key is no longer allowed closes 4401 (Task 4's `revoked`).
  - **`Ended::Unpair(s)`** in `admit_link`: in `spawn_blocking`, `controllers(dir).remove_key(key)`; then `ctx.refresh()`, `cancel_principal(root, key_principal(key))`, then `tx.send(&Frame::Json(json!({"unpaired": true})))` on the returned `SecureTx`, and close. Log `unpaired <name> <fingerprint> at its laptop's request`.
  - **`controllers_rm(root, name, keep_ops)`:**
    - look the name up (`no controller {name}`) and `Records::remove(name)`;
    - `notify_changed` → "the connector closed its connections", or "the connector isn't running; it reads the file when it starts";
    - unless `keep_ops`, `cancel_principal` → "cancelled N running op(s)", or "no daemon runs, so none of its ops do";
    - with `keep_ops`, "its ops run on until they end or are abandoned after 24 h".
    - Return the lines joined.
  - **`controllers(root, json)`:** `Records::list`; human rows `name  fingerprint  paired <local time>  last seen <local time|never>` (reuse `remote_cli::local_time` by making it `pub(crate)`), or `--json` as the list without `pubkey`/`last_hs`.
  - **`rekey(root, keep_ops, yes)`:** without `yes`, `bail!` listing the controllers it would remove and "pass --yes". With it: for each controller, `remove_key` and (unless `keep_ops`) `cancel_principal`; then remove `connector.key` and `Keypair::load_or_create` a new one; `notify_changed`; return the lines plus `restart_connector()` and "every laptop pairs again (`dat worker pair`)".
  - **`restart_connector()`:** `systemctl --user is-active --quiet dat-worker-connector.service` succeeds → `systemctl --user restart dat-worker-connector.service` and "restarted dat-worker-connector"; else "restart the connector (`dat worker connector serve`)". Under `cfg(test)` it never runs `systemctl` (a test must not restart a developer's real unit) and returns the second text. `relay_init` calls it after writing (replacing Task 2's fixed line).
  - **`cancel_principal(root, p)`** is Task 5's; `controllers_rm`, `rekey` and the `Unpair` path reuse it.
  - **`main.rs`:** `WorkerCmd::Controllers { #[arg(long)] json: bool, #[command(subcommand)] action: Option<ControllersCmd> }` with `ControllersCmd::Rm { name, #[arg(long)] keep_ops: bool }`; `ConnectorCmd::Rekey { #[arg(long)] keep_ops: bool, #[arg(long)] yes: bool }`. Both on the worker.
  - **`testing::PairedWorker::admit`:** `Records::add`, then `ctl::notify_changed` (await `Done`).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::connector`, then loop 10 times.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): controllers, revocation, unpair and connector rekey`.

---

### Task 7: the systemd units, then a final check (spec §4.1, §10.3)

**Files:**
- Modify: `crates/dat/src/worker/connector/cli.rs` (`systemd`)
- Modify: `crates/dat/src/worker/setup.rs` (`systemd_unit` :271-273 stays; add `connector_unit` beside it)
- Modify: `crates/dat/src/main.rs` (`--systemd`)

**Interfaces:**
- Produces:

  ```rust
  // setup.rs
  /// dat-worker-connector.service: wants and follows dat-worker.service, never starts the daemon itself.
  pub fn connector_unit(dat: &str, root: &str) -> String;
  // connector::cli
  /// Writes both user units (dat-worker.service only when missing or identical), enables and starts
  /// them, and says whether linger is on.
  pub fn systemd(root: &Path, dat: &Path) -> Result<String>;
  /// The units' text and the linger line, without touching systemd (tested).
  pub fn units(root: &Path, dat: &Path) -> Result<Vec<(&'static str, String)>>;
  ```

- [ ] **Step 1: Write the failing tests.**

  ```rust
  // setup.rs tests
  #[test]
  fn the_connector_unit_is_ordered_after_the_daemon_and_never_starts_it() {
      let u = connector_unit("/usr/bin/dat", "/home/o/dat-worker");
      assert!(u.contains("Wants=dat-worker.service") && u.contains("After=dat-worker.service"), "{u}");
      assert!(u.contains("ExecStart=/usr/bin/dat --root /home/o/dat-worker worker connector serve\n"), "{u}");
      assert!(u.contains("Restart=on-failure") && u.contains("WantedBy=default.target"));
  }

  // connector/cli.rs tests
  #[test]
  fn units_refuse_paths_a_unit_cannot_take() {
      let d = tempfile::tempdir().unwrap();
      assert!(units(Path::new("/home/o/my worker"), Path::new("/usr/bin/dat")).is_err());
      let u = units(d.path(), Path::new("/usr/bin/dat")).unwrap();
      assert_eq!(u.iter().map(|(n, _)| *n).collect::<Vec<_>>(), ["dat-worker.service", "dat-worker-connector.service"]);
  }
  ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::setup`
Expected: a compile error naming `connector_unit`.

- [ ] **Step 3: Implement.**
  - **`connector_unit`:**

    ```text
    [Unit]
    Description=dat worker connector for {root}
    Wants=dat-worker.service network-online.target
    After=dat-worker.service network-online.target
    StartLimitIntervalSec=0

    [Service]
    ExecStart={dat} --root {root} worker connector serve
    Restart=on-failure
    RestartSec=5

    [Install]
    WantedBy=default.target
    ```

  - **`units(root, dat)`:** paths through the same check as `remote_cli::unit_path` (`remote_cli.rs:157-164`; make it `pub(crate)`); `setup::systemd_unit(dat, root)` and `connector_unit(dat, root)`.
  - **`systemd(root, dat)`:**
    - `dat-worker.service`: written when missing; kept when identical; when it differs, kept as it is with the note "your dat-worker.service differs; it is kept (R2's `dat worker setup --local` replaces it)".
    - `dat-worker-connector.service`: written when missing or identical; when it differs, `bail!` as `remote_cli::install_unit` does (`remote_cli.rs:166-190`).
    - Then `systemctl --user daemon-reload` and `systemctl --user enable --now dat-worker.service dat-worker-connector.service`.
    - Linger: `loginctl show-user "$USER" --property=Linger --value` prints `yes`, or say "without linger the worker goes offline when you log out: `loginctl enable-linger $USER`" (spec §4.1 "Boot").
  - **`main.rs`:** `Connector { systemd: true, action: None }` runs `systemd(&root, &std::env::current_exe()?)`. `systemd: true` together with a subcommand is a usage error.
- [ ] **Step 4: Run the tests, then the final check.**
  - `cargo test -p dat`, and `cargo test -p dat-remote --all-features`.
  - Loop the connector tests 10 times: `for i in $(seq 10); do cargo test -p dat --bin dat worker::connector -q || break; done`.
  - **Manual smoke on this machine.** In a scratch dir:
    1. `cargo build -p dat -p dat-relay`;
    2. `target/debug/dat-relay serve --listen 127.0.0.1:7778 --allow-room <room>` (the room comes from step 3's output: start the relay after it);
    3. `dat --root /tmp/w worker connector relay init ws://127.0.0.1:7778`;
    4. `dat --root /tmp/w worker daemon &` and `dat --root /tmp/w worker connector serve &`;
    5. `dat --root /tmp/w worker pair --endpoints` prints a code; `dat --root /tmp/w worker controllers` prints none;
    6. stop both processes and the relay.

    R1c's `dat worker add --pair` completes this smoke from a laptop root.
  - The clippy diff for `dat` shows no added lines; `cargo clippy -p dat-remote --all-targets --all-features -- -D warnings` is clean; `cargo check -p dat-app`.
  - `pgrep -a sleep` and `pgrep -af 'dat (worker|relay)'` show nothing you started.
- [ ] **Step 5: Commit**

Commit `feat(worker): systemd units for the daemon and the connector`.

## Execution order and parallelism

- Task 1 (`crates/remote`) first: Tasks 3-6 use it.
- Task 2 (`paircode.rs`, `connector/files.rs`, `cli.rs`) needs only `crates/remote`'s existing API and may run in parallel with Task 1.
- Task 3 (`link.rs`) needs Task 1; it may run in parallel with Task 2.
- Tasks 4 → 5 → 6 → 7 run in order: they share `connector/mod.rs`. Task 4 needs Plan R1a's Tasks 2-3; Tasks 5 and 6 need R1a's Task 4.
- Plan R1c's Task 3 (`worker/paired.rs`) needs this plan's Task 4 (`link::open_client`); its `dat worker add --pair` (R1c Task 6) needs Task 5.
