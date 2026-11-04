# Worker relay, Plan R1a: the daemon speaks protocol 3

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make `dat worker daemon` ready for paired laptops, with no change for SSH workers beyond the protocol number:
- a second socket, `data/worker/connector.sock`, which is the only place a `via` preamble or an `admin` line is taken;
- a principal per session (`key:<sha256 of the laptop key>` from the preamble, or today's `hello.client` for SSH), which owns ops, blobs, boxes and jobs;
- per-op authorization (spec §5.3's table) with stable `forbidden:` refusals;
- `admin` requests: `cancel_principal`, and the drain flag whose `start` refusal is `updating: <version>, waiting for <N> jobs`;
- size-scaled transfer deadlines and slot waits on `key:` sessions (spec §6.2);
- protocol `VERSION` 3, registry row 3 implemented.

**Architecture:**
- Everything here is in `crates/dat/src/worker/` on the worker's side. Nothing connects to `connector.sock` yet except tests; Plan R1b's connector is its client.
- The daemon learns who a session is only from the socket it came in on and its first line. `daemon.sock` (SSH through `dat worker rpc`, loopback tests) behaves as today. `connector.sock` sessions start with `{"via":…}` (then `hello`) or `{"admin":…}`.
- On-disk owner strings of SSH sessions don't change, so records a v2 daemon wrote still match their laptop. Paired principals are written `key:<64 hex>`, which an SSH `hello.client` may never be.

**Tech Stack:** Rust 2021, tokio, serde, `sha2` (already a dependency of `dat`).

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R1a covers the daemon half of §14's R1 row:

| Section | Covers |
|---|---|
| §4.1, §4.3 first bullet | `connector.sock` (0600), the daemon's second socket |
| §5.1 "Key identity" | `key:<SHA-256 hex of the full key>` |
| §5.3 | preamble rules, principals, SSH owners unchanged, op `owner`, the per-op table, `admin`, the `updating:` row |
| §6.2 "Absolute transfer deadlines", "Slot waits" | daemon-side scaling on `key:` sessions |
| §9.4 step 3, first two bullets | the daemon's drain flag (in memory, per admin session), `{"running": N}`, `if_idle` grants; used by R2 |
| §10.4 | `VERSION` 3, registry row 3 implemented |
| §12 Unit | the preamble, principals, the per-op table, SSH compatibility, the `updating:` refusal at the daemon, slot waits |

**Depends on:** R0 (merged on this branch, f6118d0..4df2448). Plans R1b (connector), R1c (laptop) and R1d (app) build on this one.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | `connector.sock` takes only `via` or `admin` as a first line. A bare `hello` or the git pipe's `{"relay":…}` there is refused. | The spec says what the socket is for, not what else it refuses. The git pipe always uses `daemon.sock` (`tunnel::pipe_argv` is given `socket_path`, `daemon.rs:1346`), and a session without a preamble on `connector.sock` would be a principal nobody chose. |
| 2 | An admin session may send several admin lines. Replies are `{"ok":…}` or `{"error":…}`. A drain answers `{"drained":true}` when its flag is set and pushes `{"running":N}` at once and at each change. | §9.4 names `{"running": N}` and `{"drained": true}`; R2's connector keeps one admin session for drains and `cancel_principal`, so one request per session would make it reconnect for each. |
| 3 | A `start` whose id exists is answered as a dedupe (after the ownership check) even while drained; only creating a new op is refused `updating:`. | §9.4 lets a compatible laptop "follow and cancel its ops" during a drain. `RemoteExecutor::resume_job` resumes a running agent op by sending `start` with no arguments (`remote.rs:1397-1400`); refusing it would park a run whose op the drain waits on. Two new ops that only **read** what an admitted op left are admitted too: a `blob_get` whose target op exists and `may_touch` allows, and `upload_pack` (the fetch-back of a run branch). Refusing them would make the laptop treat a finished agent op's spilled result, or its checkpoint, as "no op was created" and run the stage again (review C1). |
| 4 | The drain's count is every live op (`Daemon::live`), and the refusal text says "job"/"jobs" by that count. | Step 4 of §9.4 needs "no op runs", not only "no agent job runs"; a running `reap` or `sync_code` must also finish before a restart. |
| 5 | A drain request is `{"drain": {"to": "<version>", "if_idle": bool}}`; `to` is the text after `updating:`. | The refusal must name the version (§5.3), and only the requester knows it. |
| 6 | The chunk rule "the tunnel's op must belong to the principal" is enforced by the existing session binding (`Tunnel::op_session`, `daemon.rs:78`). No owner is read per chunk. | A tunnel is created by its op's own session, and a session has one principal, so the binding implies the rule. A test pins it (Task 3). |
| 7 | A slot's lifetime also counts `FILES_WAIT` for its first chunk, since the receive deadline starts at the first chunk (`daemon.rs:1450`). | Without it a waiter can time out while the holder is still legally waiting for its first chunk. |
| 8 | The scaling rate is 64 KiB/s in release builds and 256 KiB/s under `cfg(test)`. | It keeps the integration test of a scaled upload under 10 s while the formula is pinned at the real rate by a unit test. |
| 9 | Where `forbidden:` appears: a `start` gets `Started { status: "error: forbidden: …" }`; a `follow` gets `Result { err: "forbidden: …" }`; a `cancel` gets `Error("cancel <id>: forbidden: …")`; a `blob_get` fails its op with `forbidden: …`. | Each is the reply the laptop already waits on for that message (`remote.rs:788`, `:812`), so R1c can map it without new plumbing. |
| 10 | `cancel_principal` also ends every daemon session of that principal, and snapshots and cancels under the drain lock that `start` holds until its op is in `live`. No deny list is kept. | Lines already in a revoked session's buffer could otherwise create an op after the snapshot (review I8). Ending the sessions stops them; a new `via` for the key can only come from the connector, which refuses a key no longer in `controllers.json`, so a deny list would only block a legitimate re-pairing of the same laptop. |
| 11 | A revoked principal's boxes, worktrees, job dirs and staged files stay owned by its `key:` until the 24 h abandonment and the hourly cleanups take what they cover; nothing reassigns them. | Spec §5.5 cancels only running ops. Reassigning another key's worktrees to a new controller is a policy the spec doesn't make; the owner can remove them on the worker. A stated limit. |
| 12 | The "an SSH session can't claim a `key:` principal" rule is protocol-level: it stops `dat worker rpc` from naming one. `connector.sock` is 0600 for the same Unix user an SSH login gets, so a shell on the worker can write any `via` line. | Worth saying in the daemon's module doc so nobody later treats it as a security boundary against the worker's own user (who already runs the worker). |

## Left to later plans

- **R1b:** the connector, the only process that writes `via` lines, and that sends `cancel_principal` for `pair --replace`, `unpair` and `controllers rm`.
- **R1c:** the laptop's mapping of `forbidden:` and `updating:` to typed errors (§6.5).
- **R2:** whoever sends `drain` (the connector's update attempts, `setup --local`'s `drain {if_idle}` that stops instead of waiting); the on-disk `applying` gate read inside `ops.create` (§9.4 step 3, third bullet); `release` in the hello reply (§9.4 step 4).

## Global Constraints

- **SSH workers are unchanged** except that both ends must speak protocol 3. Every existing daemon, remote and flow test passes with only mechanical edits: a new field in a struct literal (`owner: None`, `paired: false`), or `connector_socket_path` where a test needs it.
- **On-disk formats change only additively.** `ops/<id>/meta.json` gains `owner`, skipped when absent. Box owner files, job `.owner` files and blob `.meta` owners keep the raw `hello.client` for SSH sessions.
- **Wire spellings:**
  - `{"via":{"principal":"key:<64 hex>","controller":"<name>"}}`;
  - `{"admin":{"cancel_principal":"key:<64 hex>"}}` and `{"admin":{"drain":{"to":"<version>","if_idle":<bool>}}}`;
  - `{"running":N}`, `{"drained":true}`;
  - refusal prefixes `forbidden:` and `updating:`, exactly.
- **A principal** is `key:` followed by exactly 64 lowercase hex digits: the SHA-256 of the laptop's whole 32-byte public key. The 8-byte `noise::fingerprint` is never compared.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes the attribute. `dat` is a binary crate, so an unused `pub` item warns.
- **Commits:**
  - The subject is a conventional commit.
  - Write the message to a file with the Write tool, then run `git commit -F <file>` as its own Bash command. Never use a heredoc inside the commit command: a commit hook rejects it.
  - Check that the commit exists with `git log -1 --oneline`.
  - End every message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Test commands.** `cargo test` takes **one** name filter, and `dat` is a binary crate with no lib target:
  - `cargo test -p dat --bin dat worker::daemon`;
  - `cargo test -p dat --bin dat worker::proto`;
  - `cargo test -p dat --bin dat worker::ops`.

  A "fails" step means a compile error or failure **in the new test**, never a cargo argument error.
- **Clippy.** `cargo clippy -p dat -- -D warnings` already fails on 47 pre-existing rustc-1.96 lints, so for `dat` only changed lines must be clean:
  - before Task 1, record the baseline: `cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r1a-clippy-base.txt`;
  - after each task, run the same command into `/tmp/r1a-clippy-now.txt` and `diff /tmp/r1a-clippy-base.txt /tmp/r1a-clippy-now.txt`. Every added line is yours to fix.
- **Verification at the end of each task:** `cargo test -p dat --bin dat worker::`, then the clippy diff. Run the whole `cargo test -p dat` (slow) in Tasks 1, 3 and 6.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

---

### Task 1: protocol 3 on the wire, and op owners on disk (spec §10.4, §5.3)

**Files:**
- Modify: `crates/dat/src/worker/proto.rs` (`VERSION` :11-13, `Msg` :62-124, the registry :281-298, the stray `assert_eq!(VERSION, 2)` in `blob_refs_check_their_fields` :357)
- Modify: `crates/dat/src/worker/ops.rs` (`Meta` :51-61, test helper `meta` :338-340)
- Modify: `crates/dat/src/worker/daemon.rs` (`Meta` literals :693, :2312, :2356)
- Modify: `docs/superpowers/specs/2026-11-03-worker-relay-design.md` (§10.4 table row `| 3 | reserved |` → `| 3 | implemented |`, line 1394)

**Interfaces:**
- Produces, in `worker::proto`:

  ```rust
  pub const VERSION: u32 = 3;
  /// A refusal that is an escalation, never a retry (spec §5.3).
  pub const FORBIDDEN: &str = "forbidden:";
  /// A `start` refused while the daemon drains for an update (spec §5.3): a wait.
  pub const UPDATING: &str = "updating:";
  pub enum Msg {
      // … existing variants …
      /// First line of a paired session on connector.sock, written by the connector only.
      Via { principal: String, controller: String },
      /// A local admin request on connector.sock, without a preamble (spec §5.3).
      Admin(Value),
      /// Pushed on an admin session holding or waiting for a drain: live ops now.
      Running(u64),
      /// The drain flag of this admin session is set.
      Drained(bool),
  }
  /// `key:` + SHA-256 hex of the full public key.
  pub fn key_principal(pubkey: &[u8]) -> String;
  /// Exactly `key:` + 64 lowercase hex digits.
  pub fn is_key_principal(s: &str) -> bool;
  /// `updating: <to>, waiting for <n> job(s)`.
  pub fn updating_text(to: &str, n: usize) -> String;
  ```

- Produces, in `worker::ops`: `Meta.owner: Option<String>`, `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing tests.**
  - In `proto.rs` tests, change the registry row to `(3, Row::Implemented), // spec A R1: …` (keep the comment), delete the line `assert_eq!(VERSION, 2);` at :357, and add:

    ```rust
    #[test]
    fn v3_adds_the_preamble_admin_and_drain_messages() {
        let p = format!("key:{}", "ab".repeat(32));
        wire(&Msg::Via { principal: p.clone(), controller: "laptop".into() },
            &format!(r#"{{"via":{{"principal":"{p}","controller":"laptop"}}}}"#));
        wire(&Msg::Admin(json!({"cancel_principal": p})), &format!(r#"{{"admin":{{"cancel_principal":"{p}"}}}}"#));
        wire(&Msg::Admin(json!({"drain": {"to": "0.1.0-alpha.7", "if_idle": true}})),
            r#"{"admin":{"drain":{"to":"0.1.0-alpha.7","if_idle":true}}}"#);
        wire(&Msg::Running(2), r#"{"running":2}"#);
        wire(&Msg::Drained(true), r#"{"drained":true}"#);
        assert_eq!(VERSION, 3);
    }

    #[test]
    fn key_principals_are_exactly_key_and_64_lowercase_hex() {
        let k = format!("key:{}", "a".repeat(64));
        assert!(is_key_principal(&k));
        for bad in [format!("key:{}", "A".repeat(64)), format!("key:{}", "a".repeat(63)), format!("key:{}", "a".repeat(65)),
                    format!(" key:{}", "a".repeat(64)), "key:/home/alice/dat".to_string(), "key:".to_string()] {
            assert!(!is_key_principal(&bad), "{bad}");
        }
        assert_eq!(key_principal(&[7u8; 32]), format!("key:{}", sha256_hex(&[7u8; 32])));
        assert!(is_key_principal(&key_principal(&[7u8; 32])));
    }

    #[test]
    fn principals_hash_the_whole_key_not_its_display_fingerprint() {
        let mut other = [1u8; 32];
        other[31] = 2;
        assert_eq!(dat_remote::noise::fingerprint(&[1u8; 32]), dat_remote::noise::fingerprint(&other));
        assert_ne!(key_principal(&[1u8; 32]), key_principal(&other));
    }

    #[test]
    fn refusal_prefixes_are_stable() {
        assert_eq!((FORBIDDEN, UPDATING), ("forbidden:", "updating:"));
        assert_eq!(updating_text("0.1.0-alpha.7", 1), "updating: 0.1.0-alpha.7, waiting for 1 job");
        assert_eq!(updating_text("0.1.0-alpha.7", 0), "updating: 0.1.0-alpha.7, waiting for 0 jobs");
        assert_eq!(updating_text("0.1.0-alpha.7", 3), "updating: 0.1.0-alpha.7, waiting for 3 jobs");
    }
    ```

  - In `ops.rs` tests:

    ```rust
    #[test]
    fn op_owners_are_additive_on_disk() {
        let v2: Meta = serde_json::from_str(r#"{"op":"agent_job","created":5,"job":"j","proxy_key":"k"}"#).unwrap();
        assert_eq!(v2.owner, None, "an op a v2 daemon wrote is an SSH op");
        let text = serde_json::to_string(&v2).unwrap();
        assert!(!text.contains("owner"), "SSH ops keep writing what v2 wrote: {text}");
        let paired = Meta { owner: Some(format!("key:{}", "a".repeat(64))), ..v2 };
        assert!(serde_json::to_string(&paired).unwrap().contains(r#""owner":"key:aaaa"#));
    }
    ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::proto`
Expected: compile errors naming `Msg::Via`, `key_principal`, `FORBIDDEN`, `Meta.owner`.

- [ ] **Step 3: Implement.**
  - **`proto.rs`.**
    - `VERSION = 3`, and extend its doc: `3: the connector's \`via\` principal, op owners, \`forbidden:\`, \`updating:\`, \`admin\` (relay spec §5.3).`
    - Add the four variants after `Capacity`. `Via` is a struct variant (`{"via":{…}}` with `rename_all = "snake_case"` already on the enum); `Admin(Value)`, `Running(u64)`, `Drained(bool)` are newtype variants like `Ping(u64)`.
    - `key_principal(pubkey) = format!("key:{}", sha256_hex(pubkey))`.
    - `is_key_principal(s)`: `s.strip_prefix("key:")` is 64 bytes, all `b'0'..=b'9' | b'a'..=b'f'`.
    - `updating_text(to, n)`: `format!("{UPDATING} {to}, waiting for {n} {}", if n == 1 { "job" } else { "jobs" })`.
    - Mark `key_principal`, `is_key_principal`, `updating_text`, `FORBIDDEN` and `UPDATING` `#[allow(dead_code)] // used by Tasks 2-4`.
  - **`ops.rs`.** Add to `Meta`, after `proxy_key`:

    ```rust
    /// Who may follow, cancel or reuse the op (relay spec §5.3): `key:<id>` for a paired
    /// session; absent for an SSH session, and so for every op a v2 daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    ```

    Add `owner: None` to the test helper `meta` (:339).
  - **`daemon.rs`.** Add `owner: None` to the three `Meta { … }` literals (:693 gets its real value in Task 3).
  - **The spec.** In §10.4's table change row 3's state to `implemented`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat`
Expected: PASS. SSH tests still pass: both test ends use `proto::VERSION`.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): protocol 3 messages, key principals and op owners`.

---

### Task 2: `connector.sock` and the first-line rules (spec §4.1, §5.3)

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs`:
  - `socket_path` :37-39 (add `connector_socket_path` beside it);
  - `Session` :41-53 (add `paired`);
  - `serve` :216-270 (bind the second listener);
  - `open_session` :537-547;
  - `session` :558-585;
  - `rpc_loop` :591 (its `Session` literal :616).
- Modify: `crates/dat/src/worker/testing.rs` (`Client` :280-337: new constructors)

**Interfaces:**
- Produces:

  ```rust
  /// The connector's door to this daemon (0600): `via` preambles and `admin` only (relay spec §4.1).
  pub fn connector_socket_path(root: &Path) -> PathBuf; // data/worker/connector.sock
  /// Which socket a session came in on.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  pub(crate) enum Door { Daemon, Connector }
  pub(crate) struct Session {
      pub id: u64,
      /// The principal: `key:<id>` for a paired session, `hello.client` for an SSH one.
      pub client: String,
      /// True for a `key:` principal (a connector.sock session with a preamble).
      pub paired: bool,
      // … tx, follows, status as today …
  }
  // testing.rs
  impl Client {
      /// connector.sock: `via` (controller "test-laptop"), then `hello` as `client`.
      pub async fn via_as(sock: &Path, principal: &str, client: &str) -> Client;
      pub async fn via(sock: &Path, principal: &str) -> Client; // client "test"
      /// connector.sock: an `admin` first line; no reply is read.
      pub async fn admin(sock: &Path, req: Value) -> Client;
  }
  ```

- Consumes: Task 1's `Msg::Via`, `Msg::Admin`, `is_key_principal`, `FORBIDDEN`.

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests. Add `fn key(n: u8) -> String { proto::key_principal(&[n; 32]) }` beside `up`.

  ```rust
  /// The first `Error` line, then the end of the session.
  async fn refused(c: &mut Client) -> String {
      let Some(Msg::Error(e)) = c.recv().await else { panic!("expected a refusal") };
      assert_eq!(c.recv().await, None, "the session is closed after {e}");
      e
  }

  #[tokio::test]
  async fn a_preamble_is_taken_only_first_and_only_on_connector_sock() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let (ssh, conn) = (socket_path(tmp.path()), connector_socket_path(tmp.path()));
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(&conn).unwrap().permissions().mode() & 0o777, 0o600);
      let mut c = Client::via(&conn, &key(1)).await;
      c.send(&Msg::Ping(1)).await;
      assert_eq!(c.recv().await, Some(Msg::Pong(1)), "via, then hello: a paired session");
      for first in [Msg::Via { principal: key(1), controller: "x".into() }, Msg::Admin(json!({"cancel_principal": key(1)}))] {
          let mut s = Client::connect(&ssh).await;
          s.send(&first).await;
          assert!(refused(&mut s).await.starts_with("forbidden:"), "{first:?} on daemon.sock");
      }
      for second in [Msg::Via { principal: key(2), controller: "y".into() }, Msg::Admin(json!({})),
                     Msg::Pipe { id: "t".into(), git_protocol: String::new() }] {
          let mut c = Client::connect(&conn).await;
          c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
          c.send(&second).await;
          assert!(refused(&mut c).await.contains("expected hello"), "{second:?} after a preamble");
      }
      let mut c = Client::connect(&conn).await;
      c.send(&Msg::Hello { version: proto::VERSION, client: "t".into() }).await;
      assert!(refused(&mut c).await.contains("via or admin"), "no bare hello on connector.sock");
      let mut c = Client::connect(&conn).await;
      c.send(&Msg::Via { principal: "key:short".into(), controller: "x".into() }).await;
      assert!(refused(&mut c).await.starts_with("forbidden:"), "a malformed principal");
  }

  #[tokio::test]
  async fn an_ssh_hello_cannot_name_a_paired_principal() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let mut s = Client::connect(&socket_path(tmp.path())).await;
      s.send(&Msg::Hello { version: proto::VERSION, client: key(1) }).await;
      assert!(refused(&mut s).await.starts_with("forbidden:"));
      // A laptop whose hostname is `key` is an ordinary SSH client.
      let mut ok = Client::hello_as(&socket_path(tmp.path()), "key:/home/alice/dat").await;
      ok.send(&Msg::Ping(2)).await;
      assert_eq!(ok.recv().await, Some(Msg::Pong(2)));
  }

  #[tokio::test]
  async fn a_paired_session_is_its_principal_whatever_its_hello_says() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let mut c = Client::via_as(&connector_socket_path(tmp.path()), &key(1), "laptop-a:/home/a/dat").await;
      c.run("g1", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await.unwrap();
      assert_eq!(std::fs::read_to_string(tmp.path().join("data/worker/owners/K-A")).unwrap(), key(1));
  }

  #[tokio::test]
  async fn a_preamble_without_hello_is_dropped_like_any_silent_session() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let mut c = Client::connect(&connector_socket_path(tmp.path())).await;
      c.send(&Msg::Via { principal: key(1), controller: "x".into() }).await;
      assert_eq!(c.recv().await, None, "closed after HELLO_TIMEOUT (1 s in tests)");
  }
  ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::daemon`
Expected: compile errors naming `connector_socket_path` and `Client::via`.

- [ ] **Step 3: Implement.**
  - **`serve`.** After binding `daemon.sock` (:241-244), bind `connector.sock` the same way: remove a stale file, `UnixListener::bind`, mode 0600. Spawn one accept loop per listener; each calls `d.clone().open_session(stream, Door::Daemon | Door::Connector)`. Factor the existing loop (:256-266) into `async fn accept_loop(d: Arc<Daemon>, l: UnixListener, door: Door)`. Keep both tasks in `Handle` under `#[cfg(test)]` so `Handle::kill` aborts both: change `accept: JoinHandle<()>` to `accept: Vec<JoinHandle<()>>`, and `kill` aborts each.
  - **`open_session(self, stream, door)`** passes `door` to `session`.
  - **`session(sid, stream, door)`.** Read the first line as today (:561-573). Then:

    ```rust
    let first = proto::decode(&first)?;
    match (door, first) {
        (Door::Daemon, Msg::Hello { client, .. }) if proto::is_key_principal(&client) =>
            refuse(r, w, format!("{} the client `key:…` names a paired laptop; an SSH session can't", proto::FORBIDDEN)).await,
        (Door::Daemon, Msg::Hello { version, client }) => self.hello(sid, version, client, false, r, w).await,
        (Door::Daemon, Msg::Pipe { id, git_protocol }) => self.pipe_session(id, git_protocol, r, w),
        (Door::Daemon, m @ (Msg::Via { .. } | Msg::Admin(_))) =>
            refuse(r, w, format!("{} {} is taken only on connector.sock", proto::FORBIDDEN, if matches!(m, Msg::Via { .. }) { "via" } else { "admin" })).await,
        (Door::Connector, Msg::Via { principal, .. }) if !proto::is_key_principal(&principal) =>
            refuse(r, w, format!("{} a preamble's principal is `key:` and 64 hex digits", proto::FORBIDDEN)).await,
        (Door::Connector, Msg::Via { principal, controller }) => {
            let second = /* read_line_capped within HELLO_TIMEOUT, as for the first line */;
            match second.map(|l| proto::decode(&l)) {
                Some(Ok(Msg::Hello { version, client })) => {
                    // The laptop chose `client` (up to LINE_MAX): log at most 200 chars of it.
                    let shown: String = client.chars().take(200).collect();
                    eprintln!("worker daemon: session {sid}: {controller} ({principal}); its hello names {shown:?}");
                    self.hello(sid, version, principal, true, r, w).await
                }
                _ => refuse(r, w, "rpc: expected hello after the connector's preamble".into()).await,
            }
        }
        (Door::Connector, Msg::Admin(req)) => self.admin_session(sid, req, r, w).await,
        (Door::Connector, _) => refuse(r, w, "rpc: connector.sock takes a via preamble or an admin request".into()).await,
        (Door::Daemon, other) => bail!("expected hello, got {other:?}"),
    }
    ```

    - `hello(sid, version, principal, paired, r, w)` is today's arm (:575-581): reply `{"version", "worker"}`, return on another version, else `rpc_loop(sid, principal, paired, r, w)`.
    - `refuse(r, w, text)` writes `Msg::Error(text)`, shuts the write half, and calls `drain(r)` (:478), so the peer reads the refusal before the close. It returns `Ok(())`.
    - The second line's timeout and `TooLong` handling copy the first line's (:561-573). A second line that is EOF ends the session quietly.
    - `admin_session` is a stub in this task: `refuse(r, w, "admin: not yet".into())`, marked `// Task 4`.
  - **`rpc_loop(sid, client, paired, r, w)`.** Set `paired` in the `Session` literal (:616).
  - **`testing.rs`.** `via_as` connects, sends `Msg::Via { principal, controller: "test-laptop".into() }`, then `Msg::Hello { version: proto::VERSION, client }`, and asserts the reply is `Msg::Ok(_)` as `hello_as` does. `admin` connects and sends `Msg::Admin(req)`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`
Expected: PASS, the four new tests and every existing worker test.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): connector.sock with the via preamble and per-session principals`.

---

### Task 3: per-op authorization (spec §5.3's table)

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs`:
  - `handle` :638-668 (`Follow`, `Cancel`);
  - `start` :671-724 (dedupe and the new `owner`);
  - `run_op`'s `blob_get` arm :1104-1117 (replace its comment, which says any session may read);
  - module doc :1-6 (owners are principals now).

**Interfaces:**
- Produces:

  ```rust
  /// Spec §5.3: between SSH sessions (and ops with no owner) anyone may, as before v3; a
  /// paired principal on either side needs an exact match.
  pub(crate) fn op_access(owner: Option<&str>, client: &str, paired: bool) -> bool;
  impl Daemon {
      /// `Ok(None)` when the op doesn't exist; `Ok(Some(false))` when `me` may not touch it.
      fn may_touch(&self, id: &str, me: &Session) -> Result<Option<bool>>;
  }
  ```

- Consumes: `Session.paired` and `client` (Task 2), `Meta.owner` and `FORBIDDEN` (Task 1).

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests.

  ```rust
  #[test]
  fn op_access_follows_the_table() {
      let (a, b) = (key(1), key(2));
      assert!(op_access(None, "laptop-a:/a", false), "ssh vs ssh: anyone, as before v3");
      assert!(op_access(Some(&a), &a, true), "key vs key: the same key");
      assert!(!op_access(Some(&a), &b, true), "key vs key: another key");
      assert!(!op_access(Some(&a), "laptop-a:/a", false), "a key's op vs an ssh session");
      assert!(!op_access(None, &a, true), "an ssh op vs a key session");
  }

  #[tokio::test]
  async fn a_paired_principal_owns_its_ops_and_nobody_else_steers_them() {
      let tmp = tempfile::tempdir().unwrap();
      let d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      let job = serde_json::to_value(fake_job(&["x"; 40], 100)).unwrap();
      a.send(&start("k1", "agent_job", job.clone())).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
      assert_eq!(d.daemon.ops.meta("k1").unwrap().owner.as_deref(), Some(key(1).as_str()));
      for (who, c) in [("another key", &mut b), ("an ssh session", &mut ssh)] {
          c.send(&start("k1", "agent_job", job.clone())).await;
          assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: forbidden:")), "{who}: start");
          c.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
          assert!(matches!(c.recv().await, Some(Msg::Result { id, err: Some(e), .. }) if id == "k1" && e.starts_with("forbidden:")), "{who}: follow");
          c.send(&Msg::Cancel { id: "k1".into() }).await;
          assert!(matches!(c.recv().await, Some(Msg::Error(e)) if e.contains("forbidden:")), "{who}: cancel");
          let e = c.run(&format!("bg-{}", who.len()), "blob_get", json!({"op": "k1"})).await.unwrap_err();
          assert!(e.starts_with("forbidden:"), "{who}: blob_get: {e}");
      }
      assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Running), "nobody else cancelled it");
      a.send(&Msg::Cancel { id: "k1".into() }).await;
      a.send(&Msg::Follow { id: "k1".into(), from_seq: 0 }).await;
      assert_eq!(a.follow_to_end("k1").await.1, Err("cancelled".into()), "its owner still can");
  }

  #[tokio::test]
  async fn ssh_sessions_keep_todays_rules_between_each_other() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let sock = socket_path(tmp.path());
      let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a:/a").await, Client::hello_as(&sock, "laptop-b:/b").await);
      let job = serde_json::to_value(fake_job(&["x"; 5], 0)).unwrap();
      a.send(&start("s1", "agent_job", job.clone())).await;
      a.recv().await;
      b.send(&start("s1", "agent_job", job)).await;
      assert!(matches!(b.recv().await, Some(Msg::Started { status, .. }) if !status.starts_with("error")), "deduplicated across ssh sessions");
      b.send(&Msg::Follow { id: "s1".into(), from_seq: 0 }).await;
      assert!(b.follow_to_end("s1").await.1.is_ok(), "followed from another ssh session");
  }

  #[tokio::test]
  async fn records_written_before_v3_still_match_their_ssh_laptop() {
      let tmp = tempfile::tempdir().unwrap();
      let root = tmp.path();
      // What a v2 daemon left: a finished op without `owner`, a box and a job owned by a raw hello.client.
      let laptop = "laptop-a:/home/a/dat";
      let op = root.join("data/worker/ops/old1");
      std::fs::create_dir_all(&op).unwrap();
      std::fs::write(op.join("meta.json"), r#"{"op":"git","created":1,"job":null,"proxy_key":null}"#).unwrap();
      std::fs::write(op.join("events.jsonl"), "").unwrap();
      std::fs::write(op.join("result"), r#"{"ok":"f00d"}"#).unwrap();
      std::fs::write(op.join("status"), "done").unwrap();
      std::fs::create_dir_all(root.join("data/worker/owners")).unwrap();
      std::fs::write(root.join("data/worker/owners/K-1"), laptop).unwrap();
      std::fs::create_dir_all(root.join("data/worktrees/K-1")).unwrap();
      std::fs::create_dir_all(root.join("data/jobs/job-1")).unwrap();
      std::fs::write(root.join("data/jobs/job-1/.owner"), laptop).unwrap();
      let _d = up(root).await;
      let mut ssh = Client::hello_as(&socket_path(root), laptop).await;
      ssh.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
      assert_eq!(ssh.follow_to_end("old1").await.1, Ok(json!("f00d")));
      ssh.run("g1", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap();
      ssh.run("j1", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap();
      // A paired principal can't follow, reuse or take over any of it.
      let mut k = Client::via(&connector_socket_path(root), &key(1)).await;
      k.send(&Msg::Follow { id: "old1".into(), from_seq: 0 }).await;
      assert!(matches!(k.recv().await, Some(Msg::Result { err: Some(e), .. }) if e.starts_with("forbidden:")));
      assert!(k.run("g2", "gate", gate_args(root, "K-1", "K-1", "vcs: local")).await.unwrap_err().contains("belongs to another laptop"));
      assert!(k.run("j2", "agent_job", serde_json::to_value(fake_job(&["x"], 0)).unwrap()).await.unwrap_err().contains("belongs to another laptop"));
  }

  /// Spec §5.3's `chunk` row: a tunnel takes chunks only from its op's session, and so only
  /// from that op's principal (decision 6).
  #[tokio::test]
  async fn another_principal_cannot_feed_a_paired_tunnel() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
      let r = crate::worker::proto::BlobRef::of("blobk", b"abc");
      a.send(&start("p1", "blob_put", serde_json::to_value(&r).unwrap())).await;
      files_asked_for(&mut a, "p1", "blob").await;
      b.send(&Msg::chunk("p1", 0, b"xyz")).await;
      assert!(matches!(b.recv().await, Some(Msg::Chunk { eof: true, .. })), "not b's tunnel: told to stop");
      a.send(&Msg::chunk("p1", 0, b"abc")).await;
      a.send(&Msg::chunk_eof("p1", 1)).await;
      assert!(a.follow_to_end("p1").await.1.is_ok(), "a's own bytes went through, b's never did");
  }
  ```

  `Client::run` follows to the result, so a `blob_get` refused before its tunnel opens ends with the op's error. Check `fake_job`'s job id: it is `"job-1"` (`testing.rs:32`), which the v2 fixture owns.
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat worker::daemon`
Expected: `op_access` doesn't compile; once stubbed, the integration tests fail on the start and follow assertions (today any session may follow).

- [ ] **Step 3: Implement.**
  - **`op_access`:**

    ```rust
    pub(crate) fn op_access(owner: Option<&str>, client: &str, paired: bool) -> bool {
        match owner {
            None => !paired,
            Some(o) => paired && o == client,
        }
    }
    ```

  - **`may_touch`:** `self.ops.status(id)?` is `None` → `Ok(None)`; else `Ok(Some(op_access(self.ops.meta(id)?.owner.as_deref(), &me.client, me.paired)))`. A meta that can't be read is an error, which callers report as they report a bad op today.
  - **`start`.** First, before the proxy key and `claim_job` (:675-692), and before Task 4's drain check:

    ```rust
    match self.may_touch(&id, me) {
        Ok(Some(true)) => return self.started(&id),
        Ok(Some(false)) => return Msg::Started { id, status: format!("error: {} op {} belongs to another laptop", proto::FORBIDDEN, id), seq: 0 },
        Ok(None) => {}
        Err(e) => return Msg::Started { id, status: format!("error: {e:#}"), seq: 0 },
    }
    ```

    Write `owner: me.paired.then(|| me.client.clone())` into the `Meta` (:693). When `ops.create` returns `Ok(false)` (a racing create), check `may_touch` again before answering `started`.
  - **`Follow`** in `handle`: before taking a follow permit, `match self.may_touch(&id, me)`: `Ok(Some(false))` → send `Msg::Result { id, ok: None, err: Some(format!("{} op {id} belongs to another laptop", proto::FORBIDDEN)) }` and return. `Ok(None)` and `Err` go on as today: `follow_inner` reports "unknown op".
  - **`Cancel`**: `Ok(Some(false))` → `Msg::Error(format!("cancel {id}: {} op {id} belongs to another laptop", proto::FORBIDDEN))`; else as today.
  - **`blob_get`**: after parsing `GetArgs`, `ensure!(self.may_touch(&g.op, &owner)? != Some(false), "{} op {} belongs to another laptop", proto::FORBIDDEN, g.op)`. Replace the comment at :1104-1105 with: `Only the op's owner, by spec §5.3's table (\`op_access\`).`
  - **Module doc** (:1-6): "each reaps only its own boxes" becomes "a session's principal (`key:<id>` from the connector's preamble, or an SSH laptop's `hello.client`) owns its ops, boxes, jobs and blobs (relay spec §5.3)", plus one sentence of decision 12: the `daemon.sock` refusals stop `dat worker rpc` from naming a `key:` principal, not a process of the worker's own user, which can open the 0600 `connector.sock`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat`
Expected: PASS, including `worker::remote` and `flow` tests (all SSH, all `op_access(None, _, false)`).

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): ops belong to their principal; forbidden: refusals`.

---

### Task 4: `admin`: `cancel_principal`, the drain flag and `updating:` (spec §5.3, §9.4 step 3)

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs`:
  - `Daemon` :133-170 (new fields), `serve`'s constructor :245-254;
  - `start` :671-724 (the drain check, under the drain lock);
  - the op task's end :717-719, `stop` :1517-1527 (report the live count);
  - `admin_session` (Task 2's stub);
  - `end_session` :549-556 (lift a drain with its session).

**Interfaces:**
- Produces (daemon-internal):

  ```rust
  #[derive(Default)]
  struct DrainState {
      /// The admin session whose drain is set, and the version its refusals name.
      held: Option<(u64, String)>,
      /// An `if_idle` drain waiting for no op to run.
      waiting: Option<(u64, String)>,
  }
  // in Daemon:
  drain: Mutex<DrainState>,          // lock order: drain, then live
  running: watch::Sender<usize>,     // `live.len()`, sent on every change
  ```

  Wire (see Global Constraints): `{"admin":{"cancel_principal":"key:…"}}` → `{"ok":{"cancelled":N}}`; `{"admin":{"drain":{"to":"…","if_idle":bool}}}` → pushes `{"running":N}` (at once and on change) and `{"drained":true}` when set.
- Consumes: Tasks 1-3.
- R2's connector and `setup --local` use exactly this wire.

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests.

  ```rust
  #[tokio::test]
  async fn cancel_principal_cancels_only_that_principals_running_ops() {
      let tmp = tempfile::tempdir().unwrap();
      let d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      // One job id per principal: `fake_job` always says "job-1", and a job id belongs to the
      // laptop that used it first (`claim_job`), so a shared id would fail the others at once.
      let long = |job: &str| serde_json::to_value(JobSpec { id: job.into(), ..fake_job(&["x"; 50], 100) }).unwrap();
      let (mut a, mut b) = (Client::via(&conn, &key(1)).await, Client::via(&conn, &key(2)).await);
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      for (c, id, job) in [(&mut a, "k1", "job-a"), (&mut b, "k2", "job-b"), (&mut ssh, "s1", "job-s")] {
          c.send(&start(id, "agent_job", long(job))).await;
          c.recv().await;
      }
      let mut admin = Client::admin(&conn, json!({"cancel_principal": key(1)})).await;
      assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"cancelled": 1}))));
      assert_eq!(d.daemon.ops.status("k1").unwrap(), Some(Status::Cancelled));
      assert_eq!(d.daemon.ops.status("k2").unwrap(), Some(Status::Running));
      assert_eq!(d.daemon.ops.status("s1").unwrap(), Some(Status::Running));
      // The revoked principal's session was ended too: a start it still sends creates nothing.
      a.send(&start("k1-late", "agent_job", long("job-a2"))).await;
      assert!(!matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"), "its session is closed");
      assert!(!tmp.path().join("data/worker/ops/k1-late").exists());
      admin.send(&Msg::Admin(json!({"cancel_principal": "laptop-a"}))).await;
      assert!(matches!(admin.recv().await, Some(Msg::Error(e)) if e.contains("key:")), "only key principals are cancelled this way");
  }

  /// Decision 3: reads of what an admitted op left stay open during a drain.
  #[tokio::test]
  async fn a_drain_still_serves_the_result_blob_of_a_finished_op() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let mut a = Client::via(&conn, &key(1)).await;
      // A result over BLOB_INLINE_MAX is spilled to the op's result.blob.
      let wt = tmp.path().join("data/worktrees/K-1");
      std::fs::create_dir_all(&wt).unwrap();
      let big = a.run("g1", "git", json!({"wt": wt, "op": {"diff": {"base": crate::worker::testing::BIG_DIFF_BASE, "stat": false}}})).await.unwrap();
      assert!(proto::as_blob_result(&big).is_some(), "spilled");
      let mut admin = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
      assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
      let got = a.run("bg1", "blob_get", json!({"op": "g1"})).await;
      assert!(got.is_ok(), "blob_get of the caller's own op is admitted: {got:?}");
      let mut b = Client::via(&conn, &key(2)).await;
      let e = b.run("bg2", "blob_get", json!({"op": "g1"})).await.unwrap_err();
      assert!(e.starts_with("forbidden:"), "another principal is still refused: {e}");
      let e = a.run("bg3", "blob_get", json!({"op": "nope"})).await.unwrap_err();
      assert!(e.contains("updating:"), "a blob_get of no op is a new op like any other: {e}");
  }

  #[tokio::test]
  async fn a_drain_refuses_new_starts_with_updating_and_lifts_with_its_session() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let mut a = Client::via(&conn, &key(1)).await;
      a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
      a.recv().await;
      let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
      assert_eq!(admin.recv().await, Some(Msg::Drained(true)), "the needed mode sets its flag at once");
      assert_eq!(admin.recv().await, Some(Msg::Running(1)));
      let want = Msg::Started { id: "new1".into(), status: "error: updating: 0.1.0-alpha.7, waiting for 1 job".into(), seq: 0 };
      a.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert_eq!(a.recv().await, Some(want.clone()));
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("new1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert_eq!(ssh.recv().await, Some(want), "every session kind");
      assert!(!tmp.path().join("data/worker/ops/new1").exists(), "refused before the op exists: a retry with this id is safe");
      // The running op: a start of its own id is a dedupe, and it is followed to its end.
      a.send(&start("run1", "agent_job", Value::Null)).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
      a.send(&Msg::Follow { id: "run1".into(), from_seq: 0 }).await;
      assert!(a.follow_to_end("run1").await.1.is_ok());
      assert_eq!(admin.recv().await, Some(Msg::Running(0)));
      // The drain lasts as long as the session that set it.
      drop(admin);
      let mut n = 0;
      loop {
          n += 1;
          ssh.send(&start(&format!("after{n}"), "git", json!({"wt": "/x", "op": "head"}))).await;
          match ssh.recv().await {
              Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
              Some(Msg::Started { status, .. }) => { assert!(!status.contains("updating:"), "{status}"); break }
              other => panic!("{other:?}"),
          }
      }
  }

  #[tokio::test]
  async fn an_if_idle_drain_is_granted_the_moment_the_last_op_ends() {
      let tmp = tempfile::tempdir().unwrap();
      let d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let mut a = Client::via(&conn, &key(1)).await;
      a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 100)).unwrap())).await;
      a.recv().await;
      let mut admin = Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7", "if_idle": true}})).await;
      assert_eq!(admin.recv().await, Some(Msg::Running(1)), "busy: no grant yet");
      a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "optional mode: normal until granted");
      // run2's start and end push counts too, and a watch may coalesce them: read to the grant.
      let mut seen = vec![];
      while seen.last() != Some(&Msg::Drained(true)) {
          seen.push(admin.recv().await.expect("the admin session stays open"));
      }
      assert_eq!(&seen[seen.len() - 2..], &[Msg::Running(0), Msg::Drained(true)], "{seen:?}");
      assert_eq!(d.daemon.ops.status("run1").unwrap(), Some(Status::Done), "granted only once run1 ended");
      a.send(&start("run3", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating: 0.1.0-alpha.7, waiting for 0 jobs")));
  }

  #[tokio::test]
  async fn one_drain_at_a_time() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let conn = connector_socket_path(tmp.path());
      let mut first = Client::admin(&conn, json!({"drain": {"to": "x"}})).await;
      assert_eq!(first.recv().await, Some(Msg::Drained(true)));
      let mut second = Client::admin(&conn, json!({"drain": {"to": "y"}})).await;
      assert!(matches!(second.recv().await, Some(Msg::Error(e)) if e.contains("another admin session")));
  }
  ```

  `run2` (a `git` on `/x`) fails as an op ("not a worktree"), which doesn't matter: it was admitted, and it ends at once, so it doesn't delay the grant.
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat worker::daemon`
Expected: the four tests fail on Task 2's `admin: not yet` refusal.

- [ ] **Step 3: Implement.**
  - **Fields.** `drain: Mutex<DrainState>` (std `Mutex`), `running: watch::Sender<usize>` (`watch::channel(0).0`).
  - **Report the count.** Wherever `live` changes, call `self.running.send_replace(live.len())` **while that `live` guard is still held**, in the same critical section as the change: in `start` after the insert (:721), in the op task after its `remove` (:717-719), and in `stop` (:1518). Two separate acquisitions would let a start's stale `1` overwrite an end's `0`, and an `if_idle` grant would wait for an unrelated op (review I1). `watch::Sender::send_replace` takes no lock of its own, so this keeps the lock order.
  - **`start`.** Right after Task 3's ownership check, take `let gate = self.drain.lock().unwrap();`. If `gate.held` is `Some((_, to))` and the op isn't a read (decision 3: `op == "upload_pack"`, or `op == "blob_get"` whose `args.op` names an op `may_touch` allows), return `Msg::Started { id, status: format!("error: {}", proto::updating_text(to, self.live.lock().unwrap().len())), seq: 0 }`. Otherwise keep `gate` until the op is in `live` (the end of the `Ok(true)` path), so an `if_idle` grant can't fall between the check and the insert. The existing early returns drop it.
  - **`admin_session(sid, first, r, w)`.** Like `rpc_loop`: a writer task fed by an `mpsc::Sender<Msg>`, registered in `sessions` so `end_session` aborts it. Handle `first`, then each further line, with `handle_admin(sid, req, &tx)`:
    - **`cancel_principal`.** Not `is_key_principal` → `Msg::Error("admin: cancel_principal takes a key: principal")`. Else (decision 10):
      1. end every session in `sessions` whose `Session` has `paired && client == p` (keep a `principals: Mutex<HashMap<u64, String>>` beside `sessions`, filled in `rpc_loop`, so `end_session` can be called by id);
      2. take the `drain` lock, so no `start` is between its check and its `live` insert;
      3. for each id in `live`, read `ops.meta(id)`; skip one that can't be read (log it); `self.cancel(id)` when `owner == Some(p)`;
      4. reply `Msg::Ok(json!({"cancelled": n}))`.
    - **`drain {to, if_idle}`.** Deserialize into `struct DrainReq { to: String, #[serde(default)] if_idle: bool }`: a request without `if_idle` is the needed mode. `to` must be non-empty and at most 64 printable characters (it is echoed into refusals). Under `drain`: if another session holds or waits, `Msg::Error("admin: a drain is already held by another admin session")`. Needed mode: `held = Some((sid, to))`, push `Drained(true)`. `if_idle`: `waiting = Some((sid, to))`, then `try_grant(sid)`. Then spawn a watcher task (registered in `sessions` under `sid`): it pushes `Running(n)` for the current value and each change of `self.running.subscribe()`, and after each push, if this session waits, calls `try_grant(sid)` and pushes `Drained(true)` when it returns true.
    - **`try_grant(sid) -> bool`.** Under `drain`, then `live`: only when `waiting` is this session's and `live` is empty, move `waiting` into `held`.
    - Anything else: `Msg::Error("admin: unknown request")`.
  - **`end_session(id)`.** Under `drain`, clear `held` and `waiting` when their session is `id`. Log `worker daemon: drain lifted (its admin session ended)` when one was held.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`
Expected: PASS. Then loop the drain tests to catch races: `for i in $(seq 10); do cargo test -p dat --bin dat worker::daemon::tests::a_drain -q || break; done`, and the same for `an_if_idle_drain`.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): admin requests on connector.sock: cancel_principal and drain`.

---

### Task 5: size-scaled deadlines and slot waits on `key:` sessions (spec §6.2)

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs`:
  - constants :92-105 (`FILES_WAIT`, `FILES_DEADLINE`, `BLOB_DEADLINE`, slot counts);
  - `Daemon.files_slots`, `blob_slots` :157-162 and their construction :251-252;
  - `blob_put` :1093-1103;
  - `box_files` :1390-1416.

**Interfaces:**
- Produces (daemon-internal):

  ```rust
  /// Half the supported 1 Mbit/s floor (spec §6.2); 256 KiB/s in tests (decision 8).
  const SCALE_RATE: u64 = if cfg!(test) { 256 << 10 } else { 64 << 10 };
  /// Local finishing or staging after a receive, at most (spec §6.2's margin).
  const FINISH_MARGIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
  /// `max(base, base64 bytes of raw / rate)`.
  fn scaled_by(base: Duration, raw_bytes: u64, rate: u64) -> Duration;
  /// `scaled_by(base, raw, SCALE_RATE)` on a key: session; `base` on an SSH one.
  fn deadline_for(me: &Session, base: Duration, raw_bytes: u64) -> Duration;
  /// How long a slot can be held: the first-chunk wait, the receive, a box_files turn wait, the finish.
  fn slot_lifetime(receive: Duration, turn: bool) -> Duration;
  pub(crate) struct Slots { /* semaphore + holders' end times */ }
  impl Slots {
      pub(crate) fn new(n: usize) -> Arc<Slots>;
      /// SSH: waits `FILES_WAIT`. Paired: waits until the latest holder's end, at least `FILES_WAIT`.
      pub(crate) async fn acquire(self: &Arc<Self>, scaled: bool, lifetime: Duration) -> Option<SlotGuard>;
  }
  pub(crate) struct SlotGuard; // held: frees the permit and its holder entry when dropped
  ```

- Consumes: `Session.paired`.

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests.

  ```rust
  #[test]
  fn transfer_deadlines_scale_with_size_on_paired_sessions() {
      let rate = 64 << 10;
      let (blob, files) = (Duration::from_secs(600), Duration::from_secs(120));
      assert_eq!(scaled_by(blob, 1 << 20, rate), blob, "a 1 MiB blob keeps the LAN deadline");
      assert_eq!(scaled_by(blob, 256 << 20, rate).as_secs(), 5462, "a 256 MiB blob gets about 91 minutes");
      assert_eq!(scaled_by(files, 8 << 20, rate).as_secs(), 171, "an 8 MiB files: shipment");
      assert_eq!(slot_lifetime(blob, false), FILES_WAIT + blob + FINISH_MARGIN);
      assert_eq!(slot_lifetime(files, true), FILES_WAIT + files + FILES_DEADLINE + FINISH_MARGIN);
  }

  #[tokio::test]
  async fn a_paired_upload_waits_for_the_latest_holder_and_an_ssh_one_does_not() {
      let slots = Slots::new(1);
      let held = slots.acquire(false, Duration::from_secs(10)).await.unwrap();
      let t = tokio::time::Instant::now();
      assert!(slots.acquire(false, Duration::from_secs(1)).await.is_none(), "ssh: FILES_WAIT, then try again later");
      assert!(t.elapsed() >= FILES_WAIT && t.elapsed() < FILES_WAIT + Duration::from_secs(1));
      let s = slots.clone();
      let waiter = tokio::spawn(async move { s.acquire(true, Duration::from_secs(1)).await.is_some() });
      tokio::time::sleep(FILES_WAIT + Duration::from_millis(500)).await; // past the ssh bound
      drop(held);
      assert!(waiter.await.unwrap(), "the paired upload got the slot after FILES_WAIT");
  }

  #[tokio::test]
  async fn a_slow_paired_upload_outlives_the_lan_deadline() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let data: Vec<u8> = (0..(2u32 << 20)).map(|i| (i % 251) as u8).collect(); // 2 MiB: 10.7 s at 256 KiB/s
      let send_slowly = |mut c: Client, id: &'static str, blob: &'static str| {
          let data = data.clone();
          async move {
              let r = crate::worker::proto::BlobRef::of(blob, &data);
              c.send(&start(id, "blob_put", serde_json::to_value(&r).unwrap())).await;
              files_asked_for(&mut c, id, "blob").await;
              for (seq, piece) in data.chunks(256 << 10).enumerate() {
                  c.send(&Msg::chunk(id, seq as u64, piece)).await;
                  tokio::time::sleep(Duration::from_millis(800)).await; // 6.4 s in all, past BLOB_DEADLINE (5 s)
              }
              c.send(&Msg::chunk_eof(id, 8)).await;
              c.follow_to_end(id).await.1
          }
      };
      let paired = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
      let ssh = Client::hello(&socket_path(tmp.path())).await;
      let (p, s) = tokio::join!(send_slowly(paired, "up1", "blob-p"), send_slowly(ssh, "up2", "blob-s"));
      assert!(p.is_ok(), "{p:?}");
      assert!(s.unwrap_err().contains("within 5 s"), "an SSH session keeps today's deadline");
  }
  ```

- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat worker::daemon`
Expected: compile errors naming `scaled_by`, `slot_lifetime` and `Slots`.

- [ ] **Step 3: Implement.**
  - **`scaled_by`:** `base.max(Duration::from_secs((raw_bytes.div_ceil(3) * 4).div_ceil(rate)))`. `deadline_for(me, base, raw)` returns `base` when `!me.paired`.
  - **`slot_lifetime(receive, turn)`:** `FILES_WAIT + receive + if turn { FILES_DEADLINE } else { ZERO } + FINISH_MARGIN`.
  - **`Slots`:**

    ```rust
    pub(crate) struct Slots {
        sem: Arc<Semaphore>,
        /// Holder id → when its slot is free at the latest.
        holders: Mutex<HashMap<u64, tokio::time::Instant>>,
        next: AtomicU64,
    }
    pub(crate) struct SlotGuard { _permit: OwnedSemaphorePermit, slots: Arc<Slots>, id: u64 }
    impl Drop for SlotGuard { fn drop(&mut self) { self.slots.holders.lock().unwrap().remove(&self.id); } }
    ```

    `acquire(scaled, lifetime)`: the wait is `FILES_WAIT` when `!scaled`; when `scaled` it is `max(FILES_WAIT, latest holder end − now)`, computed once when the wait starts. `timeout(wait, sem.clone().acquire_owned())`; on success, record `now + lifetime` under a fresh id. Expired or closed → `None`.
  - **`Daemon`.** `files_slots` and `blob_slots` become `Arc<Slots>` (`Slots::new(FILES_AT_ONCE)`, `Slots::new(BLOBS_AT_ONCE)`).
  - **`blob_put`.**

    ```rust
    let deadline = deadline_for(&owner, BLOB_DEADLINE, r.size);
    let _slot = self.blob_slots.acquire(owner.paired, slot_lifetime(deadline, false)).await
        .ok_or_else(|| anyhow!("blob: {BLOBS_AT_ONCE} uploads at once already on this worker; try again later"))?;
    // … receive_chunks(…, deadline, …)
    ```

  - **`box_files`.** `let deadline = deadline_for(&owner, FILES_DEADLINE, total);` Acquire with `slot_lifetime(deadline, true)`. `receive_chunks` gets `deadline`. The turn wait (:1404-1405) keeps `FILES_DEADLINE` (spec: "the turn wait in `FILES_DEADLINE` keeps its own 120 s"). The slot moves into the blocking stage as today (:1411-1414).
  - Keep the existing refusal texts: "try again later" is what the laptop treats as final (spec §6.2 "Retries stay as today").
  - Update the doc comments of `FILES_DEADLINE` (:94-96) and `BLOB_DEADLINE` (:100) to say they are scaled on `key:` sessions (spec §6.2).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::daemon`
Expected: PASS, including `shipments_at_once_are_capped_worker_wide` and `a_trickling_shipment_fails_at_its_deadline` (SSH sessions, unchanged).

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): scale transfer deadlines and slot waits on paired sessions`.

---

### Task 6: final check

- [ ] Run `cargo test -p dat` in full.
- [ ] Loop the new daemon tests 10 times: `for i in $(seq 10); do cargo test -p dat --bin dat worker::daemon -q || break; done`.
- [ ] Run `scripts/worker-loopback-e2e.sh` with `DAT_WORKER_E2E=1` if Docker and credentials are available: an SSH-style worker over `dat worker rpc` must behave as before, at protocol 3 on both ends. If they aren't, say so in the PR body.
- [ ] `grep -rn 'any session' crates/dat/src/worker/daemon.rs` finds no comment that still says any session may follow or read an op.
- [ ] The clippy diff against `/tmp/r1a-clippy-base.txt` shows no added lines.
- [ ] `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

## Execution order and parallelism

- Tasks run in order: 1 → 2 → 3 → 4 → 5 → 6. They all edit `daemon.rs`, so they can't run in parallel.
- Task 5 depends only on Task 2 (`Session.paired`); it may run before Task 4 if that helps, but not at the same time.
- Plan R1b may start its Tasks 1-3 (`crates/remote`, files, link messages) while this plan runs. Its Task 4 (the connector's splice) needs this plan's Tasks 2 and 3 (its first test reads the op `owner`); its Task 5 (pairing, whose `--replace` cancels the old key's ops) needs this plan's Task 4.
- Plan R1c's Task 1 (profile entry) may run in parallel with this plan; its Task 2 needs this plan's Task 1 (`proto::UPDATING`, `FORBIDDEN`), and its Task 4 needs this plan's Tasks 3 and 4 (`forbidden:` and `updating:` on the wire).
