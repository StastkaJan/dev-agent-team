# Worker relay, Plan R0: groundwork

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Lay the groundwork for paired relay workers with no user-visible change. That means:
- the git `ext::` helper is renamed from `relay` to `git-pipe`;
- the worker protocol registry is pinned by a test;
- `crates/remote` gains a purpose-bound Noise prologue, a raw-stream wire part (`0x03`), a record store generic over its file name, and a reusable room-owner loop;
- `dat-relay` gains role-neutral path aliases, and an allow-list reload drops the sockets of removed rooms at once.

**Architecture:**
- R0 changes no protocol version and no on-disk format.
- Every new piece is one of two kinds:
  - an alias that keeps the old name working;
  - a parameter whose phone-side value reproduces today's behaviour (the empty prologue, `devices.json`, `/v1/host` and `/v1/phone`).
- Plans R1 (connector, pairing, `Transport::Paired`), R2 (self-update) and R3 (`dat-org`, hosted admission) build on these pieces (spec §14).

**Tech Stack:** Rust 2021, tokio, tokio-tungstenite 0.30, snow 0.10 (Noise), serde, clap.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R0 is §14's R0 row:

| Section | Covers |
|---|---|
| §10.4 | rename and registry |
| §5.1 | `Purpose` |
| §6.1 | `0x03` parts |
| §5.2, last paragraph | generic store |
| §4.2 step 4 | `room.rs` |
| §6.4, and §7.2's self-hosted revocation row | aliases and active drop |

## Global Constraints

- **No behaviour change for users.** Existing phones, `dat remote serve`, SSH workers and self-hosted relays work unchanged, with no re-pairing.
- **Existing tests pass with only mechanical edits.** An edit is mechanical when it renames an item (`Msg::Relay`, `relay_argv`, `with_relay_exe`, `pipe::relay`) or adds the new `Purpose` argument at a call site. Never add a parallel function just to avoid touching a test.
- **Wire spellings are frozen.**
  - `Msg::Pipe` serializes as `{"relay":{…}}` and also parses `{"pipe":{…}}`.
  - The phone's Noise prologue stays empty. In snow 0.10 an empty prologue equals none (`builder.rs`: `plog.unwrap_or(&[])`).
  - **The phone host keeps the old relay paths:** it dials `/v1/host` and `/v1/host/<id>`, and phones keep `/v1/phone/<room>`. So a phone host still works against a relay older than this change. This is a deliberate exception to spec §6.4's "new code uses the new paths". Only worker code (R1) uses `/v1/room` and `/v1/dial`.
- **The worker prologue** is exactly the ASCII bytes `dat-worker/1`.
- **Part `0x03`** carries 1 to 65 518 raw bytes (`MAX_PLAIN - 1`).
  - An empty `Frame::Stream` encodes to no parts.
  - The phone host and phone client treat a received `Frame::Stream` as a protocol error that ends that one connection.
- **The protocol registry** has these rows, and `VERSION` stays 2:

  | Row | State |
  |---|---|
  | 2 | implemented |
  | 3 | reserved for spec A R1 |
  | 4 | reserved for spec B B2b |

- **In code, "relay" names only `dat-relay`.** Two exceptions remain: the frozen JSON key `relay`, and `relay` as a hidden CLI alias of `git-pipe` for one release.
- **Commits:**
  - The subject is a conventional commit.
  - Write the message to a file, then run `git commit -F <file>` as its own Bash command. Never use a heredoc inside the commit command: a commit hook rejects it.
  - Check that the commit exists with `git log -1 --oneline`.
  - End every message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Test commands.** `cargo test` takes **one** name filter, and `dat` is a binary crate with no lib target. Filtered runs look like this:
  - `cargo test -p dat --bin dat worker::proto`;
  - `cargo test -p dat-remote --all-features wire::`;
  - `cargo test -p dat-remote --all-features --test remote`.

  A "fails" step means a compile error or failure **in the new test**, never a cargo argument error.
- **Verification at the end of each task, for the crates it touches:**
  - `cargo test -p dat-remote --all-features`;
  - `cargo test -p dat-relay`;
  - `cargo test -p dat`, which is slow: run it in Task 1 and in Task 7;
  - `cargo clippy -p <crate> --all-targets --all-features -- -D warnings`, for every touched crate;
  - `cargo check -p dat-app` (app/src-tauri) after Tasks 2, 3 and 5, because it consumes `dat-remote`.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` shows nothing you started.

---

### Task 1: rename the git pipe and pin the protocol registry (spec §10.4)

**Files:**
- Modify: `crates/dat/src/worker/proto.rs` (`Msg::Relay` :104-110, wire test :267)
- Modify: `crates/dat/src/worker/pipe.rs` (`relay` :28-35, module doc :1-4)
- Modify: `crates/dat/src/worker/tunnel.rs` (`relay_argv` :36-40, module doc :1-6, test :241-243)
- Modify: `crates/dat/src/worker/daemon.rs` (`relay_exe`, `relays`, `relay_session`, the `Msg::Relay` match :582, comments :68, :120, :138, :142, :1220-1221, tests :2101-2115)
- Modify: `crates/dat/src/worker/remote.rs`. This is the laptop half of the tunnel:
  - `relay_exe` field :448, :480;
  - `with_relay_exe` :497-498;
  - `relay_argv` :1051;
  - `Msg::Relay` decode :1087;
  - the "relay: …" error strings :1078-1088;
  - tests :2287, :2352 (`relay_sock`), :2384, :2516, :2558, :2668.
- Modify: `crates/dat/src/flow.rs:4624` (`.with_relay_exe` in a test helper)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd::Relay` :266-271, dispatch :435, :449-451, :563)
- Test: `crates/dat/tests/worker_cli.rs:138` (the hidden-commands assertion)

**Interfaces:**
- Produces:
  - `proto::Msg::Pipe { id: String, git_protocol: String }`;
  - `pipe::git_pipe(socket: &Path, id: &str) -> Result<()>`;
  - `tunnel::pipe_argv(exe: &Path, socket: &Path, id: &str) -> Vec<String>`, which returns `[exe, "worker", "git-pipe", "--socket", socket, "--id", id]`;
  - `RemoteExecutor::with_pipe_exe(self, exe: PathBuf) -> Self`, and the field `pipe_exe`;
  - daemon fields `pipe_exe` and `pipes`, and the method `pipe_session`.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing tests.**
  - In `proto.rs`'s test module, replace the `Msg::Relay` wire assertion at :267 with the test below. The registry is test-only on purpose: `dat` is a binary crate, so a non-test `pub const` used only by a test fails `clippy -D warnings` with `dead_code`.

    ```rust
    #[test]
    fn the_git_pipe_keeps_its_relay_wire_spelling() {
        wire(&Msg::Pipe { id: "t".into(), git_protocol: "version=2".into() }, r#"{"relay":{"id":"t","git_protocol":"version=2"}}"#);
        let parsed: Msg = serde_json::from_str(r#"{"pipe":{"id":"t"}}"#).unwrap();
        assert_eq!(parsed, Msg::Pipe { id: "t".into(), git_protocol: String::new() });
    }

    /// The worker protocol registry, mirrored from relay spec §10.4. A plan that changes the
    /// wire takes the next free row here (and in the spec) in the same change, and marks it
    /// Implemented when it sets VERSION.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Row { Implemented, Reserved }
    const REGISTRY: &[(u32, Row)] = &[
        (2, Row::Implemented), // blobs, ChangedFiles, detached prepare_worktree
        (3, Row::Reserved),    // spec A R1: via principal, op owner, forbidden:, updating:, admin
        (4, Row::Reserved),    // spec B B2b: content_have/put, JobSpec.skills, content_missing:
    ];

    #[test]
    fn the_protocol_registry_is_unique_and_matches_version() {
        let mut seen = std::collections::HashSet::new();
        assert!(REGISTRY.iter().all(|(v, _)| seen.insert(*v)), "versions are allocated once");
        let top = REGISTRY.iter().filter(|(_, r)| *r == Row::Implemented).map(|(v, _)| *v).max();
        assert_eq!(top, Some(VERSION), "VERSION is the highest implemented row (spec §10.4)");
    }
    ```

  - In `tunnel.rs` tests, change the assertion to this:

    ```rust
    assert_eq!(pipe_argv(Path::new("/bin/dat"), Path::new("/s.sock"), "t1"), ["/bin/dat", "worker", "git-pipe", "--socket", "/s.sock", "--id", "t1"]);
    ```

  - In `main.rs`, add a `#[cfg(test)] mod tests` if none exists, with:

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

  - In `crates/dat/tests/worker_cli.rs` near :138 (the test that checks hidden worker commands stay out of `--help`), also assert that `git-pipe` isn't listed.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::proto`
Expected: compile errors naming `Msg::Pipe`, `pipe_argv` and `WorkerCmd::GitPipe`.

- [ ] **Step 3: Implement.**
  - **`proto.rs`.** Replace the variant:

    ```rust
    /// First line from `dat worker git-pipe`: which tunnel it is. `git_protocol` forwards
    /// `GIT_PROTOCOL` if git sets it; for `ext::` it doesn't, so tunnels speak protocol v0.
    /// The wire key stays `relay` (spec §10.4): old and new helpers and daemons meet in both
    /// directions during an update.
    #[serde(rename = "relay", alias = "pipe")]
    Pipe {
        id: String,
        #[serde(default)]
        git_protocol: String,
    },
    ```

  - **`pipe.rs`.** Rename `relay` to `git_pipe`, and make the context string `"git-pipe: connect {}"`. Rewrite the module doc to name `dat worker git-pipe`.
  - **`tunnel.rs`.** Rename `relay_argv` to `pipe_argv` and have it emit `"git-pipe"`. Update the module doc.
  - **`daemon.rs`.** Rename `relay_exe` to `pipe_exe`, `relays` to `pipes`, and `relay_session` to `pipe_session`. Match `Msg::Pipe`. Update the listed comments, and the parameter names of `serve`, `spawn` and `spawn_reporting`.
  - **`remote.rs`.**
    - Rename `relay_exe` to `pipe_exe` and `with_relay_exe` to `with_pipe_exe`. Call `pipe_argv` and decode `Msg::Pipe`.
    - Error strings: `"git-pipe: no header"` and `"git-pipe: unexpected header {header:?}"`.
    - In `ensure!`, the message becomes `"git-pipe for tunnel {got:?}, expected {id}"`.
    - In tests, rename `relay_sock` to `pipe_sock`.
  - **`flow.rs:4624`.** Change it to `.with_pipe_exe(…)`.
  - **`main.rs`.**

    ```rust
    /// git ext:: transport helper: pipes git's protocol into a dat tunnel socket. `relay` is
    /// its pre-rename name, kept for one release: ext:: URLs built by a running daemon name it
    /// (spec §10.4).
    #[command(name = "git-pipe", alias = "relay", hide = true)]
    GitPipe {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        id: String,
    },
    ```

    Update the three match sites. The early dispatch calls `worker::pipe::git_pipe(socket, id)`.
  - **Check the leftovers.** Run `grep -rn -i 'relay' crates/dat/src/worker crates/dat/src/flow.rs crates/dat/src/main.rs`. Every remaining hit must be one of these:
    - the serde rename;
    - the clap alias;
    - a comment that explains them;
    - the phone's `dat remote relay` command and `remote_cli` (those name the network relay, which is correct).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat`
Expected: PASS. This includes the daemon's tunnel tests and the laptop-side fetch-back tests in `remote.rs` (both tunnel directions).

- [ ] **Step 5: Clippy, then commit**

Run `cargo clippy -p dat --all-targets -- -D warnings`. Commit `refactor(worker): rename the git ext helper to git-pipe and pin the protocol registry`.

---

### Task 2: purpose-bound Noise prologue (spec §5.1)

**Files:**
- Modify: `crates/remote/src/noise.rs` (`builder` :269, `connect_ik` :300, `connect_ik_at` :305, `connect_pair` :324, `accept` :358, tests)
- Modify: `crates/remote/src/client.rs` (:109, :125)
- Modify: `crates/remote/src/server/mod.rs` (:939)
- Modify: `crates/remote/tests/remote.rs` (:38, :726, :760: `connect_ik`/`connect_ik_at` callers)
- Run `grep -rn 'connect_ik\|noise::accept\|accept(' crates/remote app/src-tauri` for any other caller.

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
  /// Unchanged signature: decodes the phone PairCode, then connect_pair_keys(.., Purpose::Phone).
  pub async fn connect_pair<L: Link>(link: L, me: &Keypair, code: &PairCode) -> Result<Secure<L>>;
  pub async fn accept<L: Link>(link: L, me: &Keypair, purpose: Purpose, check: …, psk: …) -> Result<Accepted<L>>;
  ```

- R1's worker pairing uses `connect_pair_keys(…, Purpose::Worker)`, because its code is not a phone `PairCode`.

- [ ] **Step 1: Write the failing tests** in `noise.rs` tests. Copy how the existing tests share keys and spawn the responder (:425-435, :490-500).
  - With mismatched purposes, IK always fails on the responder first. msg1's encrypted static key is authenticated against a hash that includes the prologue. The client then sees the link close ("closed during handshake").
  - XXpsk3 with mismatched purposes fails on the initiator at msg2, before msg3.
  - Every await is bounded by a 5 s timeout, so a hang fails instead of stalling the suite.

  ```rust
  const T: std::time::Duration = std::time::Duration::from_secs(5);

  #[test]
  fn purposes_have_fixed_prologues() {
      assert_eq!(Purpose::Phone.prologue(), b"");
      assert_eq!(Purpose::Worker.prologue(), b"dat-worker/1");
  }

  #[tokio::test]
  async fn ik_never_completes_across_purposes() {
      for (client, server) in [(Purpose::Phone, Purpose::Worker), (Purpose::Worker, Purpose::Phone)] {
          let (host, phone) = (Keypair::generate(), Keypair::generate());
          let (c, s) = pipe();
          let pk = phone.public.clone();
          let srv = tokio::spawn({
              let host = host.clone();
              async move { accept(s, &host, server, only(pk), || None).await.is_err() }
          });
          let cl = tokio::time::timeout(T, connect_ik(c, &phone, &host.public, client)).await.unwrap();
          assert!(cl.is_err(), "{client:?} client vs {server:?} host: client must fail");
          assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap(), "{client:?} vs {server:?}: host must fail");
      }
  }

  #[tokio::test]
  async fn pairing_never_completes_across_purposes() {
      for (client, server) in [(Purpose::Phone, Purpose::Worker), (Purpose::Worker, Purpose::Phone)] {
          let (host, laptop) = (Keypair::generate(), Keypair::generate());
          let secret = random32();
          let (c, s) = pipe();
          let srv = tokio::spawn({
              let host = host.clone();
              async move { accept(s, &host, server, nobody, || Some(secret)).await.is_err() }
          });
          let key: [u8; 32] = host.public.clone().try_into().unwrap();
          let cl = tokio::time::timeout(T, connect_pair_keys(c, &laptop, &key, &secret, client)).await.unwrap();
          assert!(cl.is_err(), "{client:?} vs {server:?}");
          assert!(tokio::time::timeout(T, srv).await.unwrap().unwrap());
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

  If `Keypair` isn't `Clone`, share it the way the existing tests do (an `Arc`, or a second `Keypair` from the same private bytes), and keep the assertions.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat-remote --all-features noise::`
Expected: compile errors (`Purpose` is missing, and calls have the wrong number of arguments).

- [ ] **Step 3: Implement.**
  - Change the builder to take the purpose. snow 0.10's `Builder::prologue` returns `Result`, hence the `map_err`:

    ```rust
    fn builder<'a>(pattern: &str, me: &'a Keypair, purpose: Purpose) -> Result<snow::Builder<'a>> {
        snow::Builder::new(pattern.parse().map_err(se)?)
            .prologue(purpose.prologue()).map_err(se)?
            .local_private_key(&me.private)
            .map_err(se)
    }
    ```

  - Thread `purpose` through `connect_ik_at`, `accept` (both the IK and the XXpsk3 builder) and the new `connect_pair_keys`.
  - Move `connect_pair`'s body into `connect_pair_keys`. `connect_pair` keeps decoding the `PairCode` (`key32`, "bad pairing code") and calls `connect_pair_keys(…, Purpose::Phone)`. Keep the "host key differs from the pairing code" check before msg3.
  - Every existing caller passes `Purpose::Phone`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`, then `cargo check -p dat-app`.
Expected: PASS.

- [ ] **Step 5: Clippy, then commit**

Run `cargo clippy -p dat-remote --all-targets --all-features -- -D warnings`. Commit `feat(remote): bind Noise handshakes to a purpose prologue`.

---

### Task 3: the `0x03` stream part (spec §6.1)

**Files:**
- Modify: `crates/remote/src/wire.rs`
- Modify: `crates/remote/src/server/mod.rs` (the device loop's frame match near :1300)
- Modify: `crates/remote/src/client.rs` (the receive loop's frame match near :387)
- Modify: any other exhaustive `match` on `Frame`. Find them with `grep -rn 'Frame::Term' crates app/src-tauri`; `frames.rs:121` only builds one.
- Test: `crates/remote/src/wire.rs`, `crates/remote/tests/remote.rs` (host side), `crates/remote/src/client.rs` tests (:495-530, client side)

**Interfaces:**
- Produces:
  - `Frame::Stream(Vec<u8>)`;
  - `pub const MAX_STREAM: usize = MAX_PLAIN - 1;` (65 518);
  - `wire::encode(&Frame::Stream(b))` returns `ceil(len / MAX_STREAM)` parts, each `[0x03, …]`;
  - `Reassembler::push` returns `Ok(Some(Frame::Stream(rest)))` for a `0x03` part with at least 1 byte, and `Err("empty stream part")` for a bare `[0x03]`.
- R1's connector and `worker/paired.rs` carry RPC bytes with this. R0 adds the encoding, and makes the phone paths refuse it.

- [ ] **Step 1: Write the failing tests.**
  - In `wire.rs` tests:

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

  - **Host side,** in `crates/remote/tests/remote.rs`. Use `start` (:16) and `raw` (:37), and use `an_unknown_message_is_skipped_not_fatal` (:824) as the template. Pair two devices with distinct keys, each opening a `raw` connection.
    1. Device A sends `Frame::Stream(vec![1])`.
    2. Within a 5 s timeout, A's next `recv()` is `Ok(None)` or `Err`. It must not hang, and it must not answer.
    3. Then device B makes one ordinary call and gets its normal reply.
  - **Client side,** in `client.rs` tests. Reuse the fake host of the tests at :495-530: the fake host sends a `Frame::Stream(vec![1])` to the client. Within 5 s, the client's connection ends, and the client goes to its reconnecting or closed state exactly as on a protocol error today. Assert that through whatever status the existing tests observe.
- [ ] **Step 2: Run the tests and check they fail**

Run each separately: `cargo test -p dat-remote --all-features wire::`, `cargo test -p dat-remote --all-features --test remote`, `cargo test -p dat-remote --all-features client::`.
Expected: compile errors first. Once the variant exists, the host and client tests fail or time out.

- [ ] **Step 3: Implement.**
  - **`encode`:** `Frame::Stream(b) => b.chunks(MAX_STREAM).map(|c| { let mut p = Vec::with_capacity(c.len() + 1); p.push(0x03); p.extend_from_slice(c); p }).collect()`.
  - **`push`:** `0x03 if rest.is_empty() => Err("empty stream part".into())`, then `0x03 => Ok(Some(Frame::Stream(rest.to_vec())))`.
  - **Module doc:** a kind table (`0x00`/`0x01` JSON, `0x02` terminal, `0x03` raw stream).
  - **Phone host device loop and phone client receive loop:** handle `Frame::Stream(_)` as an error that ends that connection, logged as "unexpected stream frame". Never ignore it silently.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`, then `cargo check -p dat-app`.
Expected: PASS.

- [ ] **Step 5: Clippy, then commit**

Commit `feat(remote): add a raw stream wire part (0x03)`.

---

### Task 4: generic record store (spec §5.2, last paragraph)

**Files:**
- Modify: `crates/remote/src/server/store.rs`

**Interfaces:**
- Produces, in `dat_remote::server::store` (behind the `server` feature, which `crates/dat` enables):

  ```rust
  pub const DEVICES: &str = "devices.json";
  /// A list of paired keys in `dir/<file>` (devices.json for phones, controllers.json for a
  /// worker's controllers), under the directory's store.lock.
  #[derive(Clone, Copy, Debug)]
  pub struct Records<'a> { pub dir: &'a Path, pub file: &'static str }
  impl Records<'_> {
      pub fn list(&self) -> Result<Vec<Device>>;
      pub fn add(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device>;        // takes the lock
      pub fn add_locked(&self, name: &str, pubkey: &[u8], now: i64) -> Result<Device>; // caller holds lock(dir)
      pub fn remove(&self, name: &str) -> Result<bool>;
      pub fn touch(&self, pubkey: &[u8], now: i64, stamp: Stamp) -> Result<()>;
  }
  pub fn lock(dir: &Path) -> Result<std::fs::File>;            // was pub(crate)
  pub fn write_atomic(path: &Path, body: &[u8]) -> Result<()>; // was pub(crate)
  ```

- `devices`, `add_device`, `remove_device`, `touch_device` and `consume_pairing` keep their signatures, and delegate to `Records { dir, file: DEVICES }`.
- R1 uses `Records { dir: <root>/data/worker, file: "controllers.json" }`, plus `lock` and `write_atomic` for its own pairing file. It doesn't use `open_pairing`, which builds a phone `PairCode`.

- [ ] **Step 1: Write the failing test** in `store.rs` tests:

```rust
#[test]
fn records_are_kept_per_file_in_one_directory() {
    let d = tempfile::tempdir().unwrap();
    let phones = Records { dir: d.path(), file: DEVICES };
    let ctl = Records { dir: d.path(), file: "controllers.json" };
    ctl.add("laptop", &[7; 32], 5).unwrap();
    assert!(phones.list().unwrap().is_empty(), "controllers never show up as phones");
    assert!(devices(d.path()).unwrap().is_empty());
    assert_eq!(ctl.list().unwrap()[0].name, "laptop");
    ctl.touch(&[7; 32], 9, [1; 12]).unwrap();
    assert_eq!(ctl.list().unwrap()[0].last_seen, Some(9));
    assert!(ctl.remove("laptop").unwrap());
    assert!(d.path().join("controllers.json").exists());
    assert!(!d.path().join(DEVICES).exists());
}
```

- [ ] **Step 2: Run the test and check it fails**

Run: `cargo test -p dat-remote --all-features store::`
Expected: a compile error (`Records` is missing).

- [ ] **Step 3: Implement.**
  - Move the bodies of `devices`, `add_unlocked`, `remove_device`, `touch_device` and `save_devices` into `Records` methods that use `self.dir.join(self.file)`.
  - The free functions delegate to them.
  - Make `lock` and `write_atomic` `pub`.
  - `consume_pairing` stays on `DEVICES`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`
Expected: PASS, with the existing store tests unchanged.

- [ ] **Step 5: Clippy, then commit**

Commit `refactor(remote): make the paired-key store generic over its file`.

---

### Task 5: reusable room owner loop, `room.rs` (spec §4.2 step 4)

**Do Task 6 first:** this task's tests dial the new `/v1/room` and `/v1/dial` paths.

**Files:**
- Create: `crates/remote/src/room.rs`
- Modify: `crates/remote/src/lib.rs`. Add `pub mod room;`. It isn't feature-gated: it needs only tokio, tokio-tungstenite and serde_json, all base dependencies.
- Modify: `crates/remote/src/server/mod.rs`. These move out of it:
  - `struct Relay` and `Relay::dial` :102-122;
  - `RelayState` and `ControlEnd` :595-630;
  - `relay_loop`, `relay_id` and `relay_control` :631-767;
  - the `RELAY_BACKOFF_*`, `RELAY_DIAL_TIMEOUT` and close-code constants that only these use;
  - `ticker` (:566), which moves or is copied if the server still uses it.

  `offer`, the per-room gate and the server's log file stay.
- Test: unit tests in `room.rs` against an in-process `dat_relay::run`. `dat-relay` is already a dev-dependency of `dat-remote`, and `crates/relay/tests/relay.rs:20-131` shows how to start one and build secrets.

**Interfaces:**
- Produces:

  ```rust
  /// Which relay paths a room owner uses. The phone host keeps the old family, so it works
  /// against relays older than the aliases; worker connectors use the new one (spec §6.4).
  #[derive(Clone, Copy, Debug)]
  pub struct Paths { pub control: &'static str, pub data_prefix: &'static str }
  pub const HOST_PATHS: Paths = Paths { control: "/v1/host", data_prefix: "/v1/host/" };
  pub const ROOM_PATHS: Paths = Paths { control: "/v1/room", data_prefix: "/v1/room/" };

  /// What the owner loop reports; the caller formats and de-duplicates it.
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub enum Event {
      /// The relay registered the room (it pinged right after the upgrade).
      Connected,
      /// The control socket ended without a close frame (error, EOF, silence); `registered`
      /// says whether the relay had registered the room first.
      Ended { registered: bool, why: String },
      /// The relay closed the control socket with a close frame; `registered` says whether
      /// it had registered the room first.
      Closed { code: u16, reason: String, registered: bool },
      /// The dial or upgrade failed.
      Unreachable(String),
  }

  pub struct Owner {
      pub url: String,                       // no trailing slash
      pub headers: Vec<(String, String)>,    // X-Dat-Relay-Secret now; Authorization in R3
      pub paths: Paths,
      pub ping_every: Duration,
      pub idle_after: Duration,
      pub write_timeout: Duration,
      pub backoff_first: Duration,           // phone host: 1 s
      pub backoff_max: Duration,             // phone host: 30 s
      /// Close codes that mean "configuration error": retried at backoff_max at once
      /// (phone host: 4400, 4403, 4409; R3 adds 4402, 4411, 4412).
      pub slow_codes: Vec<u16>,
  }
  pub type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
  impl Owner {
      /// Dial the data socket for an announced connection (10 s limit), same headers.
      pub async fn dial_data(&self, id: &str) -> anyhow::Result<Ws>;
      /// Keep the control socket up until the future is dropped. Backoff starts at
      /// backoff_first, doubles to backoff_max, and resets only after a stable session
      /// (registered and lasted ping_every). `incoming(id)` for each announced connection.
      pub async fn run(&self, incoming: impl FnMut(String), event: impl FnMut(Event));
  }
  /// `{"incoming":"<22-char base64url id>"}` → the id (was relay_id).
  pub fn connection_id(text: &str) -> Option<String>;
  ```

- **The phone server.** `Server::relay(url, secret)` keeps storing only the URL and secret. **`run()` builds the `Owner`** from the final `self.tuning`, because tests call `keepalive()` and `write_timeout()` after `relay()` (`tests/relay.rs` `serve_secret`). The fields:
  - `paths: HOST_PATHS`;
  - `headers: vec![(RELAY_SECRET_HEADER.into(), secret)]`;
  - backoff 1 s and 30 s;
  - `slow_codes: vec![4400, 4403, 4409]`.

  The server maps each `Event` to today's exact log lines through its existing state-change filter (`RelayState`, which stays in the server):

  | Event | Log line |
  |---|---|
  | `Connected` | "relay connected" |
  | `Closed { code: 4409, .. }` | "relay: another host took this room over" |
  | `Closed { code: 4400, .. }` | "relay refused the host secret: run dat remote relay init again?" |
  | `Closed { code: 4403, .. }` | the `--allow-room` text |
  | other `Closed`, `registered: true` | "relay lost: {code} {reason}" |
  | other `Closed`, `registered: false` | "relay refused: {code} {reason}" |
  | `Ended { registered: true, why }` | "relay lost: {why}" |
  | `Ended { registered: false, why }` | "relay refused: {why}" |
  | `Unreachable(e)` | "relay unreachable: {e}" |

  The data dial for `Arrival::Relay` uses `owner.dial_data(&id)`, still inside the server's existing `timeout_at(deadline, …)`: one `HANDSHAKE_TIMEOUT` covers the dial and the handshake, so a relayed handshake holds its gate no longer than today.
- R1's connector reports `Event`s in `dat worker connector relay show` and the status, without parsing log text.

- [ ] **Step 1: Write the failing tests** in `room.rs`. Start a relay with `dat_relay::run` on a `127.0.0.1:0` listener and default `Limits`. Write these helpers in the test module:
  - `secret()`: 43 chars, base64url, no padding, of 32 random bytes;
  - `owner(addr, secret, paths)`, with fast tuning: `ping_every` 100 ms, `idle_after` 1 s, `write_timeout` 1 s, backoff 50 ms → 200 ms, and `slow_codes` `[4400, 4403, 4409]`;
  - `spawn_owner(owner: Arc<Owner>) -> (JoinHandle<()>, UnboundedReceiver<String> /*ids*/, UnboundedReceiver<(Instant, Event)>)`. `wait_for` below matches on `.1`.
  - `start_relay() -> (SocketAddr, JoinHandle<()>)`: bind `127.0.0.1:0`, spawn `dat_relay::run(vec![listener], Limits::default())`.
  - `next_binary(ws) -> Vec<u8>`: the next `Message::Binary` within 5 s, skipping pings and pongs.

  Tests abort **and await** every spawned task at the end (`h.abort(); let _ = h.await;`), since dropping a `JoinHandle` detaches it. Every receive has a 5 s timeout.

  ```rust
  async fn wait_for(ev: &mut UnboundedReceiver<(Instant, Event)>, want: impl Fn(&Event) -> bool) -> Event {
      loop {
          let (_, e) = tokio::time::timeout(Duration::from_secs(5), ev.recv()).await.expect("event in time").expect("owner alive");
          if want(&e) { return e }
      }
  }

  /// Registration first, then dial: a dial before registration is upgraded and then closed
  /// 4404 by the relay, so "the dial succeeded" proves nothing.
  async fn an_owner_takes_a_dialer_on(paths: Paths, dial_path: &str) {
      let (addr, relay) = start_relay().await;
      let s = secret();
      let room = dat_relay::room_of_secret(&s).unwrap();
      let owner = std::sync::Arc::new(owner(addr, &s, paths));
      let (run, mut ids, mut ev) = spawn_owner(owner.clone());
      wait_for(&mut ev, |e| *e == Event::Connected).await;
      let (mut dialer, _) = tokio_tungstenite::connect_async(format!("ws://{addr}{dial_path}{room}")).await.unwrap();
      let id = tokio::time::timeout(Duration::from_secs(5), ids.recv()).await.unwrap().unwrap();
      let mut data = owner.dial_data(&id).await.unwrap();
      dialer.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
      assert_eq!(next_binary(&mut data).await, vec![1, 2, 3]);
      data.send(Message::Binary(vec![4].into())).await.unwrap();
      assert_eq!(next_binary(&mut dialer).await, vec![4]);
      for h in [run, relay] { h.abort(); let _ = h.await; }
  }

  #[tokio::test]
  async fn an_owner_on_the_new_paths_takes_a_dialer() { an_owner_takes_a_dialer_on(ROOM_PATHS, "/v1/dial/").await }

  #[tokio::test]
  async fn an_owner_on_the_old_paths_still_works() { an_owner_takes_a_dialer_on(HOST_PATHS, "/v1/phone/").await }

  #[tokio::test]
  async fn a_taken_over_room_is_retried_at_the_slowest_pace() {
      // Owner A registers; owner B (same secret) registers and replaces A (4409). Keep B alive.
      // With backoff_max 200 ms, A reports Closed { code: 4409, .. } at least twice within 3 s (it keeps
      // retrying and keeps being replaced or replacing B: count only A's events), and never
      // retries faster than backoff_max: the gap between A's consecutive 4409 events
      // is ≥ 150 ms.
  }
  ```

  - Write `a_taken_over_room_is_retried_at_the_slowest_pace` out completely from its comment. Use the `Instant`s that `spawn_owner` records.
  - Add a unit test in `server/mod.rs` for the server's `RelayState` filter, driven by `Event`s: the same `Closed { code: 4409, .. }` twice logs once; `Connected` and then `Closed { code: 4409, .. }` again logs again.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat-remote --all-features room::`
Expected: compile errors.

- [ ] **Step 3: Implement.** Move the code verbatim first, then generalize:
  - `Relay::dial(path)` becomes `Owner::dial(path)`, which sends `self.headers`.
  - `relay_loop` becomes `Owner::run`, using `backoff_first`, `backoff_max` and `slow_codes`.
  - `relay_control` takes `&Owner` for the tuning, plus the `incoming` closure.
  - `ControlEnd` becomes private to `room.rs`. The loop emits `Event`s instead of log lines.

  Keep the doc comments: they explain the backoff-reset rule and why the secret is never logged.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat-remote --all-features`, then `cargo check -p dat-app`.
Expected: PASS. `tests/relay.rs` drives the phone host through a real relay, and its tests stay unchanged, including the exact log lines it waits for.

- [ ] **Step 5: Clippy, then commit**

Commit `refactor(remote): move the relay room owner loop into a reusable room module`.

---

### Task 6: `dat-relay` path aliases and active drop on reload (spec §6.4, §7.2)

**Files:**
- Modify: `crates/relay/src/lib.rs`:
  - module doc :1-16;
  - `AllowList` :85-113;
  - `route` :304-322 and its unit test :894-910;
  - the `Route::Data` arm :433-444;
  - `control` :467-544;
  - `phone` :558-650;
  - `splice` :754 and `finish` :827.
- Modify: `crates/relay/src/main.rs`. The SIGHUP reload at :83-95 needs no code change; only its effect is new.
- Modify: `docs/relay.md`, rewritten in owner and dialer terms.
- Test: `crates/relay/tests/relay.rs`, which reuses its helpers `start`, `dial`, `dial_host`, `host`, `closed`, `incoming`, `next_data` and `pair` (:20-131).

**Interfaces:**
- Produces:
  - **New routes:** `GET /v1/room` (control), `GET /v1/room/<id>` (data) and `GET /v1/dial/<room>` (dialer). They reach exactly the code the old paths reach, and the old paths stay.
  - **`AllowList::set` wakes every live socket.** A socket whose room is no longer allowed is closed at once:
    - control sockets, and owner data sockets, with 4403 `room not allowed`;
    - dialers, waiting or spliced, with 4404 `host offline`.
  - `pub fn AllowList::subscribe(&self) -> tokio::sync::watch::Receiver<u64>`.
- Consumes: nothing new. R3 generalizes `disallowed` to `Admission` (spec §7.4) for token revocation.

- [ ] **Step 1: Write the failing tests.**
  - In the `route` unit test (:894), with `let id = "AAAAAAAAAAAAAAAAAAAAAA";`:

    ```rust
    assert!(matches!(route("/v1/room", s), Some(Route::Control(r)) if r == room));
    assert!(matches!(route(&format!("/v1/room/{id}"), s), Some(Route::Data(r, i)) if r == room && i == id));
    assert!(matches!(route(&format!("/v1/dial/{room}"), None), Some(Route::Phone(r)) if r == room));
    assert!(matches!(route("/v1/room", None), Some(Route::BadId)));
    assert!(matches!(route("/v1/dial/x", None), Some(Route::BadId)));
    ```

  - In `crates/relay/tests/relay.rs`, add the integration tests below. Build the limits with an `AllowList` and keep a clone of it to call `set`. Use **`max_rooms: 1`** where a test must prove that a dropped room's entry is gone. A new control for a disallowed room is refused 4403 at admission whether or not the old entry remains, so that refusal proves nothing about removal. With one room slot, a control for another allowed room registers only once the dropped room's entry has been removed; otherwise it gets 4429. Every expected close goes through `closed()` with a 2 s timeout, and every test uses a fresh relay.
    1. **`a_reload_closes_a_spliced_pair_and_the_control_of_a_dropped_room`.**
       - Use the default `max_rooms`. Start with the allow-list {A, B}.
       - Room A has a control, a dialer on `/v1/dial/<A>`, the owner's data leg on `/v1/room/<id>`, and one binary message each way.
       - Room B has a control only.
       - Then `set([B])`. Expect A's control to close 4403, A's data leg 4403, and A's dialer 4404.
       - Then room B still works: a new dialer on `/v1/dial/<B>` produces an `incoming` on B's control.
    2. **`a_reload_removes_the_room_and_closes_a_waiting_dialer`.**
       - Use `max_rooms: 1` and the allow-list {A, B}.
       - A's control is up, and a dialer is waiting with no data leg yet.
       - After `set([B])`, the dialer closes 4404 and A's control 4403.
       - Then a control for B registers: it receives the registration ping and isn't closed 4429. That proves A's entry was removed.
    3. **`a_late_data_socket_of_a_dropped_room_is_refused_4403`.** A dialer gets announced, so read the `incoming` id. Call `set([])`, then dial the data socket with that id: it closes 4403.
    4. **`a_reload_that_races_a_handoff_closes_both_legs_with_codes`.**
       - Make the handoff and the reload ready together: send the data socket's upgrade, and call `set([])` without awaiting in between.
       - Use a fresh relay and a fresh room for each of 20 runs.
       - Each run ends with the dialer closed 4404 and the data leg closed 4403. No leg may end without a close frame: `closed()` returns a code, never `None`.
       - This test is probabilistic: it shows that all paths agree on close codes, but it isn't guaranteed to hit the buffered-handoff state. Step 3's unit test only pins tokio's oneshot behaviour, which the cleanup relies on. The buffered-handoff cleanup itself (close the recovered owner leg with 4403) has **no deterministic test**. That is a known gap, accepted for R0, and code review covers it.
    5. **`a_dropped_handoff_does_not_hold_the_dialer`.**
       - The owner's data leg is announced and handed off, and the owner then never reads or answers a close frame. Make it a raw TCP client that completes the upgrade, then stops reading.
       - Call `set([])`. The dialer receives 4404 within 1 s. Its close must not wait for the owner's close handshake, which is bounded at 2 s per side.
       - If the handoff landed in the splice instead of the wait loop, the `splice` stop arm must give the same result, because `finish` joins both legs.

    **Known gap, waived for R0:** no test covers a control write blocked by an owner that stopped reading.
    - The state is reachable: dialers can come and go repeatedly, so the announcements add up. The idle check runs in the same loop as the awaited send, so it can't interrupt it, and the send then waits out `WRITE_TIMEOUT` (10 s).
    - The interruptible sends in Step 3 are what makes revocation prompt in that state; they are required, not optional.
    - A reliable test would need a controllable sink in place of a real socket, which the relay's `Ws` type doesn't allow without a refactor. Leave a comment at the wrapped sends that names this gap.
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat-relay`
Expected: the route test fails (`None` for `/v1/room`), and the integration tests fail on the new paths or time out waiting for 4403.

- [ ] **Step 3: Implement.**
  - **Routes.** Add the arms `["v1", "host"] | ["v1", "room"]`, `["v1", "phone", r] | ["v1", "dial", r]` (with `valid_id`), `["v1", "host", id] | ["v1", "room", id]`, and the `BadId` fallback `["v1", "phone" | "dial", _]`. Update the module doc's path list to name both families.
  - **AllowList.** Keep `Clone` and `Debug`, because `Limits` derives `Debug`. Write `Default` by hand. Rewrite `set`'s doc comment, which today says registered hosts stay until they reconnect.

    ```rust
    #[derive(Clone, Debug)]
    pub struct AllowList { rooms: Arc<RwLock<HashSet<String>>>, gen: Arc<watch::Sender<u64>> }
    impl Default for AllowList { fn default() -> Self { AllowList::new([]) } }
    impl AllowList {
        pub fn new(rooms: impl IntoIterator<Item = String>) -> AllowList {
            AllowList { rooms: Arc::new(RwLock::new(rooms.into_iter().collect())), gen: Arc::new(watch::channel(0).0) }
        }
        /// Replace the list; every socket of a room no longer listed is closed at once.
        pub fn set(&self, rooms: impl IntoIterator<Item = String>) {
            *self.rooms.write().unwrap_or_else(|e| e.into_inner()) = rooms.into_iter().collect();
            self.gen.send_modify(|g| *g += 1);
        }
        pub fn subscribe(&self) -> watch::Receiver<u64> { self.gen.subscribe() }
    }
    ```

  - **The wake-up future,** on `State`:

    ```rust
    /// Resolves once an allow-list reload drops `room`; never without an allow-list.
    /// It checks before it waits, and that order matters: a socket that starts after the
    /// reload (a handoff that landed just before it) is stopped on its first poll.
    /// A quick drop-and-restore between two polls drops nothing.
    async fn disallowed(&self, room: &str) {
        let Some(list) = &self.limits.allow else { return std::future::pending().await };
        let mut rx = list.subscribe();
        loop {
            if !list.allows(room) { return }
            if rx.changed().await.is_err() { return std::future::pending().await }
        }
    }
    ```

  - **`control`.**
    - Add a `select!` arm `_ = state.disallowed(&room) => { dropped = true; break }`.
    - The two awaited sends inside the arms (the `incoming` announcement and the ping) must also be interruptible. Wrap each one:

      ```rust
      tokio::select! { ok = send(&mut ws, m) => ok, _ = state.disallowed(&room) => { dropped = true; false } }
      ```

    - After the loop, when `dropped`, remove the room only if `gen` matches, as on "host gone", so a newer owner is never evicted. Then log `room dropped by reload`, once, from the control task only. Close with 4403 `room not allowed` through the existing `close()`, whose wait is bounded by `CLOSE_TIMEOUT_EACH`.
    - Removing the room drops its pending senders. Waiting dialers then see `HostGone` and close 4404, as today.
  - **The `Route::Data` arm.**
    - First, `if !state.allowed(&room) { return close(ws, CLOSE_FORBIDDEN, "room not allowed").await }`.
    - When the pending lookup finds no entry, check `state.allowed(&room)` **again** before choosing the code. A reload between the first check and the lookup may have removed the entry. Use 4403 when the room is no longer allowed, and otherwise 4404 `unknown connection` as today.
    - On `tx.send` failing with `Err(h)`, close `h.ws` with 4403 when the room is no longer allowed, and otherwise with 4404 `phone gone` as today.
  - **`phone`'s wait loop.** Add an arm `_ = state.disallowed(&room) => break Waited::Dropped`. On `Waited::Dropped`:
    1. Under the rooms lock, remove this id from the room's `pending`, if the room still exists.
    2. Call `rx.close()`.
    3. `let buffered = take_buffered(&mut rx);`, where:

       ```rust
       /// After `rx.close()`: a handoff sent before the close, but not yet received.
       fn take_buffered<T>(rx: &mut oneshot::Receiver<T>) -> Option<T> { rx.try_recv().ok() }
       ```

    4. Close the dialer (4404 `host offline`) and any buffered owner leg (4403 `room not allowed`) **concurrently**: `tokio::join!(close(ws, …), async { if let Some(h) = buffered { close(h.ws, …).await } })`. Each `close` waits up to `CLOSE_TIMEOUT_EACH` for its peer, so closing them one after the other would let the owner delay the dialer's 4404.
    5. Add a unit test in `lib.rs`, `buffered_handoff_is_taken_after_close`. Send on a `oneshot` channel, then call `rx.close()`: `take_buffered` returns the value. Close with nothing sent: it returns `None`.
  - **`splice`.** Add a parameter `stop: impl Future<Output = ()>`, passed `state.disallowed(&room)` from `phone`. Add a `select!` arm on it inside `splice` that ends the pair with the frame for 4404 `host offline` to the dialer leg (`a`) and 4403 `room not allowed` to the owner's data leg (`b`). Send them through the existing `finish` join, so the close handshake stays bounded. **Don't cancel the splice from outside:** it owns both sockets, and cancelling drops them without any close frame. The forwarding of the dialer's early messages to the owner, which happens before the pump loop, must race `stop` too: `stop` is pinned once and polled by both the early-message send and the loop. Otherwise a reload against a slow owner waits out the early sends.
  - **Unchanged:** an open relay (no allow-list) never wakes, because `disallowed` is pending forever.
- [ ] **Step 4: Rewrite `docs/relay.md`** in owner and dialer terms:
  - the path table from spec §6.4, with the old paths "kept forever";
  - "a room owner is a `dat remote serve` host (old paths) or a worker connector (new paths)";
  - SIGHUP drops the sockets of removed rooms at once, which replaces the "needs a restart" note at :35-36;
  - a warning: a rooms file that is truncated or empty when SIGHUP arrives drops every room. Write the file atomically (temp file, then rename) before the signal.

  Keep every operational instruction that exists today.
- [ ] **Step 5: Run the tests**

Run: `cargo test -p dat-relay`, then `cargo test -p dat-remote --all-features --test relay`.
Expected: PASS. The phone relay tests are unchanged.

- [ ] **Step 6: Clippy, then commit**

Run `cargo clippy -p dat-relay --all-targets -- -D warnings`. Commit `feat(relay): role-neutral path aliases and drop removed rooms on reload`.

---

### Task 7: final check

- [ ] Run the full verification list from Global Constraints. Run `cargo test -p dat` once more.
- [ ] Loop the phone relay e2e 10 times: `for i in $(seq 10); do cargo test -p dat-remote --all-features --test relay -q || break; done`.
- [ ] Loop the new relay tests 10 times: `for i in $(seq 10); do cargo test -p dat-relay -q || break; done`.
- [ ] Run `scripts/worker-loopback-e2e.sh` if docker is available. It exercises the git tunnel through `git-pipe` in both directions. If docker is missing, say so in the PR body.
- [ ] Check `pgrep -a sleep` for leftovers.

## Execution order and parallelism

- Task 1 (`crates/dat`) and Task 6 (`crates/relay`) are independent and can run in parallel.
- Tasks 2 → 3 → 4 → 5 run in sequence, because they share `crates/remote` files.
- Task 5 starts after Task 6 merges into the branch.

## Follow-on plans (written after R0, each in its own file)

| Plan | File | Covers |
|---|---|---|
| R1 | `…-worker-relay-1-connector.md` | Spec §4, §5, §6.2, §6.3, §6.5, the non-update rows of §8, §10 and §11. Protocol v3. |
| R2 | `…-worker-relay-2-self-update.md` | Spec §9 and the release CI. It ships in the same release as R1. |
| R3 | `…-worker-relay-3-org-service.md` | Spec §7.3 to §7.5: `crates/org`, `Admission::Tokens` and `dat org`. It can run in parallel with R2. |
