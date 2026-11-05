# Worker relay, Plan R2c: the update engine

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A worker installed by `setup --local` (R2b) moves itself to another signed release, and no path kills a running job:
- the daemon refuses every new `start` while `update/state.json` shows an attempt in `applying` (the on-disk gate), and names its `release` in its hello reply;
- attempts in `state.json` (`fetching` → `building` → `draining` → `applying`), started, superseded, upgraded (optional → needed), failed or abandoned under `update/state.lock`;
- the engine in the connector: download (R2a) with retries for up to 6 h, staged image builds with transient/deterministic classification, the drain in its recorded mode, then the apply unit;
- `dat worker update apply <attempt>` in a transient `dat-worker-update` unit, from the **old** binary: retag, swap `current`, restart both units, wait for the health marker, then commit, roll back, or end in `repair`;
- crash recovery at connector start (resume, re-send a drain before admitting anyone, re-run an apply whose unit isn't active), and the health marker the new connector writes;
- the owner's `dat worker update [--to <v>] [--allow-downgrade] [--now] [--yes]` and `dat worker update status`, through `connector-ctl.sock`'s `update` request.

**Architecture:**
- `crates/dat/src/update/`: `settings.rs` (the worker profile's `update:` block), `attempt.rs` (pure state rules), `engine.rs` (the `Updater` and its driver task), `apply.rs` (the apply unit's work), `cli.rs` additions. The daemon change is in `worker/daemon.rs`; the connector wiring in `worker/connector/{mod.rs, ctl.rs}`.
- The connector owns one `Updater` (`Option<Arc<Updater>>` in its `Ctx`): `None` in every R1 test, so R1 behaviour is unchanged where nobody passes one. `connector::run` builds the real one.
- Who starts an attempt: in this plan only the owner (`dat worker update`). R2d's hello decision calls the same `Updater::request` with `By::Controller`. So every step here is testable without R2d.
- Every system interaction goes through R2a's `Fetch` and R2b's `Docker` and `Systemd`; time through an injectable clock.

**Tech Stack:** Rust 2021, tokio, serde; R2a's `update::{version, manifest, fetch, keys}`; R2b's `update::{layout, state, sys, stage, drain, install}`.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R2c covers:

| Section | Covers |
|---|---|
| §4.3 `update {to?, allow_downgrade, now}` row, "What the CLI does itself", "Settings the connector re-reads", "Connector not running" | the ctl request, `update status` reading `state.json`, the `update:` block re-read before each step |
| §9.2 "The owner, locally", "Never automatically" (owner side) | `dat worker update`; `--to` clears a `failed` mark; downgrades only with `--allow-downgrade` and, when `rollback_to_previous: false`, a `y/N` |
| §9.4 all | steps 1-6, drain modes, attempt states, failed/superseded, superseding (owner rows; the controller rows' rules, used by R2d), crash recovery, data compatibility (nothing to code: a release's flags) |
| §9.4 step 3 "The `applying` gate is on disk" | the daemon's gate |
| §9.4 step 4 "The daemon's hello reply … gains `release`" | the hello reply |
| §9.5 | what the laptop can cause: enforced by `attempt.rs` and by R2d's decision |
| §10.2 `update:` | `auto` (default true), `source` (default GitHub) |
| §10.3 `dat worker update …`, `update status` | the commands |
| §12 "Self-update" | every case at unit level with fakes; the VM runs are R2d's opt-in harness |

**Depends on:** R2a (all), R2b Tasks 1-5. Task 1 (the daemon) depends on nothing in R2 beyond R2b Task 1's `Layout` and `state` types, and may start as soon as those exist. R2d builds on `Updater::request`, `attempt.rs` and `settings.rs`.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | The `applying` gate is checked in `Daemon::start` under the drain lock, right after the held-drain check (`daemon.rs:1150-1158`), not inside `OpStore::create`. | `start` is the only caller of `ops.create` outside tests (`daemon.rs:1181`; `:3129` is a test), and it holds the drain lock from that check until the op is in `live`: that is the critical section the spec means, and the refusal goes out before any op dir exists. |
| 2 | A `state.json` that exists but can't be read or parsed **closes** the gate: every new `start` is refused `updating: (update/state.json can't be read: …)`. | It is written atomically, so this is a bug or a hand edit. Admitting a job during an `applying` it can't see could get that job killed by a rollback restart (D23). The owner sees the cause in `update status`. |
| 3 | The daemon finds `state.json` through `Layout::from_env()` in `daemon::run`. A test daemon has none unless its test passes a path (`daemon::spawn_gated`). | Tests never read the real home (R2b's constraint). |
| 4 | The hello reply's `release` is `link::release()`: `null` for a dev build. | §9.4 step 4; the health check compares it with the attempt's `to`. |
| 5 | Attempt ids are `<unix seconds>-<8 hex>`; the staging suffix is the id (`<image>:staging-<id>`). | Unique across restarts, sortable, legal in a Docker tag. |
| 6 | A failed image build is **transient** when its output tail names a network cause (`Temporary failure resolving`, `Could not resolve`, `TLS handshake timeout`, `toomanyrequests`, `i/o timeout`, `connection refused`, `connection reset`, `502`, `503`, `504`, `Failed to fetch`, `network is unreachable`, `unexpected EOF`). Otherwise it is retried **once at once**; a second failure with the same last error line is **deterministic** (fails the attempt), a different one is transient. | §9.4 step 2 defines deterministic as "fails the same way twice" and names registry and apt outages as transient; two identical apt-mirror outages must not fail the attempt. |
| 7 | Retries back off from 30 s, doubling to 30 min, until `started_at + 6 h` (spec), with the bound checked against an injectable clock. | §9.4: the bound counts from `started_at`, across restarts. |
| 8 | The driver records each staging tag in `attempt.staged` **before** its build starts. A resumed `building` attempt rebuilds only the staged images whose `dat.setup` label doesn't match (R2b `stage::mismatched` with the staging tag). | §9.4: abandon and cleanup delete only the tags an attempt created, and "reuses staging images whose label matches". |
| 9 | Superseding aborts the driver task (a running `docker build` dies with it: `kill_on_drop`, `images.rs:306`), which drops its drain session, then removes the old attempt's recorded staging tags under `state.lock`. | §9.4 "Superseded". |
| 10 | Switching an optional drain to needed (an `--now` or an incompatible hello during `draining`) closes the admin session and opens a needed one. | The daemon allows one drain per session (`daemon.rs:1027-1029`); a start that slips into the gap only makes the update wait longer, it is never killed. |
| 11 | The apply unit is `systemd-run --user --unit dat-worker-update --collect --quiet [--setenv=DAT_WORKER_HOME=…] <home>/releases/<from>/dev-agent-team/target/release/dat --root <root> worker update apply <id>`: the old release's binary by its **release path**, not `current`. A failed `systemd-run` fails the attempt ("couldn't start the apply unit: …"), with nothing applied. | Step 4 runs "from the old binary"; `current` moves during the apply. `--collect` frees the unit name after a failed run. |
| 12 | After launching the apply unit the connector keeps its drain session and watches the unit every 5 s; a unit that ended while `state.json` still shows that attempt in `applying` is launched again, at most 3 times per connector process. | Crash recovery is specified at connector start; an apply killed while the old connector lives would otherwise wait for a reboot. |
| 13 | A rollback also removes `releases/<to>` and its `:dat-<to>` tags; an owner's retry downloads again. | §9.3 retention keeps `current` and `previous` exactly. |
| 14 | `failed[v]`'s `why` is the last 20 lines of each unit's journal, capped at 4 KiB, with "no health marker within 120 s" first. | §9.4 step 5. |
| 15 | `update status` is a reader only: it prints `current`, `previous`, the attempt (step, mode, who, age, `waiting_for` or "waiting for an idle moment", `last_error`), `failed`, `manual`, `repair`, whether `dat-worker-update` is active, and the linger line. The engine writes `waiting_for` into the attempt whenever the daemon's count changes. | §4.3: it "only reads `update/state.json`"; R2b decision 16 moved the linger reminder here. |
| 16 | An owner request ignores the manifest's `auto: false` but not `min_updater`; a too-old updater refuses with "install <v> by hand: `dat worker setup --local` from its tarball". A controller request with `auto: false` or a too-high `min_updater` ends the attempt and records `manual[v]`, not `failed[v]`. | §8 `manual_update`'s fix is the owner's `update --to X` (so the owner may install an `auto: false` release), or `setup --local` when the updater is too old. A manual release isn't a failure. |
| 17 | Owner `update` without `--to` uses `state.asked`; without it the CLI answers "no laptop has asked for a release yet: `dat worker update --to <version>`". `--to` equal to `current` with no attempt answers "already on <v>". | §9.2 "Without `--to`…"; the worker never lists a mirror. |
| 18 | `update.source` must be `https://` (or `http://127.0.0.1…` / `http://[::1]…` for the harness); anything else turns automatic updates off with a logged reason. A worker profile that doesn't parse also counts as `auto: false`. | Fail safe: a typo must not start downloads from a wrong place or crash the connector. |

## Left to later plans

- **R2d:** the connector hello's compatibility check and decision (which calls `Updater::request` as the controller, answers `updating`/`update_failed`/…, superseding by a hello, `update.auto` off abandoning a controller attempt at the next hello, "going back"), the laptop's display of the worker's update state, and the opt-in VM/container harness for §12's self-update cases.

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands** (one filter; `dat` has no lib target): `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`, `… worker::daemon`, `… worker::connector`, `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli`. A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real** (R2b's rule): no `systemctl`, `systemd-run`, `journalctl`, `loginctl`, `docker`, network, `~/.local/share` or `~/.config/systemd`. Use `Layout { home: tempdir }`, `FakeDocker`, `FakeSystemd`, `FakeFetch`, `TestKey`, and `UpdateTuning::fast()`. A binary test sets `DAT_WORKER_HOME` and `HOME` to temp dirs.
- **No job is ever killed by an update path** (D23). Any test where a daemon restarts with an op running must assert the op wasn't running then.
- **The daemon's admin wire is R1a's;** `state.json` is R2b's `State` (only additive changes).
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r2c-clippy-base.txt`; after each task the same into `/tmp/r2c-clippy-now.txt` and `diff`. Added lines are yours; new files have none. `dat-remote` and `dat-relay` are not touched.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** conventional subject; message written to a file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Verification at the end of each task:** the task's test filters, then the clippy diff. Run the whole `CARGO_HOME=/tmp/ch cargo test -p dat` in Tasks 1, 4, 6 and 8.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

---

### Task 1: the daemon's `applying` gate and `release` in its hello (spec §9.4 steps 3-4)

**Files:**
- Modify: `crates/dat/src/worker/daemon.rs`:
  - `Daemon` :266-319 (a field `update_state: Option<PathBuf>`);
  - `serve` :365-420 (a parameter for it; the literal :400-411); `spawn`, `spawn_reporting`, `spawn_with_docker` :344-362 pass `None`; a new `#[cfg(test)] pub async fn spawn_gated(root, state_json)`;
  - `run` :468-480 (`Layout::from_env().ok().map(|l| l.state_json())`);
  - `hello` :900-906 (the reply gains `release`);
  - `start` :1144-1160 (the gate, after the held-drain check);
  - tests `handshake_and_ping` :2351-2358 and the version-mismatch test :2383-2389 (the reply now has `release`).
- Modify: `crates/dat/src/worker/connector/mod.rs` (`DaemonSeen` :793-801 and `probe_daemon` :803-822: also return the reply's `release`)
- Modify: `crates/dat/src/worker/client.rs` (the fake daemon's hello reply :376 gains `"release": null`)

**Interfaces:**
- Produces:

  ```rust
  // daemon.rs
  /// The attempt `state.json` shows in `applying` (its `to`), `Ok(None)` for none or no file,
  /// `Err` for a file that exists but can't be read (decision 2).
  pub(crate) fn applying(state_json: &Path) -> Result<Option<String>>;
  #[cfg(test)]
  pub async fn spawn_gated(root: &Path, state_json: PathBuf) -> Result<Handle>;
  // connector/mod.rs
  pub(crate) enum DaemonSeen { Absent, Speaks(u32, Option<String>), Unclear } // + the release
  ```

- The hello reply is `{"version": 3, "worker": "<name>", "release": "<DAT_RELEASE>" | null}`; `proto::check_hello_reply` (`proto.rs:255-269`) ignores the new field.

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests:

  ```rust
  fn applying_state(dir: &Path, to: &str) -> PathBuf {
      let p = dir.join("state.json");
      std::fs::write(&p, format!(r#"{{"current":"0.1.0","attempt":{{"id":"a1","to":"{to}","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}}}"#)).unwrap();
      p
  }

  #[tokio::test]
  async fn while_an_update_applies_every_new_start_is_refused_and_creates_nothing() {
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = applying_state(home.path(), "0.2.0");
      let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      let mut k = Client::via(&connector_socket_path(tmp.path()), &key(1)).await;
      for c in [&mut ssh, &mut k] {
          c.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
          assert!(matches!(c.recv().await, Some(Msg::Started { status, .. }) if status == "error: updating: 0.2.0, waiting for 0 jobs"));
      }
      assert!(!tmp.path().join("data/worker/ops/n1").exists(), "refused before the op exists");
      // The rollback or commit clears the attempt; the same start is then admitted, once.
      std::fs::write(&state, r#"{"current":"0.1.0"}"#).unwrap();
      ssh.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
  }

  #[tokio::test]
  async fn other_attempt_steps_do_not_gate_and_a_broken_file_closes_the_gate() {
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = home.path().join("state.json");
      std::fs::write(&state, r#"{"attempt":{"id":"a1","to":"0.2.0","from":"0.1.0","step":"draining","mode":"optional","by":"owner","started_at":1}}"#).unwrap();
      let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("d1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "draining is the in-memory drain's job");
      std::fs::write(&state, "{broken").unwrap();
      ssh.send(&start("d2", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating:") && status.contains("state.json")));
  }

  #[tokio::test]
  async fn an_existing_op_is_still_followed_while_applying() {
      // Dedupe comes before the gate, as before the drain check (R1a decision 3).
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = home.path().join("state.json");
      let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
      let mut a = Client::hello(&socket_path(tmp.path())).await;
      a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 50)).unwrap())).await;
      a.recv().await;
      applying_state(home.path(), "0.2.0");
      a.send(&start("run1", "agent_job", Value::Null)).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
  }
  ```

  And change `handshake_and_ping` and the mismatch test to expect `json!({"version": proto::VERSION, "worker": "test-worker", "release": crate::worker::link::release()})`. In `connector/mod.rs` tests, `a_running_older_daemon_is_reported_not_waited_on` (`:1933`) matches `DaemonSeen::Speaks(2, _)`.
- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::daemon`
Expected: compile errors naming `spawn_gated`.

- [ ] **Step 3: Implement.**
  - `applying(p)`: `NotFound` → `Ok(None)`; read and parse as `update::state::State`; `attempt.filter(|a| a.step == Step::Applying).map(|a| a.to)`.
  - In `start`, after `if let Some((_, to)) = &gate.held { … }` (:1156-1158): `if let Some(p) = &self.update_state { match applying(p) { Ok(Some(to)) => return Started{ error: updating_text(&to, live.len()) }, Ok(None) => {}, Err(e) => return Started{ error: format!("{} (update/state.json can't be read: {e:#})", proto::UPDATING) } } }`. The `gate` guard is still held, as for the drain check.
  - `hello`: `json!({"version": proto::VERSION, "worker": self.name, "release": crate::worker::link::release()})`.
  - `probe_daemon`: keep `v["release"].as_str().map(String::from)` beside the version; `incompatible` and every match on `Speaks(v)` take `Speaks(v, _)`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): the daemon refuses starts while an update applies, and names its release`.

---

### Task 2: the `update:` settings and the attempt rules (spec §9.2, §9.4 states, superseding, §10.2)

**Files:**
- Create: `crates/dat/src/update/settings.rs`, `crates/dat/src/update/attempt.rs`

**Interfaces:**
- Produces:

  ```rust
  // update::settings
  #[derive(Debug, Clone, PartialEq)]
  pub struct UpdateSettings { pub auto: bool, pub source: String, /** why auto is off despite the file */ pub problem: Option<String> }
  /// `<root>/config/local/worker/profile.yaml`'s `update:` (spec §10.2); re-read at each step and hello. Decision 18.
  pub fn read(root: &Path) -> UpdateSettings;

  // update::attempt
  #[derive(Debug, Clone, PartialEq)]
  pub struct Request { pub to: Release, pub by: By, pub mode: Mode, pub allow_downgrade: bool }
  #[derive(Debug, Clone, PartialEq)]
  pub enum Begun {
      /// A new attempt (and the one it superseded, whose staging tags the caller drops).
      Started { attempt: Attempt, superseded: Option<Attempt> },
      /// Same target: the attempt's mode became needed.
      Upgraded(Attempt),
      /// Same target, nothing changed.
      Same(Attempt),
  }
  /// Spec §9.4 "Superseding" and §9.2 "Never automatically", under state.lock. `Err` is the
  /// refusal text for the requester. `id` makes the new attempt's id (decision 5).
  pub fn begin(s: &mut State, l: &Layout, req: &Request, now: i64, id: impl FnOnce() -> String) -> Result<Begun, String>;
  /// Ends the attempt `id` with `failed[to] = why` (spec §9.4 "Failed"); returns it.
  pub fn fail(s: &mut State, id: &str, why: &str) -> Option<Attempt>;
  /// Ends the attempt `id` with `manual[to] = why` (decision 16); returns it.
  pub fn manual(s: &mut State, id: &str, why: &str) -> Option<Attempt>;
  /// Ends the attempt `id` without a mark (superseded, or `update.auto` turned off).
  pub fn abandon(s: &mut State, id: &str) -> Option<Attempt>;
  /// Moves attempt `id` to `step`; an error when it isn't the open attempt any more.
  pub fn advance(s: &mut State, id: &str, step: Step) -> anyhow::Result<()>;
  /// `started_at + give_up` has passed.
  pub fn out_of_time(a: &Attempt, now: i64, give_up: Duration) -> bool;
  ```

- The rules `begin` applies, in order:
  1. `s.repair` set → `Err("<v> needs a manual repair: run \`dat worker setup --local\` from a release tarball")`.
  2. An attempt in `applying` → `Err("an update to <to> is being applied; try again in a minute")` (nothing supersedes it).
  3. `req.to == s.current` and no attempt → `Err("already on <v>")`.
  4. An open attempt with the same `to`: `req.mode == Needed && a.mode == Optional` → `Upgraded`; else `Same`.
  5. An open attempt with another `to`: a controller's request supersedes only a controller-started attempt; an owner's request supersedes any (spec §9.4's table). Otherwise `Err("an update to <to> that its owner started is in progress")`.
  6. `req.by == Controller`: `failed[to]` → `Err("<to> failed here: <why>")`; `manual[to]` → `Err(<why>)`; `to < current` and `to != previous` → `Err("a downgrade other than to the previous release is the owner's")` (R2d asks only for `previous` going back).
  7. `req.by == Owner`: clears `failed[to]` and `manual[to]` (§9.2 "`--to <v>` also clears a `failed` mark"); `to < current` without `allow_downgrade` → `Err("<to> is older than <current>: add --allow-downgrade")`.
  8. The new attempt: `step = Building` when `to == previous` and `l.release(to)` holds a `release.json` (a return to the retained release skips the download, `back = true`), else `Fetching`; `from = current`; `started_at = now`.

- [ ] **Step 1: Write the failing tests** in `attempt.rs`, one per rule and per row of §9.4's superseding table, with `State`/`Layout` fixtures:

  ```rust
  #[test]
  fn an_owners_attempt_is_superseded_only_by_the_owner() {
      let (l, mut s) = fixture("0.1.0", Some("0.0.9"));
      let owner = Request { to: v("0.2.0"), by: By::Owner, mode: Mode::Optional, allow_downgrade: false };
      let Ok(Begun::Started { attempt: a, superseded: None }) = begin(&mut s, &l, &owner, 10, || "a1".into()) else { panic!() };
      assert_eq!((a.step, a.by, a.from.as_str()), (Step::Fetching, By::Owner, "0.1.0"));
      let laptop = Request { to: v("0.3.0"), by: By::Controller, mode: Mode::Needed, allow_downgrade: false };
      assert!(begin(&mut s, &l, &laptop, 11, || "a2".into()).unwrap_err().contains("its owner started"));
      let again = Request { to: v("0.3.0"), ..owner.clone() };
      let Ok(Begun::Started { superseded: Some(old), .. }) = begin(&mut s, &l, &again, 12, || "a3".into()) else { panic!() };
      assert_eq!(old.id, "a1");
  }

  #[test]
  fn a_controllers_attempt_is_superseded_by_a_hello_or_the_owner_and_upgraded_by_need() {
      let (l, mut s) = fixture("0.1.0", None);
      let opt = Request { to: v("0.2.0"), by: By::Controller, mode: Mode::Optional, allow_downgrade: false };
      begin(&mut s, &l, &opt, 1, || "a1".into()).unwrap();
      assert!(matches!(begin(&mut s, &l, &Request { mode: Mode::Needed, ..opt.clone() }, 2, || "x".into()), Ok(Begun::Upgraded(a)) if a.mode == Mode::Needed));
      assert!(matches!(begin(&mut s, &l, &Request { to: v("0.2.1"), ..opt.clone() }, 3, || "a2".into()), Ok(Begun::Started { superseded: Some(_), .. })));
  }

  #[test]
  fn nothing_supersedes_applying_and_repair_refuses_everything() { /* rules 1-2 */ }

  #[test]
  fn a_failed_version_is_not_retried_automatically_but_the_owner_clears_it() { /* rules 6-7 */ }

  #[test]
  fn downgrades_need_the_owner_and_the_flag_and_previous_skips_the_download() { /* rules 6-8, back = true, step Building */ }

  #[test]
  fn the_six_hour_bound_counts_from_started_at() {
      let a = Attempt { started_at: 1_000, ..attempt("a1") };
      assert!(!out_of_time(&a, 1_000 + 6 * 3600 - 1, Duration::from_secs(6 * 3600)));
      assert!(out_of_time(&a, 1_000 + 6 * 3600, Duration::from_secs(6 * 3600)));
  }
  ```

  In `settings.rs`: no file → `{auto: true, source: DEFAULT_SOURCE, problem: None}`; `update: {auto: false}` → off; a `source` of `ftp://x` or `http://example.com` → `auto: false` with a `problem`; `http://127.0.0.1:8000/r` accepted; a profile that doesn't parse → `auto: false` with a `problem`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: compile errors naming `begin`, `UpdateSettings`.

- [ ] **Step 3: Implement** the rules above as plain functions over `State` (no I/O except `Layout::release_info`). `settings::read` parses `serde_yaml::Value` like `connector::files::listen` does (`connector/files.rs:149-161`), trims a trailing `/` from `source`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): attempt rules and the update settings`.

---

### Task 3: the engine, steps 1 and 2: download and staged builds (spec §9.4 steps 1-2)

**Files:**
- Create: `crates/dat/src/update/engine.rs`
- Modify: `crates/dat/src/update/testing.rs` (`release_tarball`, `Clock`, `UpdateTuning::fast`)

**Interfaces:**
- Produces:

  ```rust
  #[derive(Clone, Copy, Debug)]
  pub struct UpdateTuning { pub retry_first: Duration, pub retry_max: Duration, pub give_up: Duration, pub health: Duration, pub poll: Duration }
  impl Default for UpdateTuning { /* 30 s, 30 min, 6 h, 120 s, 1 s */ }
  pub struct Updater {
      pub root: PathBuf,
      pub layout: Layout,
      pub install: Install,
      pub docker: Arc<dyn Docker>,
      pub systemd: Arc<dyn Systemd>,
      pub fetch: Arc<dyn Fetch>,
      pub keys: Vec<minisign_verify::PublicKey>,
      pub tuning: UpdateTuning,
      /// Unix seconds (tests: a settable clock).
      pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
      // private: the driver's (attempt id, AbortHandle), the drain, the apply relaunch count
  }
  pub enum Outcome { Started(Attempt), Upgraded(Attempt), Same(Attempt) }
  impl Updater {
      /// Under state.lock: `attempt::begin`, drop a superseded attempt's driver and staging
      /// tags, write state.json, and (re)start the driver. `Err` is the refusal text.
      pub async fn request(self: &Arc<Self>, req: Request) -> Result<Outcome, String>;
      /// The attempt's steps from its current one; ends at the apply unit's launch, or in fail/manual/abandon.
      async fn drive(self: Arc<Self>, id: String);
  }
  // update::testing
  /// A release tarball for `version` whose asset root has this checkout's images/, a fake dat-proxy and release/policy.json.
  pub fn release_tarball(version: &str, policy: &str) -> Vec<u8>;
  pub struct Clock(pub Arc<AtomicI64>); // now() reads it; tests advance it
  impl UpdateTuning { pub fn fast() -> UpdateTuning; } // ms retries, 6 h give_up (moved by the clock), 2 s health, 20 ms poll
  ```

- Step 1 (`Fetching`): skipped for `back`. `download_release(fetch, settings.source, to, keys, layout.partial(to))`:
  - `Transient` → `last_error` written, sleep the backoff (decision 7), retry; `out_of_time` → `fail(id, "couldn't download <to> for 6 h: <last error>")`.
  - `Rejected` → `fail(id, why)` at once.
  - Ok(manifest): a controller attempt with `!manifest.auto` → `manual(id, "<to> must be installed by its owner (auto: false)")`; `installable_by(own release)` fails → `manual(id, why)` for a controller, and for the owner `fail(id, "install <to> by hand: \`dat worker setup --local\` from its tarball (<why>)")`. Else rename `partial(to)` → `release(to)` and `advance(Building)`.
- Step 2 (`Building`): `contexts(&Install::Layout{to})`; which: `back` → `mismatched(:dat-<to>)` (none → straight to `Draining`); a resumed attempt → `mismatched(:staging-<id>)` among `attempt.staged`, plus never-staged images; else all. `stage(…, suffix = id, record = push into attempt.staged and write state.json)`. A failure: classify (decision 6); deterministic → `fail(id, "image <image> failed to build: <last line>")`; transient → backoff until `out_of_time` → `fail(id, "couldn't build images for 6 h: …")`. A `fail`/`abandon` drops the attempt's recorded staging tags.
- `update.auto` (settings) is read before each step: off and `by == Controller` → `abandon(id)` and stop (spec §9.4 superseding table, "`update.auto` turned off").

- [ ] **Step 1: Write the failing tests** in `engine.rs` (an `Updater` over temp dirs, `FakeFetch` publishing `release_tarball("0.2.0", …)` signed by a `TestKey`, `FakeDocker`, `FakeSystemd`, `Clock`, `UpdateTuning::fast()`; current release `0.1.0` installed in the layout with its `:dat-0.1.0` and live tags in `FakeDocker`). The driver is observed through `state.json` and the fakes. Stop the driver at `Draining` in this task (`#[cfg(test)]` hook `stop_before: Option<Step>` on `Updater`, removed in Task 4's tests):

  | Test | Asserts |
  |---|---|
  | `a_download_and_build_reach_draining_with_nothing_live_touched` | step `draining`; `releases/0.2.0/release.json` exists; 5 `:staging-<id>` tags recorded and built; live and `:dat-0.1.0` ids unchanged |
  | `a_bad_signature_fails_at_once_and_marks_the_version` | `failed["0.2.0"]` names the signature; no attempt; no `releases/0.2.0*` |
  | `an_unreachable_source_is_retried_then_fails_after_six_hours` | first fetch fails transiently; `last_error` set; the clock moves past `started_at + 6 h`; `failed["0.2.0"]` starts "couldn't download" |
  | `a_deterministic_build_failure_after_two_images_fails_cleanly` | `fail_next("dat/proxy", [same, same])`: attempt failed; the two staging tags built before it are gone; no live or retained tag changed |
  | `a_transient_build_failure_then_success_is_one_update_without_a_mark` | `fail_next("dat/egress", ["…Temporary failure resolving…"])`: reaches `draining`; `failed` empty |
  | `a_controller_attempt_for_an_auto_false_release_ends_manual` | policy `not_auto: {"0.2.0": "x"}`: `manual["0.2.0"]` set, `failed` empty; with `By::Owner` it reaches `draining` |
  | `a_return_to_previous_with_intact_images_builds_nothing` | `previous = 0.0.9` with `:dat-0.0.9` tags labelled right: `back`, no fetch, no build, `draining` |
  | `a_resumed_building_attempt_reuses_matching_staged_images` | `attempt.staged` has 3 tags, one relabelled wrong: only that one (and the 2 never staged) are built |
  | `superseding_drops_only_the_old_attempts_staging_tags` | an owner request for `0.2.1` while `0.2.0` builds: `0.2.0`'s staging tags gone, a fresh `:staging-<other id>` set, no `failed` mark |
  | `auto_off_abandons_a_controller_attempt_at_its_next_step` | write `update: {auto: false}` while fetching: attempt gone, no mark |

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::engine`
Expected: compile errors naming `Updater`.

- [ ] **Step 3: Implement** `request` and `drive` for steps 1-2 as above. State changes always happen under `state::lock` (on a blocking thread), re-reading `state.json` and checking the attempt id is still the open one before writing (a superseded driver that wakes up writes nothing).
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): download and stage a release, with retries and classification`.

---

### Task 4: the engine, step 3: the drain, then the apply unit (spec §9.4 step 3, step 4's launch, "Drain modes")

**Files:**
- Modify: `crates/dat/src/update/engine.rs`

**Interfaces:**
- Produces (in `Updater`):

  ```rust
  /// The daemon's running count while draining (`waiting_for`), for R2d's hello answers.
  pub fn waiting_for(&self) -> Option<u64>;
  /// Re-sends the drain of an attempt recorded in `draining` and returns once the daemon set or
  /// accepted it (crash recovery, before any laptop is admitted). No-op otherwise.
  pub async fn redrain(self: &Arc<Self>) -> anyhow::Result<()>;
  ```

- Step 3 (`Draining`):
  - `Drain::open(root, to, if_idle = mode == Optional)` (R2b Task 5's client). No daemon → wait `poll` and retry (the daemon is restarting).
  - Track `drained` and the last `Running(n)`; write `waiting_for = n` into the attempt on each change.
  - Done when `drained && n == 0`. Optional mode: `Drained` arrives only at an idle moment, after `Running(0)`; needed mode: `Drained` at once, then wait for `Running(0)`.
  - The session closing (`next() == None`) means the daemon restarted: reopen and re-send (drain mode as recorded).
  - An upgrade to needed while waiting (from `request`): drop the session, open a needed one (decision 10).
  - Then, under `state.lock`: `advance(Applying)`; release the lock; `systemd.run_transient(UPDATE_UNIT, env, argv)` with decision 11's argv (`DAT_WORKER_HOME` passed only when set in this process's environment). A failure → `fail(id, "couldn't start the apply unit: …")`, the drain dropped.
  - Keep the drain session alive in `Updater` (the daemon's restart ends it). Watch the unit (decision 12): every 5 s (`poll` in tests), `!is_active(UPDATE_UNIT)` while `state.json` still shows this attempt in `applying` → launch again; after 3 launches, log "the apply unit keeps ending without finishing; see `journalctl --user -u dat-worker-update`" and stop watching.

- [ ] **Step 1: Write the failing tests** (in-process daemon on the state root via `daemon::spawn_gated(root, layout.state_json())`, so the gate of Task 1 is live):

  | Test | Asserts |
  |---|---|
  | `a_needed_drain_waits_for_the_running_op_then_launches_apply` | a running op; `request(Needed)`; new starts get `updating: 0.2.0, waiting for 1 job`; `waiting_for == Some(1)` in state.json; the op ends; state `applying`; `FakeSystemd` recorded `run dat-worker-update <home>/releases/0.1.0/dev-agent-team/target/release/dat --root <root> worker update apply <id>`; the op ended `done` (never cancelled) |
  | `an_optional_drain_waits_for_an_idle_moment_and_starts_keep_running_meanwhile` | a running op; `request(Optional)`; a second `start` is **admitted**; both end; then the grant, then `applying` |
  | `now_upgrades_a_waiting_optional_drain_to_needed` | as above, then `request(Needed)` same target: the next start is refused `updating:` |
  | `a_daemon_restart_during_the_drain_re_sends_it` | needed drain with a running op; kill and respawn the daemon (`Handle::kill`, `spawn_gated`; the op fails `WorkerRestarted` by today's rule, which is the "daemon restarts (crash)" row of §8, not an update path); the re-sent drain is set again (a new start refused) |
  | `a_failed_systemd_run_fails_the_attempt_and_lifts_the_drain` | `fail_run`: `failed["0.2.0"]` starts "couldn't start the apply unit"; a new start is admitted |
  | `an_apply_unit_that_dies_is_launched_again_at_most_three_times` | `FakeSystemd` reports the unit inactive after each run: 1 + 3 launches in `calls`, then none |

- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::engine`
Expected: FAIL: the driver stops at `draining`.

- [ ] **Step 3: Implement** step 3 and the watch. Remove Task 3's `stop_before` hook from the tests that now run to `applying`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS. Loop the drain tests 10 times: `for i in $(seq 10); do CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::engine -q || break; done`.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): drain in the attempt's mode, then launch the apply unit`.

---

### Task 5: `dat worker update apply <attempt>`: swap, health, commit, rollback, repair (spec §9.4 steps 4-6)

**Files:**
- Create: `crates/dat/src/update/apply.rs`

**Interfaces:**
- Produces:

  ```rust
  pub struct ApplyEnv<'a> {
      pub root: &'a Path, pub layout: &'a Layout,
      pub docker: &'a dyn Docker, pub systemd: &'a dyn Systemd,
      pub tuning: UpdateTuning,
  }
  #[derive(Debug, PartialEq)]
  pub enum Applied { Committed, RolledBack(String), Repair(String), NotOpen }
  /// Idempotent: a re-run after a crash at any point finishes the same attempt (spec §9.4 "Crash recovery").
  pub async fn apply(env: &ApplyEnv<'_>, id: &str) -> anyhow::Result<Applied>;
  ```

- The steps:
  1. Read `state.json`; no open attempt `id` in `applying` → `NotOpen` (a finished re-run).
  2. **Retag:** `stage::promote(&a.staged, Some(to))` (staged images → `:dat-<to>` → live), then `stage::live_from(to)` (covers a `back` attempt with nothing staged, and a re-run). **Swap:** `layout.swap_current(to)`.
  3. `systemctl restart dat-worker.service`, then `systemctl restart dat-worker-connector.service`.
  4. Wait up to `tuning.health` for `layout.healthy(id)`, polling every `tuning.poll`.
  5. **Commit** (marker present), under `state.lock`: `previous = from`, `current = to`, attempt ended, `failed.remove(to)`; drop `a.staged`; retention: remove every release other than `to` and `from`, with its `:dat-<v>` tags (R2b's retention helper); remove the marker. The drain needs no lift: the daemon restarted.
  6. **Rollback** (no marker, and `layout.release_info(to).rollback_to_previous`): `live_from(from)`, `swap_current(from)`; under `state.lock`: `failed[to] = why` (decision 14), attempt ended, `current = from`; drop `a.staged`, `releases/<to>` and `:dat-<to>` tags (decision 13); **then** restart both units, so the rolled-back connector starts with no attempt.
  7. **Repair** (no marker, rollback not allowed): under `state.lock`: `failed[to] = why`, `repair = {to, why}`, attempt ended; `systemctl stop dat-worker.service`. The worker stays on `to`.

- [ ] **Step 1: Write the failing tests** in `apply.rs` (no daemon: `FakeSystemd::on_restart` stands for the new connector and writes the marker, or doesn't):

  | Test | Asserts |
  |---|---|
  | `a_healthy_apply_commits_and_keeps_current_and_previous_only` | releases 0.0.9 (previous), 0.1.0 (current), 0.2.0 (to): after: `current` → 0.2.0, `previous = 0.1.0`, `releases/0.0.9` and `:dat-0.0.9` gone, staging tags gone, live `dat/box` id = `:dat-0.2.0`'s, `calls` = restart daemon then connector |
  | `no_marker_rolls_back_by_retagging_only` | no marker: live ids = `:dat-0.1.0`'s again; no `build` in docker calls; `current` → 0.1.0; `failed["0.2.0"]` starts "no health marker within"; attempt gone **before** the second pair of restarts (assert via `on_restart` reading state.json) |
  | `a_marker_from_another_attempt_never_counts` | `healthy-old` exists: rolled back |
  | `rollback_to_previous_false_ends_in_repair` | `release.json` of 0.2.0 says `rollback_to_previous: false`: `Repair`, `repair` set, `systemctl stop dat-worker.service`, `current` stays 0.2.0 |
  | `a_re_run_after_a_crash_at_each_step_finishes_the_same_attempt` | for each crash point (after retag, after swap, after the first restart, after commit's write): set up that state, run `apply` again: same end state as the uninterrupted run; after commit `NotOpen` |
  | `retained_images_missing_is_a_repair_not_a_hang` | rollback with `:dat-0.1.0` removed (another user's commit, spec §5.4): `Repair` with "manual repair" in `why` |

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::apply`
Expected: compile errors naming `apply`.

- [ ] **Step 3: Implement** the steps. Every state write re-reads `state.json` under the lock and checks the attempt is still `id`. The journal tails come from `systemd.journal_tail(DAEMON_UNIT, 20)` and `(CONNECTOR_UNIT, 20)`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): apply an update: swap, health check, commit or roll back`.

---

### Task 6: the connector runs the updater: recovery, the health marker, `update` on connector-ctl.sock (spec §4.3, §9.4 "Crash recovery")

**Files:**
- Modify: `crates/dat/src/worker/connector/mod.rs`:
  - `Ctx` :186-215 (`update: Option<Arc<Updater>>`);
  - `serve_with` :850-981: a parameter `update: Option<Arc<Updater>>`; after the daemon wait (:888-925) and **before** the listeners (:927) and the relay loop (:934-955): `updater.resume()`; after `log(…)` (:956): spawn the health-marker task;
  - `run` :1009-1011 builds the real `Updater` (`Layout::from_env`, `Install::of_exe(current_exe)`, `RealDocker`, `RealSystemd`, `Http`, `keys::trusted()`).
- Modify: `crates/dat/src/worker/connector/ctl.rs` (`CtlMsg` :16-41: `Update`, `Attempt`; `session` :223-246: the `update` arm replaces the `// \`update\` is R2's.` comment at :243)
- Modify: `crates/dat/src/worker/testing.rs` (`PairedWorker` :497-560: `start_updating(…)` passing an `Updater`; the existing `spawn_connector` passes `None`)
- Modify: `crates/dat/src/update/engine.rs` (`resume`, `healthy_marker`)

**Interfaces:**
- Produces:

  ```rust
  impl Updater {
      /// At connector start (spec §9.4 "Crash recovery"): `fetching`/`building` → the driver
      /// resumes, **no** drain; `draining` → `redrain()` returns once the drain is set, then the
      /// driver resumes; `applying` → if `dat-worker-update` isn't active, launch the apply again
      /// (counts toward decision 12's 3). A crash or restart never marks a version failed.
      pub async fn resume(self: &Arc<Self>) -> anyhow::Result<()>;
      /// While an attempt to **this** release is `applying`: once the daemon's hello names this
      /// release (`probe_daemon`) and the connector's loops are up, write `update/healthy-<id>`.
      /// Relay registration is not required (spec §9.4 step 4).
      pub async fn healthy_marker(self: &Arc<Self>);
  }
  // ctl.rs
  pub enum CtlMsg { /* … */
      /// CLI → connector (spec §4.3).
      Update { to: Option<String>, allow_downgrade: bool, now: bool },
      /// connector → CLI: the attempt as stored (Value of `state::Attempt`).
      Attempt(serde_json::Value),
  }
  /// `dat worker update`'s request; "the connector isn't running; `systemctl --user start dat-worker-connector`" when nobody answers.
  pub async fn request_update(root: &Path, to: Option<String>, allow_downgrade: bool, now: bool) -> anyhow::Result<serde_json::Value>;
  ```

- The ctl `update` arm: no `Updater` (a checkout connector) → `Error("this worker runs dat from a checkout without self-update")`; `to: None` → `state.asked` or `Error(decision 17's text)`; `Updater::request(Request { by: Owner, mode: if now { Needed } else { Optional }, … })` → `Attempt(value)` or `Error(text)`.

- [ ] **Step 1: Write the failing tests** in `connector/mod.rs` tests (with `PairedWorker::start_updating`, a layout in the worker's temp dir, fakes, the daemon spawned gated):

  | Test | Asserts |
  |---|---|
  | `the_owners_update_runs_through_connector_ctl` | `ctl::request_update(root, Some("0.2.0"), false, false)` answers an attempt; state reaches `applying`; `run dat-worker-update` recorded |
  | `a_restarted_connector_resumes_building_without_a_drain` | state `building` (needed mode) + idle daemon: after `serve_with` starts, a paired laptop's `start` is admitted (no drain), and the attempt goes on |
  | `a_restarted_connector_re_sends_a_drain_before_admitting_anyone` | state `draining` (needed) + a running op: the first paired `start` after the connector is up is refused `updating:` (never admitted in between) |
  | `applying_with_the_unit_active_is_left_to_it_and_the_marker_is_written` | state `applying` to the test binary's release (set `Updater.install` to `Layout { version: to }`), `FakeSystemd` with `dat-worker-update` active, and the daemon answering that release: no `run` call; `healthy-<id>` exists |
  | `applying_with_the_unit_gone_is_applied_again` | unit inactive: one `run dat-worker-update` call |
  | `the_marker_waits_for_the_daemon_of_this_release` | daemon answers another release: no marker within 1 s |
  | `update_with_the_connector_stopped_says_how_to_start_it` | no connector: `request_update` fails with the spec's text |

  The daemon's `release` in tests is `link::release()` (`None` in a test build): tests that need a release set it through `Updater.install`'s version and a daemon hello hook — add `#[cfg(test)] release_override: Option<String>` to `Daemon` (set by `spawn_gated_with_release`), so no test depends on `DAT_RELEASE`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `start_updating`, `request_update`.

- [ ] **Step 3: Implement** the wiring above. `serve_with`'s new order after the daemon answers: `resume` (awaited; an error is logged and the connector serves on, with the attempt left for the next start), then listeners, relay, `log`, `ready`, and `spawn(healthy_marker)`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS, including every R1 connector test (they pass `None`).

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): the connector runs updates and recovers them after a restart`.

---

### Task 7: the owner's commands and the docs (spec §10.3)

**Files:**
- Modify: `crates/dat/src/main.rs` (`WorkerCmd` :258-388: `Update`; `on_worker` :526-528; the on-worker dispatch :564-621)
- Modify: `crates/dat/src/update/cli.rs` (`update_cli`, `status_text`, `apply_cli`)
- Modify: `crates/dat/tests/worker_cli.rs`
- Modify: `docs/features/workers.md` (a "Self-update" subsection after "Supported envelope", :70), `docs/MANUAL.md` §8 (after "Paired workers", :599)

**Interfaces:**
- Produces:

  ```rust
  // main.rs
  /// Self-update of this worker (on the worker): to the release a laptop asked for, or `--to`.
  Update {
      #[command(subcommand)]
      action: Option<UpdateCmd>,
      #[arg(long)] to: Option<String>,
      /// Allow an older release than the installed one.
      #[arg(long)] allow_downgrade: bool,
      /// Drain now: refuse new jobs until the running ones end (they are never killed).
      #[arg(long)] now: bool,
      /// Answer yes to the downgrade warning.
      #[arg(long)] yes: bool,
  },
  #[derive(Subcommand)]
  enum UpdateCmd {
      /// What the updater is doing (reads update/state.json only).
      Status { #[arg(long)] json: bool },
      /// Run by the dat-worker-update unit.
      #[command(hide = true)]
      Apply { attempt: String },
  }
  // update::cli
  pub async fn update_cli(root: &Path, to: Option<String>, allow_downgrade: bool, now: bool, yes: bool) -> anyhow::Result<String>;
  pub fn status_text(root: &Path, l: &Layout, sys: &dyn Systemd, json: bool) -> anyhow::Result<String>;
  pub async fn apply_cli(root: &Path, attempt: &str) -> anyhow::Result<()>;
  ```

- `update_cli`: reads `state.json` first: `repair` → refuse "run `dat worker setup --local` from a release tarball" whether or not the connector runs (§9.4 state table); no `--to` and no `asked` → decision 17; a `--to` older than `current` whose `current` `release.json` says `rollback_to_previous: false` → the warning and `y/N` (or `--yes`), then `ctl::request_update`. Prints the attempt as `status_text` prints one.

- [ ] **Step 1: Write the failing tests** in `worker_cli.rs` (temp `--root`, `DAT_WORKER_HOME`, `HOME`; no connector runs):
  - `update_status_reads_state_json_only`: with a written `state.json` (`current 0.1.0`, an optional `draining` attempt to `0.2.0` without `waiting_for`), `dat --root R worker update status` prints `current 0.1.0`, `updating to 0.2.0: waiting for an idle moment`; `--json` prints the state.
  - `update_in_repair_is_refused_with_the_fix`: `repair` set → non-zero, text contains "dat worker setup --local".
  - `update_without_a_connector_says_how_to_start_it`: `--to 0.2.0` → "the connector isn't running; `systemctl --user start dat-worker-connector`".
  - `update_without_to_and_no_ask_names_the_flag`: decision 17's text.
- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli update`
Expected: FAIL: unknown subcommand `update`.

- [ ] **Step 3: Implement** the commands. `apply_cli` builds the real `ApplyEnv` (`Layout::from_env`, `RealDocker`, `RealSystemd`) and runs `apply::apply`; it logs its outcome to stderr (the unit's journal). Docs:
  - `docs/features/workers.md` "Self-update": what triggers an update (a laptop on a newer release, or `dat worker update`); that images are built before any drain and jobs keep running meanwhile; that an update never kills a running job; `dat worker update status`; the 6 h retry bound; rollback and `repair`; `update.auto: false` and `update.source` in `config/local/worker/profile.yaml`; the `--allow-downgrade` warning.
  - `docs/MANUAL.md` §8: the same commands in brief, with `journalctl --user -u dat-worker-update` for an apply's log.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): dat worker update and update status`.

---

### Task 8: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat` in full.
- [ ] Loop the engine and connector update tests 10 times: `for i in $(seq 10); do CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update:: -q || break; done`, and the same for `worker::connector::tests::a_restarted`.
- [ ] Every row of spec §12 "Self-update" maps to a test here, or is named as R2d's (hello-driven: superseding by a hello, going back, `images_missing`, `auto_update_off`) or the harness's; list the mapping in the PR body.
- [ ] `grep -rn 'kill\|cancel' crates/dat/src/update/` finds no call that ends an op (only the driver's own task abort).
- [ ] The clippy diff against `/tmp/r2c-clippy-base.txt` shows no added lines.
- [ ] `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

## Execution order and parallelism

- Task 1 (daemon) is independent of Tasks 2-5 and may run in parallel with them in its own worktree; it edits `daemon.rs`, `connector/mod.rs` (`probe_daemon` only) and `client.rs`.
- Tasks 2 → 3 → 4 run in order (`engine.rs` grows). Task 5 needs Task 2 (and R2b's stage helpers) but not Tasks 3-4, so it may run in parallel with them (`apply.rs` is its own file).
- Task 6 needs Tasks 1, 4 and 5. Task 7 needs Task 6. Task 8 last.
- Plan R2d's Task 1 (the compatibility check, pure) may run in parallel with this plan; its Task 2 needs this plan's Task 2 (`attempt`, `settings`), and its Task 3 needs Task 6.
