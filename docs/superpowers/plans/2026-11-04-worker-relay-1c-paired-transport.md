# Worker relay, Plan R1c: paired workers on the laptop

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A laptop runs Flow runs on a paired worker through a self-hosted relay (or its direct listener) exactly as on a LAN worker:
- a third worker kind, `paired:`, in the local profile, with its checks;
- `Transport::Paired`: an in-process Noise transport, direct first, then the relay;
- typed errors and spec §6.5's contract: which errors wait, which escalate, and which leave the op behind; `updating:` on `start` parks the run without dropping the connection;
- size-scaled write and blob deadlines, and liveness by decrypted bytes;
- `dat worker add --pair`, `--update-endpoints`, `rm` with `unpair`, and `via`/RTT in `status` and `check`.

**Architecture:**
- **`worker/paired.rs`** wraps R1b's `link::open_client` with the profile entry, the laptop key (`data/worker/client.key`), the hello (`proto`, `release`, image digests), a 5-minute memory of a failed direct dial, and the classification of failures into typed errors.
- **`RemoteExecutor` and `ToolConn`** get their byte halves from it; everything above the bytes (hello, ops, follows, tunnels, blobs) is unchanged. A `Conn` on a paired transport also knows its liveness clock and scales its write deadline.
- **The error types** live in `worker/mod.rs` beside `WorkerLost` and `VersionMismatch`. `settled_err`, `RemoteExecutor::conn`, `host::wait_cause` and `flow::probe_failed` decide by type, never by text.

**Tech Stack:** Rust 2021, tokio, serde, clap; TypeScript for the one shared validation mirror (`app/src/workers.ts`).

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R1c covers the laptop half of §14's R1 row:

| Section | Covers |
|---|---|
| §4.2 "Laptop connection" | direct (3 s, skipped 5 min after a failure), then the relay; IK; the hello |
| §5.2 steps 2-3, §5.4 last bullet, §5.5 "On the laptop" | `add --pair`, `--update-endpoints`, `rm`'s `unpair` |
| §6.2 | laptop write deadline, blob collector deadline, byte liveness |
| §6.3 | `via` per connection, no migration |
| §6.5 | `worker/paired.rs`, `Transport::Paired`, the error table, `updating:` on `start` |
| §8 rows not about updates | the laptop's texts and classes |
| §10.1 | the `paired:` entry and `Worker::check` |
| §10.3 laptop rows | `add --pair`, `add --update-endpoints`, `check/status/rm/drain` |
| §12 | `Worker::check`, the error contract, the `updating:` refusal through Flow, the relay and connector faults |

**Depends on:** R0, Plan R1a (the daemon's `forbidden:` and `updating:`, `connector.sock`), Plan R1b (`link::open_client`, `pair_client`, `unpair_client`, `testing::PairedWorker`). Plan R1d (the app) builds on this one.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | `ToolConn::connect` takes the laptop root: `connect(root, name, w, client)`. | A paired transport needs `data/worker/client.key` and the image digests for its hello; the four callers all have the root. |
| 2 | A failed direct dial is remembered as the file `data/workers/<name>/direct-failed` (its mtime); direct is skipped while it is under 5 minutes old. | `dat serve` and the CLI's status and check run in different processes, and all should skip a dead direct path (§4.2 step 1). |
| 3 | `paired::open` returns R1b's `link::Opened` (halves, `via`, the welcome and the liveness clock) instead of the spec's `(BoxRead, BoxWrite, Via)`. | `Conn`'s watchdog needs the clock (§6.2 "Liveness counts bytes"), and status reports the worker's release from the welcome. |
| 4 | 4401 reasons map to types: `unknown controller` → `Unpaired`; `clock skew` → `ClockSkew`; `key mismatch` → `KeyMismatch`; any other reason (`replayed handshake`) → `WorkerOffline`. | R1b decision 3 gives each refusal its reason. A replayed stamp from this laptop can only be a fluke, so it retries. |
| 5 | A start-time `WorkerUpdating` also clears `ctx.worktree_intent` where a settled error does (`flow.rs:1548-1552`, `:2117-2122`). | No op was created, so no worktree was made: the same "definite answer" those sites already act on. |
| 6 | `Forbidden` disarms the `CancelGuard` and never kills the connection. | A cancel for another principal's op would be refused as well; the run escalates with the reason. |
| 7 | `dat worker rm` saves first and then sends `unpair` (best effort, 5 s) with the removed entry. | The removal can be refused (runs use it, pending cleanups, `run_on`); an `unpair` must never go out for a worker that stays configured. |
| 8 | A `paired:` entry's `root` must be absolute without control characters; the shell-safe rule stays for `ssh:`/`command:`. | `root` comes from the worker's pairing reply and is "display and cleanup only" (§10.1); it never reaches a shell. |
| 9 | `RemoteExecutor::open` (and only it) writes `data/workers/<name>/link.json` `{via, at}` on each new executor connection; `ToolConn` probes never do. | The run detail's "via relay" (§11, Plan R1d) is read by `dat-api`, which has no connection of its own, and it must describe the runs' connection, not the 30 s status poll's (review I2). |
| 10 | Texts that tell a paired worker's owner how to fix images name `dat worker setup --local` (R2). Until R2 merges, R1's acceptance builds a paired worker's images once **on the worker machine itself**: a temporary loopback entry `command: [dat, worker, rpc, --root, <root>]` in a laptop bundle there, and `dat worker setup <name>` (no SSH from the real laptop). | R1 and R2 ship together (§14); R1 alone needs some way to build images, and the loopback setup already does (review M12). |
| 12 | `dat worker add --pair` validates the row it will save (`Worker::check` with a placeholder absolute root) and reads the save's revision **before** dialling. A save that still fails after the worker committed prints the recovery: the same code again within its 5 minutes (the worker answers from its used-code record), else `dat worker pair --replace` on the worker, which revokes nothing for the same key. | Spec §12's "a crash between the worker's commit and the laptop's save": the worker would otherwise keep a controller this laptop has no entry for (review I4). |
| 13 | The code is read from stdin when `--pair -` is given; the app always passes it that way. | A pairing code carries the PSK, and `--pair=<code>` would sit in `/proc/<pid>/cmdline` for up to 5 minutes (review M16). |
| 14 | `dat worker rm` skips the `unpair` when another profile of this laptop root has an entry with the same `paired.key`, and says so. | `client.key` is one per root, so the worker knows one controller for all of the root's profiles; an `unpair` from one would cut off the others (review M8). |
| 11 | The laptop's scaling rate is 64 KiB/s in release builds and 256 KiB/s under `cfg(test)`. | As R1a decision 8: fast integration tests, the formula pinned by a unit test at the real rate. |

## Left to later plans

- **R1d:** Settings → Workers pairing UI, paired rows, Inbox and run-detail texts, the docs.
- **R2:** every connector `refuse` kind but `no_updater` (the texts are already here), the hello's image judgement, `dat worker setup --local`, the hello `update` field.
- **R3:** tokens on the laptop (`dat org …`); laptops never hold a relay credential.

## Global Constraints

- **SSH and `command:` workers are unchanged.** Entries without `paired:` are checked exactly as today, and an entry with both `ssh:` and `command:` stays valid (`profile.rs:421-427`).
- **No secret in the profile.** `paired:` holds the worker's public key and endpoints only. The laptop key is `data/worker/client.key` (0600), one per laptop root.
- **Types decide, never texts.** Use `e.downcast_ref::<T>()` (it sees through `anyhow::Context`). Only the daemon's wire prefixes `forbidden:` and `updating:` are matched as text, once, in `call_on`.
- **The error table** (spec §6.5) is the contract; Task 2's tests mirror it row by row.
- **dat-remote and dat-relay are not touched** by this plan.
- **Clippy for `dat`:** record a baseline before Task 1: `cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r1c-clippy-base.txt`; after each task write `/tmp/r1c-clippy-now.txt` the same way and `diff`. Added lines are yours.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Test commands** (one filter; `dat` has no lib target): `cargo test -p dat --bin dat worker::remote`, `worker::paired`, `worker::cli`, `profile`, `flow::tests::a_drain`, `host`. A "fails" step means a compile error or failure in the new test.
- **App check:** `cd app && pnpm check` after Task 1 (the shared worker cases).
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat (worker|relay|serve)'` show nothing you started.

---

### Task 1: the `paired:` entry (spec §10.1)

**Files:**
- Modify: `crates/dat/src/profile.rs`:
  - `Worker` :348-367;
  - `check` :417-438;
  - `ssh_args` :441-450, `worker_dat` :453-458, `shell_argv` :466-484, `transport_argv` :486-500;
  - `to_yaml` :502-520;
  - tests: `worker_validation_cases_shared_with_the_app` :1117, `workers_serialize_only_what_is_set` :1131.
- Modify: `crates/dat/tests/fixtures/workers/cases.json`
- Modify: `crates/dat/src/settings.rs` (`WorkerRow` :60-71, `parse_workers_save`'s keys :100 and fields :101-108, `workers_read` :216, `workers_save` :313)
- Modify: `crates/dat/src/worker/setup.rs` (`run` :429-437: refuse paired workers first)
- Modify: `crates/dat/src/worker/cli.rs` (`list` :46-62; `add`'s `WorkerRow` literal :85 gets `paired: None`; the test helper `worker` :196-199)
- Modify: `crates/dat/src/worker/stale.rs` (`why` :117-120)
- Modify: `app/src/workers.ts` (`WorkerRow`, `checkWorker`)

**Interfaces:**
- Produces:

  ```rust
  /// A worker reached through its connector (relay spec §10.1): pinned at pairing, never edited by hand.
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  #[serde(deny_unknown_fields)]
  pub struct Paired {
      /// The worker's static key, base64 of 32 bytes: the pin.
      pub key: String,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub relay: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub room: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub direct: Option<String>,
  }
  impl Paired {
      pub fn key_bytes(&self) -> Option<[u8; 32]>;
      pub fn endpoints(&self) -> dat_remote::endpoint::Endpoints;
  }
  pub struct Worker { /* … */ #[serde(default)] pub paired: Option<Paired> }
  // settings
  pub struct WorkerRow { /* … */ #[serde(default)] pub paired: Option<crate::profile::Paired> }
  // stale
  /// `why`, with the fix a paired worker's owner runs there.
  pub fn why_for(name: &str, stale: &[String], paired: bool) -> String;
  ```

  ```ts
  // app/src/workers.ts
  export interface PairedEntry { key: string; relay?: string | null; room?: string | null; direct?: string | null }
  export interface WorkerRow { /* … */ paired?: PairedEntry | null }
  ```

- `transport_argv` stays SSH/`command:` only; Task 3 adds `Transport::of`. `shell_argv`, `worker_dat` and `ssh_args` return `None` for `paired`.

- [ ] **Step 1: Write the failing tests.**
  - Add to `cases.json` (before the closing `]`), with `K = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="` (32 bytes of 0x01) and `S = "AQEBAQEBAQEBAQEBAQEBAQEBAQEB"` (24 bytes):

    ```json
    {"name": "desk", "worker": {"root": "/home/o/dat-worker", "paired": {"key": "K", "relay": "wss://relay.example", "room": "AAAAAAAAAAAAAAAAAAAAAA"}}, "error": null},
    {"name": "lan", "worker": {"root": "/home/o/dat-worker", "paired": {"key": "K", "direct": "192.168.1.20:7790"}}, "error": null},
    {"name": "spaced", "worker": {"root": "/home/o/my worker", "paired": {"key": "K", "direct": "192.168.1.20:7790"}}, "error": null},
    {"name": "x", "worker": {"ssh": "mrc@desk", "root": "/w", "paired": {"key": "K", "direct": "h:1"}}, "error": "take no `ssh` or `command`"},
    {"name": "x", "worker": {"command": ["dat"], "root": "/w", "paired": {"key": "K", "direct": "h:1"}}, "error": "take no `ssh` or `command`"},
    {"name": "x", "worker": {"root": "/w", "paired": {"key": "S", "direct": "h:1"}}, "error": "32-byte"},
    {"name": "x", "worker": {"root": "/w", "paired": {"key": "K", "relay": "wss://r.example"}}, "error": "room"},
    {"name": "x", "worker": {"root": "/w", "paired": {"key": "K", "relay": "https://r.example", "room": "AAAAAAAAAAAAAAAAAAAAAA"}}, "error": "ws://"},
    {"name": "x", "worker": {"root": "/w", "paired": {"key": "K", "relay": "wss://r.example", "room": "short"}}, "error": "room"},
    {"name": "x", "worker": {"root": "/w", "paired": {"key": "K"}}, "error": "a relay or a direct address"},
    {"name": "x", "worker": {"root": "relative", "paired": {"key": "K", "direct": "h:1"}}, "error": "absolute"}
    ```

    (write the real `K`/`S` strings in the file). The legacy case with both `ssh` and `command` already in the file must stay `null`.
  - In `profile.rs` tests:

    ```rust
    #[test]
    fn a_paired_worker_has_no_shell_and_serializes_its_pin() {
        let w: Worker = serde_yaml::from_str(
            "{root: /home/o/dat-worker, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, relay: 'wss://relay.example', room: AAAAAAAAAAAAAAAAAAAAAA}}").unwrap();
        w.check("desk").unwrap();
        assert_eq!((w.shell_argv("true"), w.worker_dat(), w.ssh_args()), (None, None, None));
        assert_eq!(w.paired.as_ref().unwrap().key_bytes(), Some([1u8; 32]));
        let eps = w.paired.as_ref().unwrap().endpoints();
        assert_eq!((eps.direct, eps.relay), (None, Some(("wss://relay.example".into(), "AAAAAAAAAAAAAAAAAAAAAA".into()))));
        let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
        assert_eq!(back, w);
        assert!(serde_yaml::from_str::<Worker>("{root: /w, paired: {key: x, extra: 1}}").is_err(), "deny_unknown_fields");
    }
    ```

  - In `settings.rs` tests: a save with a `paired` row round-trips through `workers_save` and `workers_read`, and a row with `paired` and `ssh` is refused with "take no `ssh` or `command`". Copy `workers_save_keeps_the_rest_of_the_local_file` (:1309) for the setup.
  - In `setup.rs` tests:

    ```rust
    #[tokio::test]
    async fn setup_refuses_a_paired_worker_and_names_the_local_command() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "workers:\n  desk: {root: /w, paired: {key: AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=, direct: 'h:1'}}\n", "{}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let mut lines = vec![];
        assert!(!run(tmp.path(), &p, "desk", &Opts::default(), &mut |v| lines.push(v)).await.unwrap());
        let detail = lines.last().unwrap()["detail"].as_str().unwrap().to_string();
        assert!(detail.contains("paired worker") && detail.contains("dat worker setup --local"), "{detail}");
    }
    ```

    (If `Opts` has no `Default`, build it with `restart: false, systemd: false, images: ImageMode::Build`.)
  - In `stale.rs` tests: `why_for("desk", &["dat/agent-base".into()], true)` contains "its owner runs `dat worker setup --local` there", and `why_for(…, false)` equals today's `why(…)`.
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat profile`, then `cd app && pnpm check`.
Expected: compile errors naming `Paired`, then the shared cases fail on the Rust side and in `workers-check.mjs`.

- [ ] **Step 3: Implement.**
  - **`Worker::check`.** First the name checks (:419-420). Then:

    ```rust
    if let Some(p) = &self.paired {
        anyhow::ensure!(self.ssh.is_none() && self.command.is_none(), "`paired` workers take no `ssh` or `command`: pairing replaced them");
        anyhow::ensure!(p.key_bytes().is_some(), "`paired.key` must be a 32-byte key (base64)");
        match (&p.relay, &p.room) {
            (Some(u), Some(r)) => {
                // The error's own text must reach `to_string()`: the shared cases match on it.
                dat_remote::endpoint::check_relay_url(u).map_err(|e| anyhow::anyhow!("`paired.relay`: {e}"))?;
                anyhow::ensure!(dat_remote::endpoint::valid_room(r), "`paired.room` is not a relay room");
            }
            (None, None) => {}
            _ => anyhow::bail!("`paired.relay` and `paired.room` come together"),
        }
        anyhow::ensure!(p.relay.is_some() || p.direct.is_some(), "`paired` needs a relay or a direct address");
        if let Some(d) = &p.direct {
            anyhow::ensure!(!d.is_empty() && !d.chars().any(|c| c.is_whitespace() || c.is_control()), "`paired.direct` must be host:port");
        }
        anyhow::ensure!(self.root.starts_with('/') && !self.root.chars().any(char::is_control), "`root` must be absolute: {:?}", self.root);
    } else {
        // today's ssh/command and root checks, unchanged (:421-435)
    }
    anyhow::ensure!(self.jobs >= 1, "`jobs` must be at least 1");
    ```

  - **`shell_argv`, `worker_dat`, `ssh_args`:** return `None` first when `self.paired.is_some()`.
  - **`to_yaml`:** add `paired` (as `serde_yaml::to_value(p)`) after `command` when set.
  - **`Paired::endpoints()`:** `Endpoints::new(self.direct.as_deref().unwrap_or(""), self.relay.as_deref(), self.room.as_deref())`.
  - **`settings.rs`:** `paired` in `WorkerRow`; the allowed keys at :100 gain `"paired"`; `parse_workers_save` reads it with `at(row.get("paired"), …)`; `workers_read` and `workers_save` copy it between `WorkerRow` and `profile::Worker`.
  - **`setup::run`:** right after `let w = …` (:430): when `w.paired.is_some()`, `s.fail("shell", &format!("{name} is a paired worker: set it up on that machine with \`dat worker setup --local\`"))` and `return Ok(false)`.
  - **`cli::list`:** a paired row shows `paired (relay)`, `paired (direct)` or `paired (direct, relay)` in the SSH column.
  - **`stale::why_for(name, stale, paired)`:** the paired form ends `— its owner runs \`dat worker setup --local\` there`. `why` stays as is and is `why_for(…, false)`.
  - **`app/src/workers.ts`:** `paired?: PairedEntry | null` in `WorkerRow`. In `checkWorker`, before the `ssh` checks: when `w.paired` is set, mirror the Rust order and texts above. The key check is `try { atob(w.paired.key).length === 32 } catch { false }`, the URL check mirrors `check_relay_url` (`ws://` or `wss://`, a host, no `?`, `#` or whitespace), and the room is `/^[A-Za-z0-9_-]{22}$/`. The root check for paired is `startsWith("/")` with no control character. Update the file's header comment.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat profile`, `cargo test -p dat --bin dat settings`, `cargo test -p dat --bin dat worker::`, then `cd app && pnpm check`.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(profile): paired workers in the local profile`.

---

### Task 2: typed errors and the §6.5 contract

**Files:**
- Modify: `crates/dat/src/worker/mod.rs` (beside `WorkerRestarted`, `VersionMismatch`, `WorkerLost` :21-63; `settled_err` :100-104)
- Modify: `crates/dat/src/host.rs` (`wait_cause` :107-113)
- Modify: `crates/dat/src/flow.rs`:
  - `probe_failed` :55-60;
  - the agent job's error path :939-957 (`forget_op` when no op was created);
  - the two `worktree_intent` sites :1546-1552 and :2116-2122.

**Interfaces:**
- Produces, in `worker`:

  ```rust
  /// Nothing reaches the worker now (dial failure, 4404, 4429): wait.
  #[derive(Debug)] pub struct WorkerOffline { pub worker: String, pub why: String }
  /// The worker is updating. `why` reads after "<worker> is" ("updating dat to X, waiting for 1 job").
  /// `op` is the op id whose `start` the daemon refused (no such op was created); `None` at the
  /// connector hello.
  #[derive(Debug)] pub struct WorkerUpdating { pub worker: String, pub why: String, pub op: Option<String> }
  #[derive(Debug)] pub struct KeyMismatch { pub worker: String }
  /// 4401 `unknown controller`: the worker no longer accepts this laptop.
  #[derive(Debug)] pub struct Unpaired { pub worker: String }
  #[derive(Debug)] pub struct ClockSkew { pub worker: String }
  /// Any other connector `refuse` kind (spec §8), with its text.
  #[derive(Debug)] pub struct WorkerRefused { pub worker: String, pub kind: String, pub text: String }
  /// The daemon's `forbidden:`: escalate (a bug or an attack).
  #[derive(Debug)] pub struct Forbidden { pub worker: String, pub detail: String }
  /// A verdict about the op (Flow may forget it): none of the above, `WorkerLost` or `VersionMismatch`.
  pub fn settled_err(e: &anyhow::Error) -> bool;
  /// Returned at once by `RemoteExecutor::conn`, an Inbox escalation in Flow.
  pub fn escalates(e: &anyhow::Error) -> bool;
  /// The op id a start-time `WorkerUpdating` names: that op was never created. Flow forgets
  /// `ctx.remote_op` only when this is **its** op, never for a `blob_get` or fetch-back the
  /// call made on the way (review I1).
  pub fn refused_op(e: &anyhow::Error) -> Option<&str>;
  /// The laptop's text for a connector `refuse` (spec §8's rows).
  pub fn refusal(worker: &str, r: &super::worker::link::Refuse) -> anyhow::Error; // WorkerUpdating or WorkerRefused
  /// The text of the daemon's `updating: <to>, waiting for <N> jobs` for this worker.
  pub fn updating_at_start(worker: &str, op: &str, daemon_text: &str) -> WorkerUpdating;
  ```

  Each type implements `Display` with its §8 text and `std::error::Error`.
- Consumes: `link::Refuse` (R1b Task 3).

- [ ] **Step 1: Write the failing tests.**
  - In `worker/mod.rs` (a new `#[cfg(test)] mod tests`):

    ```rust
    fn all_new(w: &str) -> Vec<anyhow::Error> {
        vec![
            WorkerOffline { worker: w.into(), why: "relay unreachable".into() }.into(),
            WorkerUpdating { worker: w.into(), why: "x".into(), op: None }.into(),
            WorkerUpdating { worker: w.into(), why: "x".into(), op: Some("op1".into()) }.into(),
            KeyMismatch { worker: w.into() }.into(),
            Unpaired { worker: w.into() }.into(),
            ClockSkew { worker: w.into() }.into(),
            WorkerRefused { worker: w.into(), kind: "no_updater".into(), text: "t".into() }.into(),
            Forbidden { worker: w.into(), detail: "op x belongs to another laptop".into() }.into(),
        ]
    }

    #[test]
    fn no_new_error_is_a_verdict_about_an_op() {
        for e in all_new("desk-pc") {
            assert!(!settled_err(&e), "{e}");
            assert!(!settled_err(&e.context("worker desk-pc: sync")), "through context too");
        }
        assert!(settled_err(&anyhow::anyhow!("worker desk-pc: git: boom")), "a plain failure still is");
    }

    #[test]
    fn escalations_are_exactly_the_spec_rows() {
        let esc: Vec<bool> = all_new("d").iter().map(escalates).collect();
        assert_eq!(esc, [false, false, false, true, true, true, true, true]);
        assert!(escalates(&VersionMismatch { worker: "d".into(), theirs: 2 }.into()));
        assert!(!escalates(&WorkerLost { worker: "d".into(), secs: 1, last: "x".into() }.into()));
        let nop: Vec<Option<&str>> = all_new("d").iter().map(refused_op).collect();
        assert_eq!(nop, [None, None, Some("op1"), None, None, None, None, None]);
    }

    #[test]
    fn refusals_read_as_the_failure_matrix() {
        use crate::worker::link::Refuse;
        let r = |kind: &str, extra: serde_json::Value| Refuse { kind: kind.into(), detail: "d".into(), extra: extra.as_object().unwrap().clone() };
        let text = |kind: &str, extra: serde_json::Value| refusal("desk-pc", &r(kind, extra)).to_string();
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "waiting_for": 2})), "desk-pc is updating dat to 0.1.0-alpha.7, waiting for 2 jobs");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "fetching": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (downloading)");
        assert_eq!(text("updating", json!({"to": "0.1.0-alpha.7", "building": true})), "desk-pc is updating dat to 0.1.0-alpha.7 (building images)");
        assert_eq!(text("updating", json!({})), "desk-pc is being updated by its owner (installing dat there)");
        assert!(refusal("desk-pc", &r("updating", json!({}))).downcast_ref::<WorkerUpdating>().is_some_and(|u| u.op.is_none()));
        assert_eq!(text("no_updater", json!({})), "desk-pc runs dat from a checkout without self-update; its owner must update it there");
        assert_eq!(text("images_missing", json!({})), "desk-pc's images don't match its dat release; its owner runs `dat worker setup --local` there");
        assert_eq!(text("auto_update_off", json!({})), "desk-pc's owner must run `dat worker update`");
        assert_eq!(text("update_failed", json!({"version": "X", "why": "manual repair"})),
            "desk-pc needs a manual repair after updating to X; its owner must run `dat worker setup --local` from X's release tarball there");
        assert!(text("update_failed", json!({"version": "X", "why": "health check"})).starts_with("desk-pc couldn't update to X: health check;"));
        assert!(text("manual_update", json!({"version": "X"})).starts_with("desk-pc's owner must install X by hand there"));
        assert!(text("laptop_older", json!({})).starts_with("update dat on this laptop"));
        assert!(text("no_release", json!({})).starts_with("this laptop runs a development build"));
        assert_eq!(text("something_new", json!({})), "desk-pc refused this laptop: something_new: d");
        let w = refusal("desk-pc", &r("no_updater", json!({})));
        assert_eq!(w.downcast_ref::<WorkerRefused>().map(|x| x.kind.as_str()), Some("no_updater"));
        assert_eq!(Unpaired { worker: "desk-pc".into() }.to_string(),
            "desk-pc no longer accepts this laptop: pair again (`dat worker pair` on desk-pc, then `dat worker add desk-pc --pair <code>` here)");
        assert_eq!(KeyMismatch { worker: "desk-pc".into() }.to_string(),
            "desk-pc's key changed or the relay connected another machine; re-pair if the worker was re-keyed (`dat worker pair` on desk-pc, then `dat worker add desk-pc --pair <code> --replace-key` here)");
        assert_eq!(ClockSkew { worker: "desk-pc".into() }.to_string(),
            "this laptop's clock is off from desk-pc's by more than 10 min: turn on time sync on both (`timedatectl set-ntp true`)");
        let u = updating_at_start("desk-pc", "op9", "updating: 0.1.0-alpha.7, waiting for 1 job");
        assert_eq!(u.op.as_deref(), Some("op9"));
        assert_eq!(u.why, "updating dat to 0.1.0-alpha.7, waiting for 1 job", "no double space, no name");
        assert_eq!(u.to_string(), "desk-pc is updating dat to 0.1.0-alpha.7, waiting for 1 job");
    }
    ```

  - In `host.rs` tests (or beside `flow.rs`'s existing `wait_cause` asserts at :3053-3061):

    ```rust
    #[test]
    fn updating_waits_and_the_escalations_do_not() {
        let up: anyhow::Error = crate::worker::WorkerUpdating { worker: "w".into(), why: "updating dat to X, waiting for 1 job".into(), op: Some("o".into()) }.into();
        assert_eq!(wait_cause(&up), Some(("w".into(), "w is updating dat to X, waiting for 1 job".into())));
        for e in [anyhow::Error::from(crate::worker::Unpaired { worker: "w".into() }), crate::worker::KeyMismatch { worker: "w".into() }.into(),
                  crate::worker::Forbidden { worker: "w".into(), detail: "x".into() }.into()] {
            assert!(wait_cause(&e).is_none(), "{e}");
            assert!(crate::flow::probe_failed("w", e).downcast_ref::<HostUnavailable>().is_none(), "a probe passes escalations through");
        }
        let off = crate::flow::probe_failed("w", crate::worker::WorkerOffline { worker: "w".into(), why: "relay unreachable".into() }.into());
        assert!(off.downcast_ref::<HostUnavailable>().is_some_and(|u| u.why.contains("offline")));
        let upd = crate::flow::probe_failed("w", crate::worker::WorkerUpdating { worker: "w".into(), why: "updating dat to X".into(), op: None }.into());
        assert_eq!(upd.downcast_ref::<HostUnavailable>().map(|u| u.why.as_str()), Some("updating dat to X"), "`why` reads after \"worker w is\"");
        assert_eq!(upd.to_string(), "worker w is updating dat to X");
    }
    ```

    Make `flow::probe_failed` `pub(crate)` for this.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::tests`
Expected: compile errors naming the new types.

- [ ] **Step 3: Implement.**
  - **Displays** (spec §8): `WorkerOffline` → `worker {w} offline ({why})`; `WorkerUpdating` → `{worker} is {why}`; `KeyMismatch`, `Unpaired`, `ClockSkew` as in the test; `WorkerRefused` → `{text}`; `Forbidden` → `worker {w} refused: forbidden: {detail} (a bug or an attack: this laptop asked for another laptop's op)`.
  - **`settled_err`:** none of `WorkerLost`, `VersionMismatch`, `WorkerOffline`, `WorkerUpdating`, `KeyMismatch`, `Unpaired`, `ClockSkew`, `WorkerRefused`, `Forbidden` is in `e`. Keep the doc comment and add the new types.
  - **`escalates`:** any of `VersionMismatch`, `KeyMismatch`, `Unpaired`, `ClockSkew`, `WorkerRefused`, `Forbidden`.
  - **`refusal(worker, r)`:**
    - `updating`: with `to`, the text is `"{w} is updating dat to {to}"` plus `", waiting for N job(s)"` (`waiting_for`), `" (downloading)"` (`fetching`) or `" (building images)"` (`building`); without `to`, `why` is `"being updated by its owner (installing dat there)"`. `why` never names the worker; `Display` is `"{worker} is {why}"`. Returns `WorkerUpdating { op: None }`.
    - Every other kind returns `WorkerRefused` with §8's laptop text, `{version}` and `{why}` read from `extra`. An unknown kind: `"{w} refused this laptop: {kind}: {detail}"`.
  - **`updating_at_start(worker, op, t)`:** strip `proto::UPDATING` and `trim_start()` the rest (R1a's text has a space after the colon); `why = format!("updating dat to {rest}")`; `op: Some(op)`.
  - **`host::wait_cause`:** add, before `WorkerLost`: `if let Some(u) = e.downcast_ref::<crate::worker::WorkerUpdating>() { return Some((u.worker.clone(), u.to_string())) }`.
  - **`flow::probe_failed`'s `HostUnavailable`** for a `WorkerUpdating` takes `why: u.why.clone()` (the text after "worker <host> is", `host.rs:96-97`), so neither the Display nor `ctx.note` repeats the name (review M3).
  - **`flow::probe_failed(host, e)`:** `if crate::worker::escalates(&e) { return e }`; a `WorkerUpdating` becomes `HostUnavailable { why: u.why.clone() }`; everything else keeps today's `unreachable: {e:#}`.
  - **Flow's agent job error path** (:955): `if crate::worker::forgets(op.as_deref(), &e) { self.forget_op(key, ctx, &*exec, op.as_deref())?; }`, where `pub fn forgets(op: Option<&str>, e: &anyhow::Error) -> bool { settled_err(e) || (op.is_some() && refused_op(e) == op) }` lives in `worker/mod.rs`. A refusal of any other op id (the `blob_get` that fetches a spilled result, a fetch-back) keeps `ctx.remote_op`: the agent op exists and is followed again after the drain. The `job_finished` event above it keeps `"op": verdict`, which stays `None` here: no `job_lost`, no `discard_work`. Add a comment citing spec §6.5 ("no op was created: the fresh start after the update runs the stage from the top").
  - **`worktree_intent` sites** (:1549, :2119): `if crate::worker::settled_err(&e) || crate::worker::refused_op(&e).is_some()`. A `prepare_worktree` call makes exactly one op, and its result (a path) is never a blob, so a refused op there is the prepare itself.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`, `cargo test -p dat --bin dat host`, `cargo test -p dat --bin dat flow`.
Expected: PASS; `flow.rs`'s existing `wait_cause` asserts (:3053-3061) still hold.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): typed paired-worker errors and which of them wait`.

---

### Task 3: `worker/paired.rs` and `Transport::Paired` (spec §4.2, §6.3, §6.5)

**Files:**
- Create: `crates/dat/src/worker/paired.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod paired;`)
- Modify: `crates/dat/src/worker/remote.rs`:
  - `Transport` :59-67;
  - `Conn` :118-135 and `Conn::spawn` :138-169 (an optional liveness clock);
  - `RemoteExecutor::open` :518-557 (the paired arm);
  - `images_ready` :588-630 (`stale::why_for(…, paired)`).
- Modify: `crates/dat/src/flow.rs` (`remote` :1934-1946: `Transport::of`)

**Interfaces:**
- Produces:

  ```rust
  // worker::paired
  /// `data/worker/client.key` of this laptop root, created 0600 on first use.
  pub fn laptop_key(root: &Path) -> Result<Keypair>;
  /// The entry's endpoints, without `direct` while `data/workers/<name>/direct-failed` is under 5 min old.
  pub fn endpoints(root: &Path, name: &str, p: &Paired) -> Endpoints;
  /// Dial, IK, hello and pump (R1b's `link::open_client`), failures as typed errors; records
  /// a direct failure (also when the whole open fails) or a direct success. Never `link.json`.
  pub async fn open(root: &Path, name: &str, p: &Paired) -> Result<link::Opened>;
  /// What a dial or handshake failure means (decision 4).
  pub fn classify(name: &str, e: anyhow::Error) -> anyhow::Error;
  // worker::remote
  #[derive(Debug, Clone)]
  pub struct PairedTarget { pub entry: crate::profile::Paired }
  pub enum Transport { Command(Vec<String>), Paired(PairedTarget), #[cfg(test)] Unix(PathBuf) }
  impl Transport {
      /// The transport for profile entry `w`.
      pub fn of(w: &crate::profile::Worker) -> Transport;
  }
  ```

- `Conn::spawn` gains `alive: Option<Arc<AtomicU64>>`; the watchdog uses `max(heard_ms, alive)`. Task 5 uses the same clock for the scaled deadlines.
- Consumes: R1b `link::{open_client, Hello, Opened, Refusal}`, `noise::{Keypair, KeyMismatch}`, `ws::{Refused, RelayClosed}`, `stale::expected`; Task 2's types.

- [ ] **Step 1: Write the failing tests** in `paired.rs`. Build a laptop root with `profile::test_bundle` where needed, and a `testing::PairedWorker`.

  ```rust
  fn entry(w: &PairedWorker, direct: bool, relay: bool) -> Paired {
      let eps = w.endpoints(direct, relay);
      Paired { key: B64.encode(&w.key.public), relay: eps.relay.as_ref().map(|r| r.0.clone()), room: eps.relay.map(|r| r.1), direct: eps.direct }
  }

  #[tokio::test]
  async fn a_remote_executor_runs_ops_on_a_paired_worker_through_the_relay() {
      let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop");
      let r = RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: entry(&w, false, true) }), 1).unwrap();
      let reaped = r.reap(vec!["K-1".into()]).await.unwrap();
      assert_eq!(reaped.removed, ["K-1"]);
      let link: serde_json::Value = serde_json::from_slice(&std::fs::read(laptop.path().join("data/workers/desk/link.json")).unwrap()).unwrap();
      assert_eq!(link["via"], "relay");
      // A status probe on another path doesn't rewrite what the runs' connection is.
      let w2 = crate::profile::Worker { ssh: None, command: None, root: "/w".into(), jobs: 1, drain: false, paired: Some(entry(&w, true, true)) };
      crate::worker::client::ToolConn::connect(laptop.path(), "desk", &w2, "x").await.unwrap();
      let again: serde_json::Value = serde_json::from_slice(&std::fs::read(laptop.path().join("data/workers/desk/link.json")).unwrap()).unwrap();
      assert_eq!(again, link);
  }

  #[tokio::test]
  async fn an_unpaired_laptop_gets_unpaired_and_a_bad_pin_key_mismatch() {
      let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
      let e = open(laptop.path(), "desk", &entry(&w, false, true)).await.err().unwrap();
      assert!(e.downcast_ref::<crate::worker::Unpaired>().is_some(), "{e:#}");
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop");
      let other = PairedWorker::start(true).await;
      let e = open(laptop.path(), "desk", &Paired { key: B64.encode(&other.key.public), ..entry(&w, false, true) }).await.err().unwrap();
      assert!(e.downcast_ref::<crate::worker::KeyMismatch>().is_some(), "{e:#}");
  }

  #[tokio::test]
  async fn a_dead_direct_address_is_skipped_for_five_minutes() {
      let (laptop, w) = (tempfile::tempdir().unwrap(), PairedWorker::start(true).await);
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop");
      let dead = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().to_string() };
      let p = Paired { direct: Some(dead), ..entry(&w, false, true) };
      assert_eq!(open(laptop.path(), "desk", &p).await.unwrap().via, Via::Relay);
      assert_eq!(endpoints(laptop.path(), "desk", &p).direct, None, "skipped after the failure");
      let mark = laptop.path().join("data/workers/desk/direct-failed");
      let old = std::time::SystemTime::now() - std::time::Duration::from_secs(301);
      std::fs::File::options().write(true).open(&mark).unwrap().set_modified(old).unwrap();
      assert!(endpoints(laptop.path(), "desk", &p).direct.is_some(), "tried again after 5 minutes");
  }

  #[test]
  fn failures_are_classified_by_type() {
      let c = |e: anyhow::Error| classify("desk", e);
      assert!(c(dat_remote::ws::Refused("unknown controller".into()).into()).is::<crate::worker::Unpaired>());
      assert!(c(dat_remote::ws::Refused("clock skew".into()).into()).is::<crate::worker::ClockSkew>());
      assert!(c(dat_remote::ws::Refused("key mismatch".into()).into()).is::<crate::worker::KeyMismatch>());
      assert!(c(dat_remote::ws::Refused("replayed handshake".into()).into()).is::<crate::worker::WorkerOffline>());
      assert!(c(dat_remote::noise::KeyMismatch("x").into()).is::<crate::worker::KeyMismatch>());
      // classify sees only the relay leg's error when there is a relay (R1b `connect_legs`), so a
      // direct-leg "key mismatch" never reaches it; R1b's
      // `a_wrong_direct_machine_never_decides_the_outcome` pins that.
      let busy = c(dat_remote::ws::RelayClosed("relay busy").into());
      assert!(busy.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.contains("relay busy")));
      let refuse = crate::worker::link::Refuse { kind: "no_updater".into(), detail: String::new(), extra: Default::default() };
      assert!(c(crate::worker::link::Refusal(refuse).into()).is::<crate::worker::WorkerRefused>());
      let down = c(anyhow::anyhow!("Connection refused (os error 111)"));
      assert!(down.downcast_ref::<crate::worker::WorkerOffline>().is_some_and(|o| o.why.contains("unreachable")));
  }
  ```

  `PairedWorker::admit` takes the laptop's `Keypair`; `laptop_key` makes the file the executor then loads.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::paired`
Expected: compile errors (the module and `Transport::Paired` don't exist).

- [ ] **Step 3: Implement.**
  - **`laptop_key(root)`:** `dat_remote::server::store::ensure_dir(&root.join("data/worker"))`, then `Keypair::load_or_create(&root.join("data/worker/client.key"))`.
  - **`endpoints(root, name, p)`:** `p.endpoints()`, with `direct` set to `None` when `direct-failed`'s mtime is under 300 s old.
  - **`open(root, name, p)`:**

    ```rust
    let key = p.key_bytes().with_context(|| format!("worker {name}: bad paired.key"))?;
    let me = laptop_key(root)?;
    let eps = endpoints(root, name, p);
    let hello = link::Hello { proto: proto::VERSION, release: link::release(), images: super::stale::expected(root, name) };
    let opened = link::open_client(&eps, &key, &me, &hello).await.map_err(|e| classify(name, e))?;
    // direct-failed: written whenever the direct leg failed (`opened.direct_failed`, or the
    // `link::DirectFailed(true)` context of a failed open: review M5); removed when it went direct.
    Ok(opened)
    ```

    A dial with no relay and a dead direct address fails as `WorkerOffline` and writes `direct-failed` too, but `endpoints` keeps `direct` when there is no relay to fall back on (else the entry would have no path at all). An open cancelled by its caller (the 10 s `PROBE_LIMIT`) records nothing: a stated limit.
  - **`link.json`** is written by `RemoteExecutor::open` after `paired::open` returns, never by `paired::open` (decision 9).
  - **`classify(name, e)`:** walk `e.chain()`:
    - `link::Refusal(r)` → `super::refusal(name, &r.0)`;
    - `noise::KeyMismatch` → `KeyMismatch`;
    - `ws::Refused(reason)` → by decision 4;
    - `ws::RelayClosed(why)` → `WorkerOffline { why: format!("relay: {why}") }`.

    Anything else → `WorkerOffline { why: format!("relay unreachable: {e:#}") }` when the entry has a relay, else `format!("unreachable: {e:#}")`. Pass `p` in, or add a `relay: bool` argument; the test above uses `classify("desk", …)` for an entry with a relay.
  - **`Transport::of(w)`:** `Paired(PairedTarget { entry: p.clone() })` when `w.paired` is set, else `Command(w.transport_argv())`.
  - **`RemoteExecutor::open`:** a third arm:

    ```rust
    Transport::Paired(t) => {
        let o = super::paired::open(&self.root, &self.name, &t.entry).await?;
        (o.r, o.w, None, None, Some(o.heard))
    }
    ```

    The `Opened` tuple gains the clock, which goes to `Conn::spawn(r, w, child, pid_file, alive)`. The `hello` that follows is today's (:541-549): a paired session's `client` is ignored by the daemon (R1a), so the laptop still sends `client_id()`.
  - **`Conn`:** an `alive: Option<Arc<AtomicU64>>` field; the watchdog's `silent` is `now_ms() − max(heard_ms, alive)`.
  - **`images_ready`:** call `stale::why_for(&self.name, &st, matches!(self.transport, Transport::Paired(_)))`.
  - **`flow::remote`:** `RemoteExecutor::new(name, &self.root, Transport::of(w), w.jobs)`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::paired`, then `cargo test -p dat --bin dat worker::remote`.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): Transport::Paired, an in-process Noise transport to paired workers`.

---

### Task 4: the contract inside `RemoteExecutor`, and `updating:` through Flow (spec §6.5)

**Files:**
- Modify: `crates/dat/src/worker/remote.rs`:
  - `conn` :644-680 (the `VersionMismatch` arm :667 becomes `escalates`);
  - `call_on` :780-824 (the `Started` status :787-791, the follow's `Result` :809-816);
  - `call_inner` :827-862 and `call_once` :873-894 (disarm, no kill);
  - `serve_fetch_back`'s start check :1100-1106.
- Modify: `crates/dat/src/flow.rs` (a test only)

**Interfaces:**
- Produces: no new items. Behaviour:
  - `conn()` returns every `escalates(&e)` error at once; `WorkerOffline`, a hello-time `WorkerUpdating` and anything else are retried until `give_up`, then `WorkerLost { last }` carries their text.
  - `call_on` turns `Started { status: "error: updating: …" }` into `Err(updating_at_start(&self.name, id, ..))` (the id of the op whose start was refused), and `"error: forbidden: …"` or a follow `Result { err: "forbidden: …" }` into `Err(Forbidden)`.
  - `call_inner`/`call_once` return those two with the `CancelGuard` disarmed, without `conn.kill()`, sleep or retry.
- Consumes: Task 2's types; R1a's daemon refusals.

- [ ] **Step 1: Write the failing tests.**
  - In `remote.rs` tests, using `pair()` (:1478) and R1a's admin session (`daemon::connector_socket_path`, `testing::Client::admin`):

    ```rust
    #[tokio::test]
    async fn an_updating_start_is_a_wait_on_the_same_connection_with_no_cancel_queued() {
        let (laptop, worker, d, r) = pair().await;
        let r = Arc::new(r);
        let running = { let r = r.clone(); tokio::spawn(async move { r.call("long1", "agent_job", &serde_json::to_value(job(&lines(30), 50)).unwrap(), |_, _| Ok(())).await }) };
        assert_eq!(status_becomes(&d, "long1", "running").await, "running");
        let before = r.live_conn().unwrap();
        let mut admin = crate::worker::testing::Client::admin(&daemon::connector_socket_path(worker.path()), json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
        let e = r.git(Path::new("/x"), GitOp::Head).await.unwrap_err();
        let u = e.downcast_ref::<crate::worker::WorkerUpdating>().expect("a typed wait");
        assert!(u.op.is_some() && u.why.contains("waiting for 1 job"), "{u}");
        assert!(!crate::worker::settled_err(&e) && crate::worker::refused_op(&e).is_some());
        assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()), "the connection stayed up");
        assert!(std::fs::read_dir(laptop.path().join("data/workers/w/pending-cancels")).map_or(0, |d| d.count()) == 0, "nothing to cancel");
        assert!(running.await.unwrap().is_ok(), "the running op's follow was never interrupted");
        drop(admin);
    }

    #[tokio::test]
    async fn forbidden_escalates_without_a_cancel_or_a_reconnect() {
        let (laptop, worker, _d, r) = pair().await;
        let principal = crate::worker::proto::key_principal(&[9u8; 32]);
        let mut other = crate::worker::testing::Client::via(&daemon::connector_socket_path(worker.path()), &principal).await;
        other.send(&Msg::Start { id: "theirs".into(), op: "agent_job".into(), args: serde_json::to_value(job(&lines(30), 50)).unwrap() }).await;
        other.recv().await;
        let before = { r.probe(Duration::from_secs(5)).await.unwrap(); r.live_conn().unwrap() };
        let e = r.call("theirs", "agent_job", &Value::Null, |_, _| Ok(())).await.unwrap_err();
        assert!(e.downcast_ref::<crate::worker::Forbidden>().is_some() && crate::worker::escalates(&e), "{e:#}");
        assert!(Arc::ptr_eq(&before, &r.live_conn().unwrap()));
        assert!(!laptop.path().join("data/workers/w/pending-cancels/theirs").exists());
    }

    #[tokio::test]
    async fn escalations_leave_conn_at_once_and_waits_end_as_worker_lost() {
        let laptop = tempfile::tempdir().unwrap();
        let w = crate::worker::testing::PairedWorker::start(true).await; // this laptop isn't admitted
        let p = crate::profile::Paired { key: B64.encode(&w.key.public), relay: Some(w.relay.clone().unwrap().0), room: Some(w.relay.clone().unwrap().1), direct: None };
        let r = RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: p.clone() }), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(50), max: Duration::from_millis(100), give_up: Duration::from_secs(600) });
        let t = Instant::now();
        assert!(r.conn().await.err().unwrap().is::<crate::worker::Unpaired>());
        assert!(t.elapsed() < Duration::from_secs(5), "no retries for an escalation");
        // A room nobody owns: WorkerOffline, retried, then WorkerLost carrying it.
        let gone = crate::profile::Paired { room: Some("AAAAAAAAAAAAAAAAAAAAAA".into()), ..p };
        let r = RemoteExecutor::new("desk", laptop.path(), Transport::Paired(PairedTarget { entry: gone }), 1).unwrap()
            .with_timing(Timing { base: Duration::from_millis(50), max: Duration::from_millis(100), give_up: Duration::from_millis(400) });
        let e = r.conn().await.err().unwrap();
        let lost = e.downcast_ref::<WorkerLost>().expect("waits end as WorkerLost");
        assert!(lost.last.contains("offline"), "{}", lost.last);
    }
    ```

    `live_conn` is private: these tests are in `remote.rs`'s own test module.
  - In `flow.rs` tests, beside `an_unreachable_worker_makes_the_run_wait_then_resume_where_it_was` (:5188):

    ```rust
    #[tokio::test]
    async fn a_drain_refuses_a_new_job_which_waits_and_then_runs_once() {
        let w = WorkerRun::new().await;
        let app = w.app_giving_up_after(300);
        let mut ctx = w.started(&app).await;
        let conn = crate::worker::daemon::connector_socket_path(w.worker.path());
        let mut admin = crate::worker::testing::Client::admin(&conn, json!({"drain": {"to": "0.1.0-alpha.7"}})).await;
        assert_eq!(admin.recv().await, Some(crate::worker::proto::Msg::Drained(true)));
        let e = app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await.unwrap_err();
        assert_eq!(crate::host::wait_cause(&e).map(|c| c.1), Some("w is updating dat to 0.1.0-alpha.7, waiting for 0 jobs".into()));
        let saved = app.load("W-1").unwrap().2;
        assert!(saved.remote_op.is_none(), "no op was created: nothing to resume");
        let lost: i64 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'job_lost'", [], |r| r.get(0))?)).unwrap();
        assert_eq!(lost, 0);
        let agent_ops = || std::fs::read_dir(w.worker.path().join("data/worker/ops")).unwrap().flatten()
            .filter(|e| std::fs::read_to_string(e.path().join("meta.json")).is_ok_and(|m| m.contains(r#""op":"agent_job""#))).count();
        assert_eq!(agent_ops(), 0);
        drop(admin);
        let mut ok = None;
        for _ in 0..50 {
            match app.agent("W-1", &mut ctx, "lead", json!({"script_lines": 1})).await {
                Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                r => { ok = Some(r); break }
            }
        }
        ok.expect("the drain lifted").unwrap();
        assert_eq!(agent_ops(), 1, "the stage's fresh start ran exactly once");
    }
    ```

    Also run one step through `app.step` with the drain held: the run lands in `WAITING_HOST` with `ctx.note` containing "updating dat to 0.1.0-alpha.7". Copy the state setup of `an_unreachable_worker_makes_the_run_wait_then_resume_where_it_was` (save the run at `Chunks`).
  - In `remote.rs` tests, the review's C1/I1 case: a finished agent op whose result is spilled, fetched while a drain is held.

    ```rust
    #[tokio::test]
    async fn a_spilled_result_is_fetched_during_a_drain_and_the_op_is_kept() {
        let (laptop, worker, d, r) = pair().await;
        let r = Arc::new(r);
        // `FakeExecutor` returns `input.output`: over BLOB_INLINE_MAX, so the daemon spills it.
        // 10 lines 200 ms apart: the drain is certainly set while the job still runs.
        let mut spec = job(&lines(10), 200);
        spec.input["output"] = json!({"big": "b".repeat(1_200_000)});
        let follow = { let r = r.clone(); tokio::spawn(async move {
            r.agent_job(spec, "big-op", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await
        }) };
        assert_eq!(status_becomes(&d, "big-op", "running").await, "running");
        let mut admin = crate::worker::testing::Client::admin(&daemon::connector_socket_path(worker.path()), json!({"drain": {"to": "x"}})).await;
        assert_eq!(admin.recv().await, Some(Msg::Drained(true)));
        assert_eq!(admin.recv().await, Some(Msg::Running(1)), "the drain was set while big-op ran");
        // The job ends; fetching its spilled result is a new op, refused like any other (R1a decision 3).
        let e = follow.await.unwrap().unwrap_err();
        assert_eq!(d.daemon.ops.status("big-op").unwrap().map(|s| s.as_str()), Some("done"));
        let refused = crate::worker::refused_op(&e).expect("a start-time refusal").to_string();
        assert_ne!(refused, "big-op", "the refused op is the blob_get, not the agent op");
        assert!(!crate::worker::forgets(Some("big-op"), &e), "Flow keeps the agent op");
        assert!(laptop.path().join("data/workers/ops/big-op.seq").exists(), "its verdict is kept for the resume");
        // After the update the resume fetches the result without starting the job again.
        drop(admin);
        let mut out = None;
        for _ in 0..50 {
            match r.resume_job("big-op", "job-1", &mut |_: &str, _: &Signal| {}, Arc::new(|_: &str, _: Value| {})).await {
                Err(e) if crate::worker::refused_op(&e).is_some() => tokio::time::sleep(Duration::from_millis(50)).await,
                o => { out = Some(o); break }
            }
        }
        assert_eq!(out.expect("the drain lifted").unwrap().output.unwrap()["big"].as_str().map(str::len), Some(1_200_000));
    }
    ```

    And in `worker/mod.rs` tests: `forgets(Some("big-op"), &e)` is false for a `WorkerUpdating { op: Some("blob-op") }` and true for `op: Some("big-op")`.
  - **Uploads before the agent op's own start** (round-2 cd N6): `agent_job` ships `files:` (`ship_files`) and `follow_job` uploads a big input (`put_blob`) before the `agent_job` op is started, so a drain can refuse one of those. They are re-tagged as the agent op: only the two upload calls are wrapped, `self.ship_files(…).await.map_err(|e| retag(e, op))` in `agent_job` and `self.put_blob(…).await.map_err(|e| retag(e, op))` in `follow_job`, never the whole function (that would re-tag the result's `blob_get` refusal and bring C1 back; the spilled-result test catches it), where `retag` sets a `WorkerUpdating`'s `op` to the agent op id when it is `Some` (the agent op was never created either). A remote test: a job whose input is over 1 MiB, started while a drain is held, fails with `refused_op == Some(<agent op>)`, so `forgets(Some(op), &e)` is true and Flow clears `ctx.remote_op`. After the result has been fetched (`call_inner`'s verdict), a refused `blob_get` is never re-tagged: that op exists.
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat worker::remote`, then `cargo test -p dat --bin dat flow::tests::a_drain`.
Expected: the `updating` test fails: today the start error is a verdict (`Verdict::Err`) and `settled_err` is true; the forbidden test fails the same way; the flow test finds `remote_op` forgotten as a verdict but the error not a wait.

- [ ] **Step 3: Implement.**
  - **`conn`** (:667): `Err(e) if crate::worker::escalates(&e) => return Err(e),`.
  - **`call_on`** (:787-791):

    ```rust
    if let Some(e) = status.strip_prefix("error: ") {
        if e.starts_with(proto::UPDATING) {
            return Err(crate::worker::updating_at_start(&self.name, id, e).into());
        }
        if let Some(d) = e.strip_prefix(proto::FORBIDDEN) {
            return Err(crate::worker::Forbidden { worker: self.name.clone(), detail: d.trim().into() }.into());
        }
        return Ok(Some(Verdict::Err(format!("{op}: {e}"))));
    }
    ```

    And in the follow's `Result` arm (:810-815), before `Some(e) => Ok(Some(Verdict::Err(e)))`: `Some(e) if e.starts_with(proto::FORBIDDEN) => Err(Forbidden { … }.into())`.
  - **`call_inner`** (:845): replace `match self.call_on(…).await? {` with

    ```rust
    let r = self.call_on(&conn, id, op, args, &mut gate, Some(&mut state), on_event).await;
    if r.as_ref().is_err_and(|e| crate::worker::refused_op(e) == Some(id) || e.is::<crate::worker::Forbidden>()) {
        guard.armed = false; // nothing to cancel: no op, or another laptop's
    }
    match r? {
    ```

    so neither the kill-and-retry arm (:856-859) nor the guard runs for them. The same in **`call_once`** (:884).
  - **`serve_fetch_back`** (:1101-1106): map `updating:`/`forbidden:` in the `upload_pack` start status the same way, with `cancel.armed = false`.
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`, `cargo test -p dat --bin dat flow`, then loop the two new remote tests 10 times.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): updating and forbidden refusals keep the connection and the run waits`.

---

### Task 5: size-scaled laptop deadlines and byte liveness (spec §6.2)

**Files:**
- Modify: `crates/dat/src/worker/remote.rs`:
  - constants :31-36 (`SILENCE_LIMIT`, `WRITE_STALL`);
  - `Conn` fields and `spawn` (a `scaled: bool`), `write` :191-216;
  - `get_blob`'s collector timeout :969.

**Interfaces:**
- Produces (module-internal):

  ```rust
  /// Half the 1 Mbit/s floor; 256 KiB/s in tests (decision 11).
  const PAIRED_RATE: u64 = if cfg!(test) { 256 << 10 } else { 64 << 10 };
  /// `max(base, ceil(encoded_bytes / rate))`: the bytes as they travel (a line as written,
  /// a blob as base64). R1a's daemon-side `scaled_by` takes **raw** bytes and encodes inside;
  /// this one doesn't, hence the other name.
  fn scaled_encoded(base: Duration, encoded_bytes: u64, rate: u64) -> Duration;
  /// One line's write deadline: `WRITE_STALL`, or scaled on a paired connection.
  fn write_deadline(len: usize, scaled: bool) -> Duration;
  /// The blob collector's limit: 600 s, or scaled by the base64 size on a paired connection.
  fn blob_deadline(size: u64, scaled: bool) -> Duration;
  ```

- `Conn::spawn(r, w, child, pid_file, alive)`: `scaled` is `alive.is_some()` (only a paired transport has a clock).

- [ ] **Step 1: Write the failing tests** in `remote.rs` tests.

  ```rust
  #[test]
  fn paired_deadlines_scale_with_size() {
      let rate = 64 << 10;
      let stall = Duration::from_secs(25);
      assert_eq!(scaled_encoded(stall, 1 << 20, rate), stall, "a 1 MiB line keeps 25 s");
      assert_eq!(scaled_encoded(stall, 4 << 20, rate).as_secs(), 64, "a 4 MiB line at the floor");
      let blob = scaled_encoded(Duration::from_secs(600), (256u64 << 20).div_ceil(3) * 4, rate); // ceil(5461.3)
      assert_eq!(blob.as_secs(), 5462, "a 256 MiB blob, as base64");
      assert_eq!(write_deadline(1 << 20, false), WRITE_STALL);
      assert_eq!(blob_deadline(1 << 20, false), Duration::from_secs(600));
  }

  /// Bytes of one line arrive slowly: a paired connection whose clock moves stays up, a plain one dies.
  #[tokio::test]
  async fn a_paired_connection_lives_on_decrypted_bytes_not_lines() {
      for paired in [true, false] {
          let (ours, mut theirs) = tokio::io::duplex(1 << 16);
          let (r, w) = tokio::io::split(ours);
          let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
          let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), None, None, alive.clone());
          let feed = tokio::spawn(async move {
              use tokio::io::AsyncWriteExt;
              for _ in 0..25 {
                  let _ = theirs.write_all(b"xxxx").await; // never a newline
                  if let Some(a) = &alive { a.store(now_ms(), Ordering::SeqCst) }
                  tokio::time::sleep(Duration::from_millis(200)).await;
              }
              theirs
          });
          tokio::time::sleep(SILENCE_LIMIT + Duration::from_secs(1)).await;
          assert_eq!(c.is_dead(), !paired, "paired: {paired}");
          c.kill();
          drop(feed.await.unwrap());
      }
  }

  /// A 2 MiB line toward a reader at 512 KiB/s takes 4 s: past WRITE_STALL (2 s in tests), within the scaled 8 s.
  #[tokio::test]
  async fn a_paired_write_gets_the_scaled_deadline() {
      for paired in [true, false] {
          let (ours, theirs) = tokio::io::duplex(64 << 10);
          let (r, w) = tokio::io::split(ours);
          let alive = paired.then(|| Arc::new(AtomicU64::new(now_ms())));
          let c = Conn::spawn(BufReader::new(Box::new(r)), Box::new(w), None, None, alive.clone());
          let (mut tr, mut tw) = tokio::io::split(theirs);
          // Reads the slow way: 64 KiB every 125 ms, 512 KiB/s.
          let reader = tokio::spawn(async move {
              use tokio::io::AsyncReadExt;
              let mut buf = vec![0u8; 64 << 10];
              loop {
                  if matches!(tr.read(&mut buf).await, Ok(0) | Err(_)) { return }
                  tokio::time::sleep(Duration::from_millis(125)).await;
              }
          });
          // Keeps both silence clocks fresh, so only the write deadline can end the connection:
          // a complete line every 500 ms, and the paired clock every 200 ms.
          let keep = tokio::spawn(async move {
              use tokio::io::AsyncWriteExt;
              for i in 0..30u64 {
                  if i % 5 == 0 && tw.write_all(b"{\"pong\":1}\n").await.is_err() { return }
                  if let Some(a) = &alive { a.store(now_ms(), Ordering::SeqCst) }
                  tokio::time::sleep(Duration::from_millis(100)).await;
              }
          });
          assert!(c.send(Msg::Error("e".repeat(2 << 20))).await);
          tokio::time::sleep(Duration::from_secs(5)).await;
          assert_eq!(c.is_dead(), !paired, "paired: {paired}");
          c.kill();
          for h in [reader, keep] {
              h.abort();
              let _ = h.await;
          }
      }
  }
  ```
- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p dat --bin dat worker::remote`
Expected: compile errors naming `scaled_encoded` and `write_deadline`; once they exist, the paired write test fails at `WRITE_STALL`.

- [ ] **Step 3: Implement.**
  - **`Conn::write`:** encode once (`let mut line = proto::encode(&m); line.push('\n');`), then `timeout(write_deadline(line.len(), self.scaled), async { w.write_all(line.as_bytes()).await?; w.flush().await })`. Keep the stall log line, with the deadline it used.
  - **`get_blob`** (:969): `tokio::time::timeout(blob_deadline(r.size, conn.scaled), collect)`, where `blob_deadline(size, true) = scaled_encoded(600 s, size.div_ceil(3) * 4, PAIRED_RATE)`, with `div_ceil` for the seconds.
  - The uploaders' retries (`put_blob` :935-942, `ship_files` :1161-1166) are unchanged: only `Transient` is retried (spec §6.2 "Retries stay as today").
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::remote`, then loop the two new tests 10 times.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): size-scaled deadlines and byte liveness on paired connections`.

---

### Task 6: the laptop's commands: `add --pair`, `--update-endpoints`, `rm`, `status`, `check`

**Files:**
- Modify: `crates/dat/src/worker/client.rs` (`ToolConn` :109-123 gains `via`; `connect` :137-139 takes the root; `over_group` :201-238)
- Modify: `crates/dat/src/worker/cli.rs`:
  - `add` :82-88 (`add_paired`, `update_endpoints` beside it), `rm` :92-98;
  - `connection_fix` :108-123, `check_rows` :127-154 (its `dat` row :141-144).
- Modify: `crates/dat/src/worker/status.rs` (`WorkerStatus` :463-482 gains `via`; `probe` :565-597; `summary` :664-684)
- Modify: `crates/dat/src/worker/setup.rs` (`ToolConn::connect` callers :504, :525)
- Modify: `crates/dat/src/main.rs` (`WorkerCmd::Add` :298-309 and its dispatch :551)
- Modify: `crates/dat/src/worker/testing.rs` (move R1b's `owner` helper from `connector/mod.rs` tests here as `pub(crate) async fn owner_confirms(root, replace, answers)`)

**Interfaces:**
- Produces:

  ```rust
  // client
  impl ToolConn {
      pub async fn connect(root: &Path, name: &str, w: &Worker, client: &str) -> Result<ToolConn>;
  }
  pub struct ToolConn { /* … */ pub via: Option<dat_remote::endpoint::Via> }
  // status
  pub struct WorkerStatus { /* … */ #[serde(skip_serializing_if = "Option::is_none")] pub via: Option<String> }
  // cli
  /// `dat worker add <name> --pair <code>`: pair, then save the entry. With `json`, JSON lines:
  /// {"fingerprint": …, "worker": …} first, then {"done": true, "ok": …, "error"?}.
  pub async fn add_paired(root: &Path, conn: &Connection, name: &str, code: &str, jobs: usize, json: bool) -> Result<()>;
  /// `dat worker add <name> --update-endpoints <code>`: the same pinned key, new endpoints, saved after a handshake.
  pub async fn update_endpoints(root: &Path, conn: &Connection, name: &str, code: &str) -> Result<()>;
  /// Removes the entry; a paired worker then hears `unpair` (best effort, 5 s).
  pub async fn rm(root: &Path, conn: &Connection, name: &str, drop_cleanup: bool) -> Result<()>;
  ```

  CLI:

  ```text
  dat worker add <name> --ssh <u@h[:p]> --worker-root <dir> [--jobs N]      (unchanged)
  dat worker add <name> --pair <code|-> [--jobs N] [--json] [--replace-key]   (`-`: the code on stdin)
  dat worker add <name> --update-endpoints <code>
  ```

- Consumes: Tasks 1-5; R1b `link::{pair_client, unpair_client, PairRefused}`, `paircode::WorkerCode`.

- [ ] **Step 1: Write the failing tests** in `cli.rs` tests.

  ```rust
  /// A laptop bundle with no workers, and a paired worker on a relay.
  async fn laptop_and_worker() -> (tempfile::TempDir, rusqlite::Connection, crate::worker::testing::PairedWorker) {
      let laptop = tempfile::tempdir().unwrap();
      profile::test_bundle(laptop.path(), "{}\n", "{}\n");
      let conn = crate::db::open(&laptop.path().join("data/state.db")).unwrap();
      (laptop, conn, crate::worker::testing::PairedWorker::start(true).await)
  }

  #[tokio::test]
  async fn add_pair_pairs_saves_the_pin_and_status_reports_via() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 2, true).await.unwrap();
      owner.await.unwrap();
      let p = profile::load(laptop.path(), "t").unwrap();
      let entry = &p.workers["desk"];
      assert_eq!(entry.paired.as_ref().unwrap().key, code.worker_pubkey);
      assert_eq!((entry.root.as_str(), entry.jobs), (w.root.path().to_str().unwrap(), 2));
      let all = status::status_all(laptop.path(), &p, &[], Duration::from_secs(10)).await;
      assert!(all[0].reachable && all[0].rtt_ms.is_some(), "{:?}", all[0]);
      assert_eq!(all[0].via.as_deref(), Some("direct"), "the code carried the direct listener too");
      assert!(status::summary(&all[0]).contains("via direct"));
  }

  #[tokio::test]
  async fn a_code_for_another_key_or_an_expired_code_is_refused() {
      let (laptop, conn, w) = laptop_and_worker().await;
      // Neither attempt gets as far as the owner's confirmation: no `pair_wait` session is needed.
      let opts = crate::worker::connector::cli::PairOpts { replace: false, endpoints_only: false, direct: None, json: true };
      let mut code = crate::worker::connector::cli::make_code(w.root.path(), &opts, crate::db::now()).unwrap();
      code.exp = Some(crate::db::now() - 1);
      assert!(add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap_err().to_string().contains("expired"));
      let other = crate::worker::testing::PairedWorker::start(false).await;
      let mut code = crate::worker::connector::cli::make_code(w.root.path(), &opts, crate::db::now()).unwrap();
      code.worker_pubkey = B64.encode(&other.key.public); // XXpsk3 checks the key before msg3
      let e = add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap_err();
      assert!(e.to_string().contains("key"), "{e:#}");
      assert!(profile::load(laptop.path(), "t").unwrap().workers.is_empty(), "nothing saved");
  }

  #[tokio::test]
  async fn update_endpoints_keeps_the_pin_and_needs_a_handshake() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
      owner.await.unwrap();
      let before = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
      assert_eq!(before.direct.as_deref(), Some(w.direct.as_str()), "the pairing code carried the direct listener");
      // An endpoints code with the relay only: a visible change.
      let mut eps = crate::worker::connector::cli::make_code(w.root.path(),
          &crate::worker::connector::cli::PairOpts { replace: false, endpoints_only: true, direct: None, json: true }, crate::db::now()).unwrap();
      eps.direct = None;
      update_endpoints(laptop.path(), &conn, "desk", &eps.encode()).await.unwrap();
      let saved = profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap();
      assert_eq!((saved.direct.as_deref(), &saved.key), (None, &before.key), "endpoints changed, pin kept");
      // New endpoints that don't answer are never saved.
      let mut dead = eps.clone();
      dead.relay = Some("ws://127.0.0.1:9".into());
      assert!(update_endpoints(laptop.path(), &conn, "desk", &dead.encode()).await.is_err());
      assert_eq!(profile::load(laptop.path(), "t").unwrap().workers["desk"].paired.clone().unwrap(), saved);
      let mut wrong = eps.clone();
      wrong.worker_pubkey = B64.encode([5u8; 32]);
      assert!(update_endpoints(laptop.path(), &conn, "desk", &wrong.encode()).await.unwrap_err().to_string().contains("another worker key"));
  }

  #[tokio::test]
  async fn rm_of_a_paired_worker_unpairs_it_there() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
      owner.await.unwrap();
      rm(laptop.path(), &conn, "desk", false).await.unwrap();
      let left = dat_remote::server::store::Records { dir: &crate::worker::connector::files::dir(w.root.path()), file: "controllers.json" }.list().unwrap();
      assert!(left.is_empty(), "the worker forgot this laptop");
  }

  /// Spec §12: a crash between the worker's commit and the laptop's save. The same code again saves.
  #[tokio::test]
  async fn a_save_lost_after_the_commit_is_recovered_with_the_same_code() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      // The worker commits; the laptop "crashes" before its save (the test calls only the pairing).
      let me = crate::worker::paired::laptop_key(laptop.path()).unwrap();
      crate::worker::link::pair_client(&code, &me, "laptop").await.unwrap();
      owner.await.unwrap();
      assert!(profile::load(laptop.path(), "t").unwrap().workers.is_empty());
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
      assert!(profile::load(laptop.path(), "t").unwrap().workers.contains_key("desk"), "saved without asking the owner again");
  }

  /// A revoked laptop pairs again under the same name, with a run still pinned to the worker.
  #[tokio::test]
  async fn a_revoked_laptop_re_pairs_its_existing_entry() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 2, false).await.unwrap();
      owner.await.unwrap();
      conn.execute_batch(r#"INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('R-1', 'ESCALATED', '{"worker":"desk"}', 1, 1)"#).unwrap();
      crate::worker::connector::cli::controllers_rm(w.root.path(), &crate::worker::hostname(), true).await.unwrap();
      let (code, owner) = crate::worker::testing::owner_confirms(w.root.path(), false, vec![true]).await;
      add_paired(laptop.path(), &conn, "desk", &code.encode(), 1, false).await.unwrap();
      owner.await.unwrap();
      let p = profile::load(laptop.path(), "t").unwrap();
      assert_eq!(p.workers["desk"].jobs, 2, "the entry was updated, not replaced");
      crate::worker::client::ToolConn::connect(laptop.path(), "desk", &p.workers["desk"], "x").await.expect("admitted again");
  }

  #[tokio::test]
  async fn add_pair_refuses_a_bad_row_before_it_dials() {
      let (laptop, conn, w) = laptop_and_worker().await;
      let code = crate::worker::connector::cli::make_code(w.root.path(),
          &crate::worker::connector::cli::PairOpts { replace: false, endpoints_only: false, direct: None, json: true }, crate::db::now()).unwrap();
      assert!(add_paired(laptop.path(), &conn, "local", &code.encode(), 1, false).await.unwrap_err().to_string().contains("reserved"));
      assert!(dat_remote::server::store::Records { dir: &crate::worker::connector::files::dir(w.root.path()), file: "controllers.json" }
          .list().unwrap().is_empty(), "nothing reached the worker");
  }

  #[tokio::test]
  async fn check_names_the_typed_reason_for_a_paired_worker() {
      let (laptop, _conn, w) = laptop_and_worker().await; // this laptop isn't a controller
      let yaml = format!("workers:\n  desk: {{root: /w, paired: {{key: {}, relay: '{}', room: {}}}}}\n",
          B64.encode(&w.key.public), w.relay.clone().unwrap().0, w.relay.clone().unwrap().1);
      profile::test_bundle(laptop.path(), &yaml, "{}\n");
      let p = profile::load(laptop.path(), "t").unwrap();
      let rows = check_rows(laptop.path(), &p, "desk", &p.workers["desk"], Duration::from_secs(10)).await;
      assert!(!rows[0].ok && rows[0].detail.contains("no longer accepts this laptop: pair again"), "{}", rows[0].detail);
  }
  ```

  Add a `main.rs` test that `dat worker add desk --pair X` and `--update-endpoints X` parse, that `--pair` with `--ssh` is a usage error, and that `--ssh` alone still needs `--worker-root`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `cargo test -p dat --bin dat worker::cli`
Expected: compile errors naming `add_paired`, `update_endpoints`, `owner_confirms` and the new `connect` signature.

- [ ] **Step 3: Implement.**
  - **`ToolConn::connect(root, name, w, client)`.** With `w.paired`: `paired::open(root, name, p)`, then `over_group(name, o.r, o.w, client, None, Default::default())` and set `via = Some(o.via)`. Otherwise today's body (`via: None`). Update the callers: `cli.rs:130`, `status.rs:569` (thread `root` from `status_all` into `probe`), `setup.rs:504` and `:525`.
  - **Fix hints for paired rows** (review M13): `status::summary`'s stale-images tail (`status.rs:683`), `doctor_rows`' "`dat worker setup {}` fixes what it can" (`status.rs:635`), `stale::mark` (`stale.rs:131-138`) and `check_rows`' stale judgement take a `paired: bool` (from `w.paired.is_some()` or `WorkerStatus`, which gains `paired: bool`) and name `dat worker setup --local` on the worker instead. A test per site: a paired status with a stale image never says `dat worker setup desk`.
  - **`status::probe`:** set `s.via = c.via.map(|v| v.as_str().to_string())`. `summary`: after "reachable in N ms", add `via relay`/`via direct` when set. For an unreachable paired worker, `s.error` is the typed error's text.
  - **`cli::connection_fix`:** for `w.paired.is_some()` return `e` unchanged: the typed texts already name their fix. In `check_rows`, the `Connection` row says `handshake in N ms via relay` when `c.via` is set; the `dat` row for a paired worker whose version differs says "{v} on the worker, {here} here: its owner updates dat there".
  - **`add_paired(root, conn, name, code, jobs, json)`:**
    1. `WorkerCode::decode(code)`; `ensure!(c.is_pairing(), "this is an endpoints code: \`dat worker add {name} --update-endpoints <code>\`")`; `ensure!(c.exp > now, "the code expired; ask the worker's owner for a new one (\`dat worker pair\`)")`; the name is free (as `add` checks, :84), **or** it is a paired entry whose `paired.key` equals the code's `worker_pubkey`: then this is a re-pairing after the worker revoked this laptop (round-2 cd N2), and step 4 updates that entry's root and endpoints in place, keeping its name, `jobs` and `drain`, which leaves runs pinned to it valid. A paired entry with another key is refused unless `--replace-key` is given (a re-keyed worker, spec §5.6): then the command prints the old and new key fingerprints, and with `--json` emits them in its first line, before it dials. An SSH entry is refused as today. Then (decision 12) build the row with a placeholder root `/pending` and run `Worker::check(name)` on it, and read `settings::workers_read(root)`'s revision: any refusal happens here, before the worker is contacted. A code of `-` is read from stdin first (one line, trimmed; decision 13).
    2. `let me = paired::laptop_key(root)?;` print `confirm on the worker: this laptop's key is <fingerprint>` (or, with `json`, `{"fingerprint": fp, "worker": c.name}`) and flush.
    3. `link::pair_client(&c, &me, &crate::worker::hostname())`, up to 3 attempts while the code is valid, retrying errors that are neither `PairRefused` nor `noise::KeyMismatch` (a lost reply: R1b's used-code retry answers it), and also `PairRefused` whose text says "another laptop is being confirmed" (a previous attempt of ours that a relay blip ended), with 5 s, 10 s, 20 s waits while the code is valid (review M7). A `KeyMismatch` → `bail!("the worker answering this code has another key than the code names: …")`; `PairRefused(why)` → `bail!("{} refused the pairing: {why}", c.name)`.
    4. Save with `edit(…)`: a `WorkerRow { name, ssh: None, command: None, root: reply["root"], jobs, drain: false, paired: Some(Paired { key: c.worker_pubkey, relay: c.relay, room: c.room, direct: c.direct }) }`. The message: `paired worker {name} ({reply.worker}, dat {release}); next: \`dat worker check {name}\``. The reply's `root` must pass `Worker::check` (absolute); a failing save after the commit ends with the recovery text of decision 12.
    5. With `json`, finish with `{"done": true, "ok": true}`, or `{"done": true, "ok": false, "error": …}` and exit code 0 (as `setup::run_cli` does, `setup.rs:590-623`).
  - **`update_endpoints(root, conn, name, code)`:**
    - decode the code; a pairing code is accepted too, and its secret ignored;
    - the entry exists and is paired;
    - `ensure!(c.worker_pubkey == entry.key, "this code is for another worker key than {name}'s pin; if the worker was re-keyed, pair it again")`;
    - open the **unfiltered** `new.endpoints()` (not `paired::endpoints`, which may drop the new direct address behind an old `direct-failed` mark; review M6) with the same classification as `paired::open`, drop it, remove `data/workers/<name>/direct-failed`, then save `new` with `edit`.
  - **`rm`:** read the entry first; do the existing `edit_with` removal; then, when it was paired and no other profile under `profiles/` and `config/local/` has an entry with the same `paired.key` (decision 14; else print "kept this laptop's pairing on {name}: profile P still uses it"), `tokio::time::timeout(5 s, link::unpair_client(&entry.endpoints(), &key, &me))`. Print "told {name} to forget this laptop", or "couldn't reach {name}: its owner can remove this laptop there (`dat worker controllers rm {hostname}`)". `main.rs` awaits it (`rm` becomes async).
  - **`main.rs` `Add`:** `ssh: Option<String>`, `worker_root: Option<String>`, `pair: Option<String>` (`-` reads stdin), `update_endpoints: Option<String>`, `jobs`, `json`. Use clap groups: exactly one of `--ssh`, `--pair`, `--update-endpoints`; `--worker-root` is required with `--ssh` and refused otherwise. Dispatch to `add`, `add_paired` or `update_endpoints`.
  - **`testing::owner_confirms`:** R1b's `owner` helper, moved here (and the connector tests changed to call it).
- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat worker::`, then `cargo test -p dat --bin dat tests`, then `cargo test -p dat --test worker_cli`.
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): dat worker add --pair, --update-endpoints, and unpair on rm`.

---

### Task 7: faults through a real relay, the e2e script, and a final check (spec §8, §12)

**Files:**
- Modify: `crates/dat/src/worker/paired.rs` (integration tests)
- Create: `scripts/worker-relay-e2e.sh` (from `scripts/worker-loopback-e2e.sh`)

**Interfaces:** none new.

- [ ] **Step 1: Write the integration tests** in `paired.rs`. Each uses a `PairedWorker` on a relay, a laptop root with `laptop_key` admitted, and a `RemoteExecutor` over `Transport::Paired` with fast `Timing` (base 50 ms, max 200 ms, give_up 30 s). An agent op is `r.agent_job(fake_job(...), op, sink, box_sink)` followed through its `on_line` sink; collect its lines.

  1. **`a_job_survives_a_relay_restart_without_duplicate_lines`:**
     - start a 40-line job (100 ms gap);
     - after 5 lines, `PairedWorker::restart_relay()` (R1b Task 4's fixture: aborts the relay and rebinds its address);
     - the connector re-registers and the executor reconnects;
     - the job ends with exactly 40 lines, in order, and `data/jobs/job-1/stream.jsonl` has 40 lines;
     - the executor's connection is a new one afterwards (`live_conn` is not `Arc::ptr_eq` to the one before), so the test can't pass on a connection that never dropped.
  2. **`a_job_survives_a_connector_restart`:** the same with `stop_connector` and `start_connector`. The daemon's op never fails.
  3. **`revocation_mid_op_escalates_and_keeps_the_op`:**
     - start a job;
     - `connector::cli::controllers_rm(root, "laptop", true)` (`--keep-ops`);
     - the executor's next connect returns `Unpaired`;
     - `settled_err` is false and the laptop's seq file for the op still exists (Flow keeps `ctx.remote_op`);
     - the daemon still runs the op.
  4. **`a_cancel_during_an_outage_is_delivered_on_the_next_connection`:**
     - start a job;
     - `stop_connector`;
     - `r.cancel(op)` returns at once, and `data/workers/desk/pending-cancels/<op>` exists;
     - `start_connector`, then make any call (`r.probe`);
     - the daemon's op becomes `Cancelled` and the pending file goes.
  5. **`a_phone_room_and_a_worker_room_share_one_relay`:**
     - on the worker's relay, a second room owner on `room::HOST_PATHS` (a `room::Owner` with another secret) takes a dialer on `/v1/phone/<room>` and echoes one binary message;
     - meanwhile the executor runs a job on the worker;
     - neither is disturbed.
  6. **`a_fetch_interrupted_by_a_relay_restart_is_retried`** (spec §12 fault row "kill the relay mid-git-fetch"): a `sync_code` of a repo with a large commit (`testing::repo_with_commits` plus a 20 MiB file) through the paired executor; `restart_relay` once the daemon reports its tunnel (poll its `tunnels` map); `sync_code` still succeeds (its 3 attempts) and the worker has the commit.
  7. **`a_slow_link_keeps_deadlines_and_liveness`** (spec §12 "throttled link", in-process; round-2 cd N1):
     - **The shaper** is a delay line, not a sleep per write: a test-only "relay front" on loopback that the entry's relay URL points at forwards each direction to the real relay through a token bucket of 1 MiB/s, and stamps each forwarded chunk so it is released 300 ms after it arrived, without holding back the next one. Throughput is then 1 MiB/s, four times the 256 KiB/s test scaling rate, latency included.
     - **Sizes** are chosen to pass each LAN-sized test deadline and need its scaling:
       - a 3 MiB `files:` shipment (4 MiB as base64: about 4 s, past the 2 s test `FILES_DEADLINE`, within its scaled 16 s);
       - a 6 MiB blob up (8 MiB as base64: about 8 s, past the 5 s test `BLOB_DEADLINE`, within the scaled 32 s);
       - one 3.5 MiB RPC line, larger than the 1 MiB `DUPLEX` buffer, so `Conn::write` waits about 2.5 s for the link, past the 2 s test `WRITE_STALL`, within its scaled deadline.
     - The 6 MiB blob down is checked to arrive; the laptop's collector keeps 600 s under test, so its scaling stays covered by Task 5's unit test.
     - The connection is never killed for silence meanwhile.
  7b. **`throttled_transfers_at_the_spec_floor`**, `#[ignore]`d (spec §12's full sizes; run by hand: `cargo test -p dat --bin dat worker::paired::tests::throttled -- --ignored --test-threads=1`, about an hour): the same delay line set to 1 Mbit/s each way and 300 ms. Under `cfg(test)` the two scaling rates (R1a's `SCALE_RATE`, this plan's `PAIRED_RATE`) are read from one test-only `AtomicU64` that defaults to 256 KiB/s; this test sets it to the release 64 KiB/s first, so the deadlines are the real formula over the test-sized base constants. The same test-only override also raises the laptop's tunnel caps to their release values (`TUNNEL_TOTAL_MAX` 2 GiB and `TUNNEL_BYTES_MAX` 64 MiB, which are 16 MiB and 1 MiB under `cfg(test)`, `remote.rs:40-45`): otherwise the 200 MiB download would stop at the cap, not at a deadline. Because the override is process-wide, run 7b alone: `cargo test -p dat --bin dat worker::paired::tests::throttled -- --ignored --test-threads=1`, never with `--include-ignored`. Through it: a 200 MiB blob up and down, an 8 MiB `files:` shipment, and four 64 MiB uploads holding the blob slots while a fifth, small one waits for a slot and then finishes. It replaces a manual netem run, which would shape only egress and needs a scripted job.
  8. **`direct_then_relay_and_back`:**
     - an entry with both endpoints connects `via: direct`;
     - abort the connector's direct listener (stop the connector and restart it with `listen` pointing elsewhere), drop the connection: the next connect is `via: relay`;
     - `direct-failed` exists.
- [ ] **Step 2: Run them**

Run: `cargo test -p dat --bin dat worker::paired`, then loop 10 times: `for i in $(seq 10); do cargo test -p dat --bin dat worker::paired -q || break; done`.
Expected: PASS. A failure here is a real bug in Tasks 3-5 or in R1b: fix it there, with its own failing unit test first.

- [ ] **Step 3: Write `scripts/worker-relay-e2e.sh`.** Copy `scripts/worker-loopback-e2e.sh` and change:
  - gate it on `DAT_WORKER_E2E=1`, as the original does (:16-19); build `dat` and `dat-relay`;
  - start `target/debug/dat-relay serve --listen 127.0.0.1:<free port> --allow-room <room>` after `dat --root "$W" worker connector relay init ws://127.0.0.1:<port>` printed the room;
  - in `$W`: `dat worker daemon` and `dat worker connector serve` in the background (their pids in the trap's cleanup);
  - images on `$W`: once, with a temporary loopback `command: [dat, worker, rpc, --root, $W]` entry and `dat worker setup` (decision 10);
  - pairing:
    - `mkfifo "$T/answer"; exec 3<>"$T/answer"` (open read-write, so neither side blocks in `open()`; review M9);
    - `dat --root "$W" worker pair --json <&3 > "$T/pair.out" &`;
    - read the code from the first line of `pair.out`;
    - `printf '%s\n' "$CODE" | dat --root "$L" worker add w --pair - --json &` (decision 13);
    - wait for the `pending` line in `pair.out`, then `echo y >&3`;
    - wait for both to finish;
  - replace the original's "kill the pipe" fault with "kill and restart `dat-relay` on the same port" and "kill and restart the connector", both during the lead's job; keep its "kill the daemon" fault and all its checks (no duplicate transcript lines, the job redone from its checkpoint after the daemon kill, `box_exec` reaching the laptop);
  - `dat worker status w --json` shows `"via":"relay"`;
  - `RELAY_DROP_EVERY=<s>` (optional): a loop that kills and restarts `dat-relay` every `<s>` seconds for the whole run; with it set, the script runs its own issue-track run (calcstack, profile `e2e`, worker entry `w` = the paired worker) and then the PR review track the way `scripts/worker-review-loopback-e2e.sh` drives it against that same entry (spec §12 "a relay that drops every connection every N seconds"), and checks that both reach their end state.
- [ ] **Step 4: Final check**
  - `cargo test -p dat`.
  - `bash -n scripts/worker-relay-e2e.sh`; run it with `DAT_WORKER_E2E=1` if Docker and credentials are available, else say so in the PR body.
  - `cd app && pnpm check`.
  - The clippy diff shows no added lines.
  - `grep -rn 'transport_argv()' crates/dat/src` shows only `Transport::of` and the SSH-only paths (`setup`'s shell, `client::ToolConn` for non-paired entries).
  - `pgrep -a sleep` and `pgrep -af 'dat (worker|relay|serve)'` show nothing you started.
- [ ] **Step 5: Commit**

Commit `test(worker): relay and connector faults for paired workers, and the relay e2e script`.

## Execution order and parallelism

- Task 1 (profile) may start before R1a and R1b are done. Task 2 (types) touches other files and may run in parallel with Task 1, but needs R1a's Task 1 (`proto::UPDATING`, `FORBIDDEN`) and R1b's Task 3 (`link::Refuse`); Task 4's `updating:` tests need R1a's Task 4 (every new op refused while drained, reads included).
- Task 3 needs Tasks 1-2 and R1b's Task 4. Task 4 needs Task 3 (its last test uses `Transport::Paired`) and R1a's Tasks 3-4.
- Task 5 needs Task 3 (`Conn`'s clock). It may run in parallel with Task 4 only if one of them rebases: both edit `remote.rs`. Prefer 3 → 4 → 5.
- Task 6 needs Tasks 1-3 and R1b's Tasks 5-6; Task 7 comes last.
- Plan R1d may start its dat-api and TypeScript work once Task 6's CLI shapes (`add --pair --json` lines, `WorkerStatus.via`) are merged.
