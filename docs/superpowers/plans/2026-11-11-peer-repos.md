# Peer repos (piece 2): several repos' stacks in one run's box — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A run can bring other configured repos' compose stacks ("peers") up in its own box, beside the primary's stack and on its inner Docker, following each peer's branch between chunks, with every gate, the MR and the tracker comment recording the peer commits they ran against. Only the primary repo is changed and gets an MR. Local machine only.

**Architecture:**
- The box layer (`crates/dat/src/stack.rs`, `crates/dat/src/boxshell/`) stops hard-coding `/work` and the primary's compose file: everything takes a `Checkout` (`[0]` = primary at `/work`, project `None`; `[i]` = peer at `/peers/<repo>`, project `Some(<repo>)`). Tasks 1-2 do this with one checkout and change no argument (pinned by tests); peers start flowing through it in Task 4.
- A new pure module `crates/dat/src/peers.rs` holds the run-level model (`Peer`, `PeerArg`), parsing, validation and rendering. `Ctx` gains `peers`, `peers_fixed`, `peers_green`.
- Peers reach the box through `GateSpec.peers` → `Target.peers` (`PeerTarget`), so gates, the box shell and teardown all see them. Flow (`flow.rs`) owns choosing peers, making their detached worktrees (`data/worktrees/peers/<repo>/<key>`), and refreshing them at fixed points through a new `Executor::refresh_peer` op.

**Tech Stack:** Rust 2021 (crate `dat`, binary only), tokio, serde/serde_json/serde_yaml, clap; Node for `images/agent-base/dat-box`; React/TS for the app's start dialog.

**Spec:** `docs/superpowers/specs/2026-11-11-peer-repos-design.md` (source of truth). This plan covers piece 2 only. Out of scope: piece 1 (browser-runner `stack:` config), piece 3 (writable peers, peer gates/MRs), peers on workers (§11), shared services (§12), the post-`up` hook (adtrack).

| Spec section | Task |
|---|---|
| §6.1 Checkouts (generalization, pinned) | 1, 2 |
| §4 Run model (`Peer`, `Ctx.peers`) | 3 |
| §6.1 peer mounts/`files:`, §6.3 setup order, overrides, cache, `DAT_CACHE`, peer failures | 4 |
| §6.2 secrets, §6.4 resources/network/admission, §6.6 state/reuse/teardown | 5 |
| §6.1 peer worktree location, §6.5 refresh mechanics, §8 health check | 6 |
| §4 `--peer`/`--no-peers`, §5 host | 7 |
| §4 refiner, validation, plan review | 8 |
| §6.5 refresh points, first checkout | 9 |
| §7 prompt context, §8 gate records and "moved" note | 10 |
| §9 MR and tracker | 11 |
| §7 `dat-box --repo` | 12 |
| §4 app start dialog | 13 |
| §6.3 bid-server `prepare` + docs | 14 |
| §10 E2E | 15 |

## Decisions not in the spec (or where the spec and the code disagree)

| # | Decision | Why |
|---|---|---|
| D1 | A run with peers still gets a box in PLANNING before PLAN_REVIEW: `ensure_worktree` runs the setup and baseline gates there (`flow.rs:1729-1740`; `needs_box` includes `Planning`, `flow.rs:362`). A peer change answered at plan review (`peers: …`) tears the box down, clears `baseline_ok`, and goes back to PLANNING (one more manager call), which re-runs the baseline with the new peers and stops in PLAN_REVIEW again. | Spec §4 says plan review happens "before any box exists"; the code makes a box earlier. Rebuilding on change keeps every gate honest about its peers. |
| D2 | Refresh points (§6.5) map to code as: (a) the start of each chunk (`chunk()` when `chunk_step` is `""`, before its first gate, `flow.rs:2569`); (b) the start of each light-path round (`light_work`, after `ensure_worktree`, `flow.rs:1485`); (c) the start of `self_review` (`review.rs:262`); (d) `rebase()` just before its Green gate (`flow.rs:2743`), which is the run's pre-PR verification. VERIFY itself runs no gate (`flow.rs:1458`). | Spec names "before code review, before verify"; neither state runs a gate today. Code review agents can use the box shell, so (c) still matters. |
| D3 | Peer worktrees live at `data/worktrees/peers/<repo>/<key>` (ruling 2026-11-11, owner approved): inside the existing `nosuid,nodev` `data/worktrees` mount, so no second bind mount is needed, following the precedent of `data/worktrees/chat/<repo>` (chat.rs `CHAT_WORK`). `ensure()` still checks `mount_ok` for every checkout's parent. Any code that lists `data/worktrees/*` as run keys (reaper/forget/stale cleanup, `agent_term` folder rules, worker status) must skip `peers` the way it skips or special-cases `chat`; Task 6 greps for these and adds a test each. `agent_term` keeps refusing terminals in `data/worktrees/peers/...` (like `junk`). The run key `peers` is reserved like `chat` (git.rs:20-21, Task 6). No doctor change. | Spec §6.1 requires `mount_ok`; the owner chose this location over a second mount. |
| D4 | "Every gate result carries `peers`" (§8) is recorded in the flow's `gate` events (`{"name","ok","peers":{repo: sha}}`) and in `Ctx.peers_green` (shas at the last all-green Green gate), not as a field of `gates::GateResult` (`gates.rs:21`). | `GateResult` crosses the worker wire; peers are local-only. |
| D5 | A continued PR (`ctx.existing_pr`) keeps its description untouched (`flow.rs:2786-2797`), so it gets no "Tested with" section; the tracker comment still carries it. | The run doesn't own that description. |
| D6 | `ref` is stored empty until the first checkout, then resolved with `Repo::base_branch()` (`profile.rs:717`: `base`, else the clone's default branch), which needs the managed clone. | The default can't be known at triage without cloning. |
| D7 | Peer repo names must be valid compose project names (`^[a-z0-9][a-z0-9_-]*$`); validation refuses others with a message saying why. | A peer's name is its `-p` project and its override file name. |
| D8 | Answers of the form `peers: a, b@branch` / `peers: none` are accepted in NEEDS_INFO, PLAN_REVIEW and ESCALATED. They set `peers_fixed = true` (the refiner no longer chooses). NEEDS_INFO → TRIAGE; PLAN_REVIEW → PLANNING (D1); ESCALATED → PLANNING when the repo is known, else TRIAGE. An invalid list fails the step with the validation message (the run escalates and shows it). | Spec §4/§6.5: the start flag and plan review cover a wrong pick, and a gone `ref` "asks for another branch"; these need one answer syntax. |
| D9 | Refiner-chosen peers are filtered, not fatal: entries that fail validation are dropped with a `peers_dropped {repo, why}` event. User-given peers (`--peer`, answers) that fail validation at triage stop the run in NEEDS_INFO with the reason. A run explicitly placed on a worker (`--on <w>`) whose refiner picks peers goes to NEEDS_INFO: "peers run only on this machine; answer `peers: none` to run on <w> without them, or restart with `--on local`". | Spec only covers `--peer` + `--on`; the refiner can also pick peers. |
| D10 | `prepare` gets `DAT_CACHE` for the primary too (`/var/lib/docker/dat-cache`). This adds one env var on the single-repo path; it is pinned by a test. | Spec §6.3 "prepare gets DAT_CACHE"; a prepare that uses it must work as primary and as peer. |
| D11 | NO_PROXY now also lists network aliases and `container_name`s on the single-repo path. | Spec §6.4: one NO_PROXY from every project's names. |
| D12 | The bid-server `prepare` lives in `config/local/default/repos.yaml:78`, which is gitignored: Task 14 edits it locally and does not commit it. | Spec §6.3 "updated in the same change". |
| D13 | `dat-box --repo` changes `images/agent-base/dat-box`, so `dat/agent-base` must be rebuilt (`scripts/` or `dat doctor`'s fix) and workers see a new image context (`update/compat.rs`). | Spec §7. |
| D14 | Flow tests need a fake local executor: `App` gets `local: Option<Arc<dyn Executor>>` ("tests swap in a fake; `None` = `LocalExecutor`"), used by `App::executor` and the cleanup path for `Host::Local`. | Peer flow logic can't run real boxes in unit tests. |
| D15 | Peer `files:` resolve from the peer's own `source` exactly like the primary's (`resolve_files`); a managed bare clone supports only `{path, from}` entries, as today for the primary. | Same rules, no new path. |
| D16 | `dat stack gate` gets `--peer <repo>=<worktree>` (repeatable), so the E2E can check a peered box without paying for agents. | Spec §10 E2E; cheap box-only check like the existing "Stack box" runbook. |

## Global Constraints

- **Spec values, verbatim:** primary mount `/work`, project `None`; peer mount `/peers/<repo>`, project `Some("<repo>")`; peer override `/dat/override-<repo>.yml` (primary keeps `/dat/override.yml`); cache dirs primary `dat-cache/<svc>/<i>`, peers `dat-cache/<repo>/<svc>/<i>`; `DAT_CACHE=<that repo's cache root>`; peer worktree `data/worktrees/peers/<repo>/<key>`; peer `files:` mount `:ro` at `/peers/<repo>/<rel>`; refresh: `compose -p <repo> stop`, sweep `/peers/<repo>`, `git checkout --force --detach <sha>` + `git clean -fd`, `compose -p <repo> build`, `compose -p <repo> up -d --force-recreate`, event `peer_updated {repo, from, to}`; failure text `peer <repo>: <step> failed: …` and `peer <repo>: <service> is down`; moved note `<repo> moved <from>→<to> since the last green gate`; MR line `<repo> @ <ref> (<sha>)`.
- **Single-repo runs behave as today.** Every function changed in Tasks 1-2 returns exactly today's arguments for one checkout; tests pin the literal strings. Any test you change must keep asserting the old literal for the single-checkout case.
- **Cargo:** run from the repo root with the default `target/` (do not set `CARGO_TARGET_DIR` under `/tmp`: `/tmp` has a per-user quota). If `~/.cargo` isn't writable in your sandbox, prefix `CARGO_HOME=/tmp/ch` (it exists and is shared). `dat` has no lib target: `cargo test -p dat --bin dat <filter>`.
- **Box integration tests** (real Sysbox) only run with `DAT_BOX_TESTS=1` (`stack.rs` `box_tests_enabled`). Run them where a task says so if `docker info` lists `sysbox-runc` and `dat/box` exists; otherwise say in your report that they were skipped.
- **Temp HOME:** any test that runs agent setup scripts (anything under `scripts/` or `images/` that writes to `$HOME`) runs with `HOME` set to a temp dir.
- **Clippy:** before your task, `cargo clippy -p dat --all-targets --message-format=short 2>&1 | grep -E '^crates/' | sed -E 's/:[0-9]+:[0-9]+:/:/' | sort > /tmp/peers-clippy-base.txt`; after it, the same into `/tmp/peers-clippy-now.txt` and `diff /tmp/peers-clippy-base.txt /tmp/peers-clippy-now.txt`. No added lines. Remove both files at the end.
- **Items used only by a later task** may carry `#[allow(dead_code)] // used by Task N`; that task removes it.
- **Commits:** one per task, on branch `feat/peer-repos`, never pushed. Write the message with the Write tool to `/tmp/peers-msg.txt`, then run `git commit -F /tmp/peers-msg.txt` as its own Bash command (a hook misfires on Bash commands that contain commit text, e.g. heredocs). Conventional subject (`feat(stack): …`, `refactor(stack): …`, `test(stack): …`). The message ends with the line `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Check with `git log -1 --oneline`, then `rm /tmp/peers-msg.txt`.
- **Never** `pkill -f <pattern>` (kills its own shell); stop `dat` with `pkill -x dat`, others by PID.
- Read the spec section(s) your task names before starting; the spec wins over this plan if they disagree, except where a decision above says otherwise.

---

### Task 1: `Checkout` and the pure argument builders (behavior-neutral)

Spec §6.1. Introduces `Checkout` and moves every pure builder that hard-codes `/work`, the primary's compose file or `/dat/override.yml` onto it. One checkout produces today's arguments exactly.

**Files:**
- Modify: `crates/dat/src/stack.rs` (`BoxSpec` ~170, `box_run_args` ~192, `compose_in_box` ~227, `exec_args` ~235, `kill_args` ~336, `restart_args` ~349, `override_yaml` ~373, `sweep_script` ~700, `owner_check_script` ~705, `SETUID_CHECK` ~710, `kill_gate` ~829, `in_box` ~896, `exec_timeout` ~1133, `shell` ~1202, `start_stopped` ~1315, `ensure` ~1489, `setup_box` ~1614, `teardown_locked` ~1904; tests module)

**Interfaces:**
- Produces (all in `crate::stack`):
  ```rust
  /// One repository checkout in a run's box (spec §6.1): [0] the primary, then each peer.
  #[derive(Debug, Clone)]
  pub struct Checkout { pub repo: String, pub wt: PathBuf, pub mount: String, pub project: Option<String>, pub stack: Stack }
  impl Checkout {
      pub fn primary(repo: &str, wt: &Path, stack: &Stack) -> Checkout;   // mount "/work", project None
      pub fn peer(repo: &str, wt: &Path, stack: &Stack) -> Checkout;      // mount "/peers/<repo>", project Some(repo)
      pub fn is_primary(&self) -> bool;                                   // project.is_none()
      pub fn override_file(&self) -> String;   // "override.yml" | "override-<repo>.yml"
      pub fn override_path(&self) -> String;   // "/dat/" + override_file()
      pub fn cache_root(&self) -> String;      // CACHE_DIR | CACHE_DIR + "/" + repo
  }
  pub struct BoxSpec<'a> { /* `wt` removed */ pub checkouts: &'a [Checkout], pub files: &'a [Vec<(PathBuf, String)>], /* rest unchanged */ }
  fn compose_in_box(key: &str, c: &Checkout, compose: &str) -> Vec<String>;
  pub fn exec_args(key: &str, c: &Checkout, cmd: &str, gate: &str, service: Option<&str>) -> Vec<String>;
  pub fn kill_args(key: &str, c: &Checkout, gate: &str) -> Vec<String>;
  pub fn restart_args(key: &str, c: &Checkout) -> Option<Vec<String>>;
  pub(crate) fn compose_sh(c: &Checkout, compose: &str, global: &str, with_override: bool, sub: &str) -> String;
  pub fn override_yaml(services: &[String], built: &[String], network: NetworkMode, cache: &BTreeMap<String, Vec<String>>, cache_root: &str) -> String;
  pub fn sweep_script(uid: u32, gid: u32, roots: &[&str]) -> String;
  pub fn owner_check_script(uid: u32, roots: &[&str]) -> String;
  pub fn setuid_check(roots: &[&str]) -> String;          // replaces const SETUID_CHECK
  fn in_box_args(key: &str, dir: &str, env: &[(String, String)], script: &str) -> Vec<String>;
  async fn in_box_at(key: &str, dir: &str, env: &[(String, String)], script: &str, timeout: Duration) -> Result<(bool, String)>;
  // `in_box(key, script, timeout)` stays and calls `in_box_at(key, "/work", &[], …)`.
  fn mount_source_format(mount: &str) -> String;           // docker inspect -f template for one mount's source
  fn fixer_args(key: &str, wt: &str, uid: u32, gid: u32) -> Vec<String>;
  async fn kill_gate(root: &Path, key: &str, c: &Checkout, gate: &str) -> String;
  ```

- [ ] **Step 1: Write the pinning tests first (they use the new signatures, so they fail to compile).**

Add to the `tests` module of `stack.rs` (keep `compose_repo()` as is):

```rust
    fn primary(repo: &Repo) -> Checkout {
        Checkout::primary("atlas", Path::new("/wt/ATLAS-1"), repo.stack.as_ref().unwrap())
    }

    #[test]
    fn one_checkout_gives_todays_compose_commands() {
        let repo = compose_repo();
        let c = primary(&repo);
        assert_eq!((c.mount.as_str(), c.project.as_deref(), c.override_path().as_str(), c.cache_root().as_str()),
            ("/work", None, "/dat/override.yml", "/var/lib/docker/dat-cache"));
        assert!(c.is_primary());
        assert_eq!(compose_sh(&c, "c.yml", "", false, "config --format json"), "docker compose -f 'c.yml' config --format json");
        assert_eq!(compose_sh(&c, "c.yml", "--progress plain", true, "build"), "docker compose --progress plain -f 'c.yml' -f /dat/override.yml build");
        assert_eq!(compose_sh(&c, "c.yml", "", true, "up -d"), "docker compose -f 'c.yml' -f /dat/override.yml up -d");
        assert_eq!(in_box_args("K", "/work", &[], "true"), ["exec", "-w", "/work", "dat-box-K", "sh", "-c", "true"]);
    }

    #[test]
    fn one_checkout_gives_todays_sweep_and_teardown_commands() {
        assert_eq!(sweep_script(1000, 1001, &["/work"]),
            "find /work -xdev ! -user 1000 -exec chown -h 1000:1001 {} + ; find /work -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
        assert_eq!(owner_check_script(1000, &["/work"]), "find /work -xdev ! -user 1000 -print -quit");
        assert_eq!(setuid_check(&["/work"]), "find /work -xdev -perm /6000 -print -quit");
        assert_eq!(mount_source_format("/work"), "{{range .Mounts}}{{if eq .Destination \"/work\"}}{{.Source}}{{end}}{{end}}");
        assert_eq!(fixer_args("K-1", "/wt/K-1", 1000, 1001),
            ["run", "--rm", "--name", "dat-fix-K-1", "--runtime=sysbox-runc", "--network", "none", "-v", "/wt/K-1:/work",
             "--entrypoint", "sh", "dat/box", "-c", &sweep_script(1000, 1001, &["/work"])]);
    }

    #[test]
    fn box_run_args_for_one_checkout_are_todays() {
        let repo = compose_repo();
        let cs = [primary(&repo)];
        let files = vec![vec![(PathBuf::from("/src/.env"), ".env".to_string())]];
        let spec = BoxSpec { key: "ATLAS-1", repo_name: "atlas", stack: repo.stack.as_ref().unwrap(), memory: 10 << 30,
            checkouts: &cs, volume: "dat-boxcache-atlas-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/ATLAS-1"),
            files: &files, managed: true, storage_driver: Some("overlay2") };
        let mut want: Vec<String> = ["run", "-d", "--name", "dat-box-ATLAS-1", "--runtime=sysbox-runc", "--network", "dat-box-ATLAS-1",
            "--label", "dat.box=ATLAS-1", "--label", "dat.repo=atlas", "--label", "dat.memory=10737418240",
            "--label", "dat.boxcache=dat-boxcache-atlas-0", "--label", "dat.managed=true",
            "--memory", "10737418240", "--cpus", "8", "--pids-limit", "8192"].map(String::from).to_vec();
        want.extend(crate::runner::root_labels(Path::new("/root")));
        want.extend(["-v", "/wt/ATLAS-1:/work", "-v", "dat-boxcache-atlas-0:/var/lib/docker", "-v", "/src/.env:/work/.env:ro",
            "-v", "/root/data/boxes/ATLAS-1:/dat:ro", "--entrypoint", "dockerd", "dat/box", "--host=unix:///var/run/docker.sock",
            "--storage-driver=overlay2"].map(String::from));
        assert_eq!(box_run_args(&spec), want);
    }
```

Update the existing tests to the new signatures **without changing any expected literal**: `box_run_args_are_locked_down` (build `checkouts: &[primary(&repo)]`, `files: &[files]`), `exec_args_for_compose_and_dockerfile` (a `Checkout::primary("k", Path::new("/wt/K"), df.stack.as_ref().unwrap())` for the Dockerfile case), `exec_args_for_another_service`, `timed_out_gates_are_killed_by_marker`, `override_masks_sysfs_for_every_service` and `override_mounts_cache_dirs_from_the_cache_volume` (pass `CACHE_DIR` as `cache_root`), `sweep_script_fixes_owner_and_setuid_without_crossing_mounts` (pass `&["/work"]`; replace `SETUID_CHECK` with `setuid_check(&["/work"])`).

- [ ] **Step 2: Run them to see the compile failure**

Run: `cargo test -p dat --bin dat stack::tests 2>&1 | tail -20`
Expected: compile errors naming `Checkout`, `compose_sh`, `in_box_args`, … (not yet defined).

- [ ] **Step 3: Implement**

- `Checkout` as in Interfaces, placed right after `BoxSpec`. `override_file()`: `if self.is_primary() { "override.yml".into() } else { format!("override-{}.yml", self.repo) }`. `cache_root()`: `if primary { CACHE_DIR.into() } else { format!("{CACHE_DIR}/{}", self.repo) }`. Mark `peer` `#[allow(dead_code)] // used by Task 4`.
- `box_run_args`: replace the single `-v {wt}:/work` with: for each checkout `i`, `-v {wt}:{mount}` then, for `i == 0` only, the cache volume mount; then that checkout's `files[i]` as `-v {src}:{mount}/{rel}:ro`. Order for one checkout stays: work, volume, files, `/dat`. Concretely: push checkout 0's mount, the volume, checkout 0's files, then for `i >= 1` its mount and its files, then `/dat`.
- `compose_in_box(key, c, compose)`: `["exec", "-w", &c.mount, &box_name(key), "docker", "compose"]`, then `["-p", project]` if `Some`, then `["-f", compose, "-f", &c.override_path()]`.
- `exec_args(key, c, …)`: as today with `stack` → `&c.stack` and `compose_in_box(key, c, compose)`; the Dockerfile branch uses `-w c.mount`, `-v {m}:{m}` and the default workdir `c.mount`.
- `kill_args`/`restart_args`: same switch.
- `compose_sh`: `"docker compose"` + (` -p {sh_quote(project)}` if `Some`) + (` {global}` if non-empty) + ` -f {sh_quote(compose)}` + (` -f {override_path}` if `with_override`) + ` {sub}`.
- `override_yaml(…, cache_root)`: the volume line becomes `format!("{cache_root}/{dir}/{i}:{p}")`.
- `sweep_script/owner_check_script/setuid_check`: `let r = roots.join(" ");` then today's strings with `/work` → `{r}`. Delete `SETUID_CHECK`.
- `in_box_args(key, dir, env, script)`: `["exec"]` + for each `(k, v)`: `["-e", "k=v"]` + `["-w", dir, &box_name(key), "sh", "-c", script]`. `in_box_at` runs `docker_async(&in_box_args(..), timeout)`. `in_box` delegates with `"/work"` and `&[]`.
- `mount_source_format(mount)`: `format!("{{{{range .Mounts}}}}{{{{if eq .Destination \"{mount}\"}}}}{{{{.Source}}}}{{{{end}}}}{{{{end}}}}")`; `teardown_locked` uses `mount_source_format("/work")`.
- `fixer_args(key, wt, uid, gid)`: today's inline vector from `teardown_locked`, which now calls it.
- `kill_gate(root, key, c, gate)`; `exec_timeout` builds `let c = Checkout::primary(&t.repo_name, &t.wt, stack);` and passes `&c`; `shell` builds the same and its `marked` becomes a `Checkout` clone whose `stack.service` is the asked service; `ShellGuard.armed` stores a `Checkout` instead of a `Stack`.
- `setup_box` and `start_stopped`: build their compose command strings with `compose_sh(&Checkout::primary(&t.repo_name, &t.wt, stack), compose, …)`; `override_yaml(…, CACHE_DIR)`; sweep/owner/setuid callers pass `&["/work"]`. `ensure` builds `let cs = [Checkout::primary(&t.repo_name, &t.wt, stack)];` and `files: &[mounted.clone()]` for `BoxSpec`.

- [ ] **Step 4: Run the tests**

Run: `cargo test -p dat --bin dat stack:: && cargo test -p dat --bin dat boxshell:: && cargo test -p dat --bin dat gates::`
Expected: all pass. If Sysbox is present: `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests::proxy_box_runs_compose_gates_isolated_and_cleans_up stack::tests::open_box_runs_compose_gates_isolated_and_cleans_up` passes too.

- [ ] **Step 5: Clippy diff** (Global Constraints) — no added lines.

- [ ] **Step 6: Commit** — `refactor(stack): a Checkout for every box argument, one checkout as today`.

**Done when:** every pure builder takes a `Checkout`, the three new pin tests and all updated old tests pass with today's literals, no behavior changed.

---

### Task 2: the box lifecycle over a checkout list (behavior-neutral)

Spec §6.1 (the non-pure half): setup, preload, box files, `start_stopped`, sweeps, teardown and `boxshell::compose_services` iterate over `checkouts(t)`, which is still `[primary]`.

**Files:**
- Modify: `crates/dat/src/stack.rs` (`checkouts`, `box_files`, `box_secrets`, `write_box_files`, `setup_box`, `preload`, `start_stopped`, `sweep`, `teardown_locked`, `ensure`)
- Modify: `crates/dat/src/boxshell/mod.rs:59` (`compose_services`), `crates/dat/src/flow.rs:2135` (its caller)

**Interfaces:**
- Consumes: Task 1's `Checkout`, `compose_sh`, `in_box_at`, `sweep_script(…, roots)`, `fixer_args`.
- Produces:
  ```rust
  pub fn checkouts(t: &Target) -> Result<Vec<Checkout>>;                       // [primary] for now
  pub fn box_files(t: &Target, cs: &[Checkout]) -> Result<Vec<Vec<(PathBuf, String)>>>;  // index-aligned with cs
  pub fn box_secrets(t: &Target) -> Result<Vec<String>>;                       // signature: `stack` arg dropped
  fn sweep_roots(root: &Path, key: &str) -> Vec<String>;                       // ["/work"] for now
  async fn sweep(root: &Path, key: &str) -> Result<Swept>;                     // was sweep(key)
  fn verify_worktree(root: &Path, key: &str, wt: &str, placeholders: &Path, uid: u32, gid: u32) -> impl Future<Output = Result<()>>; // the host check + fixer, extracted
  async fn preload(t: &Target, c: &Checkout, entry: &PreloadImage) -> Result<Value, SetupErr>;
  // boxshell:
  pub fn compose_services(c: &crate::stack::Checkout) -> Option<Vec<String>>;
  ```

- [ ] **Step 1: Write failing tests**

In `stack.rs` tests:

```rust
    #[test]
    fn a_single_repo_target_has_one_checkout_at_work() {
        let tmp = tempfile::tempdir().unwrap();
        let t = Target { root: tmp.path().into(), key: "K-1".into(), repo_name: "atlas".into(), repo: compose_repo(),
            wt: PathBuf::from("/wt/K-1"), base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None };
        let cs = checkouts(&t).unwrap();
        assert_eq!(cs.len(), 1);
        assert_eq!((cs[0].repo.as_str(), cs[0].wt.as_path(), cs[0].mount.as_str(), cs[0].project.as_deref()),
            ("atlas", Path::new("/wt/K-1"), "/work", None));
        assert_eq!(sweep_roots(tmp.path(), "K-1"), ["/work"]);
        assert_eq!(box_files(&t, &cs).unwrap(), vec![Vec::<(PathBuf, String)>::new()]);
    }
```

In `boxshell/mod.rs`, change `compose_services_never_blocks_on_a_fifo` to call `compose_services(&crate::stack::Checkout::primary("r", wt.path(), repo.stack.as_ref().unwrap()))` with the same expected values.

- [ ] **Step 2: Run** `cargo test -p dat --bin dat stack::tests::a_single_repo_target boxshell::tests::compose_services` — compile errors.

- [ ] **Step 3: Implement**

- `checkouts(t)`: `let stack = t.repo.stack.as_ref().context("repository has no stack")?; Ok(vec![Checkout::primary(&t.repo_name, &t.wt, stack)])`.
- `box_files(t, cs)`: for `cs[0]` today's body (shipped / `resolve_files(source, &c.wt, &c.stack)` / empty); return `vec![that]` (later tasks add peers). `box_secrets(t)`: `let cs = checkouts(t)?;` and flatten `box_files(t, &cs)` for the secrets; behavior otherwise unchanged. Update the `exec_timeout` closure and any other caller (`grep -n "box_secrets\|box_files" crates/dat/src -r`).
- `ensure`: `let cs = checkouts(t)?;`; the `mount_ok` check loops over every checkout's `wt.parent()` (dedupe); `files = box_files(t, &cs)?`; `mount_files` applies to `files[0]` only (worker staging is primary-only); `mounted.json` gets all files' paths flattened; `BoxSpec { checkouts: &cs, files: &mounted_per_checkout, … }`.
- `write_box_files(root, dir, repo, proxy_key, cs, files)`: write `cs[i].override_file()` (placeholder `services: {}` content, as today) for every checkout; `placeholders.json` for checkout 0 and `placeholders-<repo>.json` for the others (none yet).
- `setup_box(t, cs, dir, uplink, …)`: phases as today but each loops over `cs`: preload (`for c in cs { for e in &c.stack.preload_images { images.push(preload(t, c, e).await?) } }`, then the one prune); build (Dockerfile only for `c.is_primary()`; compose config → services → override written to `dir.join(c.override_file())` → docker-config (primary's services for now) → build, each command via `compose_sh(c, …)` and `in_box_at(key, &c.mount, &[], …)`); prepare (each `c.stack.prepare` in `c.mount`); up (each). One checkout → identical commands in identical order.
- `preload(t, c, entry)`: replace `t.wt` with `c.wt`, and use `t.base_sha` only when `c.is_primary()` (else `None`).
- `start_stopped(t, cs)`: `compose up -d` for each checkout with a compose file, in order, each via `in_box_at(&t.key, &c.mount, &[], &compose_sh(c, compose, "", true, "up -d"), …)`; the marker is removed only after all succeed.
- `sweep(root, key)`: roots from `sweep_roots(root, key)` (`vec!["/work".into()]` for now); update all callers (`exec_timeout`, `shell`, `stop_box`, `sweep_locked`, `setup_box`).
- `teardown_locked`: extract the block from "Docker created empty root-owned mount points" to the dirty bail into `verify_worktree(root, key, &wt, &dir.join("placeholders.json"), uid, gid)` and call it once. The fixer uses `fixer_args`.
- `boxshell::compose_services(c)`: reads `c.stack.compose` from `c.wt` (same guard and limits). `flow.rs:2135`: build a `Checkout::primary(ctx.repo name, &wt, stack)` when `repo.stack` is `Some`.

- [ ] **Step 4: Run tests**

Run: `cargo test -p dat --bin dat stack:: && cargo test -p dat --bin dat boxshell:: && cargo test -p dat --bin dat flow::` — all pass. With Sysbox: `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests` — all pass (they exercise setup, reuse, stop/start, teardown).

- [ ] **Step 5: Clippy diff** — none added.

- [ ] **Step 6: Commit** — `refactor(stack): box setup, sweeps and teardown over a checkout list`.

**Done when:** no function in `stack.rs`/`boxshell` reads `t.wt`, `/work` or `/dat/override.yml` except through a `Checkout` or `sweep_roots`; the full `stack::` and `boxshell::` suites pass unchanged in their expectations.

---

### Task 3: the peer model (`peers.rs`) and `Ctx` fields

Spec §4, §8 (health rule), §9 (rendering). Pure functions only.

**Files:**
- Create: `crates/dat/src/peers.rs`
- Modify: `crates/dat/src/main.rs` (add `mod peers;` beside the other `mod` lines), `crates/dat/src/flow.rs:104-197` (`Ctx`)

**Interfaces:**
- Produces:
  ```rust
  // crate::peers
  #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
  pub struct Peer { pub repo: String, pub r#ref: String, pub sha: Option<String> }   // serializes as {"repo","ref","sha"}
  #[derive(Debug, Clone, PartialEq, Eq)]
  pub struct PeerArg { pub repo: String, pub r#ref: Option<String> }
  pub fn parse_arg(s: &str) -> anyhow::Result<PeerArg>;                     // "repo" | "repo@branch"
  pub fn parse_answer(a: &str) -> Option<anyhow::Result<Vec<PeerArg>>>;     // "peers: none" | "peers: a, b@x"; None when not a peers answer
  pub fn check_known(profile: &crate::profile::Profile, args: &[PeerArg]) -> anyhow::Result<()>;   // configured, compose stack, once, name rule (D7)
  pub fn validate(profile: &crate::profile::Profile, primary: &str, args: &[PeerArg]) -> anyhow::Result<()>; // check_known + != primary + primary has compose (when non-empty)
  pub fn candidates(profile: &crate::profile::Profile) -> Vec<String>;       // repos with a compose stack, sorted
  pub fn from_args(args: &[PeerArg]) -> Vec<Peer>;                           // ref = arg.ref or "", sha None
  pub fn worktree(root: &Path, repo: &str, key: &str) -> PathBuf;            // root/data/worktrees/peers/<repo>/<key>
  pub fn shas(peers: &[Peer]) -> BTreeMap<String, String>;                   // only peers with a sha
  pub fn moved_note(peers: &[Peer], green: &BTreeMap<String, String>) -> Option<String>;
  pub fn tested_with(peers: &[Peer], green: &BTreeMap<String, String>) -> String; // "" when no peers
  pub fn describe(peers: &[Peer]) -> String;                                 // "atlas @ master, pr @ default branch"
  pub fn down_service(ps: &str) -> anyhow::Result<Option<String>>;           // compose ps -a --format json
  pub fn short(sha: &str) -> &str;                                           // first 12 chars
  ```
  `Ctx` (flow.rs) gains, all `#[serde(default, skip_serializing_if = …)]`:
  ```rust
  /// Other repos' stacks this run brings up in its box (peer repos spec §4).
  pub peers: Vec<crate::peers::Peer>,
  /// Set by `--peer`/`--no-peers` or a `peers:` answer: the refiner no longer chooses them.
  pub peers_fixed: bool,
  /// Peer shas at the last all-green Green gate (spec §8, §9).
  pub peers_green: BTreeMap<String, String>,
  ```

- [ ] **Step 1: Write the failing tests** (in `peers.rs`'s own `#[cfg(test)] mod tests`)

```rust
    use super::*;
    use std::collections::BTreeMap;

    fn profile() -> crate::profile::Profile {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n",
            "atlas: {vcs: local, stack: {compose: docker-compose.yml, service: app}}\n\
             pr: {vcs: local, stack: {compose: c.yml, service: app}}\n\
             df: {vcs: local, stack: {dockerfile: Dockerfile}}\n\
             plain: {vcs: local}\n\
             Bad_Name: {vcs: local, stack: {compose: c.yml}}\n");
        crate::profile::load(tmp.path(), "t").unwrap()
    }

    #[test]
    fn args_and_answers_parse() {
        assert_eq!(parse_arg("pr").unwrap(), PeerArg { repo: "pr".into(), r#ref: None });
        assert_eq!(parse_arg("pr@feat/x").unwrap(), PeerArg { repo: "pr".into(), r#ref: Some("feat/x".into()) });
        for bad in ["", "@x", "pr@", "pr@-x", "pr@a b"] { assert!(parse_arg(bad).is_err(), "{bad:?}"); }
        assert!(parse_answer("approve").is_none());
        assert_eq!(parse_answer("peers: none").unwrap().unwrap(), vec![]);
        assert_eq!(parse_answer("Peers:  pr@x , atlas ").unwrap().unwrap(),
            vec![PeerArg { repo: "pr".into(), r#ref: Some("x".into()) }, PeerArg { repo: "atlas".into(), r#ref: None }]);
        assert!(parse_answer("peers: pr@").unwrap().is_err());
    }

    #[test]
    fn validation_names_what_is_wrong() {
        let p = profile();
        let a = |s: &str| parse_arg(s).unwrap();
        assert!(validate(&p, "atlas", &[a("pr")]).is_ok());
        assert!(validate(&p, "df", &[]).is_ok(), "no peers: nothing to check");
        for (primary, args, want) in [
            ("atlas", vec![a("nope")], "nope is not a configured repository"),
            ("atlas", vec![a("plain")], "plain has no compose `stack:`"),
            ("atlas", vec![a("df")], "df has no compose `stack:`"),
            ("atlas", vec![a("atlas")], "atlas is the run's own repository"),
            ("atlas", vec![a("pr"), a("pr@x")], "pr is listed twice"),
            ("df", vec![a("pr")], "df has no compose `stack:`, so it can't share networks with peers"),
            ("atlas", vec![a("Bad_Name")], "Bad_Name: peer names must be compose project names"),
        ] {
            let e = validate(&p, primary, &args).unwrap_err().to_string();
            assert!(e.contains(want), "{e}");
        }
        assert_eq!(candidates(&p), ["Bad_Name", "atlas", "pr"]);
    }

    #[test]
    fn notes_and_sections() {
        let peers = vec![Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("bbbbbbbbbbbbbbbbbbbb".into()) }];
        let green = BTreeMap::from([("pr".to_string(), "aaaaaaaaaaaaaaaaaaaa".to_string())]);
        assert_eq!(moved_note(&peers, &green).unwrap(), "pr moved aaaaaaaaaaaa→bbbbbbbbbbbb since the last green gate");
        assert_eq!(moved_note(&peers, &shas(&peers)), None);
        assert_eq!(moved_note(&peers, &BTreeMap::new()), None, "no green gate yet: nothing moved");
        assert_eq!(tested_with(&peers, &green), "### Tested with\n\n- pr @ master (aaaaaaaaaaaa)\n");
        assert_eq!(tested_with(&peers, &BTreeMap::new()), "### Tested with\n\n- pr @ master (bbbbbbbbbbbb)\n", "no green gate: current sha");
        assert_eq!(tested_with(&[], &green), "");
        assert_eq!(describe(&[Peer { repo: "atlas".into(), ..Default::default() }]), "atlas @ default branch");
        let old: crate::flow::Ctx = serde_json::from_str(r#"{"repo":"atlas"}"#).unwrap();
        assert!(old.peers.is_empty() && !old.peers_fixed && old.peers_green.is_empty(), "old records load as single-repo");
        let raw = serde_json::to_string(&crate::flow::Ctx::default()).unwrap();
        assert!(!raw.contains("peers"), "single-repo records don't change: {raw}");
        assert_eq!(serde_json::to_value(&peers[0]).unwrap()["ref"], "master");
    }

    #[test]
    fn a_restarting_or_failed_service_is_down() {
        let nd = "{\"Service\":\"app\",\"State\":\"running\",\"ExitCode\":0}\n{\"Service\":\"init\",\"State\":\"exited\",\"ExitCode\":0}\n";
        assert_eq!(down_service(nd).unwrap(), None, "a one-shot that exited 0 is fine");
        assert_eq!(down_service("{\"Service\":\"w\",\"State\":\"restarting\",\"ExitCode\":1}\n").unwrap().as_deref(), Some("w"));
        assert_eq!(down_service("[{\"Service\":\"w\",\"State\":\"exited\",\"ExitCode\":137}]").unwrap().as_deref(), Some("w"), "array form");
        assert_eq!(down_service("").unwrap(), None);
        assert!(down_service("garbage").is_err());
        assert_eq!(worktree(Path::new("/r"), "pr", "K-1"), PathBuf::from("/r/data/worktrees/peers/pr/K-1"));
    }
```

- [ ] **Step 2: Run** `cargo test -p dat --bin dat peers::` — compile errors.

- [ ] **Step 3: Implement** `peers.rs` (module doc: "Peer repos (spec 2026-11-11-peer-repos-design.md): the run-level model; the box side is `stack::Checkout`."):
- `parse_arg`: trim; split once on `@`; repo non-empty and not starting with `@`; branch, when present, checked with `crate::git::check_branch` (`git.rs:598`).
- `parse_answer`: `strip_prefix` of `peers:` case-insensitively (compare `a.trim().get(..6)` lowercased); rest trimmed; `none` (any case) → `Ok(vec![])`; else split on `,`, `parse_arg` each.
- `check_known`: per arg in order: configured (`profile.repos.get`) else `"{repo} is not a configured repository"`; compose stack (`stack.as_ref().and_then(|s| s.compose.as_ref())`) else `"{repo} has no compose `stack:`"`; name rule `^[a-z0-9][a-z0-9_-]*$` else `"{repo}: peer names must be compose project names (lowercase letters, digits, `-`, `_`)"`; duplicates `"{repo} is listed twice"`.
- `validate`: if `args` is empty → `Ok`. Primary has compose else `"{primary} has no compose `stack:`, so it can't share networks with peers"`; each `!= primary` else `"{repo} is the run's own repository"`; then `check_known`.
- `moved_note`: for each peer with a sha whose `green.get(repo)` is `Some(g)` and `g != sha`: `"{repo} moved {short(g)}→{short(sha)} since the last green gate"`; join several with `"; "`.
- `tested_with`: `"### Tested with\n\n"` + per peer `"- {repo} @ {ref} ({short(green sha or current sha)})\n"`; a peer with neither sha is listed as `(not checked out)`.
- `describe`: `"{repo} @ {ref}"`, ref empty → `default branch`.
- `down_service`: trimmed input empty → `Ok(None)`; starts with `[` → parse array; else parse each non-empty line; for each object `State == "restarting"` or (`State == "exited"` and `ExitCode != 0`) → `Some(Service)` (first one).
- Add the `Ctx` fields with `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, `#[serde(default, skip_serializing_if = "std::ops::Not::not")]`, `#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]`. Mark unused `peers.rs` items `#[allow(dead_code)] // used by Task N`.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat peers:: && cargo test -p dat --bin dat flow::` — pass.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(peers): the peer model, parsing and validation`.

**Done when:** `peers.rs` exists with the tested functions; `Ctx` round-trips old records unchanged.

---

### Task 4: peers in the box — mounts, files, setup order, overrides, cache, failures

Spec §6.1 (peer mounts/`files:`/`check_branch_ignores`), §6.3 (order, per-checkout override and cache, `DAT_CACHE`, peer failures). Peers now flow through the box layer.

**Files:**
- Modify: `crates/dat/src/stack.rs` (`PeerTarget`, `Target`, `checkouts`, `box_files`, `setup_box`), `crates/dat/src/executor.rs:86` (`GateSpec`), `:550` (`LocalExecutor::target`), `crates/dat/src/worker/remote.rs:1838` (`RemoteExecutor::gate` refuses peers), every `Target {` / `GateSpec {` literal (`grep -rn "Target {\|GateSpec {" crates/dat/src`), `crates/dat/src/main.rs:1080`, `crates/dat/src/gates.rs` tests, `crates/dat/src/flow.rs` `gate_spec` (pass `peers: vec![]`; Task 9 fills it).

**Interfaces:**
- Produces:
  ```rust
  // crate::stack
  #[derive(Debug, Clone, Serialize, Deserialize)]
  pub struct PeerTarget { pub repo_name: String, pub repo: Repo, pub wt: PathBuf }
  pub struct Target { /* … */ pub peers: Vec<PeerTarget> }
  // crate::executor::GateSpec
  #[serde(default, skip_serializing_if = "Vec::is_empty")] pub peers: Vec<crate::stack::PeerTarget>,
  ```
  `checkouts(t)` = `[primary] + t.peers.map(|p| Checkout::peer(&p.repo_name, &p.wt, compose stack of p.repo))`; a peer without a compose stack → `Err("peer {repo}: has no compose `stack:`")`.

- [ ] **Step 1: Write failing tests** (`stack.rs` tests)

```rust
    fn peered_target(root: &Path) -> Target {
        let peer: Repo = serde_yaml::from_str("vcs: local\negress: [registry.npmjs.org]\nstack: {compose: dc.yml, service: worker, memory: 2g, cpus: 2, cache: {worker: [/root/.npm]}, prepare: 'mkdir -p \"$DAT_CACHE/x\"'}").unwrap();
        Target { root: root.into(), key: "ATLAS-1".into(), repo_name: "atlas".into(), repo: compose_repo(), wt: PathBuf::from("/wt/ATLAS-1"),
            base_sha: None, boxes: Default::default(), managed: true, sink: noop_sink(), shipped: None,
            peers: vec![PeerTarget { repo_name: "pr".into(), repo: peer, wt: PathBuf::from("/r/data/worktrees/peers/pr/ATLAS-1") }] }
    }

    #[test]
    fn a_peer_gets_its_own_mount_project_override_and_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        assert_eq!(cs.len(), 2);
        let p = &cs[1];
        assert_eq!((p.mount.as_str(), p.project.as_deref(), p.override_path().as_str(), p.cache_root().as_str()),
            ("/peers/pr", Some("pr"), "/dat/override-pr.yml", "/var/lib/docker/dat-cache/pr"));
        assert_eq!(compose_sh(p, "dc.yml", "--progress plain", true, "build"),
            "docker compose -p 'pr' --progress plain -f 'dc.yml' -f /dat/override-pr.yml build");
        assert_eq!(exec_args("ATLAS-1", p, "ls", "g", None)[..12],
            ["exec", "-w", "/peers/pr", "dat-box-ATLAS-1", "docker", "compose", "-p", "pr", "-f", "dc.yml", "-f", "/dat/override-pr.yml"]);
        assert_eq!(restart_args("ATLAS-1", p).unwrap().last().unwrap(), "worker");
        let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Open, &p.stack.cache, &p.cache_root())).unwrap();
        assert_eq!(y["services"]["worker"]["volumes"][0], "/var/lib/docker/dat-cache/pr/worker/0:/root/.npm");
        assert_eq!(in_box_args("ATLAS-1", "/peers/pr", &[("DAT_CACHE".into(), p.cache_root())], "true"),
            ["exec", "-e", "DAT_CACHE=/var/lib/docker/dat-cache/pr", "-w", "/peers/pr", "dat-box-ATLAS-1", "sh", "-c", "true"]);
        assert_eq!(sweep_script(1, 2, &["/work", "/peers/pr"]),
            "find /work /peers/pr -xdev ! -user 1 -exec chown -h 1:2 {} + ; find /work /peers/pr -xdev -perm /6000 -exec chmod u-s,g-s {} + ; true");
    }

    #[test]
    fn box_run_args_mount_each_peer_and_its_files_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let t = peered_target(tmp.path());
        let cs = checkouts(&t).unwrap();
        let files = vec![vec![(PathBuf::from("/src/.env"), ".env".to_string())], vec![(PathBuf::from("/psrc/.env"), ".env".to_string())]];
        let spec = BoxSpec { key: "ATLAS-1", repo_name: "atlas", stack: t.repo.stack.as_ref().unwrap(), memory: 1 << 30, checkouts: &cs,
            volume: "dat-boxcache-atlas-0", proxy_key: None, box_dir: Path::new("/root/data/boxes/ATLAS-1"), files: &files, managed: true, storage_driver: None };
        let a = box_run_args(&spec).join(" ");
        let at = |s: &str| a.find(s).unwrap_or_else(|| panic!("missing {s:?} in {a}"));
        assert!(at("-v /wt/ATLAS-1:/work ") < at("-v dat-boxcache-atlas-0:/var/lib/docker ") && at("-v /src/.env:/work/.env:ro") < at("-v /r/data/worktrees/peers/pr/ATLAS-1:/peers/pr ")
            && at("-v /r/data/worktrees/peers/pr/ATLAS-1:/peers/pr ") < at("-v /psrc/.env:/peers/pr/.env:ro") && at("-v /psrc/.env:/peers/pr/.env:ro") < at("-v /root/data/boxes/ATLAS-1:/dat:ro"), "{a}");
    }

    #[test]
    fn a_failing_peer_step_is_a_box_failure_naming_the_peer() {
        let c = Checkout::peer("pr", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
        let e = peer_setup_err(&c, Step::ComposeUp.fail(anyhow::anyhow!("compose up failed:\nport is already allocated")));
        let SetupErr::Infra(e) = e else { panic!("a peer's failure escalates, never reaches the implementer") };
        assert_eq!(format!("{e:#}"), "peer pr: compose up failed:\nport is already allocated");
        let primary = Checkout::primary("atlas", Path::new("/w"), compose_repo().stack.as_ref().unwrap());
        assert!(matches!(peer_setup_err(&primary, Step::ComposeUp.fail(anyhow::anyhow!("x"))), SetupErr::Gate(_)), "the primary's stays branch-caused");
    }
```

Add `peers: vec![]` to every other `Target { … }` literal in tests. In `executor.rs` tests (or `worker/remote.rs` tests next to other `gate` tests) add:

```rust
    #[test]
    fn gate_specs_without_peers_serialize_as_before() {
        let v = serde_json::to_value(GateSpec { peers: vec![], ..test_gate_spec() }).unwrap();
        assert!(v.get("peers").is_none(), "{v}");
    }
```
(use whatever `GateSpec` constructor the nearby tests use; if none exists, build one literally).

- [ ] **Step 2: Run** `cargo test -p dat --bin dat stack::tests::a_peer stack::tests::box_run_args_mount stack::tests::a_failing_peer` — compile errors.

- [ ] **Step 3: Implement**
- `PeerTarget`, `Target.peers`, `GateSpec.peers`; `LocalExecutor::target` copies `spec.peers`. `RemoteExecutor::gate` (and `open_shell` path if it builds a target for a worker): `ensure!(spec.peers.is_empty(), "peers run only on this machine (peer repos spec §3)")` before sending.
- `checkouts(t)` as in Interfaces; remove `#[allow(dead_code)]` from `Checkout::peer`.
- `box_files(t, cs)`: for `i >= 1`, the peer's files: `match p.repo.source_path() { Some(src) => resolve_files(&src, &c.wt, &c.stack)?, None if c.stack.patterns().is_empty() => vec![], None => bail!("peer {}: `files:` needs the repository's `source` checkout", c.repo) }` (this runs `check_branch_ignores` against the peer worktree, spec §6.1). Errors from a peer are prefixed `peer {repo}: `.
- `write_box_files`: `placeholders-<repo>.json` for each peer with its rels.
- `fn peer_setup_err(c: &Checkout, e: SetupErr) -> SetupErr`: primary → `e` unchanged; peer → `SetupErr::Infra(anyhow!("peer {}: {:#}", c.repo, inner))` for both variants.
- `setup_box`: every per-checkout step result goes through `peer_setup_err(c, …)`. Phase order stays: dockerd/uplink/reset; preload all (primary first, then `t.peers` order); one prune; build all (config for all first, then each override, then each build); prepare all (`in_box_at(key, &c.mount, &[("DAT_CACHE".into(), c.cache_root())], prepare, …)` — the primary too, D10); up all. Write a test-only comment pointing to spec §6.3 ("all prepares before any up").
- Update `main.rs:1080` (`peers: vec![]`; Task 15 adds the flag), `gates.rs` tests, `flow.rs` `gate_spec` (`peers: vec![]`).

- [ ] **Step 4: Run** `cargo test -p dat --bin dat stack:: && cargo test -p dat --bin dat executor:: && cargo test -p dat --bin dat worker:: && cargo test -p dat --bin dat gates::` — pass. With Sysbox: `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests` — pass (single-repo unchanged).

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(stack): peer checkouts in the box, set up after the primary`.

**Done when:** a `Target` with peers yields peer mounts, overrides, cache roots, `DAT_CACHE`, `:ro` files at `/peers/<repo>/<rel>` and peer-named Infra failures; single-repo tests unchanged; worker gates refuse peers.

---

### Task 5: resources, network, secrets, state, reuse and teardown with peers

Spec §6.2, §6.4, §6.6.

**Files:**
- Modify: `crates/dat/src/stack.rs` (`BoxSpec`, `box_run_args`, `ensure`, `admit` caller, `allowlist`, `write_box_files`, `compose_services`, `override_yaml`, `setup_box`, `State`, `write_state`, `read_state`, `reuse_decision`, `sweep_roots`, `teardown_locked`, `box_secrets`/`mounted.json`)

**Interfaces:**
- Produces:
  ```rust
  pub struct BoxSpec<'a> { /* … */ pub cpus: f64 }            // replaces reading stack.cpus
  pub fn box_resources(cs: &[Checkout]) -> Result<(u64, f64)>; // summed memory bytes, summed cpus
  pub fn allowlist(repos: &[&Repo]) -> Vec<String>;            // union, deduped, order kept
  #[derive(Debug, Clone, PartialEq, Default)]
  pub struct ComposeInfo { pub services: Vec<String>, pub built: Vec<String>, pub names: Vec<String> }
  pub fn compose_services(json: &str) -> Result<ComposeInfo>;  // names = services + network aliases + container_names, deduped
  pub fn override_yaml(services, built, network, cache, cache_root, no_proxy_names: &[String]) -> String;
  #[derive(Debug, Clone, PartialEq)] struct StatePeer { repo: String, wt: String, sha: Option<String> }
  struct State { wt, proxy_key, managed, peers: Vec<StatePeer> }
  fn reuse_decision(running: bool, ready: bool, owner: &str, wt: &Path, same_network: bool, same_peers: bool) -> Reuse;
  ```

- [ ] **Step 1: Write failing tests**

```rust
    #[test]
    fn a_peered_box_sums_memory_and_cpus() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        let (mem, cpus) = box_resources(&cs).unwrap();
        let primary = crate::profile::parse_bytes(&compose_repo().stack.unwrap().memory).unwrap();
        assert_eq!((mem, cpus), (primary + (2 << 30), 8.0 + 2.0));
        assert_eq!(box_resources(&cs[..1]).unwrap(), (primary, 8.0), "one checkout: the stack's own");
    }

    #[test]
    fn no_proxy_lists_services_aliases_and_container_names_of_every_project() {
        let json = r#"{"services":{"rabbit":{"container_name":"atlas-rabbit","networks":{"intranet":{"aliases":["mq"]},"default":null}},"app":{"build":{}}}}"#;
        let i = compose_services(json).unwrap();
        assert_eq!(i.services, ["app", "rabbit"]);
        assert_eq!(i.built, ["app"]);
        assert_eq!(i.names, ["app", "rabbit", "atlas-rabbit", "mq"]);
        let names = vec!["app".to_string(), "rabbit".into(), "atlas-rabbit".into(), "worker".into()];
        let y: serde_yaml::Value = serde_yaml::from_str(&override_yaml(&["worker".into()], &[], NetworkMode::Proxy, &BTreeMap::new(), CACHE_DIR, &names)).unwrap();
        assert_eq!(y["services"]["worker"]["environment"]["NO_PROXY"], "localhost,127.0.0.1,app,rabbit,atlas-rabbit,worker");
        let a = allowlist(&[&compose_repo(), &peered_target(Path::new("/r")).peers[0].repo]);
        assert!(a.iter().any(|h| h == "repo.packagist.org") && a.iter().any(|h| h == "registry.npmjs.org"));
        assert_eq!(a.iter().filter(|h| *h == "registry-1.docker.io").count(), 1, "deduped: {a:?}");
    }

    #[test]
    fn a_box_is_reused_only_with_the_same_peers() {
        let wt = Path::new("/wt/K-1");
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, true, true), Reuse::Yes);
        assert_eq!(reuse_decision(true, true, "/wt/K-1", wt, true, false), Reuse::Rebuild, "peers added or removed");
    }

    #[test]
    fn state_json_records_peers_only_when_there_are_any() {
        let dir = tempfile::tempdir().unwrap();
        let s = State { wt: "/w".into(), proxy_key: None, managed: true,
            peers: vec![StatePeer { repo: "pr".into(), wt: "/r/data/worktrees/peers/pr/K".into(), sha: Some("abc".into()) }] };
        write_state(dir.path(), &s).unwrap();
        assert_eq!(read_state(dir.path()), Some(s));
        write_state(dir.path(), &State { wt: "/w".into(), proxy_key: None, managed: true, peers: vec![] }).unwrap();
        assert!(!std::fs::read_to_string(dir.path().join("state.json")).unwrap().contains("peers"));
        let root = tempfile::tempdir().unwrap();
        let bd = root.path().join("data/boxes/K");
        std::fs::create_dir_all(&bd).unwrap();
        write_state(&bd, &State { wt: "/w".into(), proxy_key: None, managed: true,
            peers: vec![StatePeer { repo: "pr".into(), wt: "/p".into(), sha: None }] }).unwrap();
        assert_eq!(sweep_roots(root.path(), "K"), ["/work", "/peers/pr"]);
    }
```

Update the existing tests that call `compose_services(json)`, `override_yaml(…)` (pass `services` as `no_proxy_names` for the old cases, same literals), `allowlist(&repo)` (→ `allowlist(&[&repo])`), `reuse_decision(…)` (add `true`), `State { … }` literals (add `peers: vec![]`), `BoxSpec { … }` (add `cpus: 8.0`).

- [ ] **Step 2: Run** `cargo test -p dat --bin dat stack::` — compile errors / failures in the new tests.

- [ ] **Step 3: Implement**
- `box_resources`: sum `parse_bytes(&c.stack.memory)` and `c.stack.cpus`. `ensure` uses it for `admit(&list()?, &t.repo_name, stack, memory, &limits)` (primary's `max_boxes` and volume, spec §6.4) and `BoxSpec { memory, cpus, … }`; `box_run_args` uses `s.cpus`.
- `allowlist(repos)`: today's chain for each repo, deduped keeping first occurrence; `write_box_files` takes `repos: &[&Repo]` (primary then peers).
- `compose_services(json)`: services sorted as `serde_json` map keys today; `names` = services, then for each service in that order its `container_name` (if string) and every `networks.*.aliases[*]`, deduped.
- `setup_box` build phase: run `config` for all checkouts first and collect `ComposeInfo`s; `let names = union of every info.names`; then write each checkout's override with `override_yaml(&info.services, &info.built, uplink.network(), &c.stack.cache, &c.cache_root(), &names)`; in proxy mode write `docker-config.json` once with `no_proxy(&names)` and run `COPY_CONFIG`; then build each. The `stack.cache` service check stays per checkout (error prefixed by `peer_setup_err`).
- `State.peers` + JSON key `"peers": [{"repo","wt","sha"}]` written only when non-empty; `read_state` tolerates its absence. `ensure` writes it from `t.peers` (sha unknown here: `None`; Task 6's refresh writes shas).
- `reuse_decision(…, same_peers)`: `(true, true) if same_network && same_peers => Yes`, else `Rebuild` for that arm. `ensure` computes `same_peers` = state's `(repo, wt)` list equals `t.peers`' `(repo_name, wt)` list (order-sensitive).
- `sweep_roots(root, key)`: `["/work"]` + `"/peers/<repo>"` for each `read_state` peer.
- `teardown_locked`: after the primary's `verify_worktree`, call it for each state peer (`wt`, `dir.join(format!("placeholders-{repo}.json"))`). An error names the peer worktree.
- `mounted.json` already holds all files (Task 2); add a test assertion in `redaction_covers_what_a_reused_box_mounted` style if cheap — `box_secrets` reads every checkout's files (spec §6.2): add one assertion to `a_peer_gets_its_own_…` or a new test using a temp source with a mapped `{path, from}` file for the peer (`files: [{path: .env, from: <tmp file 0600>}]`) and check `box_secrets(&t)` contains its value.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat stack:: && cargo test -p dat --bin dat boxshell::` — pass. With Sysbox: `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests` — pass.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(stack): peered boxes sum resources, share NO_PROXY and record their peers`.

**Done when:** the four new tests pass, old literals unchanged except where D11 adds names, teardown verifies every peer worktree recorded in `state.json`.

---

### Task 6: peer worktrees, health check and refresh in the box

Spec §6.1 (worktree location), §6.5 (the in-box half of a refresh), §8 (health check before each gate).

**Files:**
- Modify: `crates/dat/src/git.rs:25-28` (`dat_worktree`), `crates/dat/src/stack.rs` (`exec_timeout`, new `check_peers`, new `refresh_peer`), `crates/dat/src/executor.rs` (trait `Executor::refresh_peer`, `LocalExecutor` impl, `LocalExecutor::forget` removes peer worktrees), every place that lists `data/worktrees/*` as run keys (skip `peers`, see D3), `crates/dat/src/flow.rs` (the `Recording` test executor gets `refresh_peer`)

**Interfaces:**
- Produces:
  ```rust
  // crate::stack
  async fn check_peers(t: &Target) -> Result<()>;   // spec §8; Err("peer <repo>: <service> is down")
  pub async fn refresh_peer(t: &Target, repo: &str, sha: &str) -> Result<()>;
  // crate::executor::Executor (default method)
  fn refresh_peer<'a>(&'a self, spec: &'a GateSpec, repo: &'a str, sha: &'a str, sink: stack::Sink) -> BoxFut<'a, ()> {
      Box::pin(async { anyhow::bail!("peers run only on this machine (peer repos spec §3)") })
  }
  // crate::peers
  pub fn stale_worktrees(root: &Path, key: &str, keep: &[String]) -> Vec<PathBuf>; // data/worktrees/peers/*/<key> whose repo isn't in keep
  ```

- [ ] **Step 1: Write failing tests**

`git.rs` tests:
```rust
    #[test]
    fn peer_worktrees_are_dat_worktrees() {
        assert!(dat_worktree(Path::new("/r/data/worktrees/peers/pr/K-1")));
        assert!(!dat_worktree(Path::new("/r/data/elsewhere/pr/K-1")));
    }
```

`peers.rs` tests:
```rust
    #[test]
    fn stale_peer_worktrees_are_the_ones_no_longer_wanted() {
        let tmp = tempfile::tempdir().unwrap();
        for (repo, key) in [("pr", "K-1"), ("atlas", "K-1"), ("pr", "K-2")] {
            std::fs::create_dir_all(worktree(tmp.path(), repo, key)).unwrap();
        }
        assert_eq!(stale_worktrees(tmp.path(), "K-1", &["pr".into()]), vec![worktree(tmp.path(), "atlas", "K-1")]);
        assert!(stale_worktrees(tmp.path(), "K-9", &[]).is_empty());
    }
```

`stack.rs` tests — the refresh's in-box commands as a pure plan:
```rust
    #[test]
    fn a_peer_refresh_stops_sweeps_rebuilds_and_recreates() {
        let tmp = tempfile::tempdir().unwrap();
        let cs = checkouts(&peered_target(tmp.path())).unwrap();
        let p = &cs[1];
        assert_eq!(refresh_steps(p, "dc.yml"), [
            "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml stop".to_string(),
            "docker compose -p 'pr' --progress plain -f 'dc.yml' -f /dat/override-pr.yml build".into(),
            "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml up -d --force-recreate".into(),
        ]);
        assert_eq!(peer_ps(p, "dc.yml"), "docker compose -p 'pr' -f 'dc.yml' -f /dat/override-pr.yml ps -a --format json");
    }
```

`executor.rs` (or `worker/testing.rs`) test: a worker executor refuses `refresh_peer`:
```rust
    #[tokio::test]
    async fn only_this_machine_refreshes_peers() {
        let e = crate::worker::testing::FakeExecutor.refresh_peer(&spec_for_test(), "pr", "abc", crate::stack::noop_sink()).await.unwrap_err();
        assert!(e.to_string().contains("peers run only on this machine"), "{e}");
    }
```
(`spec_for_test()`: any `GateSpec` literal; reuse a nearby helper if one exists.)

- [ ] **Step 2: Run** the four tests — compile errors.

- [ ] **Step 3: Implement**
- `git::dat_worktree`: also `p.parent().is_some_and(|r| r.parent().is_some_and(|d| d.ends_with("data/worktrees/peers")))` for `data/worktrees/peers/<repo>/<key>`.
- `peers::stale_worktrees`: read `root/data/worktrees/peers/*`, keep dirs whose `<repo>/<key>` exists and `repo` not in `keep`; sorted.
- `stack::refresh_steps(c, compose) -> [String; 3]` and `peer_ps(c, compose) -> String` (pure, via `compose_sh`).
- `check_peers(t)`: for each peer checkout: `in_box_at(key, &c.mount, &[], &peer_ps(c, compose), 60 s)`; `peers::down_service(out)`; if down → `compose_sh(c, compose, "", true, "up -d")` once, look again; still down → `bail!("peer {}: {} is down", c.repo, svc)`. Failures of `ps` itself: `bail!("peer {}: compose ps failed: {}", …)` (scrubbed). Call it in `exec_timeout` right after `ensure(t)` returned `None` (an `Err` here escalates; it never becomes a `GateResult`).
- `refresh_peer(t, repo, sha)`: take the key lock; find the checkout (`bail!("peer {repo}: not part of this run")` if absent); if the box runs and is `ready`: run `refresh_steps[0]` (stop) in `/peers/<repo>`, then `in_box_at(key, "/", &[], &sweep_script(uid, gid, &[&c.mount]), …)`; then on the host `crate::git::prepare_detached(&source, &c.wt, sha)` (it does `checkout -q -f --detach` + `clean -qfd`, `git.rs:467`), where `source = git::common_dir(&p.repo.source_path()…)`; then, if the box runs, `refresh_steps[1]` and `[2]`, and update that peer's `sha` in `state.json` (`read_state` → modify → `write_state`). Every failure: `anyhow!("peer {repo}: {step} failed: {out}")`, scrubbed with `scrub(root, key, …)`. If the box doesn't run: only the host checkout.
- `Executor::refresh_peer` default method as in Interfaces; `LocalExecutor` overrides: `stack::refresh_peer(&self.target(spec, sink)?, repo, sha)`. The flow-test `Recording` executor records `"refresh_peer {repo} {sha}"` and returns `Ok(())`.
- `LocalExecutor::forget(key)`: after `git::remove_worktree(&wt)`, remove every `peers::stale_worktrees(&self.root, key, &[])` with `git::remove_worktree`.
- `ensure` (`stack.rs`): the `mount_ok` loop already covers peer parents (Task 2); make the message use the failing dir.
- Doctor (`settings.rs`): no change (peer worktrees share the `data/worktrees` mount). Instead: grep every place that lists `data/worktrees/*` entries as run keys (e.g. `rg -n 'data/worktrees|"worktrees"' crates/dat/src`) and make each skip `peers` like `chat`; one test per place; reserve the key `peers` next to `chat` (git.rs:20-21) with a test.

- [ ] **Step 4: Real-box test (Sysbox-gated).** Add `peered_box_sets_up_in_order_refreshes_and_restarts` next to `proxy_box_runs_compose_gates_isolated_and_cleans_up` (`stack.rs:~2941`), gated the same way (`if !box_tests_enabled() { return; }`), built like it (temp root, `git init` repos, a key lock), with two compose repos in temp dirs:
  - peer `pr`: `prepare: docker network create e2epeer >/dev/null 2>&1 || true`; service `echo` (`image: busybox`, `command: sh -c 'while true; do echo pong | nc -l -p 7000; done'`, networks `default` and `e2epeer` with alias `peer-echo`; `e2epeer: {external: true}`);
  - primary: service `app` (`image: busybox`, `command: sleep infinity`) on external network `e2epeer`, no `prepare`;
  - assert: `exec(&t, "t", "nc peer-echo 7000 </dev/null | grep -q pong")` is `ok` (the network exists only because the peer's prepare ran before the primary's up, spec §6.3);
  - `state.json` lists the peer; `stop_box` then the next `exec` succeeds again (`start_stopped` brought both projects back, spec §6.6);
  - commit a change to the peer repo, `refresh_peer(&t, "pr", &new_sha)`, and the peer worktree's HEAD is `new_sha` and the next gate passes;
  - health: `in_box(key, "docker kill $(docker ps -q --filter label=com.docker.compose.service=echo)", …)` (the service exits non-zero), then `check_peers(&t)` is `Ok` (it ran `up -d` once) and the next gate passes;
  - `teardown(&root, key)` leaves both worktrees host-clean.
  Run: `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests::peered_box` (skip with a note when Sysbox is missing).

- [ ] **Step 5: Run** `cargo test -p dat --bin dat git:: && cargo test -p dat --bin dat peers:: && cargo test -p dat --bin dat stack:: && cargo test -p dat --bin dat executor:: && cargo test -p dat --bin dat settings::` — pass.

- [ ] **Step 6: Clippy diff.**  **Step 7: Commit** — `feat(stack): peer health before gates and in-box peer refresh`.

**Done when:** `refresh_peer` and `check_peers` exist and are wired; worker executors refuse refreshes; `forget` removes peer worktrees; code listing `data/worktrees/*` as run keys skips `peers` (one test each).

---

### Task 7: `dat start --peer/--no-peers` and host selection

Spec §4 (start options), §5 (host).

**Files:**
- Modify: `crates/dat/src/main.rs:142-155` (`Cmd::Start`), `:1150-1163` (handler); `crates/dat/src/flow.rs:405-428` (`enqueue_with_package`), `:1815-1846` (`resolve_host`); every `enqueue_with_package` caller (`grep -rn enqueue_with_package crates`: `main.rs` ×3, `flow.rs`, `packages.rs:205`); `crates/dat/src/peers.rs` (`check_host`)

**Interfaces:**
- Consumes: `peers::{parse_arg, check_known, from_args, PeerArg}`.
- Produces:
  ```rust
  pub fn enqueue_with_package(c, issue, via, package, instructions, choice: &HostChoice, peers: Option<Vec<crate::peers::PeerArg>>) -> Result<()>;
  // None: the refiner chooses. Some(v): fixed (v empty = --no-peers).
  pub fn check_host(choice: &crate::host::HostChoice, peers: &[PeerArg]) -> anyhow::Result<()>; // in crate::peers
  ```

- [ ] **Step 1: Write failing tests**

`main.rs` tests:
```rust
    #[test]
    fn start_takes_peers_or_no_peers() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--peer", "atlas@feat/x"]).unwrap();
        let Cmd::Start { peer, no_peers, .. } = cli.cmd else { panic!() };
        assert_eq!((peer, no_peers), (vec!["pr".to_string(), "atlas@feat/x".into()], false));
        assert!(Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--no-peers"]).is_err());
    }
```

`peers.rs` tests:
```rust
    #[test]
    fn peers_refuse_an_explicit_worker() {
        use crate::host::{Host, HostChoice};
        let pr = vec![parse_arg("pr").unwrap()];
        let e = check_host(&HostChoice::Explicit(Host::Worker("desk".into())), &pr).unwrap_err().to_string();
        assert!(e.contains("peers run only on this machine") && e.contains("--on desk"), "{e}");
        assert!(check_host(&HostChoice::Explicit(Host::Local), &pr).is_ok());
        assert!(check_host(&HostChoice::Default, &pr).is_ok());
        assert!(check_host(&HostChoice::Explicit(Host::Worker("desk".into())), &[]).is_ok());
    }
```

`flow.rs` tests:
```rust
    #[test]
    fn a_start_with_peers_fixes_them_in_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let issue = Issue { key: "P-1".into(), summary: "s".into(), ..Default::default() };
        enqueue_with_package(&conn, &issue, "manual", None, None, &HostChoice::Default, Some(vec![crate::peers::parse_arg("pr@x").unwrap()])).unwrap();
        let ctx: Ctx = serde_json::from_str(&conn.query_row("SELECT ctx FROM issues WHERE key='P-1'", [], |r| r.get::<_, String>(0)).unwrap()).unwrap();
        assert!(ctx.peers_fixed);
        assert_eq!(ctx.peers, vec![crate::peers::Peer { repo: "pr".into(), r#ref: "x".into(), sha: None }]);
    }

    #[test]
    fn a_peered_run_whose_default_is_a_worker_stays_here() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "run_on: desk\nworkers:\n  desk: {root: /unused, command: ['true']}\n",
            "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
        app.db(|c| { c.execute("INSERT INTO issues (key, state, content_hash, ctx, created_at, updated_at) VALUES ('P-2','PLANNING','h','{}',0,0)", [])?; Ok(()) }).unwrap();
        let mut ctx = Ctx { repo: Some("atlas".into()), peers: vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }], ..Default::default() };
        app.resolve_host("P-2", &mut ctx).unwrap();
        assert_eq!(ctx.host, Some(Host::Local));
        let reason: String = app.db(|c| Ok(c.query_row("SELECT json_extract(json,'$.reason') FROM events WHERE kind='placed'", [], |r| r.get(0))?)).unwrap();
        assert_eq!(reason, "peers run on this machine");
    }
```
(Adjust the `issues` insert to the real schema if a column differs — copy an existing test's insert.)

- [ ] **Step 2: Run** the three filters — compile errors.

- [ ] **Step 3: Implement**
- `Cmd::Start`: `/// Bring another repo's stack up in this run's box (`<repo>` or `<repo>@<branch>`); repeatable. Overrides the refiner's choice.` `#[arg(long = "peer")] peer: Vec<String>`; `/// No peers, whatever the refiner says.` `#[arg(long, conflicts_with = "peer")] no_peers: bool`.
- Handler: `let peers = if no_peers { Some(vec![]) } else if peer.is_empty() { None } else { Some(peer.iter().map(|s| peers::parse_arg(s)).collect::<Result<Vec<_>>>()?) };` then `if let Some(p) = &peers { peers::check_known(&profile, p)?; peers::check_host(&choice, p)?; }`; pass `peers` to `enqueue_with_package`. After the start line, when peers are given and the profile default for an unknown repo is a worker, print "peers run on this machine" is not needed (placement prints later).
- `check_host`: `Explicit(Worker(w))` with non-empty peers → `bail!("peers run only on this machine (peer repos spec §3): drop --on {w}, or start with --no-peers")`.
- `enqueue_with_package(…, peers)`: `ctx.peers = peers.as_deref().map(peers::from_args).unwrap_or_default(); ctx.peers_fixed = peers.is_some();`. Other callers pass `None`.
- `resolve_host`: after computing `(host, reason)`, if `!ctx.peers.is_empty() && host.worker().is_some()` → `(Host::Local, "peers run on this machine")` and skip the worker checks.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat tests::start_takes_peers && cargo test -p dat --bin dat peers:: && cargo test -p dat --bin dat flow:: && cargo test -p dat --bin dat packages::` — pass.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(start): --peer and --no-peers; peered runs stay on this machine`.

**Done when:** the CLI stores fixed peers, refuses `--on <worker>` with peers, and a peered run whose default is a worker is placed locally with that reason.

---

### Task 8: the refiner chooses peers; `peers:` answers; plan review

Spec §4 (choosing peers, validation at triage, big ticket). Decisions D1, D8, D9.

**Files:**
- Modify: `prompts/refiner.md`, `schemas/refiner.json`, `crates/dat/src/flow.rs` (`triage` ~1593, `waiting_for_me` ~1545, `planning` ~1743-1775), `crates/dat/src/peers.rs` (`from_refiner`)

**Interfaces:**
- Consumes: Task 3/7 functions; `Ctx.peers`, `peers_fixed`.
- Produces:
  ```rust
  // crate::peers
  pub struct Chosen { pub peers: Vec<Peer>, pub dropped: Vec<(String, String)>, pub question: Option<String> }
  pub fn from_refiner(profile: &Profile, primary: &str, payload_peers: &serde_json::Value, current: &[Peer], fixed: bool, choice: &crate::host::HostChoice) -> Chosen;
  ```

- [ ] **Step 1: Write failing tests** (`peers.rs`)

```rust
    #[test]
    fn the_refiners_pick_is_filtered_and_a_fixed_set_wins() {
        use crate::host::{Host, HostChoice};
        let p = profile();
        let pick = serde_json::json!([{"repo": "pr", "ref": "feat/x"}, {"repo": "plain"}, {"repo": "atlas"}]);
        let c = from_refiner(&p, "atlas", &pick, &[], false, &HostChoice::Default);
        assert_eq!(c.peers, vec![Peer { repo: "pr".into(), r#ref: "feat/x".into(), sha: None }]);
        assert_eq!(c.dropped.iter().map(|(r, _)| r.as_str()).collect::<Vec<_>>(), ["plain", "atlas"]);
        assert!(c.question.is_none());
        let fixed = vec![Peer { repo: "pr".into(), ..Default::default() }];
        assert_eq!(from_refiner(&p, "atlas", &pick, &fixed, true, &HostChoice::Default).peers, fixed, "a fixed set ignores the refiner");
        let bad = vec![Peer { repo: "plain".into(), ..Default::default() }];
        let q = from_refiner(&p, "atlas", &serde_json::json!([]), &bad, true, &HostChoice::Default).question.unwrap();
        assert!(q.contains("plain has no compose `stack:`") && q.contains("peers:"), "{q}");
        let q = from_refiner(&p, "atlas", &pick, &[], false, &HostChoice::Explicit(Host::Worker("desk".into()))).question.unwrap();
        assert!(q.contains("peers run only on this machine") && q.contains("peers: none") && q.contains("--on local"), "{q}");
        assert!(from_refiner(&p, "atlas", &serde_json::Value::Null, &[], false, &HostChoice::Default).peers.is_empty());
    }
```

`flow.rs` tests — the answer path through `waiting_for_me` (the inbox pattern of the test around `flow.rs:4102`). This needs `App.local` (D14): add the field here as described in Task 9 Step 3, first bullet, and say so in the commit; also make the `Recording` executor record `"teardown {k}"` in its `teardown`.
```rust
    #[tokio::test]
    async fn a_peers_answer_at_plan_review_replans_with_the_new_peers() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), "{}\n",
            "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let mut app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
        let rec = Arc::new(Recording(Mutex::new(vec![])));
        app.local = Some(rec.clone());
        let card = app.inbox_add("P-3", "plan_review", "plan", json!({})).unwrap();
        app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='peers: none' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
        let mut ctx = Ctx { repo: Some("atlas".into()), worktree: Some(tmp.path().join("wt")), baseline_ok: Some(true), inbox: Some(card),
            host: Some(Host::Local), peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("a".repeat(40)) }],
            ..Default::default() };
        let next = app.waiting_for_me("P-3", IssueState::PlanReview, &mut ctx).await.unwrap();
        assert_eq!(next, IssueState::Planning);
        assert!(ctx.peers.is_empty() && ctx.peers_fixed && ctx.baseline_ok.is_none() && ctx.peers_green.is_empty());
        assert!(ctx.feedback.last().unwrap().contains("Requester changed the peers to: none"), "{:?}", ctx.feedback);
        assert!(rec.0.lock().unwrap().iter().any(|c| c == "teardown P-3"), "the old box (with the old peers) goes");

        let card = app.inbox_add("P-3", "plan_review", "plan", json!({})).unwrap();
        app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='peers: atlas' WHERE id=?1", [&card])?; Ok(()) }).unwrap();
        ctx.inbox = Some(card);
        let e = app.waiting_for_me("P-3", IssueState::PlanReview, &mut ctx).await.unwrap_err().to_string();
        assert!(e.contains("atlas is the run's own repository"), "{e}");
    }
```

- [ ] **Step 2: Run** `cargo test -p dat --bin dat peers:: flow::tests::a_peers_answer` — fails.

- [ ] **Step 3: Implement**
- `prompts/refiner.md`: input line "`peer_repos` (repos with a compose stack that can run beside the chosen repo)"; output bullet: "`peers`: other repos from `peer_repos` whose running stack the work needs to be tested against (e.g. a consumer of the queue this change writes to), each `{repo, ref?}` (`ref` only when the issue names a branch). Empty when the ticket needs no other repo running. Never the chosen `repo`." 
- `schemas/refiner.json`: in `payload.properties`, `"peers": {"type": "array", "items": {"type": "object", "properties": {"repo": {"type": "string"}, "ref": {"type": "string"}}, "required": ["repo"]}}` (not required).
- `from_refiner`: if `fixed` → `peers = current.to_vec()`, `question = validate(primary, args of current).err().map(|e| format!("{e}. Answer `peers: <repo>[@<branch>], …` or `peers: none`."))`. Else parse `payload_peers` (array of objects with string `repo`, optional `ref`), validate each entry alone against `primary` plus duplicates, collecting `dropped`; if the primary has no compose stack and some survive, drop all with that reason. Then if `choice` is `Explicit(Worker(w))` and `peers` non-empty → `question = Some(format!("This ticket needs {} running beside it; peers run only on this machine. Answer `peers: none` to run on {w} without them, or stop and restart with `--on local`.", describe(&peers)))`.
- `triage`: `input["peer_repos"] = json!(peers::candidates(&self.profile))`. After `switch_repo`, if `ctx.repo` is `Some(primary)`: `let ch = peers::from_refiner(&self.profile, &primary, &p["peers"], &ctx.peers, ctx.peers_fixed, &ctx.host_choice);` emit `peers_dropped {repo, why}` per dropped; `ctx.peers = ch.peers`; if `ch.question` is `Some(q)` → push `q` into `questions` and do not return `Planning` (fall through to NEEDS_INFO). Emit `peers {list}` event when the set is non-empty.
- `waiting_for_me`: at the top (after `let a = answer.trim();`), `if matches!(state, NeedsInfo | PlanReview | Escalated) { if let Some(parsed) = peers::parse_answer(a) { return self.answer_peers(key, state, ctx, parsed?).await; } }` — `waiting_for_me` is sync today; make the new helper sync too by recording the teardown as work for the next step: set `ctx.peers`, `peers_fixed = true`, `peers_green.clear()`, `baseline_ok = None`, and for every old peer with a sha mark the box stale by calling `self.executor(ctx)?` … (teardown is async). Simplest correct approach: make `waiting_for_me` `async` (its one caller is `handle`, `flow.rs:1453`; add `.await`) and call `self.executor(ctx)?.teardown(key).await?` when `ctx.worktree.is_some()`. Validate with `peers::validate(&self.profile, primary, &args)` when the repo is known (`check_known` otherwise); an error is returned as the step's error (escalates with the message). Old peers' shas are dropped (`from_args`). Next state per D8; for PLAN_REVIEW push feedback `format!("Requester changed the peers to: {}. Keep the plan unless the change affects it.", describe or "none")`.
- `planning`: `|| !ctx.peers.is_empty()` in the big-ticket condition; the card JSON gets `"peers": peers::describe(&ctx.peers)` when non-empty and the `how` text becomes "answer `approve`, give corrections, or `peers: <repo>[@<branch>], …` / `peers: none` to change the peers".

- [ ] **Step 4: Run** `cargo test -p dat --bin dat peers:: && cargo test -p dat --bin dat flow::` — pass. Check the schema is still valid JSON: `python3 -m json.tool schemas/refiner.json >/dev/null`.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(flow): the refiner picks peers; peers answers; peered runs pause in plan review`.

**Done when:** triage stores validated peers (or asks), `peers:` answers work in the three waiting states, and a run with peers always stops in PLAN_REVIEW showing them.

---

### Task 9: peer checkouts and refresh points in the flow

Spec §6.1 (worktree), §6.5 (refresh points and rules). Decisions D2, D6, D14.

**Files:**
- Modify: `crates/dat/src/flow.rs` (`App` struct ~240 + every `App {` literal incl. `main.rs:~1020`; `executor()` ~2095 and the cleanup `on` closure ~683; `gate_spec` ~2143; `ensure_worktree` ~1685; `chunk` ~2569; `light_work` ~1485; `rebase` ~2743), `crates/dat/src/review.rs:262` (`self_review`)

**Interfaces:**
- Consumes: `Executor::refresh_peer` (Task 6), `peers::{worktree, stale_worktrees}`, `git::{fresh_start, prepare_detached, common_dir}`.
- Produces:
  ```rust
  pub local: Option<Arc<dyn Executor>>,          // App field, D14
  async fn ensure_peer_checkouts(&self, key: &str, ctx: &mut Ctx) -> Result<()>;
  async fn refresh_peers(&self, key: &str, ctx: &mut Ctx) -> Result<()>;
  ```
  `gate_spec` fills `peers` with a `PeerTarget` for each `ctx.peers` entry that has a `sha` (wt = `peers::worktree(root, repo, key)`).

- [ ] **Step 1: Write failing tests** (`flow.rs` tests; real git repos via `crate::worker::testing::repo_with_commits`, the `Recording` executor as `app.local`)

```rust
    /// A root with primary `atlas` and peer `pr` (both local VCS with commits and compose stacks);
    /// this machine's executor is the recording fake.
    fn peered_app() -> (tempfile::TempDir, App, PathBuf, Arc<Recording>) {
        let tmp = tempfile::tempdir().unwrap();
        let (atlas, pr) = (tmp.path().join("atlas"), tmp.path().join("pr"));
        crate::worker::testing::repo_with_commits(&atlas, 2);
        crate::worker::testing::repo_with_commits(&pr, 2);
        profile::test_bundle(tmp.path(), "{}\n", &format!(
            "atlas: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n\
             pr: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n", atlas.display(), pr.display()));
        let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
        let mut app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
        let rec = Arc::new(Recording(Mutex::new(vec![])));
        app.local = Some(rec.clone());
        (tmp, app, pr, rec)
    }

    /// A ctx of an `atlas` run with `pr` as its (not yet checked out) peer.
    fn peered_ctx(root: &Path) -> Ctx {
        Ctx { repo: Some("atlas".into()), worktree: Some(root.join("wt")), host: Some(Host::Local),
            peers: vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }], ..Default::default() }
    }

    fn refreshes(rec: &Recording) -> Vec<String> {
        rec.0.lock().unwrap().iter().filter(|c| c.starts_with("refresh_peer")).cloned().collect()
    }

    #[tokio::test]
    async fn the_first_checkout_resolves_the_ref_and_makes_a_detached_peer_worktree() {
        let (tmp, app, pr, _rec) = peered_app();
        let mut ctx = peered_ctx(tmp.path());
        app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
        let head = crate::worker::testing::git(&pr, &["rev-parse", "master"]);
        assert_eq!((ctx.peers[0].r#ref.as_str(), ctx.peers[0].sha.as_deref()), ("master", Some(head.as_str())));
        let wt = crate::peers::worktree(tmp.path(), "pr", "P-1");
        assert_eq!(crate::git::head(&wt).unwrap(), head);
        assert_eq!(app.gate_spec("P-1", &ctx).unwrap().peers[0].wt, wt);
        let mut gone = peered_ctx(tmp.path());
        gone.peers[0].r#ref = "nope".into();
        let e = app.ensure_peer_checkouts("P-2", &mut gone).await.unwrap_err().to_string();
        assert!(e.contains("peer pr: branch nope not found") && e.contains("peers: pr@<branch>"), "{e}");
    }

    #[tokio::test]
    async fn a_moved_or_dirty_peer_is_refreshed_and_a_still_one_is_not() {
        let (tmp, app, pr, rec) = peered_app();
        let mut ctx = peered_ctx(tmp.path());
        app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
        app.refresh_peers("P-1", &mut ctx).await.unwrap();
        assert!(refreshes(&rec).is_empty(), "nothing moved and the worktree is clean");
        // The branch moves: refreshed to the new head.
        std::fs::write(pr.join("moved.txt"), "x").unwrap();
        sh_git(&pr, &["add", "moved.txt"]);
        sh_git(&pr, &["commit", "-qm", "move"]);
        let new = crate::worker::testing::git(&pr, &["rev-parse", "master"]);
        app.refresh_peers("P-1", &mut ctx).await.unwrap();
        assert_eq!(ctx.peers[0].sha.as_deref(), Some(new.as_str()));
        assert_eq!(refreshes(&rec), [format!("refresh_peer pr {new}")]);
        let ev: i64 = app.db(|c| Ok(c.query_row("SELECT count(*) FROM events WHERE kind='peer_updated'", [], |r| r.get(0))?)).unwrap();
        assert_eq!(ev, 1);
        // Same sha, but something in the box changed the worktree: refreshed too.
        std::fs::write(crate::peers::worktree(tmp.path(), "pr", "P-1").join("left-by-a-service"), "x").unwrap();
        app.refresh_peers("P-1", &mut ctx).await.unwrap();
        assert_eq!(refreshes(&rec).len(), 2);
    }
```
(`sh_git` is the existing test helper at `flow.rs:~4108`; `Recording::refresh_peer` pushes `format!("refresh_peer {repo} {sha}")`. The fake doesn't move the worktree, which is fine: the run's `sha` is what the test checks.)

Add one more test that the refresh is never mid-chunk: drive `app.chunk(...)` is heavy; instead assert by construction — `refresh_peers` is called only in the `""` arm of `chunk()`. Pin it with a source-level test like `sink_kinds_lists_every_kind_this_module_emits` does:
```rust
    #[test]
    fn peers_refresh_only_at_the_refresh_points() {
        let src = [include_str!("flow.rs"), include_str!("review.rs")].concat();
        assert_eq!(src.matches("self.refresh_peers(key, ctx).await?").count(), 4, "chunk start, light round, self review, rebase");
    }
```

- [ ] **Step 2: Run** `cargo test -p dat --bin dat flow::tests::the_first_checkout flow::tests::a_moved_or_dirty flow::tests::peers_refresh_only` — fails.

- [ ] **Step 3: Implement**
- `App.local` (skip if Task 8 already added it; doc: "This machine's executor; tests swap in a fake. `None`: `LocalExecutor`."); `None` in every constructor; `executor()` and the cleanup `on` closure use `self.local.clone().unwrap_or_else(|| Arc::new(LocalExecutor::new(…)))` for `Host::Local`.
- `ensure_peer_checkouts(key, ctx)`: `ensure!(ctx.worker.is_none(), "peers run only on this machine")`; remove `peers::stale_worktrees(root, key, &wanted)` via `git::remove_worktree`. For each peer without a sha: `let repo = self.profile.repos.get(&p.repo)…; let source = repo.ensure_source(&self.root, &p.repo).await?;` `if p.r#ref.is_empty() { p.r#ref = repo.base_branch()?; }` `let sha = git::fresh_start(&source, &p.r#ref).map_err(|_| anyhow!("peer {}: branch {} not found; answer `peers: {}@<branch>` or `peers: none`", …))?;` `git::prepare_detached(&git::common_dir(&source)?, &peers::worktree(&self.root, &p.repo, key), &sha)?;` set `p.sha`; event `peer_checked_out {repo, ref, sha}`; `save_ctx` after each.
- Call `ensure_peer_checkouts` in `ensure_worktree` right after the primary worktree exists and before the setup gate.
- `refresh_peers(key, ctx)`: return if `ctx.peers` is empty; `ensure_peer_checkouts` first (creates missing ones). For each peer with a sha: `let fetched = git::fresh_start(&source, &p.r#ref);` on `Err(e)` → event `peer_fetch_failed {repo, error}` and keep the sha; `dirty = git status --porcelain` in the peer worktree is non-empty (add `git::is_clean(wt) -> Result<bool>` if none exists, bounded like other git calls); if `new != sha || dirty` → `self.executor(ctx)?.refresh_peer(&self.gate_spec(key, ctx)?, &p.repo, &new, self.box_sink(key)).await?`, then `p.sha = Some(new)`, event `peer_updated {repo, from, to}`, `save_ctx`.
- Call sites (D2), exactly four: in `chunk()`'s `""` arm before `chunk_base` is taken; in `light_work` after `ensure_worktree`; at the start of `self_review` (before any read); in `rebase()` just before `self.run_gate(key, ctx, GateKind::Green)`. Use the literal `self.refresh_peers(key, ctx).await?` at each.
- `gate_spec`: `peers` = for each `ctx.peers` with a sha: `PeerTarget { repo_name, repo: self.profile.repos[repo].clone(), wt: peers::worktree(&self.root, repo, key) }`.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat flow:: && cargo test -p dat --bin dat review::` — pass.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(flow): peer worktrees follow their branch between chunks`.

**Done when:** peers get detached worktrees at the first checkout, refresh only at the four points, and every gate spec carries them.

---

### Task 10: gate records, the "moved" note, and the agents' peer context

Spec §7 (prompt context), §8 (gate records, moved note). Decision D4.

**Files:**
- Modify: `crates/dat/src/flow.rs` (`run_gate` ~2165 and its 8 callers; the `gate` events at ~1520, ~1730, ~1737, ~2650, ~2744; `agent_job` ~847)

**Interfaces:**
- Produces:
  ```rust
  pub(crate) async fn run_gate(&self, key: &str, ctx: &mut Ctx, kind: GateKind) -> Result<Vec<GateResult>>; // was &Ctx
  fn gate_event(&self, key: &str, ctx: &Ctx, r: &GateResult) -> Result<()>; // {"name","ok"} + "peers" when non-empty
  ```

- [ ] **Step 1: Write failing tests** (`flow.rs`, using Task 9's `peered_app` with checked-out peers; the `Recording` executor's `gate` returns all-ok via `FakeExecutor`; add a switch to make it fail, e.g. `Recording` returns `ok: false` when its log's first entry is `"fail gate"`, mirroring the existing `"fail put_back"` switch)

```rust
    #[tokio::test]
    async fn gates_record_their_peers_and_a_failure_after_a_move_says_so() {
        let (tmp, app, _pr, rec) = peered_app();
        let mut ctx = peered_ctx(tmp.path());
        app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
        let green = app.run_gate("P-1", &mut ctx, GateKind::Green).await.unwrap();
        for r in &green { app.gate_event("P-1", &ctx, r).unwrap(); }
        let sha = ctx.peers[0].sha.clone().unwrap();
        assert_eq!(ctx.peers_green.get("pr"), Some(&sha));
        let ev: String = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='gate' ORDER BY id DESC LIMIT 1", [], |r| r.get(0))?)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&ev).unwrap()["peers"]["pr"], sha.as_str());
        ctx.peers[0].sha = Some("f".repeat(40)); // the peer moved since
        rec.0.lock().unwrap().insert(0, "fail gate".into());
        let red = app.run_gate("P-1", &mut ctx, GateKind::Green).await.unwrap();
        assert!(red[0].output.starts_with(&format!("pr moved {}→ffffffffffff since the last green gate\n", &sha[..12])), "{}", red[0].output);
        assert_eq!(ctx.peers_green.get("pr"), Some(&sha), "a red gate keeps the last green shas");
    }

    #[test]
    fn agents_are_told_where_to_read_each_peer() {
        let sha = "c".repeat(40);
        let ctx = Ctx { peers: vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some(sha.clone()) }], ..Default::default() };
        let mut input = json!({"chunk": 1});
        add_peer_context(&mut input, &ctx);
        assert_eq!(input["peers"], json!([{"repo": "pr", "ref": "master", "sha": sha, "read": format!("git -C /refs/pr show {sha}:<path>")}]));
        assert!(input["peers_note"].as_str().unwrap().contains("beside /work"));
        let mut plain = json!({"chunk": 1});
        add_peer_context(&mut plain, &Ctx::default());
        assert_eq!(plain, json!({"chunk": 1}), "a run without peers gets nothing new");
    }
```
`add_peer_context(input: &mut Value, ctx: &Ctx)` is the pure helper `agent_job` calls (Step 3).

- [ ] **Step 2: Run** `cargo test -p dat --bin dat flow::tests::gates_record flow::tests::agents_are_told` — fails.

- [ ] **Step 3: Implement**
- `run_gate(&mut Ctx)`: unchanged when `ctx.peers` is empty. Else: results from the executor; if `kind == GateKind::Green && !results.is_empty() && results.iter().all(|r| r.ok)` → `ctx.peers_green = peers::shas(&ctx.peers)`; for each failed result, if `peers::moved_note(&ctx.peers, &ctx.peers_green)` is `Some(n)` → `r.output = format!("{n}\n{}", r.output)`. Update the 8 callers (they already hold `&mut Ctx`).
- `gate_event`: `json!({"name": r.name, "ok": r.ok})` plus `"peers": peers::shas(&ctx.peers)` when non-empty; replace the five `self.event(key, "gate", json!({"name": r.name, "ok": r.ok}))` sites (keep the `baseline` one's shape: add peers there too).
- `fn add_peer_context(input: &mut Value, ctx: &Ctx)`: no-op when `ctx.peers` is empty or `input` isn't an object; else insert `"peers": [{"repo", "ref", "sha", "read": format!("git -C /refs/{repo} show {sha}:<path>")}]` (peers without a sha are skipped) and `"peers_note": "Peer repos run in the same box beside /work; read their code with each peer's `read` command (no new mount). Their stacks are not yours to change."`. `agent_job` calls it when `!finalize`.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat flow:: && cargo test -p dat --bin dat review::` — pass.

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(flow): gates record peer commits; agents see each peer's ref and sha`.

**Done when:** gate events carry peer shas, `peers_green` follows all-green Green gates, a failure after a move starts with the moved note, agents get the peers list.

---

### Task 11: "Tested with" in the MR and the tracker comment

Spec §9. Decision D5.

**Files:**
- Modify: `crates/dat/src/flow.rs` (`pr_draft` ~2770, `pr_ready` ~2890)

- [ ] **Step 1: Write failing test** — a pure helper so it's testable without a VCS:

```rust
    #[test]
    fn the_pr_body_and_comment_name_the_peers_tested_with() {
        let peers = vec![crate::peers::Peer { repo: "pr".into(), r#ref: "master".into(), sha: Some("b".repeat(40)) }];
        let green = std::collections::BTreeMap::from([("pr".to_string(), "a".repeat(40))]);
        assert_eq!(with_tested_with("Body", &peers, &green), format!("Body\n\n### Tested with\n\n- pr @ master ({})\n", "a".repeat(12)));
        assert_eq!(with_tested_with("Body", &[], &green), "Body");
    }
```

- [ ] **Step 2: Run** `cargo test -p dat --bin dat flow::tests::the_pr_body_and_comment` — fails.

- [ ] **Step 3: Implement** `fn with_tested_with(text: &str, peers: &[Peer], green: &BTreeMap<String, String>) -> String` (empty peers → unchanged; else `format!("{text}\n\n{}", peers::tested_with(…))`). In `pr_draft`, after the required sections loop: `body = with_tested_with(&body, &ctx.peers, &ctx.peers_green);` — `body` is only used for new or own PRs (D5). In `pr_ready`, the tracker comment `text = with_tested_with(&text, &ctx.peers, &ctx.peers_green)`.

- [ ] **Step 4: Run** `cargo test -p dat --bin dat flow::` — pass.  **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(flow): the MR and tracker comment say which peer commits were tested`.

**Done when:** MR body (own PRs) and the "PR ready" tracker comment end with the Tested-with section when the run has peers.

---

### Task 12: `dat-box --repo`

Spec §7 (box shell in a peer's project). Decision D13.

**Files:**
- Modify: `images/agent-base/dat-box`, `images/agent-base/dat-box.test.mjs`, `crates/dat/src/boxshell/mod.rs` (`Request` ~128, `ShellCall` ~115, `serve` ~685, `stack_note` ~69, the `start` runner ~272), `crates/dat/src/stack.rs` (`shell`)

**Interfaces:**
- Produces: `Request.repo: Option<String>`; `ShellCall.repo: Option<String>`; `pub async fn shell(t: &Target, repo: Option<&str>, service: Option<&str>, cmd: &str, timeout: Duration, on_out: …) -> Result<ShellResult>` (`None` = primary).

- [ ] **Step 1: Write failing tests**

`dat-box.test.mjs` (follow the file's existing pattern of a fake socket server capturing the request):
```js
test('--repo goes into the request', async () => {
  const req = await requestFor(['--repo', 'pr', '--service', 'worker', '--', 'ls']); // existing helper name may differ: reuse it
  assert.equal(req.repo, 'pr');
  assert.equal(req.service, 'worker');
});
test('--repo needs a name', async () => {
  const r = await run(['--repo', '--', 'ls']);
  assert.equal(r.code, 2);
});
```
`boxshell/mod.rs` tests (same helpers as `service_names_are_checked_and_the_default_is_named`, `boxshell/mod.rs:1394`):
```rust
    #[tokio::test]
    async fn a_call_can_name_a_peer_repo() {
        let wt = repo();
        let seen = Arc::new(Mutex::new(vec![]));
        let s = seen.clone();
        let run = runner(move |c| { s.lock().unwrap().push(c.repo.clone()); Box::pin(async { ok(0) }) });
        let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
        for bad in ["-x", "a b", "", "a/b"] {
            let lines = call(&sock, json!({"command": "id", "repo": bad})).await;
            assert!(lines[0]["error"].as_str().unwrap().contains("bad repo name"), "{bad}: {lines:?}");
        }
        call(&sock, json!({"command": "id"})).await;
        call(&sock, json!({"command": "id", "repo": "pr"})).await;
        assert_eq!(*seen.lock().unwrap(), [None, Some("pr".to_string())]);
        assert_eq!(box_exec(&events).last().unwrap()["repo"], "pr");
    }
```
`stack.rs` test (pure helper `fn shell_checkout(t: &Target, repo: Option<&str>) -> Result<Checkout>`):
```rust
    #[test]
    fn the_shell_runs_in_the_named_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let t = peered_target(tmp.path());
        assert_eq!(shell_checkout(&t, None).unwrap().mount, "/work");
        assert_eq!(shell_checkout(&t, Some("pr")).unwrap().mount, "/peers/pr");
        assert_eq!(shell_checkout(&t, Some("atlas")).unwrap().mount, "/work", "the primary by name");
        let e = shell_checkout(&t, Some("nope")).unwrap_err().to_string();
        assert!(e.contains("nope is not a peer of this run"), "{e}");
    }
```

- [ ] **Step 2: Run** `node --test images/agent-base/dat-box.test.mjs` and `cargo test -p dat --bin dat boxshell:: stack::tests::shell_` — fail.

- [ ] **Step 3: Implement**
- `dat-box`: `--repo <name>` (same validation as `--service`), sent as `repo`; usage text: `[--repo <peer>]` "runs in that peer repo's stack (its default service unless --service)".
- `Request.repo`, validated with `call_service`'s character rule (rename the check to a shared `fn name_ok`); `ShellCall.repo`; the runner passes it to `stack::shell`.
- `stack::shell(t, repo, service, …)`: `let c = shell_checkout(t, repo)?;` then today's logic with `c` (default service = `c.stack.service`; kill/restart on timeout go to the same project via the `marked` checkout). The box-exec event gets `"repo"` when `Some`.
- `stack_note`: when the job's target has peers, add one line: "`dat-box --repo <peer> …` runs in a peer's stack: <list of peer names>". Get the names from the `ShellSpec.gate.peers`.
- Rebuild note for the report: `dat/agent-base` must be rebuilt for agents to have the new flag (D13); do not rebuild images in this task unless `docker` is available and the task runner asks.

- [ ] **Step 4: Run** `node --test images/agent-base/dat-box.test.mjs && cargo test -p dat --bin dat boxshell:: && cargo test -p dat --bin dat stack::` — pass. (Tests that spawn `dat-box` must run with `HOME` set to a temp dir if they touch `$HOME`.)

- [ ] **Step 5: Clippy diff.**  **Step 6: Commit** — `feat(boxshell): dat-box --repo runs in a peer's stack`.

**Done when:** an agent can run `dat-box --repo pr -- '…'` in the peer's project; unknown repos are refused; single-repo calls unchanged.

---

### Task 13: the app's start dialog gets peers

Spec §4 ("The app's start dialog gets the same field").

**Files:**
- Modify: `crates/api/src/cli.rs:403-410` (`start_ticket`) and its test `start_ticket_passes_its_options` (~700); `app/src-tauri/src/desktop.rs:144-146`; `app/src/Packages.tsx` (`Selection`, `EMPTY`, the dialog form); `app/src/Tickets.tsx:232` only if it doesn't spread the selection already.

**Interfaces:**
- Produces: `start_ticket(&self, key, package, subagents, instructions, host, peers: Option<String>, no_peers: Option<bool>)`; `peers` is a comma-separated `repo[@branch]` list from the dialog, sent as one `--peer=<item>` per item (trimmed, empties dropped); `no_peers == Some(true)` sends `--no-peers` (and no `--peer`).

- [ ] **Step 1: Write failing test** (extend `start_ticket_passes_its_options` with the existing fake-`dat` log pattern):
```rust
        t.host.start_ticket("T-1".into(), None, None, None, None, Some(" pr@feat/x , atlas ".into()), None).await.unwrap();
        assert!(t.log().contains("start --package=team --peer=pr@feat/x --peer=atlas -- T-1"), "{}", t.log()); // match the file's real arg order
        t.host.start_ticket("T-1".into(), None, None, None, None, Some("pr".into()), Some(true)).await.unwrap();
        assert!(t.last().contains("--no-peers") && !t.last().contains("--peer="));
```
(Use the test's actual helpers for reading the logged argv.)

- [ ] **Step 2: Run** `cargo test -p dat-api start_ticket` — fails.

- [ ] **Step 3: Implement** `cli.rs` (`fn peers_args(peers, no_peers) -> Vec<String>`); `desktop.rs` command takes `peers: Option<String>, no_peers: Option<bool>`; `Packages.tsx`: `Selection` gets `peers?: string; noPeers?: boolean`, `EMPTY` sets `peers: "", noPeers: false`; in the dialog, only when the dialog is the ticket start (not chat/review; follow how `host` is shown), an input "Peer repos (repo or repo@branch, comma-separated; empty = the refiner decides)" and a checkbox "No peers". Keep the existing styling classes.

- [ ] **Step 4: Run** `cargo test -p dat-api && (cd app && pnpm exec tsc --noEmit)`; if `app/src-tauri` builds in this environment, `cargo check -p dat-app` (skip and say so if its system deps are missing). Optional visual check with the `dat-ui-screenshot` skill.

- [ ] **Step 5: Clippy diff** (add `-p dat-api` to the clippy commands for this task).  **Step 6: Commit** — `feat(app): peers in the ticket start dialog`.

**Done when:** the dialog's peers field and checkbox reach `dat start` as `--peer`/`--no-peers`.

---

### Task 14: bid-server `prepare` uses `$DAT_CACHE`; docs

Spec §6.3 (bid-server's prepare), plus reference docs. Decision D12, D3.

**Files:**
- Modify (local, gitignored, **not committed**): `config/local/default/repos.yaml:78`
- Modify: `docs/reference/03-stacks-and-boxes.md`; `.claude/skills/dat-stack-setup/SKILL.md` (peer worktrees under `data/worktrees/peers`, `DAT_CACHE`, how a repo serves as a peer); `.claude/skills/dat-sandbox-e2e/SKILL.md` (Task 15 adds the runbook section; here only a pointer if needed)

- [ ] **Step 1:** In `config/local/default/repos.yaml`, replace `d=/var/lib/docker/dat-cache/server/$i` with `d="${DAT_CACHE:-/var/lib/docker/dat-cache}/server/$i"`. Verify YAML still loads: `cargo run -q -p dat -- doctor 2>&1 | head -40` shows no repos.yaml parse error (or `DAT_PROFILE=default target/debug/dat doctor`).
- [ ] **Step 2:** Use the `dat-docs-reference` skill to update `docs/reference/03-stacks-and-boxes.md`: concepts rows for `checkout`, `peer`, `peer worktree`, `DAT_CACHE`; a short "Peer repos" section (mounts `/peers/<repo>`, projects `-p <repo>`, overrides `/dat/override-<repo>.yml`, cache `dat-cache/<repo>/…`, setup order, health check, refresh steps, `state.json` peers); a mermaid L1/L2 diagram update if the page's diagrams list setup phases; file:line links to `Checkout`, `checkouts`, `setup_box`, `check_peers`, `refresh_peer`, `peers.rs`. Run the skill's mermaid/link validation.
- [ ] **Step 3:** `dat-stack-setup` skill: a "Peer repos" subsection: peer worktrees live under `data/worktrees/peers` (same mount, nothing to set up), `prepare` must use `$DAT_CACHE`, peer names must be compose project names, a peer's `memory`/`cpus` add to the box, `--peer`/`peers:` answers.
- [ ] **Step 4: Commit** the docs only — `docs: peer repos in the stacks reference and the stack setup skill`. Report that `config/local/default/repos.yaml` was edited locally.

**Done when:** docs validated; its prepare works as primary and as peer.

---

### Task 15: E2E — `dat stack gate --peer`, then the sandbox runs

Spec §10 (E2E). Decision D16. Needs Sysbox, `dat/box`, the `data/worktrees` mount. Uses the `dat-sandbox-e2e` skill's conventions (profile `e2e`, `DAT_PROFILE=e2e`, stop the app's own `dat serve` during root-sharing runs).

**Files:**
- Modify: `crates/dat/src/main.rs:253-264` (`StackCmd::Gate`), `:1070-1090`; `profiles/e2e/repos.yaml` (two repos); `.claude/skills/dat-sandbox-e2e/SKILL.md` (new "Peer repos" section with the exact commands below)

- [ ] **Step 1: Write failing test** (`main.rs` tests):
```rust
    #[test]
    fn stack_gate_takes_peer_worktrees() {
        use clap::Parser;
        let cli = Cli::try_parse_from(["dat", "stack", "gate", "calcstack", "test", "--worktree", "w", "--peer", "calcpeer=data/worktrees/peers/calcpeer/w"]).unwrap();
        let Cmd::Stack { action: StackCmd::Gate { peer, .. } } = cli.cmd else { panic!() };
        assert_eq!(peer, ["calcpeer=data/worktrees/peers/calcpeer/w"]);
    }
```
- [ ] **Step 2: Implement** `--peer <repo>=<worktree>` (repeatable): each split once on `=`, repo must be configured with a compose stack (`peers::check_known`), the worktree canonicalized; build `PeerTarget`s into the `Target`. Run `cargo test -p dat --bin dat tests::stack_gate_takes_peer_worktrees` — pass. Clippy diff. Commit — `feat(stack): dat stack gate --peer for box-only peer checks`.
- [ ] **Step 3: Sandbox repos** (under gitignored `data/sandbox/`): `calcpeer` — compose with a `prepare` that creates network `e2epeer` (`docker network create e2epeer || true`) and a service `echo` (`image: node:24-alpine`, a 5-line TCP echo server on 7000, `networks: {default: {}, e2epeer: {aliases: [peer-echo]}}`, `e2epeer: {external: true}`); `calcstack2` — copy of `calcstack` whose `app` joins external network `e2epeer` and whose `test.js` adds a test that connects to `peer-echo:7000` and expects the echo. Put both in `profiles/e2e/repos.yaml` (`vcs: local`, `source: data/sandbox/<name>`, `base: master`, compose stacks, `commands: {test: "node --test"}`). The primary has no `prepare`, so the network can only exist because the peer's prepare ran before the primary's `up` (spec §6.3).
- [ ] **Step 4: Box-only check (free):**
  ```
  cargo build -q
  git -C data/sandbox/calcstack2 worktree add --detach $PWD/data/worktrees/peere2e-1
  git -C data/sandbox/calcpeer worktree add --detach $PWD/data/worktrees/peers/calcpeer/peere2e-1
  DAT_PROFILE=e2e target/debug/dat stack gate calcstack2 test --worktree data/worktrees/peere2e-1 --peer calcpeer=data/worktrees/peers/calcpeer/peere2e-1
  ```
  Expect exit 0 and the `peer-echo` test passing. Then break the peer (`image: does-not-exist:1` in the peer worktree's compose) and rerun: expect a non-zero exit whose error starts `peer calcpeer:` and **no** gate `box` result for the primary. `DAT_PROFILE=e2e target/debug/dat stack down peere2e-1`; remove both worktrees and the cache volume `dat-boxcache-calcstack2-0`.
- [ ] **Step 5: Full flow (costs money, Haiku):** a ticket `data/local/issues/PEER-1.yaml` for `calcstack2` (a small code change whose acceptance criteria say the existing tests stay green), `DAT_PROFILE=e2e target/debug/dat start PEER-1 --peer calcpeer`, serve with `--model haiku`. Expect events `peer_checked_out`, `box_up`, a PLAN_REVIEW card listing `calcpeer @ master`; answer `approve` (`dat answer <id> approve`); `gate` events with `peers.calcpeer`; MR record `data/local/prs/calcstack2/<id>.json` body containing "### Tested with". Then a second ticket with `--peer calcpeer@broken` where `broken` makes compose up fail: expect ESCALATED with "peer calcpeer: compose up failed" and no implementer job after the first box failure. Finally a single-repo ticket on `calcstack` (no peers): same events as before this work, no `peers` keys anywhere.
- [ ] **Step 6:** Write the runbook (Steps 3-5, condensed) into the e2e skill as "## Peer repos"; clean up DB rows, jobs, worktrees and branches as the skill's Gotchas say. Commit — `docs(skills): peer repos e2e runbook`.

**Done when:** the box-only check passes and fails as described; the Haiku run produces the Tested-with MR and the escalation; the single-repo run is unchanged. Report anything that differed.

---

### Task 16: final check

- [ ] `cargo test -p dat` (whole crate) and `cargo test -p dat-api` pass; with Sysbox, `DAT_BOX_TESTS=1 cargo test -p dat --bin dat stack::tests` passes.
- [ ] Clippy diff against the base taken before Task 1 (keep `/tmp/peers-clippy-base.txt` from Task 1 for this, then delete it): no added lines.
- [ ] Self-review against the spec's §10 test list; every bullet maps to a test named in Tasks 1-15. Note any gap in the report.
- [ ] `git log --oneline main..` lists one commit per task, none pushed.

## Execution order and parallelism

Strictly sequential: 1 → 2 → 4 → 5 → 6 (box layer); 3 can run in parallel with 1-2 (it touches `peers.rs` and `Ctx` only). 7 needs 3. 8 needs 3 and 7. 9 needs 4, 6 and 8 (or adds `App.local` itself). 10 needs 9. 11 needs 10. 12 needs 4. 13 needs 7. 14 and 15 come last (15 needs everything).
