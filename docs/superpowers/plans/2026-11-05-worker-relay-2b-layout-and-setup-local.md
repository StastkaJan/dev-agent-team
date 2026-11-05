# Worker relay, Plan R2b: the install layout and `dat worker setup --local`

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A worker's owner installs dat from an unpacked release tarball with one command, into a layout the updater (R2c) can move later:
- the asset home `~/.local/share/dat-worker/` (`releases/<v>/`, `current`, `update/state.json`, `update/state.lock`), and the state types every later plan uses;
- injectable seams for every system interaction: `Docker` (build, tag, rmi, label) and `Systemd` (systemctl, systemd-run, journal, linger);
- setup images built under **staging tags** from the asset root, then retagged live and as `:dat-<version>`;
- an admin-session drain client for the daemon's `drain {if_idle}`;
- `dat worker setup --local [--systemd] [--images build|check] [--allow-downgrade] [--yes]`, run on the worker, which never changes `current`, live tags, units or processes under a running job, and leaves no drain behind on any exit (spec §9.3's five steps), including the conversion of a v2 or checkout install.

**Architecture:**
- Everything is in `crates/dat/src/update/` (R2a's module): `layout.rs`, `state.rs`, `sys.rs`, `stage.rs`, `install.rs`, `drain.rs`, `local.rs`, plus fakes in `update/testing.rs`.
- Two directories (spec §9.3): the **state root** is the worker root (`--root`), never changed by an install; the **asset root** is one unpacked release under the asset home. Units run `<home>/current/dev-agent-team/target/release/dat --root <state root> worker …`.
- `setup --local` runs **from the new tarball's binary**. Its steps are: exclusion (locks), which daemon, build first (staged), quiesce, install. Every step talks to the system through `Docker` and `Systemd`, so its tests run with fakes and touch no real unit, image or `~/.local/share`.

**Tech Stack:** Rust 2021, tokio, serde, R2a's `update::{version, manifest}`.

**Spec:** `docs/superpowers/specs/2026-11-03-worker-relay-design.md`. R2b covers:

| Section | Covers |
|---|---|
| §4.1 "One worker root per Unix user", "Boot" | `setup --local` refuses a second root and names the first; it checks linger and prints the command |
| §9.3 | the state and asset roots, the layout, units running `current`, `setup --local` (all five steps and "Every exit path"), contexts from the asset root, retention of `current` and `previous`, checkout installs without an updater |
| §9.4 step 2 (the tag mechanics) | `<image>:staging-<tag>` builds with the `dat.setup` label, `:dat-<version>` retained tags, live tags changed only at install |
| §9.4 step 3, "Drain modes" row 1 | the `drain {if_idle: true}` client; `setup --local` stops instead of waiting |
| §10.3 `dat worker setup --local` | the command |
| §12 "`setup --local` on an installed worker" | each case at unit level, with fakes; the real ones are R2d's opt-in harness |

**Depends on:** R2a Tasks 1-2 (`update::version::Release`, `manifest::{Policy, ReleaseInfo}`). R1a's daemon `admin` drain (`worker/daemon.rs:906-1074`). Plan R2c builds its engine on this plan's layout, state, seams, staging and drain client; R2d's harness runs `setup --local` for real.

## Decisions not in the spec

| # | Decision | Why |
|---|---|---|
| 1 | The asset home a **running** worker process uses is derived from its own binary when that sits at `<home>/releases/<v>/dev-agent-team/target/release/dat` (`Layout::of_exe`); only otherwise (the first `setup --local`, a checkout) is it `$DAT_WORKER_HOME`, else `$XDG_DATA_HOME/dat-worker`, else `$HOME/.local/share/dat-worker` (`Layout::from_env`). Belt and braces: both units carry `Environment=DAT_WORKER_HOME=<home>`, and R2c passes it to every `systemd-run`. Code takes a `Layout` value; only `main` and `Layout::for_process` resolve one. | The spec names `~/.local/share/dat-worker`; `XDG_DATA_HOME` is honoured as `dat_core::install::installed_root` does (`crates/core/src/install.rs:15-16`). A systemd user manager doesn't carry the installing shell's variables (`setup.rs:265-274` writes no `Environment=`), so a daemon resolving the home from its environment could read another `state.json` and leave the `applying` gate open (round-1 ab-I3, cd-I7, cx-I10). |
| 2 | `state.json` adds three fields to the spec's `{current, previous, attempt?, failed, repair?}`: `root` (the state root this install serves), `manual` (version → why it needs a manual install: `auto: false` or `min_updater`) and `asked` (the last release a controller's hello named). | `root` lets `setup --local` refuse a second root by name (§4.1); `manual` lets R2d answer `manual_update` again without refetching; `asked` is what `dat worker update` without `--to` installs (§9.2). Additive, as every on-disk format (§9.4). |
| 3 | `setup --local` also holds `update/install.lock` for its whole run, beside `state.lock`. | §9.4's state table: while `setup --local` holds the lock, an incompatible hello gets `updating {}`. `state.lock` is also taken briefly by the connector and the apply unit, so only a lock that `setup --local` alone holds tells the connector "the owner is installing". |
| 4 | Every installed release keeps `releases/<v>/release.json` (R2a's `ReleaseInfo`: version, proto, min_updater, auto, rollback_to_previous). `setup --local` writes it from its own binary (`DAT_RELEASE`, `proto::VERSION`) and its tarball's `release/policy.json`. | A tarball has no manifest of its own (R2a decision 3). R2d's "going back" needs the previous release's `proto` and the current one's `rollback_to_previous` without running an old binary. |
| 5 | `setup --local` installs from a **source**: the asset root of the binary running it, and that binary's release identity (`version::this()` plus the tree's `release/policy.json`). A source with a release is installed **into the layout** (copied to `releases/<v>`), wherever it was unpacked (`~/Downloads`, `/tmp`, or `current/…` itself on a re-run); a source without one is a checkout install. The source tree is validated first (`release/policy.json`, `images/`, `target/release/dat-proxy`); a binary whose tree lacks them (a deb/rpm `/usr/bin/dat`, a stray copy) is refused: "a package install has no updater (spec §9.3): run setup --local from the release tarball". | Round-1 ab-C1/cx-I4: where the binary sits says nothing about whether it is a release; `DAT_RELEASE` is the one fact CI controls. CI sets `DAT_RELEASE` for the whole release job, so deb/rpm binaries carry it too (ab-M8). |
| 6 | `Install::of_exe` answers a different question: what the **running** connector or daemon is (R2c's `Updater.install`, R2d's `View.updater`). Its asset root is three levels above the canonical binary (`<x>/target/release/dat` → `<x>`); it is a layout install when that is `<home>/releases/<v>/dev-agent-team`, with `home` from `Layout::of_exe` (decision 1). `setup --local` never uses it to decide what to install. | Release binaries find their files by walking up from `target/release` (`release.yml:52-53`); systemd starts `current/…`, and `/proc/self/exe` resolves the symlink to `releases/<v>/…`. |
| 7 | The release is **copied** (not moved) from the unpacked tarball into `releases/.partial-<v>-local/dev-agent-team` (a leading dot: no temporary name parses as a release; final review B), modes kept, relative links inside the tree kept, anything else refused; then renamed to `releases/<v>`. A `releases/<v>` that exists and holds the same `release.json` is reused. | The owner's unpacked download stays where they put it; a crash leaves only `.partial-local`, which the next run removes first and retention sweeps. |
| 8 | A checkout install gets no layout release and no `:dat-<v>` tags: its images are staged under `staging-local-<ns>-<unix>-<pid>` (decision 20) and retagged live at install; its units run the checkout's binary; `state.json` records only `root`. A checkout `setup --local` on a worker whose `current` is a layout release is refused ("this worker runs release X with self-update; run `setup --local` from a release tarball, or remove <home> first"). | §9.3: a checkout has no updater. Silently switching a self-updating worker to a checkout would remove its updater. |
| 9 | `setup --local` always writes and (re)starts both units. `--systemd` is accepted and implied. | §9.3 step 5 writes and restarts the units unconditionally; §12's acceptance runs `setup --local --systemd`. |
| 10 | `--images check` reports each image (label vs the asset root's context) and changes nothing, no install. | The spec lists the flag without saying what it means here; `dat worker setup`'s `check` only reports (`worker/setup.rs:105-112`). |
| 11 | `--yes` answers the unit-replacement and downgrade prompts; without a terminal and without `--yes` both are refused, not assumed. | §9.3 step 5 "after `y`"; a unit or script must not hang on a prompt. |
| 12 | Which daemon (step 2): `daemon.lock` free → none runs. Held → `probe_daemon` (`worker/connector/mod.rs:803-822`): `Speaks(n)` with `n >= 3` is a **drainable** daemon (it has `admin`; a v4 daemon after spec B's B2b, or a newer one before a downgrade, is drained the same way); `Speaks(n < 3)` gets the conversion procedure (decision text below); `Unclear` (nothing within 2 s) is probed twice more, then refused with "the daemon didn't answer; run this again". | §9.3 step 2: only a daemon without `admin` needs the conversion; a slow v3 daemon must not be told it lacks self-update (round-1 ab-I4). |
| 13 | The `if_idle` drain's first push decides: the daemon answers `{"ok":{"drain":"waiting"}}`, then `{"running":N}` (`daemon.rs:1021-1062`). `N > 0` → "desk-pc has N running jobs; run this again when they end", and the session closes (lifting the request). `{"drained":true}` → granted. | §9.3 step 4: "stops instead of waiting". |
| 14 | Quiesce stops `dat-worker-connector.service`, then `dat-worker.service` (one `systemctl --user stop` call naming both), then takes `daemon.lock`, waiting up to 30 s for the stopped daemon to release it. When `dat-worker.service` wasn't active (a daemon `dat worker rpc` started over SSH with `setsid`, `worker/pipe.rs:45`), the drained, idle daemon is stopped by SIGTERM to the pid in `data/worker/daemon.pid`, after checking its `/proc/<pid>/cmdline` names this root (as `setup::stop_daemon_script` does, `setup.rs:247-252`), and the owner is told so. The drain session stays open until the lock is taken. | The connector must not reconnect and re-drain against a daemon that's going away; the lock is the proof the daemon exited. The daemon is drained and idle, so stopping it kills no job (round-1 ab-I5). |
| 18 | After step 5 restarts the units, `setup --local` waits up to `LocalOpts.restart_wait` (30 s in `main`, a few ms in tests) for the daemon to answer `hello`, through the `LocalEnv.daemon_answer` seam (`probe_daemon` in `main`; tests return the injected release at once). It expects the installed release, or `null` for a checkout install. **Outcomes:** the expected answer → `Ok(true)`; nothing answers in time → `Ok(false)` with "the daemon didn't start: `journalctl --user -u dat-worker`" (the install itself is complete and stays); another answer means a daemon started by an SSH `dat worker rpc` won the free `daemon.lock` between the release and the restart (the unit's daemon then exits 0 at once, `daemon.rs:469-472`); the owner gets "a daemon started over SSH took this root; stop it when idle and run `systemctl --user restart dat-worker`". A stated limit: closing that window would need the unit to wait for the lock. | Round-1 ab-I5's race; the window is a few milliseconds, and the result is reported, never a killed job. |
| 19 | `state.json` is the **source of truth** for `current` and `previous`; the `current` symlink follows it. Step 5 writes `{current: v, previous: <old state.current>}` **before** swapping the symlink, and every run of `setup --local` (and R2c's apply and connector start) re-points the symlink at `state.current` when they differ, **except while an attempt is `applying` or `rolling_back`**: then the apply unit owns the link and `follow_state` does nothing (R2c decision 27). `setup --local` calls it only after its open-attempt refusal. "Differs" is always computed from `state.current`. | A crash between the swap and the state write must not make the next run delete the release the worker really ran before (round-1 ab-I9). During an apply `state.current` is still `from` while the link is `to`; following the state there would undo the swap (round-2 ab-N1). |
| 23 | A **broken** `state.json` (decision 22) is recoverable by `setup --local` from a release tarball: it shows the error, asks (or `--yes`), moves the file to `update/state.json.broken-<unix>`, and rebuilds `{root, current: <readlink current>, previous: <the one other releases/* directory, if exactly one exists>}` before step 1 goes on; with more than one other release, that run's retention keeps every existing release. It **refuses** to set the file aside while `systemd.is_active(UPDATE_UNIT)`, or while the file is valid JSON whose `attempt` is non-null ("an update may be running: `dat worker update status`; stop `dat-worker-update` first"), since dropping a live attempt would open the daemon's gate under an apply (round-3 ab-M-a). R2c's `repair:` refusal and `update status` name this way out. | Round-2 ab-N3: a broken file refuses every job with "run `setup --local`", which otherwise failed on the same file. |
| 24 | `dat worker connector --systemd` on a layout install (`Install::of_exe` is `Layout`) changes nothing and says "this worker's units are managed by `dat worker setup --local`". | Round-2 ab-N6: it would write units without `Environment=` and with the canonical `releases/<v>` path, which `Keep` then refuses as differing. |
| 20 | Staging tags never outlive the install: after `promote`, the staged tags are dropped (the live and `:dat-<v>` tags keep the images); local staging tags carry a stable per-installation namespace, `staging-local-<ns>-<unix>-<pid>`, where `<ns>` is the first 8 hex digits of SHA-256 of `<uid>:<canonical layout home>`; at step 1, under this installation's `install.lock`, only `<image>:staging-local-<ns>-*` tags are swept (`Docker::tags(image, "staging-local-<ns>-")`). | Ctrl-C and SIGKILL don't run `Drop`, and a leaked staging tag pins an old image forever (round-1 ab-I6). Other Unix users share Docker with their own layouts and locks (§5.4), so a sweep of every `staging-local-*` tag would delete another user's install in progress (Codex round-2 N3). |
| 21 | A re-run of the installed release restores **both** tag families: it stages every image whose live **or** `:dat-<v>` label mismatches, and for an image whose live tag matches but whose `:dat-<v>` is missing or wrong, it tags `<image>` as `<image>:dat-<v>` in step 5. | Spec §9.4 step 2: `setup --local` gives the release it installs both tags; a missing retained tag would turn a later rollback into `repair` (round-1 ab-I10). |
| 22 | `state.json`'s versions are typed `Release` (`current`, `previous`, `asked`, `failed`/`manual` keys, `Repair.version`, `Attempt.to`/`from`), the attempt id must match `^[0-9]+-[0-9a-f]{8}$` (or `local`), and each `staged` entry must have the **shape** `^dat/[a-z0-9-]+:staging-<id>$` (not membership in this build's `SETUP_IMAGES`, so `dat/mcp` joining the list later is additive). A file that violates any of this is "broken" (`read` errors), exactly like one that doesn't parse. An attempt whose `step` this build doesn't know (a later release's additive variant, `Step::Unknown` via `#[serde(other)]`) is **not** broken: the daemon's gate refuses new starts `updating:` while it is open, and `setup --local` and `dat worker update` refuse as for any open attempt (round-3 ab-M-b, spec §9.4 "formats change only additively"). | `state.json` is untrusted input that feeds paths, Docker tags and the binary the apply unit runs (round-1 ab-M11, cd-I11). |
| 15 | Stopped units are restarted on every exit path after step 4 **only** when step 5 completed; a failure inside step 5 leaves them stopped and says so, with the command to start them. | §9.3's stated limit: "a crash after step 4 stopped the units leaves the worker stopped"; restarting a half-installed worker would serve jobs on mismatched images. |
| 16 | `dat doctor` is not changed: a worker has no bundle, so `doctor` doesn't run there. `setup --local` prints the linger line, and R2c's `dat worker update status` repeats it. | §4.1 says `dat doctor` repeats the linger check, but `doctor` needs a bundle and a profile (`main.rs:624-627`). |
| 17 | The conversion text (spec §9.3 step 2) names the worker by `cli::code_name(hostname())`, the name its laptops see (R1b ruling). | One name per worker. |

## Left to later plans

- **R2c:** attempts (`fetching` … `applying`), the update engine and apply unit, `dat worker update`, the daemon's on-disk `applying` gate, `release` in the daemon's hello reply.
- **R2d:** the connector's hello reading `install.lock` and `state.json`; the opt-in harness that runs `setup --local` for real in a container (§12's VM cases).

## Global Constraints

- **Cargo:** every cargo command runs with `CARGO_HOME=/tmp/ch`.
- **Test commands** (one filter; `dat` has no lib target): `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`, `… worker::connector`, `… worker::images`, `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli`. A "fails" step means a compile error or failure **in the new test**.
- **Tests touch nothing real.** No test runs `systemctl`, `systemd-run`, `loginctl`, `journalctl` or `docker`, reads or writes `~/.local/share` or `~/.config/systemd`, or resolves a `Layout` from the environment. Tests build `Layout { home: tempdir }` and pass `update::testing::{FakeDocker, FakeSystemd}`. A test that runs the built binary sets `DAT_WORKER_HOME` and `HOME` to temp dirs and never reaches a real `Systemd` (the binary's paths in Task 7 that would are not exercised by tests).
- **The daemon's admin wire is R1a's** (`daemon.rs:906-920`): `{"admin":{"drain":{"to":"…","if_idle":true}}}` → `{"ok":{"drain":"waiting"}}`, then pushes `{"running":N}` and, when granted, `{"drained":true}`. Don't change it here.
- **Clippy.** Before Task 1: `CARGO_HOME=/tmp/ch cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/r2b-clippy-base.txt`; after each task the same into `/tmp/r2b-clippy-now.txt` and `diff`. Added lines are yours; new files have none. `dat-remote` and `dat-relay` are not touched.
- **Items a later task uses** may carry `#[allow(dead_code)] // used by Task N` (or `// used by R2c`); that task removes it.
- **Commits:** conventional subject; message written to a file with the Write tool and committed with `git commit -F <file>` as its own Bash command (a hook rejects heredocs); check with `git log -1 --oneline`; end with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Verification at the end of each task:** `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::` (and the task's other filters), then the clippy diff. Run the whole `CARGO_HOME=/tmp/ch cargo test -p dat` in Tasks 2, 5 and 8.
- **No stray processes.** Never pipe `sleep` into `cargo`. After each task, `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

---

### Task 1: the layout and `state.json` (spec §9.3, §9.4 "Attempt states")

**Files:**
- Create: `crates/dat/src/update/layout.rs`, `crates/dat/src/update/state.rs`
- Modify: `crates/dat/src/update/mod.rs`

**Interfaces:**
- Produces, in `update::layout`:

  ```rust
  #[derive(Debug, Clone, PartialEq)]
  pub struct Layout { pub home: PathBuf }
  impl Layout {
      /// Decision 1: the environment's home. Only `main` (and `for_process`) call it.
      pub fn from_env() -> anyhow::Result<Layout>;
      /// Decision 1: `<home>` when `exe` (canonicalized) is `<home>/releases/<v>/dev-agent-team/target/release/dat`.
      pub fn of_exe(exe: &Path) -> Option<Layout>;
      /// `of_exe(current_exe)`, else `from_env()`: what the daemon, the connector and the apply unit use.
      pub fn for_process() -> anyhow::Result<Layout>;
      pub fn releases(&self) -> PathBuf;                    // home/releases
      pub fn release(&self, v: &Release) -> PathBuf;        // home/releases/<v>
      pub fn partial(&self, v: &Release, owner: &str) -> PathBuf; // home/releases/.partial-<v>-<owner> (an attempt id, or `local`)
      pub fn asset_root(&self, v: &Release) -> PathBuf;     // release(v)/dev-agent-team
      pub fn dat(&self, v: &Release) -> PathBuf;            // asset_root(v)/target/release/dat
      pub fn current_link(&self) -> PathBuf;                // home/current
      /// What the units run: home/current/dev-agent-team/target/release/dat.
      pub fn current_dat(&self) -> PathBuf;
      pub fn update_dir(&self) -> PathBuf;                  // home/update (0700)
      pub fn state_json(&self) -> PathBuf;
      pub fn state_lock(&self) -> PathBuf;
      pub fn install_lock(&self) -> PathBuf;                // decision 3
      pub fn healthy(&self, attempt: &str) -> PathBuf;      // update/healthy-<attempt>
      /// The release `current` points at (`readlink`), if any.
      pub fn current(&self) -> Option<Release>;
      /// Points `current` at `releases/<v>`: a new symlink renamed over the old one.
      pub fn swap_current(&self, v: &Release) -> anyhow::Result<()>;
      /// Decision 19: re-points `current` at `state.current` when they differ (idempotent).
      pub fn follow_state(&self, s: &State) -> anyhow::Result<()>;
      pub fn release_info(&self, v: &Release) -> Option<ReleaseInfo>; // releases/<v>/release.json
  }
  /// What runs: a release of this layout, or anything else (a checkout).
  #[derive(Debug, Clone, PartialEq)]
  pub enum Install {
      Layout { layout: Layout, version: Release },
      Checkout { asset_root: PathBuf },
  }
  impl Install {
      /// Decision 6, for the binary at `exe` (canonicalized here).
      pub fn of_exe(exe: &Path, layout: &Layout) -> Install;
      pub fn asset_root(&self) -> PathBuf;
      /// The dat-proxy that dat/proxy's context is built from (`asset_root/target/release/dat-proxy`).
      pub fn proxy_bin(&self) -> PathBuf;
  }
  ```

- Produces, in `update::state`:

  ```rust
  #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
  #[serde(default)]
  pub struct State {
      pub root: Option<PathBuf>,
      pub current: Option<String>,
      pub previous: Option<String>,
      pub attempt: Option<Attempt>,
      pub failed: BTreeMap<String, String>,
      pub manual: BTreeMap<String, String>,
      pub repair: Option<Repair>,
      pub asked: Option<String>,
  }
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Repair { pub version: String, pub why: String }
  /// One attempt (spec §9.4). R2c moves it; R2b only reads `attempt.is_some()`.
  #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
  pub struct Attempt {
      pub id: String,
      pub to: String,
      pub from: String,
      pub step: Step,
      pub mode: Mode,
      pub by: By,
      /// Unix seconds; the 6 h transient bound counts from it (spec §9.4 "Superseding").
      pub started_at: i64,
      /// `<image>:staging-<id>` tags this attempt created (spec §9.4 step 2).
      #[serde(default)]
      pub staged: Vec<String>,
      /// A return to the retained `previous` (no download).
      #[serde(default)]
      pub back: bool,
      #[serde(default)]
      pub waiting_for: Option<u64>,
      #[serde(default)]
      pub last_error: Option<String>,
  }
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(rename_all = "snake_case")]
  pub enum Step { Fetching, Building, Draining, Applying }
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(rename_all = "snake_case")]
  pub enum Mode { Optional, Needed }
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
  #[serde(rename_all = "snake_case")]
  pub enum By { Controller, Owner }

  /// A missing file is the default; a file that doesn't parse is an error (never a silent reset).
  pub fn read(l: &Layout) -> anyhow::Result<State>;
  /// Atomic (tmp + rename), 0600.
  pub fn write(l: &Layout, s: &State) -> anyhow::Result<()>;
  /// `update/state.lock` (flock), held while the guard lives.
  pub struct Locked { _f: std::fs::File }
  pub fn lock(l: &Layout, wait: Duration) -> anyhow::Result<Locked>;
  /// No wait: `Ok(None)` when held (R2d's hello path never blocks on it, round-1 ab-M10).
  pub fn try_lock(l: &Layout) -> anyhow::Result<Option<Locked>>;
  /// `update/install.lock`: `Ok(None)` when another process holds it.
  pub fn try_install_lock(l: &Layout) -> anyhow::Result<Option<Locked>>;
  /// True while some process holds install.lock (R2d's hello).
  pub fn installing(l: &Layout) -> bool;
  ```

- [ ] **Step 1: Write the failing tests.** In `layout.rs`:

  ```rust
  fn v(s: &str) -> Release { Release::parse(s).unwrap() }

  #[test]
  fn current_swaps_atomically_and_reads_back() {
      let d = tempfile::tempdir().unwrap();
      let l = Layout { home: d.path().to_path_buf() };
      assert_eq!(l.current(), None);
      for r in ["0.1.0", "0.2.0"] {
          std::fs::create_dir_all(l.asset_root(&v(r))).unwrap();
          l.swap_current(&v(r)).unwrap();
          assert_eq!(l.current(), Some(v(r)));
      }
      assert_eq!(std::fs::read_link(l.current_link()).unwrap(), Path::new("releases/0.2.0"), "relative, so the home can move");
      assert!(l.current_dat().ends_with("current/dev-agent-team/target/release/dat"));
  }

  #[test]
  fn an_install_is_a_layout_release_only_under_releases() {
      let d = tempfile::tempdir().unwrap();
      let l = Layout { home: d.path().join("home") };
      let exe = l.dat(&v("0.1.0"));
      std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
      std::fs::write(&exe, "").unwrap();
      std::fs::create_dir_all(l.asset_root(&v("0.1.0"))).unwrap();
      l.swap_current(&v("0.1.0")).unwrap();
      let via_current = l.current_dat();
      assert_eq!(Install::of_exe(&via_current, &l), Install::Layout { layout: l.clone(), version: v("0.1.0") });
      let co = d.path().join("checkout/target/release/dat");
      std::fs::create_dir_all(co.parent().unwrap()).unwrap();
      std::fs::write(&co, "").unwrap();
      assert_eq!(Install::of_exe(&co, &l), Install::Checkout { asset_root: std::fs::canonicalize(d.path().join("checkout")).unwrap() });
      // The home comes from the binary, whatever the environment says (decision 1).
      assert_eq!(Layout::of_exe(&via_current), Some(Layout { home: std::fs::canonicalize(d.path().join("home")).unwrap() }));
      assert_eq!(Layout::of_exe(&co), None);
  }
  ```

  In `state.rs`:

  ```rust
  #[test]
  fn state_round_trips_and_a_broken_file_is_an_error() {
      let d = tempfile::tempdir().unwrap();
      let l = Layout { home: d.path().to_path_buf() };
      assert_eq!(read(&l).unwrap(), State::default());
      let s = State {
          root: Some("/home/o/dat-worker".into()), current: Some("0.1.0".into()),
          attempt: Some(Attempt { id: "a1".into(), to: "0.2.0".into(), from: "0.1.0".into(), step: Step::Draining, mode: Mode::Needed,
              by: By::Controller, started_at: 5, staged: vec!["dat/box:staging-a1".into()], back: false, waiting_for: Some(1), last_error: None }),
          ..Default::default()
      };
      write(&l, &s).unwrap();
      assert_eq!(read(&l).unwrap(), s);
      // Decision 22: fields that would leave their place are a broken file.
      for bad in [r#"{"current":"../../x"}"#, r#"{"attempt":{"id":"../a","to":"0.2.0","from":"0.1.0","step":"draining","mode":"needed","by":"owner","started_at":1}}"#,
                  r#"{"attempt":{"id":"1-0a0b0c0d","to":"0.2.0","from":"0.1.0","step":"draining","mode":"needed","by":"owner","started_at":1,"staged":["postgres:16"]}}"#] {
          std::fs::write(l.state_json(), bad).unwrap();
          assert!(read(&l).is_err(), "{bad}");
      }
      let text = std::fs::read_to_string(l.state_json()).unwrap();
      assert!(text.contains(r#""step":"draining""#) && text.contains(r#""mode":"needed""#), "{text}");
      std::fs::write(l.state_json(), "{not json").unwrap();
      assert!(read(&l).is_err());
  }

  #[test]
  fn the_install_lock_is_seen_from_outside() {
      let d = tempfile::tempdir().unwrap();
      let l = Layout { home: d.path().to_path_buf() };
      assert!(!installing(&l));
      let held = try_install_lock(&l).unwrap().unwrap();
      assert!(installing(&l) && try_install_lock(&l).unwrap().is_none());
      drop(held);
      assert!(!installing(&l));
  }
  ```

  (`flock` locks are per open file description, so a second `open` + `try_lock` in the same process sees the first; that is what `installing` does.)
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: compile errors naming `Layout`, `State`.

- [ ] **Step 3: Implement.**
  - `from_env`: as decision 1; an empty variable counts as unset.
  - `swap_current`: `std::os::unix::fs::symlink(format!("releases/{v}"), home/".current.tmp")` (remove a stale tmp first), then `rename` over `current`.
  - `current()`: `read_link`, take the last component, `Release::parse`; anything else is `None`.
  - `Install::of_exe`: canonicalize `exe` and `l.releases()` (when it exists); the asset root is `exe.parent()?.parent()?.parent()?`; layout iff its parent's parent equals the canonical `releases` and its parent's name parses as a `Release`.
  - `state::lock`: open (create, 0600) `state.lock`, `try_lock` in a loop with 50 ms sleeps until `wait` (blocking thread: callers use `spawn_blocking` from async code); error "update/state.lock is held (another update step runs)".
  - `update_dir` is created 0700 by `write`, `lock` and `try_install_lock`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): the install layout and update/state.json`.

---

### Task 2: the `Docker` and `Systemd` seams (decision: no test touches the system)

**Files:**
- Create: `crates/dat/src/update/sys.rs`
- Modify: `crates/dat/src/update/testing.rs` (`FakeDocker`, `FakeSystemd`)
- Modify: `crates/dat/src/worker/images.rs` (`setup_build_args` :253-259 and `setup_build` :302-324 take the tag; `setup_image` :331 passes `image`)
- Modify: `crates/dat/src/worker/connector/cli.rs` (`systemd` :104-129 and `restart_connector` :37-52 use `sys::Systemd`)

**Interfaces:**
- Produces, in `update::sys`:

  ```rust
  /// The Docker calls an install or update makes (`docker` from PATH, as `setup-image` uses).
  pub trait Docker: Send + Sync {
      /// `docker build` of `tar` labelled `dat.setup=<digest>` (and the root labels), tagged `tag`
      /// (`<image>:staging-…`, or the live `<image>` for `setup-image`). Output lines to `emit`.
      fn build<'a>(&'a self, root: &'a Path, image: &'a str, tag: &'a str, digest: &'a str, tar: &'a [u8], emit: &'a (dyn Fn(&str) + Send + Sync)) -> BoxFut<'a, ()>;
      /// `docker tag src dst`.
      fn tag(&self, src: &str, dst: &str) -> anyhow::Result<()>;
      /// `docker rmi <tag>` without `-f`: a tag only; a missing tag is not an error.
      fn untag(&self, tag: &str) -> anyhow::Result<()>;
      /// The `dat.setup` label of `tag`: `Ok(None)` when no such tag, `Some("")` when unlabelled.
      fn label(&self, tag: &str) -> anyhow::Result<Option<String>>;
      /// The image id `tag` points at, if any (tests and rollback checks).
      fn id(&self, tag: &str) -> anyhow::Result<Option<String>>;
      /// The tags of `image` (repository) that start with `prefix` (`dat-`, `staging-`).
      fn tags(&self, image: &str, prefix: &str) -> anyhow::Result<Vec<String>>;
  }
  pub struct RealDocker { pub docker: String }

  /// The user's systemd (always `--user`) and logind.
  pub trait Systemd: Send + Sync {
      fn systemctl(&self, args: &[&str]) -> anyhow::Result<()>;
      fn is_active(&self, unit: &str) -> bool;
      /// `systemd-run --user --unit <unit> --collect --quiet [--setenv=K=V…] <argv…>`.
      fn run_transient(&self, unit: &str, env: &[(String, String)], argv: &[String]) -> anyhow::Result<()>;
      /// The last `n` lines of `journalctl --user -u <unit>`, "" when unreadable.
      fn journal_tail(&self, unit: &str, n: usize) -> String;
      /// `loginctl show-user $USER --property=Linger`: `None` when it can't tell.
      fn linger(&self) -> Option<bool>;
      /// Where user units live (`~/.config/systemd/user`).
      fn unit_dir(&self) -> PathBuf;
  }
  pub struct RealSystemd { pub home: PathBuf }
  pub const DAEMON_UNIT: &str = "dat-worker.service";
  pub const CONNECTOR_UNIT: &str = "dat-worker-connector.service";
  pub const UPDATE_UNIT: &str = "dat-worker-update";
  ```

- Produces, in `update::testing` (`#[cfg(test)]`):

  ```rust
  /// Tags → (image id, dat.setup label), in memory. Builds succeed unless `fail_build` names the image.
  pub struct FakeDocker { pub tags: Mutex<BTreeMap<String, (String, String)>>, pub calls: Mutex<Vec<String>>, pub fail_build: Mutex<HashMap<String, VecDeque<String>>> }
  impl FakeDocker {
      pub fn new() -> FakeDocker;
      /// `tag` points at a fresh id labelled `label`.
      pub fn put(&self, tag: &str, label: &str) -> String;
      /// The next builds of `image` fail with these output tails, in order.
      pub fn fail_next(&self, image: &str, tails: &[&str]);
  }
  /// Records every call; `active` units; `on_restart` runs on `systemctl restart|start` (tests write a health marker there).
  pub struct FakeSystemd { pub calls: Mutex<Vec<String>>, pub active: Mutex<BTreeSet<String>>, pub linger: Option<bool>, pub unit_dir: PathBuf, pub journal: String, pub on_restart: Mutex<Option<Box<dyn Fn(&str) + Send + Sync>>>, pub fail_run: AtomicBool }
  impl FakeSystemd { pub fn new(unit_dir: PathBuf) -> FakeSystemd; }
  ```

- Changes: `images::setup_build_args(image, tag, digest, root_labels)` puts `-t <tag>`; `setup_build(docker, root, image, tag, digest, tar, emit)`; `setup_image` passes `image` as the tag (unchanged behaviour). `connector::cli::systemd(root, dat)` builds a `RealSystemd` and passes it to `systemd_with(…, sys: &dyn Systemd)`, which replaces the `systemctl` closure (`:133`); `restart_connector()` becomes `restart_connector(sys: &dyn Systemd)`, keeping its `cfg!(test)` guard.

- [ ] **Step 1: Write the failing tests.**
  - In `images.rs` tests: `setup_build_args("dat/box", "dat/box:staging-a1", "0123456789abcdef", &[])` ends with `["-t", "dat/box:staging-a1", "-"]` and has `--label dat.setup=0123456789abcdef`; the existing `setup_image_builds_dats_own_images_from_a_checked_context` (`:479`) still sees ` -t dat/egress -` (`:505`).
  - In `sys.rs` tests: `RealSystemd`'s argv builders, tested as pure functions without running anything:

    ```rust
    #[test]
    fn the_transient_apply_unit_is_collected_and_carries_the_home() {
        let argv = transient_argv("dat-worker-update", &[("DAT_WORKER_HOME".into(), "/w/h".into())],
            &["/h/releases/0.1.0/dev-agent-team/target/release/dat".into(), "--root".into(), "/w".into(), "worker".into(), "update".into(), "apply".into(), "a1".into()]);
        assert_eq!(&argv[..6], ["systemd-run", "--user", "--unit", "dat-worker-update", "--collect", "--quiet"]);
        assert!(argv.contains(&"--setenv=DAT_WORKER_HOME=/w/h".to_string()));
        assert_eq!(argv.last().unwrap(), "a1");
    }

    #[test]
    fn docker_untag_never_forces() {
        assert_eq!(untag_argv("dat/box:staging-a1"), ["rmi", "dat/box:staging-a1"]);
    }
    ```

  - In `connector/cli.rs` tests: the existing `systemd_beside_an_older_daemon_says_so_and_touches_nothing` (`:609`) uses a `FakeSystemd` instead of its closure, and asserts `calls` is empty in the refused case and `["daemon-reload", "enable --now dat-worker.service dat-worker-connector.service"]` otherwise.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat worker::images`
Expected: compile errors on `setup_build_args`'s arity.

- [ ] **Step 3: Implement.**
  - `RealDocker`: `build` calls `images::setup_build` with the tag (a temp file for the tar under `<root>/data/worker/build`, `ctx-` prefix as `setup_image` does, `:347`, so the daemon's sweep takes a leftover); `tag`/`untag`/`label`/`id`/`tags` call `docker` with `env_remove("DOCKER_CONTEXT")` like `setup_build` (:304-305); `label` reads `docker image inspect --format '{{index .Config.Labels "dat.setup"}}' <tag>` (exit 1 with "No such image" → `Ok(None)`); `untag` treats "No such image" as success.
  - `RealSystemd`: `systemctl --user …`; `is_active` = `systemctl --user is-active --quiet <unit>`; `run_transient` runs `transient_argv`; `journal_tail` = `journalctl --user -u <unit> -n <n> --no-pager -o cat`; `linger` as `connector::cli::systemd` does today (`:118-127`, moved here); `unit_dir` = `home/.config/systemd/user`.
  - `FakeDocker::build`: if `fail_build[image]` has a tail, pop it and fail with it as the error text; else `put(tag, digest)` and record `build <tag>`. `tag` copies the entry (missing src → error); `untag` removes; `label`/`id` read.
  - `FakeSystemd`: records `systemctl <args…>`, `run <unit> <argv…>`; `restart`/`start` add the units to `active` and call `on_restart`; `stop` removes them; `run_transient` fails when `fail_run` is set.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): Docker and systemd seams, staged setup builds`.

---

### Task 3: staged image builds from the asset root (spec §9.3 "Where image contexts come from", §9.4 step 2)

**Files:**
- Create: `crates/dat/src/update/stage.rs`

**Interfaces:**
- Produces:

  ```rust
  /// Every setup image's context from `install`'s asset root (`setup::context_for`), in
  /// `SETUP_IMAGES` order. An image without a context (no dat-proxy beside dat) is an error:
  /// a release tarball carries everything (R2a).
  pub fn contexts(install: &Install) -> anyhow::Result<Vec<Context>>;
  /// The images whose `tag` (live `<image>`, or `<image>:dat-<v>`) doesn't carry its context's label.
  pub fn mismatched(d: &dyn Docker, ctxs: &[Context], tag_of: impl Fn(&str) -> String) -> anyhow::Result<Vec<String>>;
  /// Builds `which` (all when `None`) as `<image>:staging-<suffix>`; calls `record(tag)` **before**
  /// each build starts, so a crash leaves the tag on record. Returns the staged tags.
  pub async fn stage(d: &dyn Docker, root: &Path, ctxs: &[Context], suffix: &str, which: Option<&[String]>,
      record: &mut (dyn FnMut(&str) -> anyhow::Result<()> + Send), emit: &(dyn Fn(&str) + Send + Sync)) -> anyhow::Result<Vec<String>>;
  /// Install: each staged image tagged `:dat-<v>` (when `v` is given), then each live tag pointed
  /// at it. An image that wasn't staged keeps its `:dat-<v>` tag, or, without `v`, its live tag
  /// (it already matched). Idempotent.
  pub fn promote(d: &dyn Docker, staged: &[String], v: Option<&Release>) -> anyhow::Result<()>;
  /// Every live tag pointed at `<image>:dat-<v>` (a rollback or a re-run apply). Idempotent.
  pub fn live_from(d: &dyn Docker, v: &Release) -> anyhow::Result<()>;
  /// Removes `tags` (only these: never a tag someone else created).
  pub fn drop_tags(d: &dyn Docker, tags: &[String]);
  ```

- Consumes: Task 2's `Docker`, Task 1's `Install`, `worker::setup::{context_for, Context}` (`setup.rs:17-21`, `:64-80`), `worker::status::SETUP_IMAGES` (`status.rs:30`).

- [ ] **Step 1: Write the failing tests** in `stage.rs` (an asset root fixture: `images/…` copied from this checkout's `images/` with `CARGO_MANIFEST_DIR/../../images`, and a fake `target/release/dat-proxy`):

  ```rust
  #[tokio::test]
  async fn staged_builds_never_touch_a_live_or_retained_tag_until_promoted() {
      let (fx, d) = (fixture(), FakeDocker::new());
      let live_box = d.put("dat/box", "old");
      let kept = d.put("dat/box:dat-0.1.0", "old");
      let ctxs = contexts(&fx.install).unwrap();
      let mut recorded = vec![];
      let staged = stage(&d, fx.root(), &ctxs, "a1", None, &mut |t| { recorded.push(t.to_string()); Ok(()) }, &|_| {}).await.unwrap();
      assert_eq!(staged.len(), SETUP_IMAGES.len());
      assert_eq!(recorded, staged, "each tag recorded before its build");
      assert_eq!(d.id("dat/box").unwrap(), Some(live_box.clone()), "live untouched");
      assert_eq!(d.id("dat/box:dat-0.1.0").unwrap(), Some(kept), "retained untouched");
      promote(&d, &staged, Some(&v("0.2.0"))).unwrap();
      let new = d.id("dat/box:staging-a1").unwrap();
      assert_eq!(d.id("dat/box").unwrap(), new);
      assert_eq!(d.id("dat/box:dat-0.2.0").unwrap(), new);
      assert_eq!(d.label("dat/box").unwrap().as_deref(), Some(ctxs[0].digest.as_str()));
      promote(&d, &staged, Some(&v("0.2.0"))).unwrap(); // idempotent
      live_from(&d, &v("0.1.0")).unwrap();
      assert_eq!(d.id("dat/box").unwrap(), Some(live_box), "a rollback only retags");
  }

  #[tokio::test]
  async fn only_mismatched_images_are_staged_and_a_failure_names_its_image() {
      let (fx, d) = (fixture(), FakeDocker::new());
      let ctxs = contexts(&fx.install).unwrap();
      for c in &ctxs {
          d.put(&c.image, &c.digest);
      }
      d.put("dat/egress", "stale");
      let which = mismatched(&d, &ctxs, |i| i.to_string()).unwrap();
      assert_eq!(which, ["dat/egress"]);
      d.fail_next("dat/egress", &["E: Unable to locate package"]);
      let e = stage(&d, fx.root(), &ctxs, "a2", Some(&which), &mut |_| Ok(()), &|_| {}).await.unwrap_err();
      assert!(format!("{e:#}").contains("dat/egress") && format!("{e:#}").contains("Unable to locate"), "{e:#}");
  }
  ```

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::stage`
Expected: compile errors naming `contexts`, `stage`.

- [ ] **Step 3: Implement.**
  - `contexts`: `context_for(&install.asset_root(), image, &install.proxy_bin())` for each of `SETUP_IMAGES`.
  - `stage`: for each image in order (filtered by `which`): `tag = format!("{image}:staging-{suffix}")`, `record(&tag)?`, `d.build(root, image, &tag, &ctx.digest, &ctx.tar, emit).await.with_context(|| format!("building {image}"))?`. Sequential: one setup build of an image at a time (`images.rs:343-345`'s lock is per image; sequential keeps the output readable).
  - `promote`: for each staged tag `<image>:staging-…`: with `v`, `tag(staged, <image>:<v.image_tag()>)` then `tag(<image>:<v.image_tag()>, <image>)`; without `v`, `tag(staged, <image>)`.
  - `live_from`: `tag(<image>:<v.image_tag()>, <image>)` for each image that has that tag; an image without it is an error naming it ("manual repair": R2c reports it).
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): stage setup images under staging tags`.

---

### Task 4: installing a release and its units (spec §9.3 "Units", step 5, decisions 4, 7, 8, 9)

**Files:**
- Create: `crates/dat/src/update/install.rs`
- Modify: `crates/dat/src/worker/connector/cli.rs` (`units` :55-62, `write_units` :72-102: the replace-after-`y` mode)

**Interfaces:**
- Produces:

  ```rust
  /// Copies the release tree at `asset_root` (an unpacked tarball's `dev-agent-team/`, anywhere)
  /// into `releases/.partial-<v>-local/dev-agent-team`, writes `release.json` (decision 4), renames
  /// to `releases/<v>`. Reuses an existing `releases/<v>` whose release.json equals `info`; when
  /// `asset_root` **is** `l.asset_root(v)` (a re-run from `current/…`) it copies nothing.
  pub fn copy_release(l: &Layout, v: &Release, asset_root: &Path, info: &ReleaseInfo) -> anyhow::Result<()>;
  /// Pure (round-1 ab-M6): `v`'s `ReleaseInfo` from the tree's `release/policy.json` and this build's proto.
  pub fn release_info_for(v: &Release, asset_root: &Path) -> anyhow::Result<ReleaseInfo>;
  /// This binary's release: `version::this()` and `release_info_for` (decision 5); `Ok(None)` for a dev build.
  pub fn own_release_info(asset_root: &Path) -> anyhow::Result<Option<(Release, ReleaseInfo)>>;
  /// Decision 5's check of a source tree: policy, images, dat-proxy.
  pub fn check_source(asset_root: &Path) -> anyhow::Result<()>;
  /// Retention (spec §9.3, "current and previous, exactly"): removes every `releases/*` not of a
  /// version in `keep`, every `*.partial-*` except `in_flight` (the open attempt's, if any), and
  /// **every** `<image>:dat-<v>` tag whose `v` isn't in `keep`, whether or not its directory still
  /// exists (round-2 ab-N4). Used by `setup --local` and by R2c's commit and rollback.
  pub fn retain(l: &Layout, d: &dyn Docker, keep: &[&Release], in_flight: Option<&Path>) -> anyhow::Result<()>;
  /// The two units for `root`, running `dat` (layout: `l.current_dat()`; checkout: its binary),
  /// both with `Environment=DAT_WORKER_HOME=<home>` when `home` is given (decision 1).
  pub fn units(root: &Path, dat: &Path, home: Option<&Path>) -> anyhow::Result<Vec<(&'static str, String)>>;
  /// How an existing unit that differs is handled.
  pub enum Differing { Keep, Replace }
  /// `Keep` is today's `connector::cli::write_units` exactly (round-1 ab-M5): a differing
  /// `dat-worker.service` of the **same** root is kept with a note, any other differing unit is an
  /// error. `Replace`: a differing unit of the same root is replaced. Another root's unit is always
  /// refused (spec §4.1). Returns the notes and the replaced units' names.
  pub fn write_units(dir: &Path, units: &[(&'static str, String)], differing: Differing) -> anyhow::Result<Vec<String>>;
  /// The units that exist and differ from `units` (shown before the `y` prompt).
  pub fn differing_units(dir: &Path, units: &[(&'static str, String)]) -> anyhow::Result<Vec<(String, String, String)>>; // (name, old, new)
  ```

- Consumes: Task 1, `connector::cli::{units, exec_root}` (`cli.rs:55-70`), `setup::{systemd_unit, connector_unit}` (`setup.rs:254-263`; both gain an optional `Environment=` line, and `connector::cli::units` passes `None`, so `dat worker connector --systemd` writes what it writes today on a checkout; on a layout install it changes nothing and says so, decision 24, with a test in `connector/cli.rs`), R2a `Policy::read`.

- [ ] **Step 1: Write the failing tests** in `install.rs`:
  - `copy_release_lands_whole_or_not_at_all` (the source tree lives **outside** `Layout.home`): a tree with `target/release/dat` (0755), `images/box/Dockerfile`, a relative symlink inside; `copy_release` gives `releases/0.2.0/dev-agent-team/…` with the mode and the link kept, `release.json` matching; a tree with a symlink to `/etc` fails and leaves only `releases/0.2.0.partial-local` (or nothing), never `releases/0.2.0`; a second call with the same info is a no-op.
  - `release_info_follows_the_trees_policy`: `release_info_for(0.3.0, root)` with `release/policy.json` `{"no_rollback": {"0.3.0": "x"}, "not_auto": {"0.3.0": "x"}}` → `rollback_to_previous: false`, `auto: false`, `proto == proto::VERSION`; for `0.3.1` both true.
  - `a_package_binary_is_not_a_source`: `check_source("/")`-like trees (no policy, no images, no dat-proxy) fail with the package text.
  - `retain_keeps_current_and_previous_only`: releases 0.1.0, 0.2.0, 0.3.0, a `0.4.0.partial-x`, a `0.3.0.partial-y` (a kept version's leftover), an orphan `dat/box:dat-0.0.5` with no directory, tags `:dat-` of each: `retain([0.3.0, 0.2.0], None)` leaves exactly those two trees and their tags (both partials and the orphan tag gone); with `in_flight = 0.4.0.partial-x` that one stays; other images' tags are untouched.
  - `units_carry_the_home`: `units(root, dat, Some(home))` has `Environment=DAT_WORKER_HOME=<home>` in both texts and `systemd-analyze`-style syntax (one `Environment=` line under `[Service]`); `units(…, None)` equals today's text.
  - `keep_and_replace_do_what_they_say`: checkout units for root `/w` exist; `write_units(…, Keep)` with a differing layout `dat-worker.service` for `/w` keeps it with the note (as `cli.rs:86-92` today) and refuses the differing connector unit; `Replace` writes both; layout units for root `/other` are refused even with `Replace`, naming `/w`.
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::install`
Expected: compile errors naming `copy_release`.

- [ ] **Step 3: Implement.**
  - `copy_release`: walk the tree (`std::fs::read_dir` recursion); regular files copied with mode; directories created; a symlink copied only when its target is relative and stays inside the tree; anything else refused. Into `partial(v)` (removed first if left over); `release.json` written last (atomic), then `rename(partial, release(v))`.
  - `release_info_for`: `Policy::read(asset_root)`; `ReleaseInfo { version, proto: proto::VERSION, min_updater: policy.min_updater, auto: policy.auto(&v), rollback_to_previous: policy.rollback_to_previous(&v) }`. `own_release_info` wraps it with `version::this()`.
  - `retain`: list `releases/`; remove each dir whose version isn't in `keep`, and each `*.partial-*` that isn't `in_flight`; for each image of `SETUP_IMAGES`, `Docker::tags(image, "dat-")` and untag every one whose version isn't in `keep`.
  - `write_units`: move the body of `connector::cli::write_units` here with the `Differing` parameter; `connector::cli::write_units` becomes a call with `Differing::Keep` (its existing test, `write_units_checks_everything_before_writing`, `cli.rs:581`, keeps passing).
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::` and `… worker::connector`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): copy a release into the layout and write its units`.

---

### Task 5: which daemon, and the `if_idle` drain client (spec §9.3 steps 2 and 4, decisions 12-14)

**Files:**
- Create: `crates/dat/src/update/drain.rs`
- Modify: `crates/dat/src/worker/daemon.rs` (`lock_root` :454-465 becomes `pub(crate)`)
- Modify: `crates/dat/src/worker/testing.rs` (move `old_daemon` from `connector/mod.rs:1916-1931` here as `pub(crate)`, so both test modules use it)

**Interfaces:**
- Produces:

  ```rust
  /// One admin session's drain (R1a's wire). Dropping it ends the session, which lifts the drain.
  pub struct Drain { /* reader task + write half */ }
  #[derive(Debug, Clone, PartialEq)]
  pub enum DrainEvent { Running(u64), Drained }
  impl Drain {
      /// Opens connector.sock, sends `{"admin":{"drain":{"to","if_idle"}}}`, reads the `{"ok":…}`
      /// reply (an `{"error":…}` is an error). `None` when no daemon serves connector.sock.
      pub async fn open(root: &Path, to: &str, if_idle: bool) -> anyhow::Result<Option<Drain>>;
      /// The next push; `None` when the daemon closed the session (it stopped or restarted).
      pub async fn next(&mut self) -> Option<DrainEvent>;
  }
  impl Drain {
      /// `open`, retrying for up to 5 s while the daemon still answers "a drain is already held by
      /// another admin session" (it ends a closed session's drain only once it read its EOF,
      /// `daemon.rs:815-834`): a quick reopen must not fail (round-1 cd-I8).
      pub async fn open_retrying(root: &Path, to: &str, if_idle: bool) -> anyhow::Result<Option<Drain>>;
  }
  /// What runs for this root (decision 12).
  pub enum Seen { None(std::fs::File /* daemon.lock, held */), Drainable, Old(String /* the conversion text */), Silent }
  pub async fn which_daemon(root: &Path, worker: &str) -> anyhow::Result<Seen>;
  /// Step 4 with a v3 daemon: an `if_idle` drain, granted or not at its first push (decision 13).
  pub enum Quiet { Granted(Drain), Busy(u64) }
  pub async fn drain_if_idle(root: &Path, to: &str) -> anyhow::Result<Quiet>;
  /// Waits up to `wait` for daemon.lock (after the units stopped).
  pub fn take_daemon_lock(root: &Path, wait: Duration) -> anyhow::Result<std::fs::File>;
  ```

- The conversion text (spec §9.3 step 2, decision 17), exactly:

  `a dat worker daemon without self-update runs here. On each laptop that uses <worker> run \`dat worker drain <worker>\`; when no run there uses <worker> and \`dat worker status <worker>\` shows no running job, stop it here (\`systemctl --user stop dat-worker\`, or end the \`dat worker daemon\` process) and run this again.`

- [ ] **Step 1: Write the failing tests** in `drain.rs` (in-process daemons from `worker::daemon::spawn`, as R1a's tests). `spawn` doesn't take `daemon.lock` (only `run` does, `daemon.rs:345-349`, `:467-472`), so the local `up()` helper **holds `daemon::lock_root(root)` for the daemon's lifetime** and returns both (round-1 ab-I2); Task 6's fixture does the same and its `on_stop` hook drops the lock and kills the daemon:

  ```rust
  #[tokio::test]
  async fn an_idle_v3_daemon_grants_and_the_drain_ends_with_the_session() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      assert!(matches!(which_daemon(tmp.path(), "desk-pc").await.unwrap(), Seen::Drainable));
      let Quiet::Granted(drain) = drain_if_idle(tmp.path(), "0.2.0").await.unwrap() else { panic!("idle: granted") };
      let mut ssh = Client::hello(&socket_path(tmp.path())).await;
      ssh.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating: 0.2.0")));
      drop(drain);
      eventually_admits(&mut ssh).await; // the drain lifted with its session
  }

  #[tokio::test]
  async fn a_busy_daemon_is_left_alone() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let mut a = Client::hello(&socket_path(tmp.path())).await;
      a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 20], 100)).unwrap())).await;
      a.recv().await;
      assert!(matches!(drain_if_idle(tmp.path(), "0.2.0").await.unwrap(), Quiet::Busy(1)));
      a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
      assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain left behind");
  }

  #[tokio::test]
  async fn an_old_daemon_gets_the_conversion_procedure_and_no_daemon_gives_the_lock() {
      let tmp = tempfile::tempdir().unwrap();
      let Seen::None(lock) = which_daemon(tmp.path(), "desk-pc").await.unwrap() else { panic!("no daemon") };
      drop(lock);
      let _held = crate::worker::daemon::lock_root(tmp.path()).unwrap().unwrap(); // what a running v2 daemon holds
      let _old = crate::worker::testing::old_daemon(tmp.path(), 2);
      let Seen::Old(text) = which_daemon(tmp.path(), "desk-pc").await.unwrap() else { panic!("old") };
      assert!(text.contains("`dat worker drain desk-pc`") && text.contains("systemctl --user stop dat-worker"), "{text}");
  }

  #[tokio::test]
  async fn a_newer_daemon_is_drainable_and_a_silent_one_is_not_called_old() {
      let tmp = tempfile::tempdir().unwrap();
      let _held = crate::worker::daemon::lock_root(tmp.path()).unwrap().unwrap();
      let _v4 = crate::worker::testing::old_daemon(tmp.path(), 4); // answers hello with version 4
      assert!(matches!(which_daemon(tmp.path(), "desk-pc").await.unwrap(), Seen::Drainable));
  }

  #[tokio::test]
  async fn a_quick_reopen_waits_for_the_old_sessions_end() {
      let tmp = tempfile::tempdir().unwrap();
      let _d = up(tmp.path()).await;
      let first = Drain::open(tmp.path(), "0.2.0", false).await.unwrap().unwrap();
      drop(first);
      assert!(Drain::open_retrying(tmp.path(), "0.2.0", false).await.unwrap().is_some());
  }
  ```

  (`up`, `start`, `eventually_admits` are small local helpers; `eventually_admits` retries a `start` every 20 ms, up to 100 times, until it isn't refused `updating:`, as R1a's `a_drain_refuses_new_starts_with_updating_and_lifts_with_its_session` does, `daemon.rs` tests.)
- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::drain`
Expected: compile errors naming `drain_if_idle`.

- [ ] **Step 3: Implement.**
  - `Drain::open`: `UnixStream::connect(connector_socket_path(root))` (absent → `Ok(None)`); write `Msg::Admin(json!({"drain": {"to": to, "if_idle": if_idle}}))`; read lines with `proto::read_line_capped(…, LINE_MAX)` within 10 s: `Msg::Ok(v)` with `v["drain"]` `held|waiting` → keep reading in a task that forwards `Msg::Running(n)` / `Msg::Drained(true)` into an mpsc; `Msg::Error(e)` → `bail!`.
  - `which_daemon`: `daemon::lock_root(root)?` → `Some(lock)` is `Seen::None(lock)`; else `connector::probe_daemon(root)`: `Speaks(n, _)` with `n >= 3` → `Drainable`; `Speaks(n < 3, _)` → `Old(text)`; `Unclear` or `Absent` while the lock is held (a slow or starting daemon) → probe twice more, 1 s apart, then `Silent` ("the daemon didn't answer; run this again"). (`Speaks` has two fields from R2c Task 1; if this task lands first, match `Speaks(n)` and R2c Task 1 updates it.)
  - `open_retrying`: on `Err` whose text contains "already held by another admin session", sleep 100 ms and retry, up to 5 s.
  - `drain_if_idle`: `Drain::open(root, to, true)`; no daemon → error "the daemon stopped meanwhile; run this again"; first push `Running(n)`: `n > 0` → drop and `Busy(n)`; `Running(0)` → the next push must be `Drained` (within 5 s) → `Granted`.
  - `take_daemon_lock`: `lock_root` in a 100 ms loop until `wait`; error "the daemon didn't stop within 30 s".
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat`
Expected: PASS, including the connector's `a_running_older_daemon_is_reported_not_waited_on` (`connector/mod.rs:1933`) with the moved helper.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): tell which daemon runs, and drain it only when idle`.

---

### Task 6: `setup --local`, all five steps (spec §9.3)

**Files:**
- Create: `crates/dat/src/update/local.rs`

**Interfaces:**
- Produces:

  ```rust
  pub struct LocalOpts { pub images: ImageMode, pub allow_downgrade: bool, pub yes: bool, /** decision 18 */ pub restart_wait: Duration }
  /// What `setup --local` talks to; `main` builds the real one, tests the fakes.
  /// What `setup --local` installs (decision 5): the running binary's tree and release.
  pub struct Source {
      pub asset_root: PathBuf,
      /// `own_release_info(asset_root)`: `None` for a checkout (dev build).
      pub release: Option<(Release, ReleaseInfo)>,
  }
  pub struct LocalEnv<'a> {
      pub root: &'a Path,               // the state root (--root)
      pub layout: &'a Layout,
      pub source: Source,               // main: current_exe's asset root + own_release_info; tests inject it
      /// Step 0's machine checks (`status::gather` + `status::checks` in `main`); tests return fixed rows,
      /// so no test runs the host's `docker` (round-1 ab-I1, cx-I11).
      pub preflight: &'a (dyn Fn(&Path) -> BoxFut<'_, Vec<Check>> + Send + Sync),
      /// Decision 18's check after the restart: the daemon's hello (`probe_daemon` in `main`).
      pub daemon_answer: &'a (dyn Fn(&Path) -> BoxFut<'_, DaemonSeen> + Send + Sync),
      pub docker: &'a dyn Docker,
      pub systemd: &'a dyn Systemd,
      /// The y/N prompts (decision 11): `None` without a terminal.
      pub ask: Option<&'a mut (dyn FnMut(&str) -> bool + Send)>,
      pub emit: &'a mut (dyn FnMut(serde_json::Value) + Send), // {"step","state","detail"} and {"log"}, as `setup::run`
  }
  /// Spec §9.3: `Ok(true)` installed (or, with `--images check`, nothing to do); `Ok(false)` a
  /// refusal or failure that changed nothing live; every step reported through `emit`.
  pub async fn setup_local(env: LocalEnv<'_>, o: &LocalOpts) -> anyhow::Result<bool>;
  ```

- The steps, in order (spec §9.3; each `emit`s a step line):
  0. **Checks:** `(env.preflight)(root)` (in `main`: `status::gather(Some("docker"), root)` and `status::checks(&f, &root.join("data/worktrees"))`, `status.rs:277`, `:394`) reported as in `dat worker setup`; a failed Docker check stops here. A source with a release must pass `check_source` (decision 5). `state.json`'s `root`, when set, must equal `root` (canonical), else refuse: "this Unix user's worker root is <first>; a second root needs another Unix user (spec §4.1)". The same for an existing `dat-worker.service` naming another root (`exec_root`).
  1. **Exclusion:** `try_install_lock` (held → "another `setup --local` runs"), then `state::lock(…, 5 s)` held to the end; a broken `state.json` → decision 23 (release source only; a checkout source refuses, naming the file). `state.attempt` open → refuse "an update to <to> is in progress: `dat worker update status`", with nothing changed. Only then `layout.follow_state(&state)` (decision 19) and the sweep of this installation's `<image>:staging-local-<ns>-*` tags (decision 20). A checkout source while `state.current` is a release → refuse (decision 8). A release older than `state.current` without `--allow-downgrade` → refuse "<v> is older than the installed <current>: add --allow-downgrade"; with it, and `current`'s `release.json` saying `rollback_to_previous: false`, ask "… can't read what <current> wrote; install anyway? [y/N]".
  - **`--images check`** returns right after step 0, before any lock, copy or build: it reports, per image, the source tree's context against the live label (and `:dat-<v>`), and changes nothing (decision 10, round-1 ab-M4).
  2. **Which daemon:** `which_daemon` (Task 5). `Old(text)` → refuse with `text`; `Silent` → refuse "the daemon didn't answer; run this again"; nothing changed.
  3. **Build first:** release source: `copy_release(layout, v, source.asset_root, info)` (Task 4; from wherever it was unpacked), then contexts from `Install::Layout { version: v }` (the copy); checkout: contexts from the source tree. Which images: a re-run of `state.current` stages the images whose live **or** `:dat-<v>` label mismatches (decision 21); anything else stages all. `stage(…, suffix, …)` with `suffix` = `local-<ns>-<unix>-<pid>` (decision 20); a failure removes the staged tags and stops (`Ok(false)`).
  4. **Quiesce:** `Seen::None(lock)` → keep the lock. `Drainable` → `drain_if_idle(root, <v or "a local install">)`: `Busy(n)` → "<worker> has N running jobs; run this again when they end", drop staged tags, `Ok(false)`. `Granted(drain)` → if `systemd.is_active(DAEMON_UNIT)`: `systemctl stop dat-worker-connector.service dat-worker.service`; else stop the connector unit (if active) and SIGTERM the drained daemon by its pid file (decision 14); `take_daemon_lock(root, 30 s)`, then drop `drain`.
  5. **Install:** `promote(staged, Some(v))` (checkout: `None`), then `drop_tags(staged)` (decision 20); for each image whose live tag matches but `:dat-<v>` doesn't, `tag(<image>, <image>:dat-<v>)` (decision 21); clear `repair` and `failed[v]`; `root = root`; when `v` differs from `state.current`: `previous = state.current`, `current = v`; write `state.json` **first**, then `layout.follow_state` (decision 19); then `install::retain(layout, docker, [current, previous], None)`. Units: `units(root, dat, Some(home))` (`dat` = `layout.current_dat()`; checkout: the source's binary, with no `Environment=` line); `write_units(…, Replace)` when the owner agreed to replace differing units. That question (show each differing unit from `differing_units`, then ask, or `--yes`) is asked **at the end of step 3, before step 4 stops anything**: a "no" there refuses with nothing changed and the staged tags dropped, whereas after step 4 a "no" would leave the worker stopped. Release `daemon.lock` and both update locks, then `systemctl daemon-reload` and `systemctl enable dat-worker.service dat-worker-connector.service` and `systemctl restart dat-worker.service dat-worker-connector.service`; wait for the daemon's hello to name `v` (decision 18). Finally the linger line (`systemd.linger()`), as `connector::cli::systemd` words it (`cli.rs:118-127`).
  - **Every exit path:** the drain lives in `drain` (a local), so an early return or a panic drops it with the session; the staged tags are dropped on every refusal and failure (a guard holding the list), and the next run's sweep (decision 20) takes those a Ctrl-C or SIGKILL left; a failure inside step 5 after the units stopped reports "the worker is stopped: run this again, or `systemctl --user start dat-worker dat-worker-connector`" (decision 15).

- [ ] **Step 1: Write the failing tests** in `local.rs`. A fixture builds: a temp state root, a temp layout home, a **source** tree in a third temp dir, outside the home (as Task 3's asset root, with `release/policy.json`), a `Source` with an injected release (`Some((0.2.0, release_info_for(…)))`, so tests don't depend on the test binary's `DAT_RELEASE`) or `None` (a checkout), a `preflight` returning passing rows, `FakeDocker`, `FakeSystemd` with `unit_dir` in the temp dir (and `DAEMON_UNIT` active unless a row says not), and a recorder for `emit`. In-process daemons for the "running daemon" cases hold `daemon.lock` (Task 5's `up`), and `FakeSystemd::on_stop` drops it and kills the daemon. One test per row:

  | Test | Asserts |
  |---|---|
  | `a_first_install_from_a_download_builds_installs_and_starts_both_units` | source outside the home, no daemon; `releases/0.2.0/dev-agent-team` is a copy; all five images live and `:dat-0.2.0`, **no `staging-` tag left**; `current` → 0.2.0; `state.json` `{root, current: 0.2.0}`; units run `<home>/current/dev-agent-team/target/release/dat --root <root>` with `Environment=DAT_WORKER_HOME=<home>`; `systemctl` calls end with `enable …` and `restart dat-worker.service dat-worker-connector.service` |
  | `an_upgrade_from_a_newer_tarball_goes_into_the_layout` | installed 0.2.0, source 0.3.0 outside the home, an idle daemon: `releases/0.3.0` copied, `current` 0.3.0, `previous` 0.2.0 |
  | `a_re_run_from_current_copies_nothing` | source = `layout.asset_root(0.2.0)`: no copy, the run completes |
  | `a_re_run_restores_a_missing_retained_tag` | `dat/box:dat-0.2.0` removed, live matches: after, `dat/box:dat-0.2.0` points at live's id; nothing built |
  | `a_crash_between_state_and_symlink_heals` | state says 0.3.0 / previous 0.2.0, symlink still 0.2.0 (and the reverse: symlink 0.3.0, state 0.2.0): a re-run re-points the symlink at `state.current` and retention keeps `previous`'s tree and tags |
  | `leaked_staging_tags_are_swept` | `dat/box:staging-local-<ns>-1-2` exists from a killed run: gone after the next run's step 1 |
  | `another_installations_staging_tags_survive` | two `LocalEnv`s with different layout homes (independent locks) sharing one `FakeDocker`: B stages and pauses at its unit question (an `ask` seam blocking on a channel); A runs to completion; B then answers yes and promotes: every one of B's staged tags existed until B's own `promote` (Codex round-2 N3) |
  | `a_daemon_not_under_systemd_is_stopped_by_pid_after_its_drain` | `DAEMON_UNIT` inactive, a drained idle in-process daemon whose pid file names this root (the test's own pid, cmdline checked through a seam): a SIGTERM is recorded (signal sent through a `kill` seam in `LocalEnv`, never to the test process; the fake seam, like `on_stop`, drops the fixture's `daemon.lock` and kills the in-process daemon, round-2 ab-N5), the lock taken, the run completes |
  | `a_broken_state_with_a_live_attempt_is_not_set_aside` | `UPDATE_UNIT` active, or a valid-JSON file with a non-null `attempt` that fails validation: refused, the file stays; a rebuild with one other `releases/0.1.0` sets `previous = 0.1.0` and keeps its tree and tags (round-3 ab-M-a) |
  | `a_broken_state_is_set_aside_after_yes` | `state.json` holds `{"current":"../x"}`: with `ask` answering yes, the file is moved to `update/state.json.broken-<unix>`, the install completes; with no, `Ok(false)` and the file stays (round-2 ab-N3) |
  | `setup_local_during_an_apply_changes_nothing` | attempt `applying`, link → `to`: refused, and the link still → `to` (round-2 ab-N1) |
  | `a_daemon_that_never_answers_is_reported` | `daemon_answer` returns `Absent`, `restart_wait` 10 ms: `Ok(false)` with "the daemon didn't start", the install (state, link, units) complete |
  | `a_package_binary_is_refused` | a source tree without `release/policy.json`: `Ok(false)` with the package text, nothing touched |
  | `check_mode_touches_nothing` | `--images check`: no `releases/` dir, no lock files left held, no build, no `systemctl` |
  | `the_images_missing_fix_stages_only_the_mismatched_image` | `current` = 0.2.0, live `dat/egress` relabelled; only `dat/egress:staging-local-…` is built; others untouched |
  | `a_busy_worker_is_refused_after_its_build_with_nothing_live_changed` | a v3 daemon with a running op: `Ok(false)`, text "has 1 running jobs"; no staging tag left; live ids unchanged; `current` unchanged; no `systemctl stop`; the next SSH `start` is admitted (no drain left) |
  | `a_failed_build_changes_nothing` | `fail_next("dat/agent-base", …)`: `Ok(false)`, staged tags gone, live/`current`/units unchanged, no drain |
  | `an_idle_v3_daemon_is_drained_stopped_and_replaced` | a v3 daemon (holding `daemon.lock`), idle: `systemctl stop dat-worker-connector.service dat-worker.service` recorded before `promote`; the fake's `on_stop` drops the lock and kills the daemon, so `take_daemon_lock` succeeds only then |
  | `an_old_daemon_is_refused_with_the_conversion_procedure` | `old_daemon(root, 2)` + held lock: `Ok(false)`, the exact text, nothing built |
  | `an_open_attempt_refuses` | `state.attempt` set: refused before anything is built |
  | `repair_is_cleared_by_a_release_install` | `state.repair = {0.2.0, …}`, `failed[0.2.0]` set, no daemon: both cleared after install |
| `only_current_and_previous_are_retained` | releases 0.1.0 (previous) and 0.2.0 (current), installing 0.3.0: `releases/0.1.0` and every `:dat-0.1.0` tag are gone; 0.2.0 is `previous` and keeps its tags |
  | `a_second_root_is_refused_by_name` | `state.root = /first`: refused naming `/first` |
  | `a_downgrade_needs_the_flag_and_a_yes_when_rollback_is_off` | `current` 0.3.0 with `rollback_to_previous: false`: refused without `--allow-downgrade`; with it and `ask` answering no → refused; yes → installed, `previous` = 0.3.0 |
  | `a_checkout_install_replaces_its_differing_unit_only_after_yes` | checkout units exist for `root`; installing a release asks, and writes after yes; a checkout `setup --local` on a layout worker is refused (decision 8) |
  | `an_incompatible_hello_meanwhile_sees_the_owner_installing` | while the fake docker's build blocks (a `Notify` in the fixture), `state::installing(layout)` is true; after return it's false |

- [ ] **Step 2: Run the tests and check they fail to compile**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::local`
Expected: compile errors naming `setup_local`.

- [ ] **Step 3: Implement** the steps above. Keep `setup_local` a sequence of small functions (`exclusion`, `build_first`, `quiesce`, `install`), each returning the next step's input; the `StagedGuard` drops tags in `Drop`. `FakeSystemd` gets an `on_stop` hook (as `on_restart`) for the in-process daemon kill. `LocalEnv` gets a `signal: &dyn Fn(u32 /*pid*/, &Path /*root*/) -> Result<()>` seam (real: read `/proc/<pid>/cmdline`, check it names `root`, `kill(SIGTERM)`), so no test signals a real process.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS. Loop the daemon-backed tests 10 times: `for i in $(seq 10); do CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::local -q || break; done`.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(update): dat worker setup --local installs a release into the layout`.

---

### Task 7: the CLI, the app's help and the docs

**Files:**
- Modify: `crates/dat/src/main.rs`:
  - `WorkerCmd::Setup` :333-347 (`name: Option<String>`, `--local`, `--allow-downgrade`, `--yes`);
  - `WorkerCmd::on_worker` :526-528 (`Setup { local: true, .. }` runs on the worker);
  - the on-worker dispatch :564-621 (the `--local` arm) and the laptop arm :685-689 (`name` required there);
- Create: `crates/dat/src/update/cli.rs` additions (`setup_local_cli`)
- Modify: `crates/dat/tests/worker_cli.rs`
- Modify: `docs/features/workers.md` (:28-68 flow chart and steps, :85, :96), `docs/MANUAL.md` §8 "Paired workers" (:599-625), `app/src/Workers.tsx` help (:318-324)

**Interfaces:**
- Produces:

  ```rust
  // main.rs
  Setup {
      /// The worker to set up over ssh (on the laptop). Not with --local.
      #[arg(required_unless_present = "local", conflicts_with = "local")]
      name: Option<String>,
      /// On the worker itself: install this unpacked release (or checkout) for --root, build its images, write and start both units.
      #[arg(long)]
      local: bool,
      /// With --local: allow installing an older release than the installed one.
      #[arg(long, requires = "local")]
      allow_downgrade: bool,
      /// With --local: answer yes to replacing differing units and to a downgrade warning.
      #[arg(long, requires = "local")]
      yes: bool,
      // json, restart, systemd, images as today; `restart` conflicts_with = "local"
  },
  // update::cli
  /// The layout `setup --local` works on: `Layout::of_exe(exe)` when the running binary already
  /// sits in a managed layout (a re-run, or a retained older release), else `Layout::from_env` with
  /// the given variables (a newly unpacked tarball). Pure: tests pass the exe path and the env.
  pub fn local_layout(exe: &Path, env: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Layout>;
  /// Builds the real `LocalEnv` (`local_layout(current_exe, std::env::var)`, the `Source` of current_exe, the real preflight, RealDocker, RealSystemd, a tty prompt) and prints steps as `dat worker setup` does (`--json` lines or text).
  pub async fn setup_local_cli(root: &Path, json: bool, o: LocalOpts) -> anyhow::Result<bool>;
  ```

- [ ] **Step 1: Write the failing tests.** In `update/cli.rs` (Codex round-2 I10):
  - `a_managed_binary_finds_its_own_home_without_env`: a temp home `H` (a custom path, not `~/.local/share`) with `releases/0.2.0` and `releases/0.3.0`, `state.json` `current 0.3.0`, `previous 0.2.0`; `local_layout(H/releases/0.2.0/dev-agent-team/target/release/dat, |_| None)` (every home-selection variable cleared) is `Layout { home: H }`; a binary outside any layout with `DAT_WORKER_HOME=X` gives `X`.
  - `the_retained_older_binary_needs_allow_downgrade_even_with_yes`: `setup_local` with that layout, `Source` 0.2.0, `LocalOpts { yes: true, allow_downgrade: false }`: refused "0.2.0 is older than the installed 0.3.0: add --allow-downgrade"; `--yes` never stands in for `--allow-downgrade`.
  In `worker_cli.rs`:
  - `setup_needs_a_name_or_local`: `dat worker setup` (no name) fails with clap's "required" message; `dat worker setup x --local` fails ("cannot be used with").
  - `setup_local_needs_a_root_and_stops_at_a_failing_docker_without_touching_the_system`: `dat worker setup --local` without `--root` says "needs --root"; with `--root <tmp>`, `DAT_WORKER_HOME=<tmp2>`, `HOME=<tmp3>` and a `PATH` of **only** a stub directory holding a fake `docker` that fails everything and fake `systemctl`, `systemd-run`, `loginctl` and `journalctl` that append their argv to `<tmp4>/called` and exit 1 (round-1 cd-I10, cx-I11), the run stops at step 0 (Docker) with a non-zero exit; `<tmp4>/called` lists no `systemctl`/`systemd-run`/`loginctl`/`journalctl` call; nothing exists under `<tmp3>/.config/systemd` or `<tmp2>/releases`. The real install is R2d's harness.
- [ ] **Step 2: Run the tests and check they fail**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli setup`
Expected: FAIL on clap's argument rules.

- [ ] **Step 3: Implement.**
  - The CLI fields and dispatch; `--systemd` is accepted with `--local` (decision 9); `--restart` conflicts with `--local`.
  - The laptop arm unwraps `name` (clap guarantees it without `--local`).
  - **Docs** (no text names a command that doesn't exist yet: `dat worker update` arrives with R2c, so name it only in R2c's docs task):
    - `docs/features/workers.md`: the paired flow chart's W2 node becomes "dat --root WORKER_ROOT worker setup --local --systemd, from an unpacked release tarball"; steps 3.1-3.3 (:51-61) become one step: download and unpack the release tarball of the laptop's release, then `<unpacked>/dev-agent-team/target/release/dat --root /home/owner/dat-worker worker setup --local --systemd`; it installs into `~/.local/share/dat-worker`, builds the images, writes and starts both units and reports linger; re-running it from a newer tarball is safe and waits for no job (it refuses while jobs run). Step 5 (`connector --systemd`) is dropped (setup --local does it; on a layout worker `connector --systemd` now only says the units are managed by `setup --local`, decision 24). Line :85 loses "`dat worker setup --local` from a release" from "Not in this release"; line :96's fix becomes "the owner runs `dat worker setup --local` there from the same release's tarball".
    - `docs/MANUAL.md` §8 "Paired workers" (:604-621): the loopback bootstrap becomes the same one step, with a note for a worker set up before (v2 or checkout): `setup --local` refuses with the conversion procedure while an older daemon runs.
    - `app/src/Workers.tsx` help (:318-324): item 1 becomes "On the PC, unpack this laptop's release tarball and run `<unpacked>/dev-agent-team/target/release/dat --root /home/owner/dat-worker worker setup --local --systemd`"; item 2 keeps `connector relay init` and drops `connector --systemd`; the "coming with self-update" line goes.
  - Run `cd app && pnpm check`.
- [ ] **Step 4: Run the tests**

Run: `CARGO_HOME=/tmp/ch cargo test -p dat --test worker_cli` and `CARGO_HOME=/tmp/ch cargo test -p dat --bin dat update::`
Expected: PASS.

- [ ] **Step 5: Clippy diff, then commit**

Commit `feat(worker): dat worker setup --local, and docs for installing a paired worker`.

---

### Task 8: final check

- [ ] `CARGO_HOME=/tmp/ch cargo test -p dat` in full; `cd app && pnpm check && pnpm build`.
- [ ] The clippy diff against `/tmp/r2b-clippy-base.txt` shows no added lines.
- [ ] `grep -rn 'Layout::from_env\|Layout::for_process\|RealSystemd\|RealDocker' crates/dat/src` finds them only in `main.rs`, `update/cli.rs`, `update/layout.rs` and `connector/cli.rs`'s non-test paths.
- [ ] `grep -rn 'loopback entry\|desk-pc-setup' docs app/src` finds nothing.
- [ ] No test wrote outside its temp dirs: `ls ~/.local/share/dat-worker ~/.config/systemd/user/dat-worker*.service 2>&1` shows the same as before the plan (record it before Task 1).
- [ ] `pgrep -a sleep` and `pgrep -af 'dat worker'` show nothing you started.

## Execution order and parallelism

- Task 1 first. Tasks 2 and 4 depend only on Task 1 and touch different files (`sys.rs`, `images.rs`, `connector/cli.rs` vs `install.rs`): they may run in parallel worktrees, but Task 4's `write_units` move edits `connector/cli.rs` too, so merge Task 2 first and rebase Task 4.
- Task 3 needs Task 2 (`Docker`). Task 5 needs only Task 1 and may run in parallel with Tasks 2-4 (it edits `daemon.rs`, `testing.rs`, `drain.rs`). R2c Task 1 changes `DaemonSeen::Speaks` to two fields and edits `drain.rs`'s `which_daemon`: run it **after** this plan's Task 5 (round-1 ab-M9).
- Task 6 needs Tasks 1-5 **and R2c Task 1** (decision 18 reads the daemon hello's `release` through `DaemonSeen::Speaks(n, release)`; round-2 ab-N2). Task 7 needs Task 6. Task 8 last.
- Plan R2c's Task 1 (the daemon's gate and hello `release`) needs this plan's Tasks 1 and 5; its Task 2 (attempts) needs Task 1; its engine tasks need Tasks 2-5.
