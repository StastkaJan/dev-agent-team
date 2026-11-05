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

**Depends on:** R2a (all), R2b Tasks 1-5. Task 1 (the daemon) needs R2b Task 1's `Layout` and `state` types and R2b Task 5's `drain.rs` (it edits `which_daemon`), so it starts after those. R2d builds on `Updater::request`, `attempt.rs` and `settings.rs`.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | The on-disk gate is checked in `Daemon::start` under the drain lock, right after the held-drain check (`daemon.rs:1150-1158`), not inside `OpStore::create`. It refuses every new `start` when `state.json` shows (a) an attempt in `applying`; (b) an attempt in `rolling_back` **and** this daemon's release is the attempt's `to` (the failed release; the restarted `from` daemon is admitted); (c) a `repair` whose `version` is this daemon's release. A `state.json` whose `root` names another state root than the daemon's `--root` gates nothing (round-1 cd-M8). | `start` is the only caller of `ops.create` outside tests (`daemon.rs:1181`; `:3129` is a test), and it holds the drain lock from that check until the op is in `live`. Gating by release keeps starts out until the failed release's daemon is gone, so no restart or stop that follows can kill an admitted job (round-1 cd-C1, cx-I1); (c) keeps a repaired worker's daemon, which a reboot or a connector restart (`Wants=`) brings back, from running jobs on the release that failed its health check (cd-I13). |
| 2 | A `state.json` that exists but is broken (unreadable, unparsable, or failing R2b decision 22's checks) **closes** the gate with a new refusal prefix `repair:` ("repair: update/state.json on <worker> can't be read: …; its owner runs `dat worker setup --local` from a release tarball there, which sets the broken file aside", R2b decision 23; `update status` says the same), and (c) above uses the same prefix. The laptop maps a `start` refused `repair:` to `WorkerRefused { kind: "update_failed" }` naming that op (`WorkerRefused` gains `op: Option<String>`; `refused_op` returns it), so Flow forgets the op that was never created and **escalates**. | A broken file is a bug or a hand edit; admitting a job during an `applying` the daemon can't see could get it killed (D23). An `updating:` text would park the run forever without telling anyone (round-1 cd-M9). |
| 3 | The daemon, the connector and the apply unit find the asset home with R2b's `Layout::for_process()` (from their own binary's path, else the environment); the units also carry `DAT_WORKER_HOME`. A test daemon has none unless its test passes a path (`daemon::spawn_gated`). | Round-1 ab-I3/cd-I7/cx-I10: a daemon reading another home's `state.json` would leave the gate open. Tests never read the real home (R2b's constraint). |
| 4 | The hello reply's `release` is `link::release()`: `null` for a dev build. | §9.4 step 4; the health check compares it with the attempt's `to`. |
| 5 | Attempt ids are `<unix seconds>-<8 hex>`; the staging suffix is the id (`<image>:staging-<id>`). | Unique across restarts, sortable, legal in a Docker tag. |
| 6 | A failed image build is classified on the **last 50 output lines the engine itself passed to `emit`** for that build (it keeps them in a ring; `images::setup_build`'s error is only "docker build of X failed … its output is above", `images.rs:321-322`). It is **transient** when those lines name a network cause (`Temporary failure resolving`, `Could not resolve`, `TLS handshake timeout`, `toomanyrequests`, `i/o timeout`, `connection refused`, `connection reset`, `HTTP 502`/`503`/`504` or a whole-word ` 50[234] `, `Failed to fetch`, `network is unreachable`, `unexpected EOF`; round-1 cd-I3, cd-M14). Otherwise it is retried **once at once**; a second failure with the same last error line is **deterministic** (fails the attempt), a different one is transient. | §9.4 step 2 defines deterministic as "fails the same way twice" and names registry and apt outages as transient; two identical apt-mirror outages must not fail the attempt. |
| 7 | Retries back off from 30 s, doubling to 30 min, until `started_at + 6 h` (spec), with the bound checked against an injectable clock. The bound also cuts an **in-flight** fetch: the driver races each `fetch_manifest`/`fetch_release` against a deadline watcher that polls `now()` every `poll` until `started_at + give_up`; when it fires, the driver sets the attempt's cancel flag **first** (R2a decision 16: a running blocking unpack then removes its own `.partial-<id>`), drops the fetch future, removes the `.partial-<id>` itself (best effort; a still-running unpack's own cleanup removes whatever it writes after), and fails the attempt "couldn't download <to> within 6 h". R2a's `Http` already bounds the wait for response headers and for each body chunk with its 60 s idle limit; this watcher bounds a source that trickles a byte a minute. | §9.4: the bound counts from `started_at`, across restarts; an in-flight fetch must not outlive it (Codex round-2 N4). |
| 8 | The driver records each staging tag in `attempt.staged` **before** its build starts. A resumed `building` attempt rebuilds only the staged images whose `dat.setup` label doesn't match (R2b `stage::mismatched` with the staging tag). | §9.4: abandon and cleanup delete only the tags an attempt created, and "reuses staging images whose label matches". |
| 9 | Superseding sets the old attempt's cancel flag (R2a decision 16: its blocking unpack removes its own `.partial-<id>`), aborts the driver task (a running `docker` client dies with it: `kill_on_drop`, `images.rs:306`), clears the drain slot (decision 21), then removes the old attempt's recorded staging tags under `state.lock`. **Stated limit:** dockerd may still finish a build whose client was killed and tag `:staging-<old id>` after the cleanup; that tag leaks (a prefix sweep would touch another Unix user's tags, spec §5.4). | §9.4 "Superseded" (round-1 cd-M11). |
| 10 | Upgrading an optional drain to needed is a message to the driver. While the optional drain is still waiting for its grant, the driver closes that session and opens a needed one (`Drain::open_retrying`, R2b); once the grant arrived (or the attempt is past `draining`) the upgrade only records `mode = needed`: a granted optional drain is already as strong as a needed one. | Round-1 cd-C2: dropping a granted drain after the driver decided "idle" would admit a start that the apply's restart then kills. |
| 11 | The apply unit is `systemd-run --user --unit dat-worker-update --collect --quiet --setenv=DAT_WORKER_HOME=<home> <home>/releases/<from>/dev-agent-team/target/release/dat --root <root> worker update apply <id>`: the old release's binary by its **release path** (built from the validated `from`, R2b decision 22), not `current`, and the home **always** passed. A failed `systemd-run` fails the attempt ("couldn't start the apply unit: …"), with nothing applied. | Step 4 runs "from the old binary"; `current` moves during the apply. `--collect` frees the unit name after a failed run. |
| 12 | The connector watches the apply unit every 5 s whenever an attempt is `applying` or `rolling_back`, including one it found already active at start (round-1 cd-I2). A unit that ended while the attempt is still open is launched again, at most 3 times per connector process; after that the connector **ends the attempt** itself with `attempt::end_applying` (decision 26), deciding on **what runs**, not on `state.current` (which is `from` throughout `applying`): `Failed("the apply unit kept ending: <journal tail>")` only when `layout.current()` is `from` **and** `probe_daemon` answers `from` (the swap and restart never happened), and only after `live_from(from)` and `swap_current(from)` (both idempotent; retagging kills no job), since a killed apply may have retagged the live tags to `to` before its swap (round-3 R3-I1); a `live_from` error → `Repair` without a stop; otherwise `Repair(…)`, written with gate case (c) and **without** stopping anything (round-2 cd-N4). | An apply killed while the old connector lives would otherwise wait for a reboot, and an attempt left in `applying` would refuse every job forever (round-1 cd-I1). |
| 13 | Retention after a commit or a rollback keeps exactly the **resulting** `current` and `previous` (`install::retain`, R2b). A failed forward attempt's `releases/<to>` and `:dat-<to>` go with it (an owner's retry downloads again); a failed **return to `previous`** keeps them, since `to` is still `previous`. | §9.3 retention; round-1 cx-I9. |
| 14 | `failed[v]`'s `why` is the last 20 lines of each unit's journal, capped at 4 KiB, with "no health marker within 120 s" first. | §9.4 step 5. |
| 15 | `update status` is a reader only: it prints `current`, `previous`, the attempt (step, mode, who, age, `waiting_for` or "waiting for an idle moment", `last_error`), `failed`, `manual`, `repair`, whether `dat-worker-update` is active, and the linger line. The engine writes `waiting_for` into the attempt whenever the daemon's count changes. | §4.3: it "only reads `update/state.json`"; R2b decision 16 moved the linger reminder here. |
| 16 | An owner request ignores the manifest's `auto: false` but not `min_updater`; a too-old updater refuses with "install <v> by hand: `dat worker setup --local` from its tarball". A controller request with `auto: false` or a too-high `min_updater` ends the attempt and records `manual[v]`, not `failed[v]`. | §8 `manual_update`'s fix is the owner's `update --to X` (so the owner may install an `auto: false` release), or `setup --local` when the updater is too old. A manual release isn't a failure. |
| 17 | Owner `update` without `--to` uses `state.asked`; without it the CLI answers "no laptop has asked for a release yet: `dat worker update --to <version>`". `--to` equal to `current` with no attempt answers "already on <v>". | §9.2 "Without `--to`…"; the worker never lists a mirror. |
| 18 | `update.source` must be `https://`, or `http://` whose **parsed** host (`reqwest::Url`) is exactly `127.0.0.1` or `[::1]` (the harness); anything else turns automatic updates off with a logged reason. A worker profile that doesn't parse also counts as `auto: false`. | Fail safe: a typo must not start downloads from a wrong place or crash the connector; a prefix match would accept `http://127.0.0.1.evil.com/` (round-1 cd-M7). |
| 19 | A rollback is a recorded step, `rolling_back` (a new `Step` variant in R2b's `state.rs`): the apply unit writes it **before** touching tags or units, restarts the units onto `from`, waits (bounded by `health`) for the daemon to answer with `from`, and only then ends the attempt with `failed[to]`. A crash at any point leaves `rolling_back`, which a re-run of `apply` finishes. Repair writes `failed[to]` and `repair` **in the same write** that ends the attempt (the gate's case (c) closes as `applying` opens), then stops the daemon. | Round-1 cd-C1, cx-I1, cd-I2(a): the spec's order (end the attempt, then restart) opens the gate while the failed daemon still runs, and a crash after that write left nothing to finish the restart. |
| 20 | Before its first restart the apply unit waits until the daemon reports no running op: a new admin request `{"admin":{"running":{}}}` → `{"ok":{"running":N}}` (Task 1), polled every `poll`, unbounded. The on-disk gate is already closed (`applying`), so the count only falls. No admin socket counts as "nothing runs" **only when `daemon.lock` is free** (no daemon at all; a restarted daemon fails its ops at start, as today); a held lock without an admin socket (`connector.sock` failed to bind, `daemon.rs:430-447`) means wait, as for a busy daemon (round-2 cd-N8). The same wait runs before **every** restart or stop on every path, the rollback's and the repair's included. | Defence in depth for D23: the apply never trusts that the connector drained the daemon (round-1 cd-C2b). The connector's own drain session still holds, so the apply can't open a second drain (`daemon.rs:1027-1036`); a read-only count is enough. |
| 21 | One owner for the drain session: `Updater.drain: Mutex<Option<(attempt id, Drain)>>`, written only by the driver task. `request` (when it supersedes or cancels), `fail`, `manual` and `abandon` abort the driver and then `take()` the slot explicitly. | Round-1 cd-I9: the plan had the session both in the driver and in `Updater`, so a supersede could leave the daemon drained for hours. |
| 22 | `apply` maps **every** error to one of the attempt's endings, through `attempt::end_applying` (decision 26): before the swap, `live_from(from)` and `Failed(why)` (the old daemon never restarted, the connector's watch drops its drain); after the swap, the rollback of decision 19 when `release_info(to)` allows it, else `repair`; an unreadable `release_info(to)` is `repair`. | Round-1 cd-I1: any `?` inside `apply` would leave the attempt in `applying`, refusing every job forever. |
| 23 | A connector with an `Updater` recovers before it waits for its daemon: an attempt in `applying`/`rolling_back` with the unit inactive gets its apply relaunched at once (the daemon may be the broken one the apply has to roll back). It binds its listeners and relay early behind an **admission barrier**: until the daemon answers and a `draining` attempt's drain is re-sent (retried every `poll`, never given up), every hello is refused `updating` with the open attempt's `to`, never welcomed; with **no** attempt open (a boot, an ordinary daemon crash) the connector closes the link without a welcome, as R1 does (`NoWelcome`, a plain retry on the laptop), never a false "owner is installing" (round-2 cd-N5). | Round-1 cx-I5 (a connector waiting for a daemon that can't start never rolls back; one in `repair` must still answer laptops), cx-I6 and cd-I8 (a failed re-drain must not open admission). |
| 24 | An owner's `--to <current>` while an attempt is open (`fetching`/`building`/`draining`) **cancels** it: the attempt is abandoned and none is started ("the update to X was cancelled"). For a controller it is a refusal. | Round-1 cd-I12: superseding with an attempt to `current` would commit `previous = current` and delete the real previous release. |
| 25 | A download reuses a verified `releases/<to>` (its `release.json` parses as `to`) instead of fetching again; the policy checks then read that `ReleaseInfo`. Otherwise `fetch_manifest` into `partial(to, id)`, the policy checks (`auto`, `min_updater`, `UnknownKey`), **then** `fetch_release` (R2a decision 16), then the rename. Every path that ends an attempt removes its `.partial-<id>` (the blocking job does it when cancelled) and runs `retain`. | Round-1 cd-I4, cx-I7, ab-I8, cd-M12: leftovers must not block a resume or a retry, and a manual-only release must not cost a 1 GiB download. |
| 26 | Attempts in `applying`/`rolling_back` end only through `attempt::end_applying(s, id, Ending::{Committed, Failed(why), RolledBack(why), Repair(why)})`, which only `apply`, the connector's give-up (decision 12) and the driver's **launch failure** call. The launch-failure ending is `Failed("couldn't start the apply unit: …")`, allowed only when `run_transient` returned an error, `!is_active(UPDATE_UNIT)`, and no `update/apply-started-<id>` exists. **`state.lock` is the startup fence** (Codex round-3 N5): `apply`, as its very first act, takes `state.lock`, validates that attempt `id` is open in `applying`/`rolling_back`, creates `apply-started-<id>` (atomic), and only then releases the lock; the launch-failure handler holds `state.lock` **continuously** across its `is_active` check, its marker check and its terminal write. So either the driver wins (it ends the attempt; a delayed `apply` then sees `NotOpen` under the lock and mutates nothing) or `apply` wins (the driver sees the marker and leaves the attempt to decision 12's watch). Any other combination is ambiguous and is left to the watch and recovery (Codex round-2 N2). `fail`, `manual` and `abandon` keep refusing those steps for every other caller (hellos, `request`, the driver). | Round-2 cd-N2: the round-1 refusal in `fail` contradicted decisions 12 and 22, so an apply error would have written nothing. |
| 27 | The `current` link belongs to the apply unit while an attempt is `applying`/`rolling_back`: R2b's `follow_state` does nothing then (R2b decision 19). | Round-2 ab-N1, cd-N3: re-pointing the link at `state.current` (still `from`) during the health window would let a crashed daemon restart onto `from`, against `to`'s images, and roll back a healthy release. |
| 28 | A re-run of `apply` on an attempt already in `rolling_back` first asks what runs (`daemon_release`): a daemon answering `from` means the rollback restart already happened, so it skips the restart: it runs `live_from(from)` and `swap_current(from)` (idempotent, they kill no job, and they undo a step-3 retag or swap whose restart never took effect, round-3 R3-I1), then the final write and retention; never a restart or stop. A `live_from` error → `Repair` without a stop. This holds on a first entry into step 7 too, not only a re-entry. Otherwise it restarts only the gated `to` daemon (or starts the stopped units), after decision 20's wait. Step 7's wait for `from` ends after `health` either way: the attempt is ended `RolledBack` (gate case (b) refused `to` until then) and the log says whether `from` answered. | Round-2 cd-N1: the round-1 re-run restarted, without any wait, a `from` daemon that may already run admitted jobs, and a step-7 timeout had no outcome, so the watch would relaunch it again and again. |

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
  - `run` :468-480 (`Layout::for_process().ok().map(|l| l.state_json())`, decision 3);
  - `hello` :900-906 (the reply gains `release`);
  - `start` :1144-1160 (the gate, after the held-drain check);
  - tests `handshake_and_ping` :2351-2358 and the version-mismatch test :2383-2389 (the reply now has `release`).
- Modify: `crates/dat/src/worker/connector/mod.rs` (`DaemonSeen` :793-801 and `probe_daemon` :803-822: also return the reply's `release`)
- Modify: `crates/dat/src/worker/client.rs` (the fake daemon's hello reply :376 gains `"release": null`)

**Interfaces:**
- Produces:

  ```rust
  // daemon.rs
  /// Decision 1's gate for a daemon of `root` at `release`: `None` admits; `Some(text)` is the
  /// refusal (`updating: …` or `repair: …`, decision 2). No file admits.
  pub(crate) fn gate(state_json: &Path, root: &Path, release: Option<&str>, live: usize) -> Option<String>;
  #[cfg(test)]
  pub async fn spawn_gated(root: &Path, state_json: PathBuf) -> Result<Handle>;
  /// `spawn_gated` whose hello and gate use `release` instead of `link::release()` (tests never depend on `DAT_RELEASE`).
  #[cfg(test)]
  pub async fn spawn_gated_with_release(root: &Path, state_json: PathBuf, release: &str) -> Result<Handle>;
  // admin: `{"admin":{"running":{}}}` → `{"ok":{"running":N}}` (decision 20), on any admin session.
  // proto.rs
  pub const REPAIR: &str = "repair:";
  // connector/mod.rs
  pub(crate) enum DaemonSeen { Absent, Speaks(u32, Option<String>), Unclear } // + the release
  ```

- The hello reply is `{"version": 3, "worker": "<name>", "release": "<DAT_RELEASE>" | null}`; `proto::check_hello_reply` (`proto.rs:255-269`) ignores the new field.
- Also changed: R2b's `update/state.rs` (`Step::RollingBack`, decision 19), `update/drain.rs` (`which_daemon` matches `Speaks(n, _)`), and the laptop: `worker/remote.rs` `start_refused` (:490-496) maps `error: repair: …` to `WorkerRefused { kind: "update_failed", op: Some(id), … }`, `worker/mod.rs` `WorkerRefused` (:218-229) gains `op`, `refused_op` (:279-281) returns it.

- [ ] **Step 1: Write the failing tests** in `daemon.rs` tests:

  ```rust
  fn applying_state(dir: &Path, to: &str) -> PathBuf {
      let p = dir.join("state.json");
      std::fs::write(&p, format!(r#"{{"current":"0.1.0","attempt":{{"id":"1-0a0b0c0d","to":"{to}","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}}}"#)).unwrap();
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
      std::fs::write(&state, r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"optional","by":"owner","started_at":1}}"#).unwrap();
      let _d = spawn_gated(tmp.path(), state.clone()).await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("d1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "draining is the in-memory drain's job");
      std::fs::write(&state, "{broken").unwrap();
      ssh.send(&start("d2", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:") && status.contains("state.json")));
  }

  #[tokio::test]
  async fn a_rollback_keeps_the_failed_release_out_and_lets_the_old_one_in() {
      // Decision 1 (b): rolling_back gates only the daemon of `to`.
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = home.path().join("state.json");
      std::fs::write(&state, r#"{"current":"0.1.0","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"rolling_back","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
      let d = spawn_gated_with_release(tmp.path(), state.clone(), "0.2.0").await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("r1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating:")));
      d.kill();
      let _old = spawn_gated_with_release(tmp.path(), state, "0.1.0").await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("r2", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")));
  }

  #[tokio::test]
  async fn a_repaired_release_runs_no_job_and_says_so() {
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = home.path().join("state.json");
      std::fs::write(&state, r#"{"current":"0.2.0","repair":{"version":"0.2.0","why":"no health marker"}}"#).unwrap();
      let _d = spawn_gated_with_release(tmp.path(), state, "0.2.0").await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("p1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.starts_with("error: repair:")));
  }

  #[tokio::test]
  async fn another_roots_state_gates_nothing_and_running_is_counted() {
      let (tmp, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
      let state = home.path().join("state.json");
      std::fs::write(&state, r#"{"root":"/some/other/root","attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"applying","mode":"needed","by":"owner","started_at":1}}"#).unwrap();
      let _d = spawn_gated(tmp.path(), state).await.unwrap();
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("o1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status == "running"));
      let mut admin = Client::admin(&connector_socket_path(tmp.path()), json!({"running": {}})).await;
      assert_eq!(admin.recv().await, Some(Msg::Ok(json!({"running": 1}))));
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
  - `gate(p, root, release, live)`: `NotFound` → `None`; `update::state::read`-style parse **with R2b decision 22's checks** (a failure → `Some(format!("{} update/state.json on {} can't be read: {e:#}; its owner runs `dat worker setup --local` from a release tarball there, which sets the file aside", proto::REPAIR, hostname()))`); `state.root` set and not equal to the canonical `root` → `None`; then decision 1's cases (a)-(c): (a)/(b) → `Some(proto::updating_text(&to, live))`, (c) → `Some(format!("{} {v} needs a manual repair on {}: its owner runs \`dat worker setup --local\` from a release tarball there", proto::REPAIR, hostname()))`.
  - In `start`, after `if let Some((_, to)) = &gate.held { … }` (:1156-1158): `if let Some(p) = &self.update_state { if let Some(text) = gate(p, &self.root, self.release().as_deref(), self.live.lock().unwrap().len()) { return Msg::Started { id, status: format!("error: {text}"), seq: 0 }; } }`. The drain guard is still held, as for the drain check. `self.release()` is `link::release()`, or the test override.
  - `handle_admin` (:951-968): `req.get("running")` → `Msg::Ok(json!({"running": self.live.lock().unwrap().len()}))`.
  - Laptop: `start_refused` adds `if e.starts_with(proto::REPAIR) { return Some(WorkerRefused { worker, kind: "update_failed".into(), text: <e after the prefix>, op: Some(id.into()) }.into()) }`; `refused_op` returns `WorkerRefused.op` too, so `forgets` lets Flow drop the never-created op; `WorkerRefused` from a hello keeps `op: None`. A `worker::mod` test pins both.
  - `hello`: `json!({"version": proto::VERSION, "worker": self.name, "release": crate::worker::link::release()})`.
  - `probe_daemon`: keep `v["release"].as_str().map(String::from)` beside the version; `incompatible` and every match on `Speaks(v)` take `Speaks(v, _)` (`connector/mod.rs`, `connector/cli.rs`, R2b's `update/drain.rs`).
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
      /// Same target, nothing changed (an owner request still takes the attempt over: `by = Owner`).
      Same(Attempt),
      /// An owner's `--to <current>` cancelled the open attempt (decision 24); none started.
      Cancelled(Attempt),
  }
  /// Spec §9.4 "Superseding" and §9.2 "Never automatically", under state.lock. `Err` is the
  /// refusal text for the requester. `id` makes the new attempt's id (decision 5).
  pub fn begin(s: &mut State, l: &Layout, settings: &UpdateSettings, req: &Request, now: i64, id: impl FnOnce() -> String) -> Result<Begun, String>;
  /// Ends the attempt `id` with `failed[to] = why` (spec §9.4 "Failed"); returns it.
  pub fn fail(s: &mut State, id: &str, why: &str) -> Option<Attempt>;
  /// Ends the attempt `id` with `manual[to] = why` (decision 16); returns it.
  pub fn manual(s: &mut State, id: &str, why: &str) -> Option<Attempt>;
  /// Ends the attempt `id` without a mark (superseded, or `update.auto` turned off). Refuses
  /// (`None`, nothing changed) an attempt in `applying` or `rolling_back`: nothing ends those
  /// but the apply unit (round-1 cx-I2). `fail` and `manual` refuse them the same way.
  pub fn abandon(s: &mut State, id: &str) -> Option<Attempt>;
  pub enum Ending { Committed, Failed(String), RolledBack(String), Repair(String) }
  /// Decision 26: the only way to end an attempt in `applying`/`rolling_back` (`apply` and the
  /// connector's give-up). Writes `current`/`previous` (Committed), `failed[to]` (Failed,
  /// RolledBack), or `failed[to]` and `repair` (Repair), all in the one write that ends the attempt.
  /// Repair also records the release **the `current` link points at** as `state.current` (with
  /// `previous = from` when that is `to`), so recovery's `follow_state` keeps the link where the
  /// apply left it and never re-points it at a release the policy forbids (Codex round-2 N1).
  pub fn end_applying(s: &mut State, id: &str, how: Ending) -> Option<Attempt>;
  /// Moves attempt `id` to `step`; an error when it isn't the open attempt any more.
  pub fn advance(s: &mut State, id: &str, step: Step) -> anyhow::Result<()>;
  /// `started_at + give_up` has passed.
  pub fn out_of_time(a: &Attempt, now: i64, give_up: Duration) -> bool;
  ```

- The rules `begin` applies, in order:
  1. `s.repair` set → `Err("<v> needs a manual repair: run \`dat worker setup --local\` from a release tarball")`.
  2. An attempt in `applying` or `rolling_back` → `Err("an update to <to> is being applied; try again in a minute")` (nothing supersedes it).
  3. `req.to == s.current`: no attempt → `Err("already on <v>")`; an open attempt and `req.by == Owner` → abandon it, `Cancelled` (decision 24); a controller → `Err("already on <v>")`.
  4. An open attempt with the same `to`: an owner request sets `by = Owner` (round-1 cd-M3: `update.auto: false` then can't abandon the owner's `--now`); `req.mode == Needed && a.mode == Optional` → `Upgraded`; else `Same`.
  5. An open attempt with another `to`: a controller's request supersedes only a controller-started attempt; an owner's request supersedes any (spec §9.4's table). Otherwise `Err("an update to <to> that its owner started is in progress")`.
  6. `req.by == Controller`: `!settings.auto` → `Err("automatic updates are off")`; `failed[to]` → `Err("<to> failed here: <why>")`; `manual[to]` → `Err(<why>)`; `to < current` and `to != previous` → `Err("a downgrade other than to the previous release is the owner's")`; `to == previous < current` and the current release's `release.json` doesn't say `rollback_to_previous: true` → `Err("<current> can't be rolled back automatically")` (round-1 cd-M1: §9.2's conditions are re-checked under the lock, not only in R2d's snapshot).
  7. `req.by == Owner`: clears `failed[to]` and `manual[to]` (§9.2 "`--to <v>` also clears a `failed` mark"); `to < current` without `allow_downgrade` → `Err("<to> is older than <current>: add --allow-downgrade")`.
  8. The new attempt: `step = Building` when `to == previous` and `l.release(to)` holds a `release.json` (a return to the retained release skips the download, `back = true`), else `Fetching`; `from = current`; `started_at = now`.

- [ ] **Step 1: Write the failing tests** in `attempt.rs`, one per rule and per row of §9.4's superseding table, with `State`/`Layout` fixtures:

  ```rust
  #[test]
  fn an_owners_attempt_is_superseded_only_by_the_owner() {
      let (l, mut s) = fixture("0.1.0", Some("0.0.9"));
      let owner = Request { to: v("0.2.0"), by: By::Owner, mode: Mode::Optional, allow_downgrade: false };
      let Ok(Begun::Started { attempt: a, superseded: None }) = begin(&mut s, &l, &auto_on(), &owner, 10, || "1-0000000a".into()) else { panic!() };
      assert_eq!((a.step, a.by, a.from.as_str()), (Step::Fetching, By::Owner, "0.1.0"));
      let laptop = Request { to: v("0.3.0"), by: By::Controller, mode: Mode::Needed, allow_downgrade: false };
      assert!(begin(&mut s, &l, &auto_on(), &laptop, 11, || "2-0000000b".into()).unwrap_err().contains("its owner started"));
      let again = Request { to: v("0.3.0"), ..owner.clone() };
      let Ok(Begun::Started { superseded: Some(old), .. }) = begin(&mut s, &l, &auto_on(), &again, 12, || "3-0000000c".into()) else { panic!() };
      assert_eq!(old.id, "1-0000000a");
  }

  #[test]
  fn a_controllers_attempt_is_superseded_by_a_hello_or_the_owner_and_upgraded_by_need() {
      let (l, mut s) = fixture("0.1.0", None);
      let opt = Request { to: v("0.2.0"), by: By::Controller, mode: Mode::Optional, allow_downgrade: false };
      begin(&mut s, &l, &auto_on(), &opt, 1, || "1-0000000a".into()).unwrap();
      assert!(matches!(begin(&mut s, &l, &auto_on(), &Request { mode: Mode::Needed, ..opt.clone() }, 2, || "4-0000000d".into()), Ok(Begun::Upgraded(a)) if a.mode == Mode::Needed));
      assert!(matches!(begin(&mut s, &l, &auto_on(), &Request { to: v("0.2.1"), ..opt.clone() }, 3, || "2-0000000b".into()), Ok(Begun::Started { superseded: Some(_), .. })));
  }

  #[test]
  fn nothing_supersedes_applying_and_repair_refuses_everything() { /* rules 1-2; abandon/fail/manual return None for applying and rolling_back */ }

  #[test]
  fn the_owner_asking_for_current_cancels_the_open_attempt() { /* rule 3: Cancelled, no attempt left, previous unchanged */ }

  #[test]
  fn a_controller_return_needs_rollback_allowed_and_auto_on_under_the_lock() { /* rule 6 */ }

  #[test]
  fn a_failed_version_is_not_retried_automatically_but_the_owner_clears_it() { /* rules 6-7 */ }

  #[test]
  fn downgrades_need_the_owner_and_the_flag_and_previous_skips_the_download() { /* rules 6-8, back = true, step Building */ }

  #[test]
  fn the_six_hour_bound_counts_from_started_at() {
      let a = Attempt { started_at: 1_000, ..attempt("1-0000000a") };
      assert!(!out_of_time(&a, 1_000 + 6 * 3600 - 1, Duration::from_secs(6 * 3600)));
      assert!(out_of_time(&a, 1_000 + 6 * 3600, Duration::from_secs(6 * 3600)));
  }
  ```

  In `settings.rs`: no file → `{auto: true, source: DEFAULT_SOURCE, problem: None}`; `update: {auto: false}` → off; a `source` of `ftp://x`, `http://example.com`, `http://127.0.0.1.evil.com/` or `http://127.0.0.1@evil.com/` → `auto: false` with a `problem`; `http://127.0.0.1:8000/r` and `http://[::1]:8000/r` accepted; a profile that doesn't parse → `auto: false` with a `problem`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: compile errors naming `begin`, `UpdateSettings`.

- [ ] **Step 3: Implement** the rules above as plain functions over `State` (no I/O except `Layout::release_info`). `settings::read` parses `serde_yaml::Value` like `connector::files::listen` does (`connector/files.rs:149-161`), trims a trailing `/` from `source`, and checks the host with `reqwest::Url::parse` (decision 18). Test fixtures use attempt ids of decision 5's form (`"1-0a0b0c0d"`), since `state::read` refuses others (R2b decision 22).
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
      // private: the driver's (attempt id, AbortHandle, cancel flag, upgrade sender), the drain slot
      // (decision 21), the apply relaunch count
  }
  pub enum Outcome { Started(Attempt), Upgraded(Attempt), Same(Attempt), Cancelled(Attempt) }
  impl Updater {
      /// Under state.lock (on a blocking thread): `attempt::begin`; for a superseded or cancelled
      /// attempt: cancel flag, abort its driver, clear the drain slot, drop its staging tags,
      /// `retain`; write state.json; (re)start the driver, or send it the upgrade (decision 10).
      /// `Err` is the refusal text. `try_request` is the same with `state::try_lock` (R2d's hello).
      pub async fn request(self: &Arc<Self>, req: Request) -> Result<Outcome, String>;
      pub async fn try_request(self: &Arc<Self>, req: Request) -> Result<Option<Outcome>, String>;
      /// The attempt's steps from its current one; ends at the apply unit's launch, or in fail/manual/abandon.
      async fn drive(self: Arc<Self>, id: String);
  }
  // update::testing
  /// A release tarball for `version` whose asset root has this checkout's images/, a fake dat-proxy and release/policy.json.
  pub fn release_tarball(version: &str, policy: &str) -> Vec<u8>;
  pub struct Clock(pub Arc<AtomicI64>); // now() reads it; tests advance it
  impl UpdateTuning { pub fn fast() -> UpdateTuning; } // ms retries, 6 h give_up (moved by the clock), 2 s health, 20 ms poll
  ```

- Step 1 (`Fetching`): skipped for `back`. Every fetch call runs under decision 7's deadline watcher.
- Test helpers (`update/testing.rs`, R2a's file): `FakeFetch::hang(url)` (the get never completes) and `FakeFetch::trickle(url, body, per_chunk: Duration)` (writes one small chunk per real `per_chunk`, so a test can advance the fake clock while bytes keep coming). No change to R2a's `Http` or `fetch.rs` is needed.
- Step 1 detail: Decision 25: a verified `releases/<to>` is reused (policy from its `release.json`); else `fetch_manifest(fetch, settings.source, to, keys, layout.partial(to, id))`, the policy checks, then `fetch_release(…, cancel)`, then `rename(partial(to, id), release(to))`:
  - `Transient` → `last_error` written, sleep the backoff (decision 7), retry; `out_of_time` → `fail(id, "couldn't download <to> for 6 h: <last error>")`.
  - `Rejected` with `Refused::UnknownKey` → `manual(id, "<to> is signed with a key this release doesn't know: install it by hand (\`dat worker setup --local\` from its tarball)")` (R2a decision 15); any other `Rejected` → `fail(id, why)` at once.
  - The policy: a controller attempt with `!auto` → `manual(id, "<to> must be installed by its owner (auto: false)")`; `installable_by(own release)` fails → `manual(id, "install <to> by hand: \`dat worker setup --local\` from its tarball (<why>)")` for the controller **and** the owner (round-1 cd-M4: the laptop's `manual_update` text names `setup --local`; a `failed` mark would tell it to retry `update --to`, which fails the same way). These checks run **before** the tarball is fetched.
- Step 2 (`Building`): `contexts(&Install::Layout{to})`; which: `back` → `mismatched(:dat-<to>)` (none → straight to `Draining`); a resumed attempt → `mismatched(:staging-<id>)` among `attempt.staged`, plus never-staged images; else all. `stage(…, suffix = id, record = push into attempt.staged and write state.json, emit = also into a 50-line ring per build)`. A failure: classify on the ring (decision 6); deterministic → `fail(id, "image <image> failed to build: <last line>")`; transient → backoff until `out_of_time` → `fail(id, "couldn't build images for 6 h: …")`. A `fail`/`manual`/`abandon` drops the attempt's recorded staging tags, its `.partial-<id>`, and runs `retain(current, previous)` (which removes a downloaded `releases/<to>` that is neither).
- A resumed attempt whose `started_at + give_up` has already passed is failed at once ("… for 6 h"), with no fetch or build (round-1 cd-M13).
- `R2b`'s `FakeDocker::fail_next` changes so its tail goes through `emit` and the returned error is the fixed text `images::setup_build` returns, so the tests exercise the real classification path (round-1 cd-I3).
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
  | `a_resumed_fetch_replaces_its_half_written_partial` | `releases/.partial-0.2.0-<id>` (`partial(0.2.0, id)`) with junk, attempt `fetching`: reaches `draining` |
  | `a_second_attempt_reuses_a_verified_release` | `releases/0.2.0` already verified (an earlier attempt failed at build): no fetch at all, reaches `draining`; after `fail`, `releases/0.2.0` is gone (retention) |
  | `a_manual_only_release_is_never_downloaded` | `not_auto` for 0.2.0, controller: `manual` set and the tarball URL was never asked |
  | `an_unknown_key_is_manual_not_failed` | signed by a `TestKey` the updater doesn't trust: `manual["0.2.0"]`, `failed` empty |
  | `two_identical_network_failures_stay_transient` | the same "Temporary failure resolving" tail twice, then success: no `failed` |
  | `a_hanging_fetch_is_cut_at_the_six_hour_bound` | `hang` on the manifest URL; the clock moves past `started_at + 6 h`: within a few `poll`s the attempt is failed ("within 6 h"), `releases/.partial-0.2.0-<id>` is gone, no tarball URL asked (Codex round-2 N4) |
  | `a_trickling_tarball_is_cut_at_the_six_hour_bound` | `trickle` on the tarball; the clock moves past the bound mid-download: failed, the partial gone, the cancel flag was set before the future was dropped |
  | `a_resumed_attempt_past_its_six_hours_fails_without_work` | `started_at` 7 h ago, step `building`: failed, no build call |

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
  - `Drain::open_retrying(root, to, if_idle = mode == Optional)` (R2b Task 5's client), stored in the drain slot (decision 21). No daemon, or an `Err` after `open_retrying`'s 5 s → wait `poll` and reopen; it never fails the attempt (round-2 cd-N6).
  - Track `drained` and the last `Running(n)`; write `waiting_for = n` into the attempt on each change.
  - Done when `drained && n == 0`. Optional mode: `Drained` arrives only at an idle moment, after `Running(0)`; needed mode: `Drained` at once, then wait for `Running(0)`.
  - The session closing (`next() == None`) means the daemon restarted: reopen and re-send (drain mode as recorded), with `open_retrying`.
  - An upgrade to needed (a message from `request`): decision 10 — reopen as needed only while the optional drain still waits for its grant; after the grant, record the mode and keep the session.
  - Then, under `state.lock`: `advance(Applying)` (the on-disk gate closes); release the lock; `systemd.run_transient(UPDATE_UNIT, env, argv)` with decision 11's argv. A failure → take `state.lock` and hold it through all of: the unit isn't active, no `update/apply-started-<id>` exists, the attempt is still `id` in `applying` → `end_applying(Failed("couldn't start the apply unit: …"))` (decision 26) and write; release; the drain slot cleared, the gate reopened at once. Any check failing → release and start decision 12's watch (ambiguous). A `#[cfg(test)]` pause hook sits between the checks and the write, **inside** the lock.
  - The drain slot keeps its session (the daemon's restart ends it). Watch the unit (decision 12): every 5 s (`poll` in tests), `!is_active(UPDATE_UNIT)` while the attempt is still `applying`/`rolling_back` → launch again; after 3 launches, end the attempt (decision 12) and clear the drain slot. An attempt that `apply` ended before swapping (decision 22) also clears the slot when the watch sees it gone.

- [ ] **Step 1: Write the failing tests** (in-process daemon on the state root via `daemon::spawn_gated(root, layout.state_json())`, so the gate of Task 1 is live):

  | Test | Asserts |
  |---|---|
  | `a_needed_drain_waits_for_the_running_op_then_launches_apply` | a running op; `request(Needed)`; new starts get `updating: 0.2.0, waiting for 1 job`; `waiting_for == Some(1)` in state.json; the op ends; state `applying`; `FakeSystemd` recorded `run dat-worker-update <home>/releases/0.1.0/dev-agent-team/target/release/dat --root <root> worker update apply <id>`; the op ended `done` (never cancelled) |
  | `an_optional_drain_waits_for_an_idle_moment_and_starts_keep_running_meanwhile` | a running op; `request(Optional)`; a second `start` is **admitted**; both end; then the grant, then `applying` |
  | `now_upgrades_a_waiting_optional_drain_to_needed` | as above, then `request(Needed)` same target: the next start is refused `updating:` |
  | `a_daemon_restart_during_the_drain_re_sends_it` | needed drain with a running op; kill and respawn the daemon (`Handle::kill`, `spawn_gated`; the op fails `WorkerRestarted` by today's rule, which is the "daemon restarts (crash)" row of §8, not an update path); the re-sent drain is set again (a new start refused) |
  | `a_failed_systemd_run_fails_the_attempt_and_lifts_the_drain` | `fail_run`: without any connector restart, the attempt is ended (`state.attempt` is `None`), `failed["0.2.0"]` starts "couldn't start the apply unit", and a new start through the gated daemon is admitted |
  | `the_launch_failure_and_a_delayed_apply_never_both_win` | deterministic interleavings with the pause hook and an `apply::apply` started on another task: (a) the driver holds the lock at the hook while `apply` starts: `apply` blocks on `state.lock`, then sees `NotOpen`, creates no marker and makes no `FakeDocker`/`FakeSystemd` call; the attempt is ended and a start is admitted; (b) `apply` takes the lock first and writes its marker: the driver's check sees it, ends nothing, and starts the watch; the attempt stays `applying` and the gate stays closed (Codex round-3 N5) |
  | `an_ambiguous_launch_is_left_to_the_watch` | `fail_run` but the unit reports active (or `apply-started-<id>` exists): the attempt stays `applying` and the watch takes over |
  | `an_apply_unit_that_dies_is_launched_again_then_the_attempt_ends` | `FakeSystemd` reports the unit inactive after each run: 1 + 3 launches in `calls`, then the attempt is failed ("kept ending"), the drain lifted: a new start is admitted |
  | `an_upgrade_after_the_grant_never_lifts_the_drain` | optional drain granted; a `Notify` hook between "done" and `advance(Applying)`; `request(Needed)` there: no start is admitted from then on, and when `FakeSystemd` records `run dat-worker-update` the daemon's `running` is 0 (round-1 cd-C2) |
  | `superseding_during_the_drain_lifts_it` | owner supersedes a draining controller attempt: a new start is admitted at once (round-1 cd-I9) |
  | `two_quick_reopens_do_not_fail` | upgrade while still waiting for the grant, twice in a row: the attempt stays `draining`, no error |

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
  pub enum Applied { Committed, Failed(String), RolledBack(String), Repair(String), NotOpen }
  /// Idempotent: a re-run after a crash at any point finishes the same attempt (spec §9.4 "Crash recovery").
  pub async fn apply(env: &ApplyEnv<'_>, id: &str) -> anyhow::Result<Applied>;
  ```

- The steps (each logs `apply <id>: <step>` to stderr, the unit's journal, so the harness can kill it at a known point, round-1 cd-M10):
  0. **Startup fence** (decision 26): take `state.lock`; read `state.json`; no open attempt `id` in `applying` or `rolling_back` → release, `NotOpen` (a finished re-run, or a launch the driver already ended), creating nothing; else create `update/apply-started-<id>` (atomic, idempotent) and release the lock. `retain`/commit remove the marker.
  1. (The attempt was validated in step 0.) `rolling_back` → continue at step 7.
  2. **Wait idle** (decision 20): poll `{"admin":{"running":{}}}` until 0. Never kills, never times out.
  3. **Retag:** `stage::promote(&a.staged, Some(to))` (staged images → `:dat-<to>` → live), then `stage::live_from(to)` (covers a `back` attempt with nothing staged, and a re-run). An error here → `live_from(from)`, `end_applying(Failed(why))`, `Failed` (decision 22). **Swap:** `layout.swap_current(to)`.
  4. Remove `layout.healthy(id)` if present (a marker left by a killed earlier run of this same apply never counts, round-1 cd-I2c), then `systemctl restart dat-worker.service`, then `systemctl restart dat-worker-connector.service`. A restart error counts as an unhealthy release (step 6).
  5. Wait up to `tuning.health` for `layout.healthy(id)`, polling every `tuning.poll`.
  6. **Commit** (marker present), under `state.lock`: `end_applying(Committed)` (`previous = from`, `current = to`, `failed.remove(to)`); write; `layout.follow_state` (now a no-op: the link already points at `to`); drop `a.staged`; `install::retain(layout, docker, [to, from], None)` (R2b); remove the marker. The drain needs no lift: the daemon restarted.
  7. **Rollback** (no marker, and `layout.release_info(to)` says `rollback_to_previous`; decision 19): under `state.lock`, `advance(RollingBack)` and write `failed[to] = why` (decision 14) — the gate still refuses the `to` daemon. **Daemon already on `from`** (decision 28, first entry or re-entry): `live_from(from)` (an error → step 8, without a stop) and `swap_current(from)`, then skip to the final write below, with no restart. Else: `live_from(from)` (an error → step 8), `swap_current(from)`; decision 20's wait (the `to` daemon is gated, so its count only falls); restart both units (or start them if stopped); wait up to `tuning.health` for the daemon to answer `hello` with `from` (`probe_daemon`), and go on either way after it. Final write, under `state.lock`: `end_applying(RolledBack(why))` (`current = from`, unchanged); write; `follow_state`; drop `a.staged`; `retain(layout, docker, [from, state.previous], None)` (decision 13: a failed return to `previous` keeps it).
  8. **Repair** (no marker and no rollback allowed, an unreadable `release_info(to)`, or a failed rollback retag): under `state.lock`, **one write**: `end_applying(Repair(why))` (`failed[to]`, `repair = {to, why}`, and `state.current = layout.current()`: `to` when the swap happened, so `follow_state` after a connector restart or a reboot keeps `to` and never starts `from`; `from` only when the link was never swapped, i.e. `to` never ran and wrote nothing; the gate's case (c) refuses the `to` daemon from that moment). Then, only when `daemon_release` answers `to` (never a `from` daemon on a re-run), decision 20's wait and `systemctl stop dat-worker.service`. The worker stays on `to`; the connector stays up and answers `update_failed` "manual repair".

- [ ] **Step 1: Write the failing tests** in `apply.rs` (no daemon: `FakeSystemd::on_restart` stands for the new connector and writes the marker, or doesn't):

  | Test | Asserts |
  |---|---|
  | `a_healthy_apply_commits_and_keeps_current_and_previous_only` | releases 0.0.9 (previous), 0.1.0 (current), 0.2.0 (to): after: `current` → 0.2.0, `previous = 0.1.0`, `releases/0.0.9` and `:dat-0.0.9` gone, staging tags gone, live `dat/box` id = `:dat-0.2.0`'s, `calls` = restart daemon then connector |
  | `no_marker_rolls_back_by_retagging_only` | no marker: live ids = `:dat-0.1.0`'s again; no `build` in docker calls; `current` → 0.1.0; `failed["0.2.0"]` starts "no health marker within"; at the second pair of restarts (`on_restart` reading state.json) the attempt is **still open in `rolling_back`**, so `daemon::gate(…, release "0.2.0")` still refuses; it ends only after the restarted daemon answers `0.1.0` (round-1 cd-C1) |
  | `repair_closes_the_gate_before_the_stop` | `rollback_to_previous: false`: at `systemctl stop` (`on_stop` reading state.json), `daemon::gate(…, "0.2.0")` refuses `repair:` |
  | `apply_waits_for_running_ops_before_any_restart` | a gated in-process daemon with one running op (started before `applying` was written): no `systemctl` call until the op ends; then the restarts (round-1 cd-C2b) |
  | `every_error_ends_the_attempt` | `promote` fails (a staged tag missing) → `Failed`, live tags back at 0.1.0, no restart, attempt ended; `systemctl restart` fails → rollback; `release_info(0.2.0)` unreadable → `Repair` (round-1 cd-I1) |
  | `a_failed_return_to_previous_keeps_previous` | current 0.2.0, previous 0.1.0, a back attempt to 0.1.0 fails health: rolled back to 0.2.0; `releases/0.1.0` and every `:dat-0.1.0` tag still there, `previous` still 0.1.0 (round-1 cx-I9) |
  | `a_marker_from_another_attempt_never_counts` | `healthy-old` exists: rolled back |
  | `rollback_to_previous_false_ends_in_repair` | `release.json` of 0.2.0 says `rollback_to_previous: false`: `Repair`, `repair` set, `systemctl stop dat-worker.service`, `current` stays 0.2.0 |
  | `a_killed_retag_is_undone_by_every_ending_onto_from` | apply killed after step 3's retag and before the swap, three times; the give-up ends `Failed`: live ids equal `:dat-<from>`'s, `current` → `from`, no `systemctl` call. The same with step 4 failing after the swap while the daemon still answers `from`: step 7 retags and swaps back without a restart, and `retain` never untags an image the live tags still use (round-3 R3-I1) |
  | `repair_keeps_current_on_to_across_restarts` | `rollback_to_previous: false`, no marker: after `Repair`, `state.current == to`, `previous == from`; then `Updater::resume_early` (a connector restart) and a fresh `follow_state` (a reboot) leave the link → `to`, and no `FakeSystemd` call starts a unit while the link → `from` (Codex round-2 N1) |
  | `repair_before_the_swap_keeps_from` | `Repair` entered while the link still → `from` (the give-up's `live_from` error): `state.current == from`, link unchanged |
  | `a_rollback_re_run_never_restarts_a_daemon_on_from` | attempt `rolling_back`, a gated in-process daemon answering `from` with one op it admitted after the rollback restart: the re-run makes no `systemctl` call, ends the attempt `RolledBack`, and the op is still `running` (round-2 cd-N1) |
  | `a_rollback_whose_from_never_answers_still_ends` | no daemon answers after the restart: after `health`, the attempt is ended `RolledBack` and the log says `from` didn't answer; no relaunch loop |
  | `a_re_run_after_a_crash_at_each_step_finishes_the_same_attempt` | for each crash point (after retag, after swap, after the first restart, **after the marker was written but before the commit** (the re-run deletes it and needs a fresh one), after commit's write, **after `rolling_back` was written**, **after the rollback's restarts but before its final write**): set up that state, run `apply` again: same end state as the uninterrupted run; after the end `NotOpen` |
  | `retained_images_missing_is_a_repair_not_a_hang` | rollback with `:dat-0.1.0` removed (another user's commit, spec §5.4): `Repair` with "manual repair" in `why` |

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::apply`
Expected: compile errors naming `apply`.

- [ ] **Step 3: Implement** the steps. Every state write re-reads `state.json` under the lock and checks the attempt is still `id`. The journal tails come from `systemd.journal_tail(DAEMON_UNIT, 20)` and `(CONNECTOR_UNIT, 20)`. `ApplyEnv` gains the probes the steps need as seams (`running: &dyn Fn() -> BoxFut<Option<u64>>`, `daemon_release: &dyn Fn() -> BoxFut<Option<String>>`); `apply_cli` wires them to the admin socket and `probe_daemon`.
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
  - `serve_with` :850-981: a parameter `update: Option<Arc<Updater>>`. With an `Updater`, decision 23's order: `resume_early()` **before** the daemon wait (:888-925); the listeners (:927-933) and the relay loop (:934-955) start before the daemon wait, behind the admission barrier (`Ctx.ready: watch::Sender<bool>`; `admission` :418-456 refuses `updating` while it is false); after the daemon answers, `resume()` (retried every `poll` until it succeeds), then the barrier opens and the health-marker task starts. Without an `Updater` the order is today's;
  - `run` :1009-1011 builds the real `Updater` **only for a layout install** (`Layout::for_process`, `Install::of_exe(current_exe)` is `Install::Layout`), with `RealDocker`, `RealSystemd`, `Http`, `keys::trusted()`; a checkout connector gets `None` (R2d still judges its hellos, round-1 cd-I6).
- Modify: `crates/dat/src/worker/connector/ctl.rs` (`CtlMsg` :16-41: `Update`, `Attempt`; `session` :223-246: the `update` arm replaces the `// \`update\` is R2's.` comment at :243)
- Modify: `crates/dat/src/worker/testing.rs` (`PairedWorker` :497-560: `start_updating(…)` passing an `Updater`; the existing `spawn_connector` passes `None`)
- Modify: `crates/dat/src/update/engine.rs` (`resume`, `healthy_marker`)

**Interfaces:**
- Produces:

  ```rust
  impl Updater {
      /// Before the daemon wait (decision 23): `follow_state` (a no-op while an attempt is
      /// `applying`/`rolling_back`, decision 27); `applying`/`rolling_back` → if
      /// `dat-worker-update` isn't active, launch the apply again (counts toward decision 12's 3);
      /// either way start decision 12's watch. Needs no daemon.
      pub async fn resume_early(self: &Arc<Self>) -> anyhow::Result<()>;
      /// After the daemon answers (spec §9.4 "Crash recovery"): `fetching`/`building` → the driver
      /// resumes, **no** drain; `draining` → `redrain()` returns once the drain is set, then the
      /// driver resumes. A crash or restart never marks a version failed (but a resumed attempt
      /// past its 6 h fails, Task 3).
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
  | `an_apply_left_by_a_crash_is_relaunched_with_no_daemon_running` | state `applying`, unit inactive, **no daemon socket**: the `run dat-worker-update` call happens although the daemon wait never ends; a hello is refused `updating`, never welcomed (round-1 cx-I5) |
  | `a_connector_in_repair_serves_without_its_daemon` | `repair` set, daemon stopped: the listener accepts and the hello is answered (R1's judge plus the barrier: `updating`; R2d turns it into `update_failed`), and `connector-ctl.sock` answers |
  | `a_failed_redrain_keeps_admission_closed_until_it_succeeds` | state `draining`; the first `Drain::open` fails (a daemon hook refuses once): no laptop is welcomed until the retry set the drain; then the first paired `start` is refused `updating:` |
  | `a_connector_restarted_mid_apply_leaves_current_at_to` | state `applying` from 0.1.0 to 0.2.0, `current` → 0.2.0 (the apply swapped it): after `serve_with` starts, `current` still → 0.2.0 (round-2 ab-N1, cd-N3) |
  | `the_give_up_decides_on_what_runs` | 3 relaunches used: with `current` → `from` and the daemon answering `from` → `failed`, gate open; with `current` → `to` → `repair`, no `systemctl stop` recorded (round-2 cd-N4) |
  | `a_daemon_restart_with_no_attempt_closes_without_a_welcome` | no attempt, daemon not up yet: the laptop's open fails with `NoWelcome`, not `WorkerUpdating` (round-2 cd-N5) |
  | `an_active_apply_found_at_start_is_watched` | unit active at start, then reported inactive with the attempt still `applying`: relaunched (round-1 cd-I2b) |

  The daemon's `release` in tests comes from Task 1's `spawn_gated_with_release`, so no test depends on `DAT_RELEASE`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::connector`
Expected: compile errors naming `start_updating`, `request_update`.

- [ ] **Step 3: Implement** the wiring above, in decision 23's order. `resume` is retried every `poll` (logging only state changes) and the barrier stays closed until it succeeds; it is never "logged and served on".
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

- `update_cli`: reads `state.json` first: `repair` → refuse "run `dat worker setup --local` from a release tarball" whether or not the connector runs (§9.4 state table). It then resolves the **effective target**: `--to`, else `state.asked`, else decision 17's text. All downgrade checks run on that target (round-1 cx-I12): older than `current` without `--allow-downgrade` → refused; with it, and `current`'s `release.json` saying `rollback_to_previous: false` → the warning and `y/N` (or `--yes`). The CLI then sends **that exact version** (`to: Some(target)`) to `ctl::request_update`, so a change of `asked` after the prompt can't change what is installed. Prints the attempt as `status_text` prints one.
- `status_text(root, l, sys, json)`: with `json`, `state.json` only (no `Systemd` call); as text, also `sys.is_active(UPDATE_UNIT)` and `sys.linger()`. Tested as a unit with `FakeSystemd`; the binary tests use `--json` only (round-1 cd-I10, cx-I11).

- [ ] **Step 1: Write the failing tests.** In `update/cli.rs` (unit, `FakeSystemd`): `status_text_describes_the_attempt`: `state.json` with `current 0.1.0` and an optional `draining` attempt to `0.2.0` without `waiting_for` → the text has `current 0.1.0`, `updating to 0.2.0: waiting for an idle moment`, the apply unit's state and the linger line; `asked_based_downgrade_asks_first`: `asked = 0.0.9` < `current 0.1.0` whose `release.json` forbids rollback, no `--to`: without `--allow-downgrade` refused; with it the `ask` seam is called with the warning, and the request carries `to: Some("0.0.9")`.
  In `worker_cli.rs` (temp `--root`, `DAT_WORKER_HOME`, `HOME`, and a `PATH` of only a stub dir whose `systemctl`, `systemd-run`, `loginctl` and `journalctl` record their argv to a file and exit 1; each test asserts the file stays empty; no connector runs):
  - `update_status_json_reads_state_json_only`: `dat --root R worker update status --json` prints the state.
  - `update_in_repair_is_refused_with_the_fix`: `repair` set → non-zero, text contains "dat worker setup --local".
  - `update_without_a_connector_says_how_to_start_it`: `--to 0.2.0` → "the connector isn't running; `systemctl --user start dat-worker-connector`".
  - `update_without_to_and_no_ask_names_the_flag`: decision 17's text.
- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli update`
Expected: FAIL: unknown subcommand `update`.

- [ ] **Step 3: Implement** the commands. `apply_cli` builds the real `ApplyEnv` (`Layout::for_process`, `RealDocker`, `RealSystemd`) and runs `apply::apply`; it logs its outcome to stderr (the unit's journal). Docs:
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

- Task 1 (daemon, laptop `repair:` mapping) is independent of Tasks 2-5 and may run in parallel with them in its own worktree, after R2b Task 5; it edits `daemon.rs`, `proto.rs`, `remote.rs`, `mod.rs`, `connector/mod.rs` (`probe_daemon`), `client.rs`, and R2b's `state.rs` (`RollingBack`) and `drain.rs`.
- Tasks 2 → 3 → 4 run in order (`engine.rs` grows). Task 5 needs Task 2 (and R2b's stage helpers) but not Tasks 3-4, so it may run in parallel with them (`apply.rs` is its own file).
- Task 6 needs Tasks 1, 4 and 5. Task 7 needs Task 6. Task 8 last.
- Plan R2d's Task 1 (the compatibility check, pure) may run in parallel with this plan; its Task 2 needs this plan's Task 2 (`attempt`, `settings`), and its Task 3 needs Task 6.
