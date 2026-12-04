# Worker relay, Plan R3c: the worker's machine token, relay close codes, and the hosted end-to-end test

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A worker connector runs on the hosted relay of R3b with a machine token from R3a, and its owner can see and fix what goes wrong:
- `dat worker connector relay init <url> --token-file <f>` and `relay token --token-file <f>` store the machine token (and, from a `dat org token … --out` file, its id and expiry) in `data/worker/relay.json`; `relay token` keeps the room and its secret and restarts the connector; `relay show` prints the URL, room, token id and expiry and the last relay close code with what to do, never the secret or token;
- the connector names 4402, 4411 and 4412 in its log and in `connector-state.json`, and retries at their paces (30 s, 5 min, 60 s);
- a token that expires within 14 days (or has expired) is reported in the connector's `welcome`, so `dat worker status` and Settings → Workers warn on the laptop (spec §11);
- an in-process end-to-end test with `TestOrg` + a `Tokens`-mode `dat-relay` + a paired worker covers spec §12 acceptance step 7: a revoked machine token takes the worker offline at the next snapshot, and `relay token` brings it back on the same room with the pairing untouched.

**Architecture:**
- `crates/remote/src/room.rs`'s `Owner` gains per-code pauses beside its `slow_codes`; the connector (`worker/connector/mod.rs`) passes its three new codes with paces from `Tuning`, and `RelayState` words them. The laptop needs no change for these codes: it never sees them (the relay forgets the room, so a dialer gets 4404, `worker/paired.rs:137-163` → `WorkerOffline`), which is exactly spec §8's "worker offline".
- The token file is read by `dat_org::token::read_token_file` (R3a), so the worker and `dat org login` (R3d) accept the same files.
- The expiry note is computed at each hello from `relay.json`'s stored expiry (the connector reads the file at start; `relay token` restarts it), and travels as an optional `welcome.relay_token`, like R2d's `welcome.update` (`worker/link.rs:49-58`).

**Tech Stack:** Rust 2021, tokio, serde; `dat-org` (lib; `testing` in dev-dependencies), `dat-relay`; React/TypeScript (`app/src/Workers.tsx`).

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R3c covers:

| Section | Covers |
|---|---|
| §5.6 "Relay token" | `relay token --token-file` replaces the token, keeps the room and secret; laptops see only a reconnect |
| §7.5 Client storage, Worker | the machine token only in `relay.json` (0600), written by `relay init|token --token-file`; no `dat org login` on a worker |
| §7.5 Rotation (worker) | mint a new token for the same machine handle, then `relay token` |
| §8 rows 4411, 4412, 4402, 4429 | the connector's log, retry paces (5 min, 60 s, 30 s), `relay show`; the laptop's "worker offline" |
| §4.3 "Changes that need a connector restart" | `relay token` restarts `dat-worker-connector.service` (or prints "restart the connector") |
| §10.3 `relay init … [--token-file <f>]`, `relay token`, `relay show` | the commands, `--allow-room` printed only for a self-hosted relay |
| §11 "the relay token's expiry warning when the connector reports one" | `welcome.relay_token`, `dat worker status`, Settings → Workers |
| §12 Acceptance 7 | automated in-process (Task 4); the manual run on a real network stays manual (R3d's docs) |
| §12 Integration "pair … → a full op through the relay" (hosted variant) | Task 4 |

**Depends on:** R3a (Task 1 for `read_token_file`; Tasks 5-6 for `TestOrg` and `admin::quotas` in Task 4), R3b (Task 1's close-code constants and `Admission::Tokens` for Tasks 1 and 4; Tasks 2 and 5 for Task 4's fetch loop).

## Decisions

| # | Decision | Why |
|---|---|---|
| U1 | `crates/org` (binary `dat-org`) lives in this repo, MIT. | User decision (spec §15 Q5). |
| U2 | Hosted deployment is out of R3 (R3d's script deploys on bare metal; no test runs it against a real host). There is **no built-in hosted relay URL**: `relay init <url>` keeps requiring the URL. | User decision; the domain is spec §15 Q1, still open. |
| U3 | Quota defaults are spec §7.3's, set per org in the service. | User decision. |
| 1 | A token file is JSON (`TokenFile`, written by `dat org token create|self|recover --out`, R3d) or one line holding only the token; `-` reads it from stdin. The token is never an argument. From JSON the worker keeps `id` and `expires_at`; from a bare line both are unknown and `relay show` says "token id and expiry unknown (the file held only the token)". | The spec has the worker show "the token's id and expiry" (§10.3) without a network call to the org service (the worker doesn't know its URL); codes and secrets never go in argv (R1d ruling). |
| 2 | `RelayCfg` gains `token_id: Option<String>` and `token_expires_at: Option<i64>`, both `#[serde(default, skip_serializing_if = "Option::is_none")]`, so R1's `relay.json` files read unchanged. | Additive. |
| 3 | `relay init` prints `on the relay: --allow-room <room>` only when no token is stored; with a token it prints `token <id>` and the expiry instead. `relay init --force` keeps the token (R1's rule, `connector/cli.rs:13-14`) unless `--token-file` names a new one. | §10.3 "(and the `--allow-room` line for a self-hosted relay)". |
| 4 | `relay token --token-file <f>` refuses without a `relay.json` ("run `dat worker connector relay init <url> --token-file <f>` first"); it writes under the worker dir's store lock (as `relay_init`, `cli.rs:18-19`) and then calls `restart_connector` (`cli.rs:44-55`). | §4.3, §5.6. |
| 5 | Retry paces: 4411 → `Tuning.token_retry` (5 min), 4412 → `Tuning.admission_retry` (60 s), 4402 → `backoff_max` (30 s, by adding it to `slow_codes`). `Owner` gets `code_pauses: Vec<(u16, Duration)>`: a close with a listed code sleeps exactly that pause, and the doubling backoff is untouched by it. | §8's rows give the three paces; `slow_codes` alone can only say "backoff_max". |
| 6 | Log lines (once per change, as `RelayState` does, `connector/mod.rs:773-805`): 4411 "the relay refused this worker's token (invalid, expired or revoked): an org admin mints a new one (`dat org token create --handle <name> --machine --out <f>`), then `dat worker connector relay token --token-file <f>`; retrying every 5 min"; 4412 "the relay can't check tokens now (its org service is unreachable); retrying every 60 s"; 4402 "relay quota exceeded (<reason>): close another connector using this token or org, or ask an org admin; retrying every 30 s". `connector-state.json`'s `relay` object gains `"code": <u16>` for a close. | §8: "logs a configuration error", "the connector's log and `relay show` on the worker name the cause". |
| 7 | `welcome.relay_token` is `{"id": <id or null>, "expires_at": <unix>}`, sent only when the stored expiry is within 14 days of the worker's clock (or past). `dat worker status` appends "relay token expires <YYYY-MM-DD>" or "relay token expired <YYYY-MM-DD>"; the connector logs the same once at start. | §11 asks for a warning "when the connector reports one"; 14 days gives an admin time to mint and the owner to swap. |
| 9 | **Ruling (grill r1, codex I1):** a machine token is only ever sent over `wss://`, or `ws://` to a loopback host (`127.0.0.1`, `[::1]`, `localhost`: tests and an operator on the relay's host). `relay init` with a token, `relay init --force` that keeps a token, and `relay token` refuse any other URL ("a relay token travels only over wss://"); the connector refuses to start its relay loop with a token on such a URL (a hand-edited `relay.json`) and logs why. Token-free self-hosted `ws://` behaviour is unchanged. The WebSocket dial follows no redirects and reads no proxy variables (tokio-tungstenite does neither), so no extra client setting is needed there. | The relay operator may see the token (spec §7.1), nobody else may. |
| 10 | A JSON token file whose `handle` is present and doesn't start with `machine-` is refused ("a member token belongs on a laptop: `dat org login`"); after storing a token, `relay init|token` print "delete <file>: the token now lives in relay.json" (not for stdin). | A member token sent to the relay would show a `store`/`admin` credential to the relay operator (spec §7.5, D17; grill r1 claude-cd M4). |
| 11 | Close reasons from the relay are cleaned with `paired.rs`'s `peer_text` (`paired.rs:171`, made `pub(crate)`: no control characters, at most 80 chars) before they are logged, written to `connector-state.json` or shown by `relay show`. | A hostile relay must not write terminal escapes into the journal or the owner's terminal (grill r1 claude-cd M5). |
| 8 | The end-to-end test lives in `worker/paired.rs`'s test module (its helpers `laptop_and_worker`, `executor`, `job_with`, `until` are there, `paired.rs:385-440`), with a new `PairedWorker::start_hosted(&TestOrg)` in `worker/testing.rs`. | Reuse the established relay test harness. |

## Left to later plans

- **R3d:** `dat org …` on the laptop (including `token create --machine --out <f>`, which writes the JSON token file this plan reads), the deploy script, and the docs (`docs/features/workers.md`, `docs/relay.md` operator section, `docs/MANUAL.md`) for these commands.

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands** (one filter; `dat` has no lib target): `CARGO_HOME=/tmp/ch cargo test -p dat-remote room::`, `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`, `… worker::paired`, `… worker::status`, `… worker::link`, `… worker::client`. A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real:** relays, `TestOrg` and connectors in-process on loopback; worker roots in `tempfile` dirs; `restart_connector` never runs `systemctl` under `cfg!(test)` (`cli.rs:47`); no `~/.local/share`, no real SSH host.
- **R1/R2 behaviour unchanged:** every existing connector and paired test passes; a `relay.json` without a token works as before.
- **Types decide, never texts** (R1c): the laptop's handling stays on `WorkerOffline`; no code matches a close reason's text.
- **App check:** `cd app && pnpm check && pnpm build` after Task 3.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat -p dat-remote --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r3c-clippy-base.txt`; after each task the same into `/tmp/r3c-clippy-now.txt` and `diff`. Added lines are yours; `dat-remote` stays fully clean.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a fresh, uniquely named file with the Write tool and committed with `git commit -F <file>` as its own Bash command; check with `git log -1 --oneline`; the message ends with a blank line and `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never push.
- **Verification at the end of each task:** the task's test filters, then the clippy diff. Run the whole `CARGO_HOME=/tmp/ch cargo test -p dat` in Tasks 2 and 5.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat worker|dat-relay|dat-org'` show nothing you started.

---

### Task 1: the connector's close codes 4402, 4411, 4412 and their retry paces

**Files:**
- Modify: `crates/dat/src/worker/paired.rs` (`peer_text` :171 becomes `pub(crate)`), `crates/remote/src/room.rs` (`Owner` :49-67; `run` :112-153; the test owner literal :277-285; a new test), `crates/remote/src/server/mod.rs` (the phone host's `Owner` literal :110-120: `code_pauses: vec![]`), `crates/dat/src/worker/connector/mod.rs` (`Tuning` :34-56; constants :77-84; `RelayState::on` :773-805; `start_loops`' `Owner` :981-992), `crates/dat/src/worker/testing.rs` (`FAST` :493-500)

**Interfaces:**
- Consumes: R3b's `dat_relay::{CLOSE_QUOTA, CLOSE_TOKEN, CLOSE_ADMISSION}`.
- Produces:

  ```rust
  // dat_remote::room::Owner
  /// Close codes with a fixed retry pause (worker connectors: 4411 5 min, 4412 60 s); checked before
  /// `slow_codes`, and the doubling backoff is left as it was.
  pub code_pauses: Vec<(u16, Duration)>,

  // worker::connector::Tuning
  /// After a 4411 close (spec §8: every 5 min).
  pub token_retry: Duration,
  /// After a 4412 close (spec §8: every 60 s).
  pub admission_retry: Duration,
  ```

  `Tuning::default()` sets 300 s and 60 s; `FAST` sets 400 ms and 300 ms. `start_loops` builds `slow_codes: vec![RELAY_BAD_ROOM, RELAY_FORBIDDEN, RELAY_REPLACED, dat_relay::CLOSE_QUOTA]` and `code_pauses: vec![(dat_relay::CLOSE_TOKEN, tuning.token_retry), (dat_relay::CLOSE_ADMISSION, tuning.admission_retry)]`.

- [ ] **Step 1: Write the failing tests.**
  - `room.rs`: `a_code_with_its_own_pause_is_retried_at_that_pause`: a test server (`tokio::net::TcpListener` on `127.0.0.1:0` + `tokio_tungstenite::accept_async`) that closes every socket with 4411 at once and records each accept's `Instant`; an `Owner` with `backoff_first: 10 ms`, `backoff_max: 50 ms`, `code_pauses: vec![(4411, Duration::from_millis(300))]`; after three accepts, each gap is ≥ 300 ms; and a second server closing with 4000 under the same owner settings shows gaps < 200 ms (doubling to 50 ms).
  - `connector/mod.rs` tests: `relay_close_codes_are_named_with_their_fix` — `RelayState::on` for `Event::Closed { code: 4411, reason: "token invalid, expired or revoked", registered: false }` writes `connector-state.json` with `{"relay": {"event": "closed 4411 token invalid, expired or revoked", "code": 4411, "at": …}}`, and the returned/logged line (factor the line into `fn relay_line(e: &Event) -> String`) contains `relay token --token-file`; 4412's line contains "org service is unreachable" and "60 s"; 4402's contains "quota" and the reason.
  - `connector/mod.rs` tests: `a_connector_with_a_refused_token_records_4411` — `let clock = TestClock::new(T0)` (`T0 = 1_900_000_000`), `let t = Tokens::with_timing(clock.clock(), Duration::from_secs(600), Duration::from_millis(20))`, `t.install(Snapshot { issued_at: T0, tokens: vec![] }, T0)` (fresh and empty: every token is unknown, so 4411, never 4412); a `dat_relay::run` with `Admission::Tokens(t)` on `127.0.0.1:0`; a worker root whose `relay.json` (written with `cli::relay_init(root, "ws://127.0.0.1:<port>", false, Some(&tf))`, `tf` a `TokenFile` of `dat_org::token::new_token("oaaaaaaaaaaaa")`) names it; a test daemon started as `PairedWorker::start_with` does (with `update: None` the connector's loops start only once the daemon answers); the connector started with `serve_with(…, FAST, …)`. Within 5 s `connector-state.json`'s `relay.code` is 4411.
  - `connector/mod.rs` tests: `a_hostile_close_reason_is_cleaned` — `RelayState::on` with a 4402 reason holding `"\x1b[31m"` and 200 chars writes and logs a reason without control characters and at most 80 chars (decision 11).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-remote room:: && CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector::tests::relay_`
Expected: FAIL (`code_pauses` is no field of `Owner`).

- [ ] **Step 3: Implement.** In `Owner::run`, after the event:

  ```rust
  let fixed = match &end_code { Some(c) => self.code_pauses.iter().find(|(k, _)| k == c).map(|(_, p)| *p), None => None };
  tokio::time::sleep(fixed.unwrap_or(pause)).await;
  if fixed.is_none() {
      pause = (pause * 2).min(self.backoff_max);
  }
  ```

  where `end_code` is the close frame's code of this session (None for `Ended` and `Unreachable`). `RelayState::on` matches the three new constants per decision 6, cleans every reason with `peer_text` (decision 11), and adds `"code"` to the state JSON for `Event::Closed`.

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat-remote && CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(worker): name relay quota, token and admission closes and retry at their paces`.

---

### Task 2: the machine token in `relay.json`: `relay init --token-file`, `relay token`, `relay show`

**Files:**
- Modify: `crates/dat/Cargo.toml` (`dat-org = { path = "../org", default-features = false }`; dev: `dat-org = { path = "../org", features = ["testing"] }`), `crates/dat/src/worker/connector/files.rs` (`RelayCfg` :38-51), `crates/dat/src/worker/connector/cli.rs` (`relay_init` :13-31; new `relay_token`; `relay_show` :240-257; tests near :630-640), `crates/dat/src/main.rs` (`ConnectorRelayCmd` :491-502; dispatch :684-689), `crates/dat/src/worker/testing.rs` (`assemble`'s `relay_init` call :563), the other `relay_init` callers in `crates/dat/src/worker/connector/mod.rs` tests (:1612, :2119, :2158, :2568: pass `None`), `crates/dat/src/worker/connector/mod.rs` (`start_loops` :965-1000: decision 9's refusal for a token on an insecure URL), `crates/dat/tests/worker_cli.rs` (help text)

**Interfaces:**
- Consumes: R3a's `dat_org::{token::read_token_file, wire::TokenFile, day::rfc3339}`.
- Produces:

  ```rust
  // files.rs
  pub struct RelayCfg {
      pub url: String,
      pub secret: String,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub token: Option<String>,
      /// From a JSON token file (decision 1).
      #[serde(default, skip_serializing_if = "Option::is_none")] pub token_id: Option<String>,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub token_expires_at: Option<i64>,
  }

  // cli.rs
  /// A token file's content: `-` is stdin. Refuses a member token (decision 10).
  pub fn read_token_arg(path: &Path) -> Result<dat_org::wire::TokenFile>;
  /// Decision 9: Ok for `wss://`, or `ws://` to a loopback host.
  pub fn token_url_ok(url: &str) -> Result<()>;
  /// `token`: a new token for the room (decision 3).
  pub fn relay_init(root: &Path, url: &str, force: bool, token: Option<&dat_org::wire::TokenFile>) -> Result<String>;
  /// Replaces the token, keeps url and secret, restarts the connector (decision 4).
  pub fn relay_token(root: &Path, token: &dat_org::wire::TokenFile) -> Result<String>;
  /// URL, room, the token's id and expiry (never the token), and the last close with its fix.
  pub fn relay_show(root: &Path) -> Result<String>;

  // main.rs
  enum ConnectorRelayCmd {
      /// Make a room on `url` (the hosted relay with --token-file, or a self-hosted dat-relay).
      Init { url: String, #[arg(long)] force: bool,
             /// The machine token from your org admin (`dat org token create --machine --out <f>`); `-` reads stdin.
             #[arg(long, value_name = "FILE")] token_file: Option<PathBuf> },
      /// Replace the machine token; the room and its secret stay.
      Token { #[arg(long, value_name = "FILE")] token_file: PathBuf },
      /// The relay URL, the room, the token's id and expiry, and the last relay event.
      Show,
  }
  ```

  `relay_show` output (each line only when known):

  ```text
  relay wss://relay.example
  room AAAAAAAAAAAAAAAAAAAAAA
  token t3k4…, expires 2027-01-31T23:59:59Z            | token t3k4…, no expiry | token id and expiry unknown (the file held only the token)
  on the relay: --allow-room AAAAAAAAAAAAAAAAAAAAAA    (only without a token)
  last relay event: closed 4411 token invalid, expired or revoked at 1762387200
  fix: an org admin mints a new machine token; then `dat worker connector relay token --token-file <f>`   (4411)
  fix: none needed; the relay can't reach its org service, and the connector retries every 60 s           (4412)
  fix: too many rooms for this token or org: stop another connector using it, or ask an org admin           (4402)
  ```

- [ ] **Step 1: Write the failing tests** in `cli.rs`'s test module (each in a tempdir root):

  ```rust
  fn token_file(expires_at: Option<i64>) -> dat_org::wire::TokenFile {
      dat_org::wire::TokenFile { token: dat_org::token::new_token("oaaaaaaaaaaaa"), id: Some("tabcdefghijkl".into()),
                                 org_id: Some("oaaaaaaaaaaaa".into()), handle: Some("machine-desk".into()), expires_at }
  }

  #[test]
  fn init_with_a_token_keeps_it_and_prints_no_allow_room() {
      let d = tempfile::tempdir().unwrap();
      let tf = token_file(Some(1_900_000_000));
      let out = relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
      assert!(!out.contains("--allow-room") && out.contains("token tabcdefghijkl"), "{out}");
      let cfg = files::relay(d.path()).unwrap().unwrap();
      assert_eq!((cfg.token.as_deref(), cfg.token_id.as_deref(), cfg.token_expires_at), (Some(tf.token.as_str()), Some("tabcdefghijkl"), Some(1_900_000_000)));
      // --force makes a new room and keeps the token with its id and expiry.
      let room = cfg.room().unwrap();
      relay_init(d.path(), "wss://relay.example", true, None).unwrap();
      let again = files::relay(d.path()).unwrap().unwrap();
      assert_ne!(again.room().unwrap(), room);
      assert_eq!((again.token, again.token_id, again.token_expires_at), (cfg.token, cfg.token_id, cfg.token_expires_at));
  }

  #[test]
  fn a_token_travels_only_over_wss_or_loopback() {
      let d = tempfile::tempdir().unwrap();
      let e = relay_init(d.path(), "ws://relay.example", false, Some(&token_file(None))).unwrap_err().to_string();
      assert!(e.contains("wss://"), "{e}");
      assert!(files::relay(d.path()).unwrap().is_none());
      relay_init(d.path(), "ws://127.0.0.1:9", false, Some(&token_file(None))).unwrap(); // loopback: tests, local operator
      assert!(relay_init(d.path(), "ws://relay.example", true, None).is_err(), "--force keeping a token onto ws://");
      let plain = tempfile::tempdir().unwrap();
      relay_init(plain.path(), "ws://relay.example", false, None).unwrap(); // token-free self-hosted: unchanged
      assert!(relay_token(plain.path(), &token_file(None)).is_err(), "a token onto an existing ws:// relay");
  }

  #[test]
  fn a_member_token_file_is_refused() {
      let d = tempfile::tempdir().unwrap();
      let p = d.path().join("alice.token");
      let tf = dat_org::wire::TokenFile { handle: Some("alice".into()), ..token_file(None) };
      std::fs::write(&p, serde_json::to_vec(&tf).unwrap()).unwrap();
      assert!(read_token_arg(&p).unwrap_err().to_string().contains("dat org login"));
  }

  #[test]
  fn relay_token_keeps_the_room_and_secret() {
      let d = tempfile::tempdir().unwrap();
      assert!(relay_token(d.path(), &token_file(None)).unwrap_err().to_string().contains("relay init"));
      relay_init(d.path(), "wss://relay.example", false, Some(&token_file(None))).unwrap();
      let before = files::relay(d.path()).unwrap().unwrap();
      let new = dat_org::wire::TokenFile { id: Some("tnewnewnewnew".into()), ..token_file(Some(2_000_000_000)) };
      let out = relay_token(d.path(), &new).unwrap();
      assert!(out.contains("restart the connector"), "{out}");
      let after = files::relay(d.path()).unwrap().unwrap();
      assert_eq!((after.secret, after.url), (before.secret, before.url));
      assert_eq!((after.token, after.token_id.as_deref()), (Some(new.token.clone()), Some("tnewnewnewnew")));
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(std::fs::metadata(files::dir(d.path()).join("relay.json")).unwrap().permissions().mode() & 0o777, 0o600);
  }

  #[test]
  fn show_names_the_token_and_the_last_close_with_its_fix_but_never_secrets() {
      let d = tempfile::tempdir().unwrap();
      let tf = token_file(Some(1_900_000_000));
      relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
      std::fs::write(files::dir(d.path()).join("connector-state.json"),
          r#"{"relay":{"event":"closed 4411 token invalid, expired or revoked","code":4411,"at":5}}"#).unwrap();
      let out = relay_show(d.path()).unwrap();
      assert!(out.contains("token tabcdefghijkl, expires 2030-03-17T17:46:40Z"), "{out}");
      assert!(out.contains("closed 4411") && out.contains("relay token --token-file"), "{out}");
      let cfg = files::relay(d.path()).unwrap().unwrap();
      assert!(!out.contains(&tf.token) && !out.contains(&cfg.secret));
  }

  #[test]
  fn a_bare_token_file_has_unknown_id_and_expiry() {
      let d = tempfile::tempdir().unwrap();
      let p = d.path().join("t");
      std::fs::write(&p, format!("{}\n", dat_org::token::new_token("oaaaaaaaaaaaa"))).unwrap();
      let tf = read_token_arg(&p).unwrap();
      relay_init(d.path(), "wss://relay.example", false, Some(&tf)).unwrap();
      assert!(relay_show(d.path()).unwrap().contains("token id and expiry unknown"));
      std::fs::write(&p, "not a token").unwrap();
      assert!(read_token_arg(&p).is_err());
  }
  ```

  In `tests/worker_cli.rs`: `connector_relay_help_lists_token` — `dat worker connector relay --help` lists `init`, `token`, `show`, and `relay init --help` shows `--token-file`.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector::cli`
Expected: FAIL (`relay_init` takes 3 arguments).

- [ ] **Step 3: Implement** the functions (with decisions 9 and 10: `relay_init`/`relay_token` call `token_url_ok` whenever the resulting `relay.json` holds a token, and print the "delete <file>" line when the token came from a file), the connector's start check (a token on a URL `token_url_ok` refuses: log "relay.json has a token for a non-wss URL; run `dat worker connector relay init <wss url> --force`" and start no relay loop; the direct listeners still run, and when there are none `serve_with` fails with today's "nothing to serve" error so the unit fails visibly instead of idling; test `a_refused_token_url_without_direct_listeners_fails`), the `main.rs` variants and dispatch (`Token` → `println!("{}", relay_token(&root, &read_token_arg(token_file)?)?)`), and update every existing `relay_init(…, false)` call (`testing.rs` :563, `connector/mod.rs` tests :1612, :2119, :2158, :2568) to pass `None`. `read_token_arg` reads stdin for `-` (`std::io::read_to_string(std::io::stdin())`).

- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit** `feat(worker): machine token in relay.json with relay init --token-file, relay token and relay show`.

---

### Task 3: the relay token expiry warning: `welcome`, `dat worker status`, Settings → Workers

**Files:**
- Modify: `crates/dat/src/worker/link.rs` (`Welcome` :49-58; the literals in tests :788, :1006, :1089), `crates/dat/src/update/judge.rs` (`Welcome` literal :172-177), `crates/dat/src/worker/connector/mod.rs` (`judge_r1` :413-416; `Ctx::answer` :385-397; `serve_with` reads the relay config :1010; the start log), `crates/dat/src/worker/client.rs` (`ToolConn` :109-118, :149, :244), `crates/dat/src/worker/status.rs` (`WorkerStatus` :480-493, :600; `summary` :712-722; tests), `app/src/Workers.tsx` (`WorkerStatus` :17-21; `StatusCell` :53-64; the pairing help :333-334)

**Interfaces:**
- Produces:

  ```rust
  // link.rs
  pub struct Welcome {
      pub worker: String,
      #[serde(default)] pub release: Option<String>,
      pub proto: u32,
      #[serde(default, skip_serializing_if = "Option::is_none")] pub update: Option<Value>,
      /// Decision 7: `{"id", "expires_at"}` when the worker's relay token expires within 14 days or has expired.
      #[serde(default, skip_serializing_if = "Option::is_none")] pub relay_token: Option<Value>,
  }
  // connector/mod.rs
  pub(crate) const RELAY_TOKEN_WARN: i64 = 14 * 86_400;
  /// Decision 7's note for a token expiring at `expires_at`, at `now`.
  pub(crate) fn relay_token_note(id: Option<&str>, expires_at: Option<i64>, now: i64) -> Option<serde_json::Value>;
  // Ctx gains: relay_token: (Option<String>, Option<i64>)  — the id and expiry read from relay.json at start.
  // client.rs ToolConn and status.rs WorkerStatus gain:
  pub relay_token: Option<serde_json::Value>,   // WorkerStatus: #[serde(skip_serializing_if = "Option::is_none")]
  // status.rs
  /// "relay token expires 2026-11-20" / "relay token expired 2026-11-01".
  pub fn relay_token_text(v: &Value, now: i64) -> Option<String>;
  ```

  `Ctx::answer` sets `relay_token` on a `Welcome` it returns (from the judge or `judge_r1`) with `relay_token_note(…, crate::db::now())`; refusals carry nothing new. `summary` appends `; <relay_token_text>` in both branches, including the early "no capacity" return (`status.rs:713-716`).

  App (`Workers.tsx`): `WorkerStatus` gains `relay_token?: { id?: string | null; expires_at: number }`; `StatusCell` shows, under the update line, a `className="warn"` line "Relay token expires <date>: ask an org admin for a new machine token, then run `dat worker connector relay token --token-file <file>` on the worker." (or "expired"). The pairing help step (:334) becomes: "Still on the PC, naming its worker root: `dat --root … worker connector relay init <relay url> --token-file <file>` (the machine token from your org admin, for the hosted relay; leave `--token-file` out for a relay of your own)."

- [ ] **Step 1: Write the failing tests.**
  - `connector/mod.rs`: `relay_token_note_warns_within_14_days`:

    ```rust
    let now = 1_900_000_000;
    assert_eq!(relay_token_note(Some("t1"), None, now), None);
    assert_eq!(relay_token_note(Some("t1"), Some(now + 15 * 86_400), now), None);
    assert_eq!(relay_token_note(Some("t1"), Some(now + 3 * 86_400), now), Some(json!({"id": "t1", "expires_at": now + 3 * 86_400})));
    assert_eq!(relay_token_note(None, Some(now - 1), now), Some(json!({"id": null, "expires_at": now - 1})));
    ```

  - `worker/paired.rs`: `a_welcome_reports_a_relay_token_about_to_expire` — `PairedWorker::start(true)`; stop the connector, store a token with `cli::relay_token(w.root.path(), &TokenFile { expires_at: Some(crate::db::now() + 86_400), .. })` (the public path; `files::write_relay` is `pub(super)`; the relay URL is loopback `ws://`, so decision 9 allows it), start the connector again — the open test relay ignores the bearer; a `ToolConn::connect` has `relay_token["expires_at"]` equal to that value, and one without the field (a fresh worker) has `None`.
  - `status.rs`: `a_paired_row_warns_about_the_relay_token` — `summary` of a reachable `WorkerStatus` with `relay_token: Some(json!({"expires_at": d}))` ends with `relay token expires <utc day of d>`; with a past `d`, `relay token expired <day>`; and a reachable row **without capacity** ("reachable, no status", the early return at `status.rs:713-716`) carries the warning too.
  - `link.rs`: the wire test (:788) still serialises a `Welcome` without `relay_token` as before (no new key).

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat relay_token`
Expected: FAIL (`relay_token_note` not found).

- [ ] **Step 3: Implement**, including the app. Log at connector start: when the note is `Some`, `log("relay token <id> expires <day>: …")` with decision 6's 4411 fix text.

- [ ] **Step 4: Run the tests and the app check**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker:: && cd app && pnpm check && pnpm build`
Expected: PASS. A screenshot of the paired row with the warning (skill `dat-ui-screenshot`, mocked `worker_status` returning a row with `relay_token`) shows the line under the status.

- [ ] **Step 5: Clippy diff, then commit** `feat(worker): warn on the laptop when a worker's relay token is about to expire`.

---

### Task 4: the hosted end-to-end test (spec §12 acceptance 7, in-process)

**Files:**
- Modify: `crates/dat/src/worker/testing.rs` (`PairedWorker`: `hosted: Option<JoinHandle<()>>`, `start_hosted`, `Drop` :703-712), `crates/dat/src/worker/paired.rs` (tests)

**Interfaces:**
- Consumes: R3a's `TestOrg` (`url`, `relay_key`, `clock`, `mint_machine`, `revoke`, `stop` — which cuts warm connections, R3a decision 21 — `restart`) and R3a Task 6's `admin::quotas`; R3b's `Admission::Tokens`, `Tokens::with_timing`, `TokensConfig`, `run_tokens`; Task 2's `relay_init`/`relay_token`.
- Produces:

  ```rust
  impl PairedWorker {
      /// Daemon, a Tokens-mode relay fed by `org` every 100 ms (fail-open 600 s by `org.clock`, sweep 20 ms), a machine
      /// token for `machine-w` stored by `relay_init(…, Some(&token))`, and the connector; returns once the room is registered.
      pub async fn start_hosted(org: &dat_org::testing::TestOrg) -> (PairedWorker, dat_org::wire::Minted);
      /// `start_hosted` without waiting for the room to register (a refused registration).
      pub async fn start_hosted_unregistered(org: &dat_org::testing::TestOrg) -> (PairedWorker, dat_org::wire::Minted);
      /// `start_connector` without waiting for "connected".
      pub async fn spawn_without_waiting(&mut self);
      /// The connector's connector-state.json `relay` object, as last written.
      pub fn relay_state(&self) -> Option<serde_json::Value>;
  }
  ```

  `start_hosted` creates the state file's directory (`relay-state/`, 0700; R3b's `save_state` does too) and calls `dat_relay::hosted::load_state` once before `run_tokens` (R3b decision 12). It builds the relay with `dat_relay::run(vec![l], Limits { admission: Admission::Tokens(t.clone()), ..Default::default() })` and spawns `run_tokens(t, TokensConfig { admission_url: format!("{}{}", org.url, dat_org::wire::ADMISSION_PATH), key: org.relay_key.clone(), state_file: <a tempdir of the worker>/relay-state/admission.json, every: Duration::from_millis(100) })`; both handles are aborted on `Drop`.

- [ ] **Step 1: Write the failing tests** in `paired.rs`'s test module:

  ```rust
  #[tokio::test]
  async fn a_revoked_machine_token_takes_the_worker_offline_until_a_new_token_on_the_same_room() {
      let org = dat_org::testing::TestOrg::start().await;
      let (mut w, first) = PairedWorker::start_hosted(&org).await;
      let laptop = tempfile::tempdir().unwrap();
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
      let paired = entry(&w, false, true);
      // 1. A full op through the hosted relay.
      let r = executor(laptop.path(), paired.clone());
      let want = lines(5);
      let seen = Mutex::new(vec![]);
      let (out, ()) = job_with(&r, "op-1", &want, 0, &seen, async {}).await;
      assert!(out.is_ok(), "{out:?}");
      let controllers = std::fs::read(crate::worker::connector::files::dir(w.root.path()).join("controllers.json")).unwrap();
      // 2. Revoked: within one snapshot the relay closes the room with 4411; the laptop sees "worker offline".
      org.revoke(&first.id, false);
      until("a 4411 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4411)).await;
      let e = open(laptop.path(), "desk", &paired).await.err().unwrap();
      assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some(), "{e:#}");
      // 3. A new token for the same machine handle; `relay token` keeps the room; the connector restarts.
      let second = org.mint_machine("w", None);
      crate::worker::connector::cli::relay_token(w.root.path(), &dat_org::wire::TokenFile::from(&second)).unwrap();
      w.stop_connector().await;
      w.start_connector().await; // waits for "connected"
      let o = open(laptop.path(), "desk", &paired).await.unwrap();
      assert_eq!(o.via, Via::Relay);
      assert_eq!(std::fs::read(crate::worker::connector::files::dir(w.root.path()).join("controllers.json")).unwrap(), controllers,
                 "the pairing is untouched");
  }

  #[tokio::test]
  async fn an_unreachable_org_service_keeps_open_rooms_and_refuses_a_reconnect_with_4412() {
      let mut org = dat_org::testing::TestOrg::start().await;
      let (mut w, _t) = PairedWorker::start_hosted(&org).await;
      let laptop = tempfile::tempdir().unwrap();
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
      let paired = entry(&w, false, true);
      org.stop().await;
      org.clock.advance(601);
      assert!(open(laptop.path(), "desk", &paired).await.is_ok(), "the open room stays");
      w.stop_connector().await;
      w.spawn_without_waiting().await; // start the connector without waiting for "connected"
      until("a 4412 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4412)).await;
      assert!(open(laptop.path(), "desk", &paired).await.err().unwrap().downcast_ref::<crate::worker::WorkerOffline>().is_some());
      org.restart().await;
      // The connector retries every FAST.admission_retry (300 ms); the next fetch is fresh again.
      until("connected again", 5, || w.relay_state().is_some_and(|s| s["event"] == "connected")).await;
  }

  #[tokio::test]
  async fn a_quota_close_reaches_the_connector_not_the_laptop() {
      let org = dat_org::testing::TestOrg::start().await;
      // The org may own one room, and another worker of the org holds it: this registration is over the quota.
      // (Never 0: dat-org refuses a zero quota, R3a decision 23.)
      dat_org::admin::quotas(&org.db, &org.org_id, &[("rooms_per_org".into(), 1)], org.clock.now()).unwrap();
      let (_holder, _h) = PairedWorker::start_hosted(&org).await;
      let (w, _t) = PairedWorker::start_hosted_unregistered(&org).await;
      let laptop = tempfile::tempdir().unwrap();
      w.admit(&laptop_key(laptop.path()).unwrap(), "laptop").await;
      until("a 4402 close", 5, || w.relay_state().is_some_and(|s| s["code"] == 4402)).await;
      assert!(w.relay_state().unwrap()["event"].as_str().unwrap().contains("quota: rooms per org"));
      let e = open(laptop.path(), "desk", &entry(&w, false, true)).await.err().unwrap();
      assert!(e.downcast_ref::<crate::worker::WorkerOffline>().is_some(), "{e:#}");
  }
  ```

  `start_hosted_unregistered` is `start_hosted` without the wait for "connected"; `spawn_without_waiting` is `start_connector` without it (both share `spawn_connector`, which gains a `wait: bool`). `dat_org::admin::quotas` is R3a Task 6's (`admin.rs`), public under the `server` feature.

- [ ] **Step 2: Run them and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::paired::tests::a_revoked_machine_token`
Expected: FAIL (`start_hosted` not found).

- [ ] **Step 3: Implement** the `testing.rs` additions.

- [ ] **Step 4: Run the tests, then loop them**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::paired`, then `for i in $(seq 10); do CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::paired::tests::a_revoked -q || break; done` and the same for `an_unreachable_org` and `a_quota_close`.
Expected: PASS every time.

- [ ] **Step 5: Clippy diff, then commit** `test(worker): hosted relay end to end: revoke, 4412 and quota through a paired worker`.

---

### Task 5: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat`, `-p dat-remote`, `-p dat-relay` pass in full.
- [ ] `cd app && pnpm check && pnpm build` pass.
- [ ] `grep -rn 'token' crates/dat/src/worker/connector/*.rs | grep -n 'log(\|println\|format!'` — read each hit: no token value is printed (ids and expiry only).
- [ ] The clippy diff against `/tmp/r3c-clippy-base.txt` shows no added lines.
- [ ] Every row of the Spec coverage table below maps to a test that exists; list the mapping in the PR body.
- [ ] `pgrep -a sleep` and `pgrep -af 'dat worker|dat-relay|dat-org'` show nothing you started.

## Spec coverage (self-review)

| Spec item | Task / test |
|---|---|
| §7.5 Worker: the machine token only in `relay.json` (0600), via `relay init|token --token-file`; no `dat org login` | T2 `init_with_a_token_keeps_it…`, `relay_token_keeps_the_room_and_secret` (0600) |
| §5.6 / §7.5 Rotation: `relay token` keeps the room and secret, laptops see a reconnect | T2 `relay_token_keeps_the_room_and_secret`, T4 `a_revoked_machine_token_takes_the_worker_offline…` |
| §4.3 `relay token` restarts the connector | T2 (`restart_connector`'s by-hand text under test), decision 4 |
| §10.3 `relay init … --token-file`, `--allow-room` only self-hosted | T2 `init_with_a_token_keeps_it_and_prints_no_allow_room` |
| §10.3 `relay show`: URL, room, token id and expiry, last close code; never secret or token | T2 `show_names_the_token_and_the_last_close…`, `a_bare_token_file…` |
| §8 4411: log, retry 5 min, laptop "worker offline", `relay show` names it | T1 `a_code_with_its_own_pause…`, `relay_close_codes_are_named…`, `a_connector_with_a_refused_token_records_4411`; T4 revoke test |
| §8 4412: open rooms stay, reconnect refused, retry 60 s | T1, T4 `an_unreachable_org_service_keeps_open_rooms…` |
| §8 4402: registration refused, logged, retry 30 s, laptop "worker offline" | T1 (slow code), T4 `a_quota_close_reaches_the_connector_not_the_laptop` |
| §8 4429 "worker offline (relay busy)" | unchanged laptop mapping (`paired.rs:339-348`), R3b T3 relay side |
| §8 closing paragraph: causes look like "worker offline" from the laptop | T4 (all three tests assert `WorkerOffline`) |
| Ruling: a machine token only over `wss://` (or loopback `ws://`) | T2 `a_token_travels_only_over_wss_or_loopback`, decision 9 |
| D17: no member token on a worker | T2 `a_member_token_file_is_refused` |
| Close reasons cleaned | T1 `a_hostile_close_reason_is_cleaned` |
| §11 paired rows: the relay token's expiry warning | T3 `relay_token_note_warns_within_14_days`, `a_welcome_reports…`, `a_paired_row_warns…`, app |
| §12 Acceptance 7 | T4 `a_revoked_machine_token…` (automated); the manual run is R3d's docs |
| §12 Integration "pair → a full op through the relay" (hosted) | T4 `a_revoked_machine_token…` step 1 |

## Execution order and parallelism

- Task 1 needs R3b Task 1; Task 2 needs R3a Task 1 (Task 2's tests run without the service); Tasks 1 and 2 are independent (different files except `testing.rs`'s `FAST` vs `assemble`) and may run in parallel worktrees. Task 3 after Task 2 (`RelayCfg` fields). Task 4 after Tasks 1-3 and R3a **Task 6** (`admin::quotas`; Task 5's `TestOrg` alone isn't enough), R3b Tasks 2 and 5. Task 5 last.
- This plan and R3d may run in parallel; R3d's docs describe this plan's commands, so R3d's docs task merges after this plan's Task 2.
