# Worker relay, Plan R0: groundwork

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Lay the groundwork for paired relay workers without any user-visible change. That means:
- the git `ext::` helper is renamed from `relay` to `git-pipe`;
- the worker protocol registry is pinned by a test;
- `crates/remote` gains a purpose-bound Noise prologue, a raw-stream wire part (`0x03`), a reusable room-owner loop and a record store generic over its file name;
- `dat-relay` gains role-neutral path aliases and drops sockets as soon as an allow-list reload removes their room.

**Architecture:**
- R0 changes no protocol version and no on-disk format. Every new piece is either an alias that keeps the old name working, or a parameter whose default reproduces today's behaviour (the phone's empty prologue, `devices.json`, `/v1/host` and `/v1/phone`).
- Plans R1 (connector, pairing, `Transport::Paired`), R2 (self-update) and R3 (`dat-org`, hosted admission) build on these pieces (spec §14).

**Tech Stack:** Rust 2021, tokio, tokio-tungstenite 0.30, snow (Noise), serde, clap.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R0 implements §14's R0 row: §10.4 (rename and registry), §5.1 (`Purpose`), §6.1 (`0x03` parts), §4.2 step 4 (`room.rs`), §5.2 last paragraph (generic store), and §6.4 plus §7.2's self-hosted revocation row (aliases, active drop).

## Global Constraints

- **No behaviour change for users.** Existing phones, `dat remote serve`, SSH workers and self-hosted relays work unchanged, with no re-pairing. Every existing test passes unmodified, except tests that name renamed Rust items (`Msg::Relay`, `relay_argv`, `pipe::relay`); those are updated mechanically.
- **Wire spellings are frozen:**
  - `Msg::Pipe` serializes as `{"relay":{…}}` and also parses `{"pipe":{…}}`;
  - the phone's Noise prologue stays empty;
  - the phone host keeps dialing `/v1/host` and `/v1/host/<id>`, and phones keep `/v1/phone/<room>`, so a phone host also works against a relay older than this change.
- **The worker prologue** is exactly the ASCII bytes `dat-worker/1`.
- **Part `0x03`** carries 1 to 65 518 raw bytes (`MAX_PLAIN - 1`). An empty `Frame::Stream` encodes to no parts. Today's phone host and phone client treat a received `Frame::Stream` as a protocol error, as they treat an unknown kind today.
- **The protocol registry** has rows 2 (implemented), 3 (reserved, spec A R1) and 4 (reserved, spec B B2b). `VERSION` stays 2.
- **"relay" names only `dat-relay`.** The only exceptions are the frozen JSON key `relay`, and `relay` as a hidden CLI alias of `git-pipe` for one release.
- **Commits:** a conventional subject. Write the message to a file, run `git commit -F <file>` as its own command, and check that the commit exists (`git log -1 --oneline`). End every commit message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Verification (run at the end of every task, for the crates it touches):**
  - `cargo test -p dat-remote --all-features`;
  - `cargo test -p dat-relay`;
  - `cargo test -p dat` (slow: run only after Task 1, and once at the end);
  - `cargo clippy -p <crate> --all-targets --all-features -- -D warnings` for each touched crate;
  - `cargo check -p dat-app` (app/src-tauri) after Tasks 2 to 5, since it consumes `dat-remote`.

---

### Task 1: rename the git pipe and pin the protocol registry (spec §10.4)

**Files:**
- Modify: `crates/dat/src/worker/proto.rs` (`Msg::Relay` at :104-110, test at :267, `VERSION` at :13)
- Modify: `crates/dat/src/worker/pipe.rs` (`relay` at :28-35, module doc at :1-4)
- Modify: `crates/dat/src/worker/tunnel.rs` (`relay_argv` at :36-40, module doc :1-6, test :241-243)
- Modify: `crates/dat/src/worker/daemon.rs` (`relay_exe`, `relays`, `relay_session`, `Msg::Relay` match at :582, tests near :2101-2115)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd::Relay` at :266-271, dispatch at :435, :449-451, :563)

**Interfaces:**
- Produces:
  - `proto::Msg::Pipe { id: String, git_protocol: String }`;
  - `pipe::git_pipe(socket: &Path, id: &str) -> Result<()>`;
  - `tunnel::pipe_argv(exe: &Path, socket: &Path, id: &str) -> Vec<String>`, which returns `[exe, "worker", "git-pipe", "--socket", socket, "--id", id]`;
  - `proto::REGISTRY: &[(u32, Row)]`, where `enum Row { Implemented, Reserved }`.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing tests** in `proto.rs`'s test module. Replace the `Msg::Relay` wire assertion at :267 and add the two registry tests:

```rust
#[test]
fn the_git_pipe_keeps_its_relay_wire_spelling() {
    wire(&Msg::Pipe { id: "t".into(), git_protocol: "version=2".into() }, r#"{"relay":{"id":"t","git_protocol":"version=2"}}"#);
    let parsed: Msg = serde_json::from_str(r#"{"pipe":{"id":"t"}}"#).unwrap();
    assert_eq!(parsed, Msg::Pipe { id: "t".into(), git_protocol: String::new() });
}

#[test]
fn the_protocol_registry_is_unique_and_matches_version() {
    let mut seen = std::collections::HashSet::new();
    assert!(REGISTRY.iter().all(|(v, _)| seen.insert(*v)), "versions are allocated once");
    let top = REGISTRY.iter().filter(|(_, r)| *r == Row::Implemented).map(|(v, _)| *v).max();
    assert_eq!(top, Some(VERSION), "VERSION is the highest implemented row (spec §10.4)");
}
```

In `tunnel.rs` tests, change the `relay_argv` assertion to:

```rust
assert_eq!(pipe_argv(Path::new("/bin/dat"), Path::new("/s.sock"), "t1"), ["/bin/dat", "worker", "git-pipe", "--socket", "/s.sock", "--id", "t1"]);
```

- [ ] **Step 2: Run them and check they fail to compile**

Run: `cargo test -p dat --lib worker::proto worker::tunnel`
Expected: compile errors (`no variant Pipe`, `cannot find REGISTRY`, `cannot find pipe_argv`).

- [ ] **Step 3: Implement.**
  - In `proto.rs`, replace the variant:

    ```rust
    /// First line from `dat worker git-pipe`: which tunnel it is. Its wire key stays `relay`
    /// (spec §10.4): old and new helpers and daemons meet in both directions during an update.
    #[serde(rename = "relay", alias = "pipe")]
    Pipe {
        id: String,
        #[serde(default)]
        git_protocol: String,
    },
    ```

  - Below `VERSION`, add:

    ```rust
    /// One row per worker protocol version, allocated once across specs A and B (relay spec
    /// §10.4). A plan that changes the wire takes the next free row in the same change, and
    /// marks it Implemented when it sets VERSION.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Row { Implemented, Reserved }
    pub const REGISTRY: &[(u32, Row)] = &[
        (2, Row::Implemented), // blobs, ChangedFiles, detached prepare_worktree
        (3, Row::Reserved),    // spec A R1: via principal, op owner, forbidden:, updating:, admin
        (4, Row::Reserved),    // spec B B2b: content_have/put, JobSpec.skills, content_missing:
    ];
    ```

  - In `pipe.rs`, rename `relay` to `git_pipe` and its context string to `"git-pipe: connect …"`. Rewrite the module doc to name `dat worker git-pipe`.
  - In `tunnel.rs`, rename `relay_argv` to `pipe_argv`, emit `"git-pipe"`, and update the module doc.
  - In `daemon.rs`:
    - rename `relay_exe` to `pipe_exe`, `relays` to `pipes` and `relay_session` to `pipe_session`;
    - match `Msg::Pipe { id, git_protocol }`;
    - update the comments that say "relay" for the git pipe (:68, :120, :138, :142, :1220-1221, the test comment at :2101);
    - leave the `serve`/`spawn` parameter names consistent (`pipe_exe`).
  - In `main.rs`:

    ```rust
    /// git ext:: transport helper: pipes git's protocol into a dat tunnel socket.
    /// `relay` is its pre-rename name, kept for one release: ext:: URLs built by a running
    /// daemon name it (spec §10.4).
    #[command(name = "git-pipe", alias = "relay", hide = true)]
    GitPipe {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        id: String,
    },
    ```

    Update the three match sites, so the early dispatch calls `worker::pipe::git_pipe(socket, id)`.
  - Then run `grep -rn 'relay' crates/dat/src/worker/{pipe,tunnel,daemon,proto}.rs`. Every remaining hit must be either the serde rename or a comment explaining the frozen key.

- [ ] **Step 4: Add the CLI alias test** in `main.rs`'s tests, or create the module if there is none:

```rust
#[test]
fn the_git_pipe_answers_to_its_old_name() {
    use clap::Parser;
    for name in ["git-pipe", "relay"] {
        let cli = Cli::try_parse_from(["dat", "worker", name, "--socket", "/s", "--id", "t"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::GitPipe { .. } }), "{name}");
    }
}
```

- [ ] **Step 5: Run the tests**

Run: `cargo test -p dat`
Expected: PASS. This includes the daemon's tunnel tests and `scripts`-free loopback tests.

- [ ] **Step 6: Clippy and commit**

Run `cargo clippy -p dat --all-targets -- -D warnings`, then commit `refactor(worker): rename the git ext helper to git-pipe and pin the protocol registry`.

---

### Task 2: purpose-bound Noise prologue (spec §5.1)

**Files:**
- Modify: `crates/remote/src/noise.rs` (`builder` :269, `connect_ik` :300, `connect_ik_at` :305, `connect_pair` :324, `accept` :358, tests)
- Modify: `crates/remote/src/client.rs` (:109, :125, :465)
- Modify: `crates/remote/src/server/mod.rs` (:939)
- Modify: `crates/remote/tests/relay.rs` (:144) and any other test callers (`grep -rn 'connect_ik\|connect_pair\|noise::accept' crates app/src-tauri`)

**Interfaces:**
- Produces:

  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  pub enum Purpose { Phone, Worker }
  impl Purpose { pub fn prologue(self) -> &'static [u8] } // Phone: b"", Worker: b"dat-worker/1"
  pub async fn connect_ik<L: Link>(link: L, me: &Keypair, host: &[u8], purpose: Purpose) -> Result<Secure<L>>;
  pub async fn connect_ik_at<L: Link>(link: L, me: &Keypair, host: &[u8], stamp: Stamp, purpose: Purpose) -> Result<Secure<L>>;
  /// XXpsk3 against a known responder key and secret; fails before msg3 if the key differs.
  pub async fn connect_pair_keys<L: Link>(link: L, me: &Keypair, host_key: &[u8; 32], secret: &[u8; 32], purpose: Purpose) -> Result<Secure<L>>;
  pub async fn connect_pair<L: Link>(link: L, me: &Keypair, code: &PairCode) -> Result<Secure<L>>; // unchanged signature, = connect_pair_keys(.., Purpose::Phone)
  pub async fn accept<L: Link>(link: L, me: &Keypair, purpose: Purpose, check: …, psk: …) -> Result<Accepted<L>>;
  ```

  R1's worker pairing uses `connect_pair_keys(…, Purpose::Worker)`, because its code is not a phone `PairCode`.

- [ ] **Step 1: Write the failing tests** in `noise.rs` tests, next to the existing IK test near :429:

```rust
#[tokio::test]
async fn a_phone_and_a_worker_purpose_never_complete_a_handshake() {
    for (client, server) in [(Purpose::Phone, Purpose::Worker), (Purpose::Worker, Purpose::Phone)] {
        let (host, phone) = (Keypair::generate(), Keypair::generate());
        let (c, s) = pipe();
        let pk = phone.public.clone();
        let srv = tokio::spawn({
            let host = host.clone();
            async move { accept(s, &host, server, only(pk), || None).await.is_err() }
        });
        let cl = connect_ik(c, &phone, &host.public, client).await;
        assert!(cl.is_err() || srv.await.unwrap(), "{client:?} vs {server:?} must fail");
    }
}

#[tokio::test]
async fn worker_purpose_ik_and_pairing_work_end_to_end() {
    let (host, laptop) = (Keypair::generate(), Keypair::generate());
    let (c, s) = pipe();
    let pk = laptop.public.clone();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Worker, only(pk), || None).await }
    });
    let mut cl = connect_ik(c, &laptop, &host.public, Purpose::Worker).await.unwrap();
    let Accepted::Device(mut sv, _) = srv.await.unwrap().unwrap() else { panic!("device") };
    cl.send(&Frame::Json(json!({"hi": 1}))).await.unwrap();
    assert_eq!(sv.recv().await.unwrap(), Some(Frame::Json(json!({"hi": 1}))));

    let secret = random32();
    let (c, s) = pipe();
    let srv = tokio::spawn({
        let host = host.clone();
        async move { accept(s, &host, Purpose::Worker, nobody, || Some(secret)).await }
    });
    let key: [u8; 32] = host.public.clone().try_into().unwrap();
    connect_pair_keys(c, &laptop, &key, &secret, Purpose::Worker).await.unwrap();
    assert!(matches!(srv.await.unwrap().unwrap(), Accepted::Pairing(_)));
}
```

Before writing these, check whether `Keypair` is `Clone` and how the existing tests share it: they use `host.clone()` or `Arc`, so follow the pattern at :425-435. If `only`/`nobody` don't fit the new argument order, adapt the call, not the helpers. A failing handshake may surface on either side, so the first test asserts that at least one side fails, and that the client never ends up with a usable `Secure`. If the client's `connect_ik` returns `Ok` (IK msg2 decrypt fails only on the client), assert the error on the client side.

- [ ] **Step 2: Run them and check they fail to compile**

Run: `cargo test -p dat-remote --all-features noise::`
Expected: compile errors (`Purpose` missing, wrong argument count).

- [ ] **Step 3: Implement.**
  - `builder(pattern, me, purpose)` calls `.prologue(purpose.prologue())`. snow's `Builder::prologue` takes `&[u8]`, and an empty prologue equals today's default, so phones are unaffected.
  - Thread `purpose` through `connect_ik_at`, `accept` and the new `connect_pair_keys`.
  - Move the body of `connect_pair` into `connect_pair_keys`. `connect_pair` keeps decoding the `PairCode` (`key32`) and calls `connect_pair_keys(…, Purpose::Phone)`. Keep the "host key differs from the pairing code" check before msg3.
  - Update every caller to pass `Purpose::Phone`: client.rs :109, :125, server/mod.rs :939, tests, and app/src-tauri if it calls these directly (grep).

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features` and `cargo check -p dat-app`
Expected: PASS. The existing phone e2e tests prove the empty prologue is wire-compatible.

- [ ] **Step 5: Clippy and commit**

Run `cargo clippy -p dat-remote --all-targets --all-features -- -D warnings`, then commit `feat(remote): bind Noise handshakes to a purpose prologue`.

---

### Task 3: the `0x03` stream part (spec §6.1)

**Files:**
- Modify: `crates/remote/src/wire.rs`
- Modify: `crates/remote/src/server/mod.rs` (the frame match near :1300)
- Modify: `crates/remote/src/client.rs` (the frame match near :387)
- Modify: any other exhaustive `match` on `Frame` (`grep -rn 'Frame::Term' crates app/src-tauri`; `frames.rs:121` only builds one)

**Interfaces:**
- Produces:
  - `Frame::Stream(Vec<u8>)`;
  - `pub const MAX_STREAM: usize = MAX_PLAIN - 1;` (= 65 518);
  - `wire::encode(&Frame::Stream(b))`, which returns `ceil(b.len() / MAX_STREAM)` parts, each `[0x03, …]`;
  - `Reassembler::push`, which returns `Some(Frame::Stream(rest))` for a `0x03` part with at least 1 byte and `Err("empty stream part")` for a bare `[0x03]`.
- R1's connector and `worker/paired.rs` send and receive RPC bytes with this. R0 only adds the encoding and makes the phone paths refuse it.

- [ ] **Step 1: Write the failing tests** in `wire.rs` tests:

```rust
#[test]
fn stream_bytes_split_at_max_stream_and_keep_order() {
    assert_eq!(MAX_STREAM, 65_518);
    let data: Vec<u8> = (0..(2 * MAX_STREAM + 7)).map(|i| (i % 251) as u8).collect();
    let parts = encode(&Frame::Stream(data.clone()));
    assert_eq!(parts.len(), 3);
    assert!(parts.iter().all(|p| p[0] == 0x03 && p.len() <= MAX_PLAIN && p.len() > 1));
    let mut r = Reassembler::default();
    let mut joined = vec![];
    for p in &parts {
        match r.push(p).unwrap() {
            Some(Frame::Stream(b)) => joined.extend(b),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(joined, data);
}

#[test]
fn empty_stream_frames_send_nothing_and_bare_parts_are_refused() {
    assert!(encode(&Frame::Stream(vec![])).is_empty());
    assert!(Reassembler::default().push(&[0x03]).is_err());
}

#[test]
fn stream_parts_do_not_disturb_a_pending_json_fragment() {
    let mut r = Reassembler::default();
    assert_eq!(r.push(&[0x00, b'{']).unwrap(), None);
    assert_eq!(r.push(&[0x03, 7]).unwrap(), Some(Frame::Stream(vec![7])));
    assert_eq!(r.push(&[0x01, b'}']).unwrap(), Some(Frame::Json(serde_json::json!({}))));
}
```

Add a phone-host test in `server/mod.rs` tests that uses the existing in-process harness (find the test that sends a `Frame::Term` from a device and copy its setup). After the handshake, the device sends `Frame::Stream(vec![1])`, and the host closes the connection. Assert that the next `recv` is `Ok(None)` or `Err`, and that no other session is affected.

- [ ] **Step 2: Run them and check they fail**

Run: `cargo test -p dat-remote --all-features wire:: server::`
Expected: compile errors, then (once the variant exists) failures in the server test.

- [ ] **Step 3: Implement.**
  - In `encode`, add `Frame::Stream(b) => b.chunks(MAX_STREAM).map(|c| { let mut p = Vec::with_capacity(c.len() + 1); p.push(0x03); p.extend_from_slice(c); p }).collect()`.
  - In `push`, add `0x03 if rest.is_empty() => Err("empty stream part".into())` and `0x03 => Ok(Some(Frame::Stream(rest.to_vec())))`.
  - Update the module doc's kind table to list `0x00`/`0x01` JSON, `0x02` terminal and `0x03` raw stream.
  - In the phone host's device loop and the phone client's receive loop, handle `Frame::Stream(_)` exactly as an unknown kind is handled today: an error that ends that connection, with the log line "unexpected stream frame". Never ignore it silently.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features` and `cargo check -p dat-app`
Expected: PASS.

- [ ] **Step 5: Clippy and commit**

Commit `feat(remote): add a raw stream wire part (0x03)`.

---

### Task 4: generic record store (spec §5.2, last paragraph)

**Files:**
- Modify: `crates/remote/src/server/store.rs`

**Interfaces:**
- Produces, in `dat_remote::server::store`:

  ```rust
  /// A list of paired keys in `dir/<file>` (devices.json for phones, controllers.json for a
  /// worker's controllers), under the directory's store.lock.
  #[derive(Clone, Copy)]
  pub struct Records<'a> { pub dir: &'a Path, pub file: &'static str }
  impl Records<'_> {
      pub fn list(&self) -> Result<Vec<Device>>;
      pub fn add(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device>;
      pub fn add_locked(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device>; // caller holds lock(dir)
      pub fn remove(&self, name: &str) -> Result<bool>;
      pub fn touch(&self, pubkey: &[u8], now: i64, stamp: Stamp) -> Result<()>;
  }
  pub const DEVICES: &str = "devices.json";
  pub fn lock(dir: &Path) -> Result<std::fs::File>;            // was pub(crate)
  pub fn write_atomic(path: &Path, body: &[u8]) -> Result<()>; // was pub(crate)
  ```

- The free functions `devices`, `add_device`, `remove_device`, `touch_device` and `consume_pairing` keep their signatures and delegate to `Records { dir, file: DEVICES }`, so no caller changes.
- R1 uses `Records { dir: <root>/data/worker, file: "controllers.json" }`, plus `lock` and `write_atomic`, for its own pairing file. It doesn't use `open_pairing`, which builds a phone `PairCode`.

- [ ] **Step 1: Write the failing test** in `store.rs` tests:

```rust
#[test]
fn records_are_kept_per_file_in_one_directory() {
    let d = tempfile::tempdir().unwrap();
    let phones = Records { dir: d.path(), file: DEVICES };
    let ctl = Records { dir: d.path(), file: "controllers.json" };
    ctl.add("laptop", &[7; 32], 5).unwrap();
    assert!(phones.list().unwrap().is_empty(), "controllers never show up as phones");
    assert_eq!(devices(d.path()).unwrap().len(), 0);
    assert_eq!(ctl.list().unwrap()[0].name, "laptop");
    ctl.touch(&[7; 32], 9, [1; 12]).unwrap();
    assert_eq!(ctl.list().unwrap()[0].last_seen, Some(9));
    assert!(ctl.remove("laptop").unwrap());
    assert!(d.path().join("controllers.json").exists());
    assert!(!d.path().join(DEVICES).exists());
}
```

- [ ] **Step 2: Run it and check it fails**

Run: `cargo test -p dat-remote --all-features store::`
Expected: compile error (`Records` missing).

- [ ] **Step 3: Implement.** Move the bodies of `devices`, `add_unlocked`, `remove_device`, `touch_device` and `save_devices` into `Records` methods that use `self.dir.join(self.file)`. Have the free functions delegate. Make `lock` and `write_atomic` `pub`. Keep `consume_pairing` on `DEVICES`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`
Expected: PASS. The existing store tests are unchanged.

- [ ] **Step 5: Clippy and commit**

Commit `refactor(remote): make the paired-key store generic over its file`.

---

### Task 5: reusable room owner loop, `room.rs` (spec §4.2 step 4)

**Files:**
- Create: `crates/remote/src/room.rs`
- Modify: `crates/remote/src/lib.rs` (`pub mod room;`, not feature-gated: it needs only tokio and tokio-tungstenite, which are base deps)
- Modify: `crates/remote/src/server/mod.rs`. The code moves out of :102-122 (`Relay`), :595-630 (`RelayState`, `ControlEnd`), :631-767 (`relay_loop`, `relay_id`, `relay_control`) and the `RELAY_*` constants. `offer` stays in the server.
- Test: `crates/remote/src/room.rs` (unit tests against an in-process `dat_relay::run`; `dat-relay` is already a dev-dependency)

**Interfaces:**
- Produces:

  ```rust
  /// Which relay paths a room owner uses. The phone host keeps the old family, so it works
  /// against relays older than the aliases; worker connectors use the new one (spec §6.4).
  #[derive(Clone, Copy, Debug)]
  pub struct Paths { pub control: &'static str, pub data_prefix: &'static str }
  pub const HOST_PATHS: Paths = Paths { control: "/v1/host", data_prefix: "/v1/host/" };
  pub const ROOM_PATHS: Paths = Paths { control: "/v1/room", data_prefix: "/v1/room/" };

  pub struct Owner {
      pub url: String,                       // no trailing slash
      pub headers: Vec<(String, String)>,    // X-Dat-Relay-Secret, later Authorization (R3)
      pub paths: Paths,
      pub ping_every: Duration,
      pub idle_after: Duration,
      pub write_timeout: Duration,
  }
  pub type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
  impl Owner {
      /// Dial one data socket for an announced connection (10 s limit).
      pub async fn dial_data(&self, id: &str) -> anyhow::Result<Ws>;
      /// Keep the control socket up forever: backoff 1 s → 30 s, reset only after a stable
      /// session; `incoming(id)` for every announced connection; `say(line)` only when the
      /// state line changes. `hint(code)` names configuration errors (4400, 4403, 4409 today;
      /// R3 adds 4402, 4411, 4412) and returns the line to log; codes with a hint retry at
      /// the slowest pace.
      pub async fn run(&self, incoming: impl FnMut(String), say: impl FnMut(String), hint: impl Fn(u16) -> Option<String>);
  }
  pub fn connection_id(text: &str) -> Option<String>; // was relay_id
  ```

- The phone server builds `Owner { paths: HOST_PATHS, headers: [(RELAY_SECRET_HEADER, secret)], ping_every/idle_after/write_timeout from its tuning, .. }`. It passes `incoming = |id| offer(&ctx, &tx, id)`, `say = |l| log(&ctx.dir, &l)` (the state-change filter now lives in `Owner::run`), and a `hint` that returns today's three messages: "another host took this room over", "relay refused the host secret: run dat remote relay init again?", and the "--allow-room" text. The server's data dial (`Arrival::Relay`) uses `owner.dial_data(&id)`.

- [ ] **Step 1: Write the failing tests** in `room.rs`. Start `dat_relay::run` on `127.0.0.1:0` with default `Limits` (see `crates/remote/tests/relay.rs:45` for how a test starts it), then:

```rust
#[tokio::test]
async fn an_owner_on_the_new_paths_takes_a_dialer() {
    let (addr, _relay) = relay(Limits::default());
    let secret = test_secret();
    let room = dat_relay::room_of_secret(&secret).unwrap();
    let owner = owner(addr, &secret, ROOM_PATHS);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let run = tokio::spawn(async move { owner.run(move |id| { let _ = tx.send(id); }, |_| {}, |_| None).await });
    // Wait for registration (the relay pings right after it), then dial the room.
    let dialer = dial_eventually(&format!("ws://{addr}/v1/dial/{room}")).await;
    let id = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    assert!(connection_id(&format!(r#"{{"incoming":"{id}"}}"#)).is_some());
    drop((dialer, run));
}

#[tokio::test]
async fn an_owner_on_the_old_paths_still_works() { /* same as above with HOST_PATHS and /v1/phone/<room> */ }

#[tokio::test]
async fn a_takeover_is_reported_through_hint_once() {
    // Two owners with one secret: the first is closed 4409, `hint(4409)` is asked, and `say`
    // gets its line exactly once although the owner keeps retrying.
}
```

Write the helpers `relay`, `test_secret` (43-char base64url of 32 random bytes), `owner` and `dial_eventually` (retry the dial every 50 ms for 5 s, since registration races the dial) in the test module. Fill in the two sketched tests completely; the first test is the template. For the takeover test, use short tuning (`ping_every` 100 ms) and cap the wait at 5 s.

`/v1/dial` and `/v1/room` exist only after Task 6. **Do Task 6 before this task** if both are done by one worker. Otherwise mark the two new-path tests `#[ignore = "needs relay aliases (Task 6)"]` and un-ignore them in Task 6.

- [ ] **Step 2: Run them and check they fail to compile**

Run: `cargo test -p dat-remote --all-features room::`
Expected: compile errors.

- [ ] **Step 3: Implement.** Move the code verbatim first, then generalize:
  - `Relay::dial(path)` becomes `Owner::dial(path)`, which sends `self.headers`;
  - `relay_loop` becomes `Owner::run`;
  - `relay_control` takes `&Owner` for the tuning, plus the `incoming` closure;
  - `RelayState` becomes a private `Said(String)` in `room.rs`;
  - `ControlEnd::{Replaced, BadSecret, Forbidden}` collapse into `ControlEnd::Refused(u16)` for any close code where `hint` returns `Some`.

  Keep the doc comments: they explain the backoff-reset rule and why the secret is never logged. Keep `offer`, the per-room gate and the server's log file in `server/mod.rs`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`, including `tests/relay.rs`, which drives the phone host through a real relay, and `cargo check -p dat-app`.
Expected: PASS with unchanged phone-relay tests.

- [ ] **Step 5: Clippy and commit**

Commit `refactor(remote): move the relay room owner loop into a reusable room module`.

---

### Task 6: `dat-relay` path aliases and active drop on reload (spec §6.4, §7.2)

**Files:**
- Modify: `crates/relay/src/lib.rs` (module doc :1-16, `AllowList` :85-113, `route` :304-322, `control` :467-544, `phone` :558-650, splice call site)
- Modify: `crates/relay/src/main.rs` (SIGHUP reload :83-95: unchanged call, new effect)
- Modify: `docs/relay.md` (rewritten in owner and dialer terms)
- Test: `crates/relay/src/lib.rs` tests, plus an integration test file `crates/relay/tests/reload.rs` if the existing tests live in `lib.rs` only (keep to the existing layout)

**Interfaces:**
- Produces:
  - routes `GET /v1/room` (control), `GET /v1/room/<id>` (data) and `GET /v1/dial/<room>` (dialer). They reach exactly the code the old paths reach, and the old paths stay.
  - `AllowList::set` now wakes every live socket of the relay. Each socket whose room is no longer allowed is closed at once:
    - control and data sockets with 4403 `room not allowed`;
    - the dialer leg of a spliced pair with 4404 `host offline`.
  - `pub fn AllowList::subscribe(&self) -> tokio::sync::watch::Receiver<u64>`. The generation counter is bumped by `set`.
- Consumes: nothing new. R3 replaces `Limits::allow` with `Admission` (spec §7.4) and reuses this wake-up for token revocation.

- [ ] **Step 1: Write the failing tests.**
  - In the `route` unit test (:894), add:

    ```rust
    assert!(matches!(route("/v1/room", s), Some(Route::Control(r)) if r == room));
    assert!(matches!(route(&format!("/v1/room/{id}"), s), Some(Route::Data(r, i)) if r == room && i == id));
    assert!(matches!(route(&format!("/v1/dial/{room}"), None), Some(Route::Phone(r)) if r == room));
    assert!(matches!(route("/v1/room", None), Some(Route::BadId)));
    assert!(matches!(route("/v1/dial/", None), Some(Route::BadId)));
    ```

  - Add an async test using the file's existing in-process helpers (find the test that splices a host and a phone and reuse its setup):

    ```rust
    #[tokio::test]
    async fn a_reload_that_drops_a_room_closes_its_sockets_at_once() {
        // allow-list {room}; owner registers on /v1/room, dialer on /v1/dial/<room>, owner
        // dials /v1/room/<id>; one binary message each way proves the splice.
        // list.set([]) → within 1 s: control closed 4403, owner's data leg closed 4403, dialer
        // closed 4404. A second room still allowed is untouched (its control keeps pinging).
        // A new control for the dropped room is refused 4403.
    }
    ```

    Write it out completely, with a 2 s timeout on each expected close. Read close codes the way the existing tests do, via `CloseFrame.code`.
- [ ] **Step 2: Run them and check they fail**

Run: `cargo test -p dat-relay`
Expected: the route test fails (`None` for `/v1/room`), and the reload test times out waiting for the 4403.

- [ ] **Step 3: Implement.**
  - **Routes.** In `route`, the arms `["v1", "host"] | ["v1", "room"]`, `["v1", "phone", r] | ["v1", "dial", r]` (with `valid_id`), `["v1", "host", id] | ["v1", "room", id]`, and the `BadId` fallback for `["v1", "phone" | "dial", _]`.
  - **AllowList.**

    ```rust
    #[derive(Clone)]
    pub struct AllowList { rooms: Arc<RwLock<HashSet<String>>>, gen: Arc<watch::Sender<u64>> }
    pub fn set(&self, rooms: impl IntoIterator<Item = String>) {
        *self.rooms.write().unwrap_or_else(|e| e.into_inner()) = rooms.into_iter().collect();
        self.gen.send_modify(|g| *g += 1);
    }
    pub fn subscribe(&self) -> watch::Receiver<u64> { self.gen.subscribe() }
    ```

  - **Wake-ups.** Add a helper on `State` that returns a future resolving when `room` stops being allowed:

    ```rust
    /// Resolves once an allow-list reload drops `room`; never without an allow-list.
    async fn disallowed(&self, room: &str) {
        let Some(list) = &self.limits.allow else { return std::future::pending().await };
        let mut rx = list.subscribe();
        loop {
            if !list.allows(room) { return }
            if rx.changed().await.is_err() { return std::future::pending().await }
        }
    }
    ```

  - **Where it's used.**
    - In `control`'s `select!`, add a branch `_ = state.disallowed(&room) => { dropped = true; break }`. After the loop, remove the room as on "host gone" and close 4403 `room not allowed`.
    - In `phone`, race the wait loop and the whole splice against `state.disallowed(&room)`. On firing, close the dialer with 4404 `host offline` and the owner's data leg with 4403.
    - `splice` takes ownership of both sockets. Either pass it an extra `stop: impl Future<Output = ()>` and have it send those two close frames itself (through `finish`), or wrap the call in `select!` and close both halves after. Pick whichever keeps `splice`'s existing close handshake (`finish`) in use. Log `room dropped by reload` once per room.
  - **Unchanged.** Open relays (no allow-list) never wake: `disallowed` is pending forever.
  - **Docs.** Rewrite `docs/relay.md` in owner and dialer terms:
    - the path table from spec §6.4, old paths "kept forever";
    - "a room owner is a `dat remote serve` host or a worker connector";
    - SIGHUP now drops the sockets of removed rooms at once, which removes the "needs a restart" note at :35-36;
    - keep every operational instruction that exists today.
  - Un-ignore any `room.rs` test from Task 5 that waited on these aliases.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-relay` and `cargo test -p dat-remote --all-features`
Expected: PASS.

- [ ] **Step 5: Clippy and commit**

Run `cargo clippy -p dat-relay --all-targets -- -D warnings`, then commit `feat(relay): role-neutral path aliases and drop removed rooms on reload`.

---

### Task 7: final check

- [ ] Run the full verification list from Global Constraints, and `cargo test -p dat` once more.
- [ ] Run the dat-remote phone e2e 10 times: `for i in $(seq 10); do cargo test -p dat-remote --all-features --test relay -q || break; done`.
- [ ] Run `scripts/worker-loopback-e2e.sh` if docker is available. It exercises the git tunnel through `git-pipe`. If docker is missing, say so in the PR body.
- [ ] Update spec §10.4's registry table only if a row changed (none should in R0).

## Execution order and parallelism

- Task 1 (`crates/dat`) and Task 6 (`crates/relay`) are independent of everything else and can run in parallel.
- Tasks 2 → 3 → 4 → 5 run in sequence: they share `crates/remote` files.
- Task 5's new-path tests need Task 6.

## Follow-on plans (written after R0 merges, each in its own file)

- **R1** `2026-11-0x-worker-relay-1-connector.md`: spec §4, §5, §6.2, §6.3, §6.5, §8 (non-update rows), §10, §11. Protocol v3.
- **R2** `…-2-self-update.md`: spec §9 and the release CI changes. It must ship in the same release as R1.
- **R3** `…-3-org-service.md`: spec §7.3 to §7.5, `crates/org`, `Admission::Tokens`, `dat org`. It can run in parallel with R2.
