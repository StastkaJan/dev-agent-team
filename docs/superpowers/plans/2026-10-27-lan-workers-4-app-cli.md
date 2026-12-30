# LAN workers, Plan 4: worker CLI, setup, status, doctor and Settings → Workers — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The laptop's user can add, check, set up, drain and watch LAN workers from the CLI (`dat worker list | add | rm | check | setup | drain | status`) and from the app (Settings → Workers), `dat doctor` and `dat stack ls` cover the workers, and the run detail names the run's machine.

**Architecture:** Workers stay in `config/local/<profile>/profile.yaml`. `dat settings --action workers` reads them with a revision of the file, and `--action workers-save` splices a new `workers:` block into that file, leaving every other line as it was. It refuses the save when the revision moved. Live status is a new pair of non-durable RPC messages: `{"status": StatusArgs}` gets back `{"capacity": Capacity}`. The daemon answers from Docker, its op table and its owner files, and reports other laptops' runs only as counts. The laptop opens one short-lived `ToolConn` per worker, with a timeout around each, in parallel. `dat worker setup` uses the worker's shell for its checks and the binary copy: ssh, or the part of a `command:` before its `dat … worker rpc`. Over the RPC it ships tar contexts to a new `setup_image` op. The app calls these commands through Tauri, as it calls `dat settings` and `dat chat` today.

**Tech Stack:** Rust 2021 (rustc 1.96), tokio, serde/serde_json/serde_yaml, clap 4, Tauri 2 (`tauri-plugin-opener` 2.7), React 19 + TypeScript 5 + Vite 7, esbuild 0.28 for the app's node checks, Playwright Chromium for screenshots.

**Spec:** `docs/superpowers/specs/2026-10-27-lan-workers-design.md` is binding, including §11a. This plan covers:
- §7.3, Settings → Workers and the CLI;
- §9, worker setup, the worker doctor and the laptop's `dat doctor` Workers section;
- the machine in the run detail (§3.2);
- the `dat stack ls` machine column, which moved here (§11a);
- the §10 docs for setup and the app (the MANUAL chapter).

It does not cover automatic placement (`run_on`), `busy`, `WAITING_WORKER`, migration or `dat run move`; those are Plan 3. The format follows `docs/superpowers/plans/2026-10-27-lan-workers-2-images-files-refs.md`.

## Global Constraints

- **Plans 1 and 2 are on this branch** (`feat/lan-workers-ui`, PR #10). Line numbers drift, so anchor every edit on the function, struct or quoted code the step names, never on a line number.
- **Run cargo with `CARGO_HOME=/tmp/dat-cargo-home`**, because the user's `~/.cargo` registry points at a dead USB drive. Add `--offline` if the network is down.
- **Test commands:**
  - Rust: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`, with name filters after `--`.
  - The app's Rust: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat-app`.
  - The frontend: `cd app && pnpm run check && pnpm run build`.

  Every task ends with every result line reading `test result: ok.` and `0 failed`.
- **No new crates.** The app gains one devDependency, `esbuild` (pinned to the 0.28.2 already in its lockfile), because `pnpm run check` calls `esbuild`, which `node_modules/.bin` lacks today.
- **Commits:** conventional commits, a summary of at most 72 characters, ending with the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- **Workers live only in `config/local/<profile>/profile.yaml`** (spec §7.1). No save writes a team or default layer. A save keeps every byte of that file outside its top-level `workers:` block (keys, comments, order) and checks this by parsing before and after.
- **Validation is `profile::Worker::check`.** The app mirrors it in `app/src/workers.ts`. Both run the shared cases in `crates/dat/tests/fixtures/workers/cases.json`, and the server-side save runs `Worker::check` again.
- **Stale files:** a save whose `revision` (the FNV-1a digest of the file's bytes when the form loaded) no longer matches is refused with `config/local/<profile>/profile.yaml changed outside the app — reload`.
- **Never `sudo`, never secrets:**
  - No script dat runs on a worker contains `sudo`; only printed fixes do.
  - Status, check and setup output holds no token, key or file content. ssh's own stderr text is fine.
  - Setup copies `dat` only for the same `uname -m`, and only to `~/.local/bin/dat` or to a path under the resolved worker root.
- **Bounded:**
  - `dat worker status`, `dat doctor` and `dat stack ls` wait at most `STATUS_TIMEOUT` = 15 s per worker, all workers in parallel.
  - `dat worker check` waits at most `CHECK_TIMEOUT` = 120 s, since a starting daemon may take 90 s.
  - Dropping a `ToolConn` kills its transport.
- **The daemon's trust boundary stays** (spec §11a). The status answer reveals:
  - dat's version, protocol and arch;
  - Docker and Sysbox presence;
  - the box budget and box counts;
  - the asking laptop's own boxes by key, and other laptops' only as counts;
  - job and op counts;
  - which of the asked repositories can run, and the doctor checks.

  It holds no path outside the worker root and no raw Docker error text. `setup_image` builds only `dat/box`, `dat/egress`, `dat/proxy` and `dat/agent-base`, with §6.2's host-build rules: `--builder default`, no `--network`, no mounts, secrets or SSH.
- **Transport-agnostic:** `check`, `setup` and `status` work for `ssh:` workers and for `command:` workers. The PoC worker uses `command:`.
- **Out of scope (Plan 3):** `run_on`, `capacity()` on the `Executor` trait, `busy` and the worker-side `jobs_max` cap (Plan 4 only reports it), `WAITING_WORKER`, migration and `dat run move`. Plan 3 reuses `worker::status::{Capacity, RepoNeeds, StatusArgs, laptop_needs, status_all}`.
- **UI work** is checked with the `dat-ui-screenshot` skill (`.claude/skills/dat-ui-screenshot/SKILL.md`). Mocks live in `/tmp/pw`, never in the repo. Stop vite by PID (`ss -ltnp | grep 5199`), never with `pkill -f`.

---

## File Structure

| File | Status | Responsibility |
|---|---|---|
| `crates/dat/src/worker/mod.rs` | modify | `digest`, `client_id`; `pub mod status; client; cli; setup;` |
| `crates/dat/src/profile.rs` | modify | `Worker::to_yaml`, `ssh_args`, `worker_dat`, `shell_argv`; the shared-cases test |
| `crates/dat/tests/fixtures/workers/cases.json` | create | worker validation cases shared by Rust and the app |
| `crates/dat/src/settings.rs` | modify | `workers` / `workers-save` actions: read, splice, verify, revision, lock; the doctor's Workers section |
| `crates/dat/src/worker/status.rs` | create | status types (`StatusArgs`, `RepoNeeds`, `Capacity`, `Check`), worker-side facts, runnable, checks; laptop-side `laptop_needs`, `probe`, `status_all`, `summary`, `doctor_rows`, `ls_lines` |
| `crates/dat/src/worker/proto.rs` | modify | `Msg::Status`, `Msg::Capacity` |
| `crates/dat/src/worker/daemon.rs` | modify | answers `status`; `worker_jobs_max`; `receive_upload` (shared by `box_files`); the `setup_image` op |
| `crates/dat/src/worker/client.rs` | create | `ToolConn`: a short-lived transport and handshake, RTT, `status`, `call` with shipped data |
| `crates/dat/src/worker/cli.rs` | create | `dat worker list/add/rm/drain/check/status` |
| `crates/dat/src/worker/setup.rs` | create | `dat worker setup`: worker shell, probe, dat copy, daemon restart, image contexts (ustar), systemd unit, streamed steps |
| `crates/dat/src/worker/images.rs` | modify | `setup_build_args`, `setup_build`; `sweep_contexts` also removes `ctx-*` files |
| `crates/dat/src/worker/remote.rs` | modify | `client_id` through `worker::client_id` |
| `crates/dat/src/stack.rs` | modify | `SYSBOX_FIX`; `machine`; `ls_line(machine, b)` |
| `crates/dat/src/main.rs` | modify | `--version`; laptop-side `WorkerCmd` variants; `dat stack ls` workers; doctor Workers |
| `crates/dat/tests/worker_cli.rs` | modify | CLI tests against a loopback `command:` worker |
| `app/src-tauri/src/main.rs` | modify | `worker_status`, `worker_check`, `worker_setup` (streamed), `open_config`; `settings_action` allows `workers`, `workers-save` |
| `app/src/workers.ts` | create | `WorkerRow`, `checkWorker`, `parseSsh` (mirror of `Worker::check`) |
| `app/scripts/workers-check.mjs` | create | runs the shared cases against `workers.ts` |
| `app/src/Workers.tsx` | create | Settings → Workers |
| `app/src/Settings.tsx` | modify | the Workers tab |
| `app/src/IssueDetail.tsx` | modify | Machine row |
| `app/src/styles.css` | modify | `settings-worker*` classes |
| `app/package.json` | modify | `esbuild` devDependency; `check` runs the workers cases |
| `docs/MANUAL.md` | modify | chapter 8, LAN workers (Troubleshooting becomes 9) |
| `docs/HOW_IT_WORKS.md` | modify | a short LAN workers section |
| `scripts/worker-setup-acceptance.sh` | create | opt-in check/setup/status/UI on the `dat-poc-worker` container |
| `.claude/skills/dat-sandbox-e2e/SKILL.md` | modify | "LAN worker setup acceptance" section |

---

### Task 1: Workers in the local layer: read, save, stale refusal, shared validation cases

`dat settings --action workers` reads the local file's workers and its revision. `--action workers-save` takes `{revision, workers: [WorkerRow]}` and validates every row with `Worker::check`. Under `data/settings.lock` it then:

1. refuses a stale revision;
2. refuses to remove a worker, or to change its root, while unfinished runs are pinned to it;
3. splices the `workers:` block;
4. checks that the rest of the document parses unchanged.

The existing `save` action re-serializes the whole overlay and loses its comments. This one is the first to keep them, so it edits text, not YAML.

**Files:**
- Create: `crates/dat/tests/fixtures/workers/cases.json`
- Modify: `crates/dat/src/worker/mod.rs`, `crates/dat/src/profile.rs`, `crates/dat/src/settings.rs`

**Interfaces:**
- Consumes: `profile::{Worker, overlay_dir, active_name, load}`, `settings::{atomic_write, identifier}`, `db::open`.
- Produces:
  - `worker::digest(bytes: &[u8]) -> String`: 16 lowercase hex digits (FNV-1a 64).
  - `profile::Worker::to_yaml(&self) -> serde_yaml::Value`: only the fields that are set, with `jobs` always written.
  - `settings::WorkerRow { pub name: String, pub ssh: Option<String>, pub root: String, pub jobs: usize, pub drain: bool, pub command: Option<Vec<String>> }` (Debug, Clone, PartialEq, Serialize, Deserialize, deny_unknown_fields).
  - `settings::workers_read(root: &Path) -> Result<Value>` returns `{"profile", "file", "exists", "revision", "workers": [WorkerRow]}`.
  - `settings::workers_save(root: &Path, conn: &Connection, input: Value) -> Result<Value>` takes `{"revision", "workers": [WorkerRow]}` and returns `workers_read` after writing.
  - `settings::file_revision(path: &Path) -> Result<String>` returns `"none"` for a missing file.
  - `settings::splice_workers(text: &str, block: Option<&str>) -> String` (pub(crate)).
  - The `settings::apply` actions `"workers"` and `"workers-save"`.

- [ ] **Step 1: Write the shared validation cases**

Create `crates/dat/tests/fixtures/workers/cases.json`. Each case names a worker and either expects `null` (valid) or a substring of the error:

```json
[
  {"name": "desk-pc", "worker": {"ssh": "mrc@desk-pc.lan", "root": "~/dat-worker"}, "error": null},
  {"name": "lab", "worker": {"ssh": "mrc@10.0.0.5:2222", "root": "/srv/dat", "jobs": 1}, "error": null},
  {"name": "loop", "worker": {"root": "/tmp/w", "command": ["dat", "worker", "rpc", "--root", "/tmp/w"]}, "error": null},
  {"name": "plus", "worker": {"ssh": "mrc@desk:+22", "root": "/w"}, "error": null},
  {"name": "slash", "worker": {"ssh": "mrc@desk", "root": "/w/"}, "error": null},
  {"name": "under_score-1", "worker": {"ssh": "mrc_x@desk.lan", "root": "~/a/b.c"}, "error": null},
  {"name": "a b", "worker": {"ssh": "mrc@desk", "root": "~/w"}, "error": "worker name"},
  {"name": "..", "worker": {"ssh": "mrc@desk", "root": "~/w"}, "error": "worker name"},
  {"name": "a/b", "worker": {"ssh": "mrc@desk", "root": "~/w"}, "error": "worker name"},
  {"name": "", "worker": {"ssh": "mrc@desk", "root": "~/w"}, "error": "worker name"},
  {"name": "x", "worker": {"root": "~/w"}, "error": "set `ssh"},
  {"name": "x", "worker": {"ssh": "desk", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@desk:99999", "root": "~/w"}, "error": "bad port"},
  {"name": "x", "worker": {"ssh": "mrc@desk:0", "root": "~/w"}, "error": "bad port"},
  {"name": "x", "worker": {"ssh": "mrc@desk:", "root": "~/w"}, "error": "bad port"},
  {"name": "x", "worker": {"ssh": "mrc@-oProxyCommand=x", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "-oProxyCommand=x@desk", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@desk pc", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@desk\npc", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@de@sk", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@desk_pc", "root": "~/w"}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "bad", "root": "~/w", "command": ["dat"]}, "error": "user@host"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "dat"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~/my dat"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "/w\nx"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~/a;b"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "/a/../b"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "/"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~/"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "//"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~//"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "/./"}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~/."}, "error": "`root`"},
  {"name": "x", "worker": {"ssh": "mrc@desk", "root": "~/w", "jobs": 0}, "error": "`jobs`"},
  {"name": "x", "worker": {"root": "/w", "command": []}, "error": "`command`"},
  {"name": "x", "worker": {"root": "/w", "command": [""]}, "error": "`command`"}
]
```

- [ ] **Step 2: Write the failing tests**

Add to the `tests` module of `crates/dat/src/profile.rs`:

```rust
    #[test]
    fn worker_validation_cases_shared_with_the_app() {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!("../tests/fixtures/workers/cases.json")).unwrap();
        assert!(cases.len() > 30);
        for c in cases {
            let w: Worker = serde_json::from_value(c["worker"].clone()).unwrap();
            let got = w.check(c["name"].as_str().unwrap());
            match c["error"].as_str() {
                None => assert!(got.is_ok(), "{c}: {got:?}"),
                Some(want) => assert!(got.as_ref().is_err_and(|e| e.to_string().contains(want)), "{c}: {got:?}"),
            }
        }
    }

    #[test]
    fn workers_serialize_only_what_is_set() {
        let w: Worker = serde_yaml::from_str("{ssh: mrc@desk.lan, root: ~/w}").unwrap();
        let back: Worker = serde_yaml::from_value(w.to_yaml()).unwrap();
        assert_eq!(back, w);
        let text = serde_yaml::to_string(&w.to_yaml()).unwrap();
        assert!(text.contains("jobs: 3") && !text.contains("drain") && !text.contains("command"), "{text}");
        let c: Worker = serde_yaml::from_str("{root: /w, drain: true, command: [dat, worker, rpc]}").unwrap();
        assert_eq!(serde_yaml::from_value::<Worker>(c.to_yaml()).unwrap(), c);
    }
```

Add to the `tests` module of `crates/dat/src/settings.rs`:

```rust
    fn workers_bundle(local: &str) -> (tempfile::TempDir, Connection) {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(), local, "{}\n");
        std::fs::write(tmp.path().join("config/active_profile"), "t").unwrap();
        let conn = crate::db::open(&tmp.path().join("data/state.db")).unwrap();
        (tmp, conn)
    }

    fn worker_row(name: &str, ssh: &str, root: &str) -> Value {
        json!({"name": name, "ssh": ssh, "root": root, "jobs": 3, "drain": false, "command": null})
    }

    #[test]
    fn splice_replaces_only_the_workers_block() {
        let b = "workers:\n  a:\n    root: /w\n";
        assert_eq!(splice_workers("", Some(b)), b);
        assert_eq!(splice_workers("# mine\n{}\n", Some(b)), format!("# mine\n{b}"));
        assert_eq!(splice_workers("boxes: {max: 1}", Some(b)), format!("boxes: {{max: 1}}\n{b}"));
        assert_eq!(splice_workers("workers: {x: {root: /x}}\nboxes: {max: 1}\n", Some(b)), format!("{b}boxes: {{max: 1}}\n"));
        assert_eq!(
            splice_workers("workers:\n  x:\n    root: /x\n\n  # about y\n  y: {root: /y}\n# about boxes\nboxes: {max: 1}\n", Some(b)),
            format!("{b}# about boxes\nboxes: {{max: 1}}\n")
        );
        assert_eq!(splice_workers("workers_old: 1\nworkers:\n  x: {root: /x}\n", None), "workers_old: 1\n");
        assert_eq!(splice_workers("# only workers\nworkers:\n  x: {root: /x}\n", None), "# only workers\n{}\n");
    }

    #[test]
    fn workers_save_keeps_the_rest_of_the_local_file() {
        let local = "# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n  old: {ssh: mrc@old.lan, root: ~/dat}\n# trailing note\nreview:\n  auto: true\n";
        let (tmp, conn) = workers_bundle(local);
        let path = tmp.path().join("config/local/t/profile.yaml");
        let repos = std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap();
        let default = std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap();
        let read = workers_read(tmp.path()).unwrap();
        assert_eq!(read["workers"][0]["name"], "old");
        assert_eq!(read["revision"], file_revision(&path).unwrap());
        let saved = workers_save(tmp.path(), &conn, json!({"revision": read["revision"], "workers": [
            {"name": "desk", "ssh": "mrc@desk.lan:2222", "root": "~/dat-worker", "jobs": 2, "drain": true, "command": null}]})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# my laptop\nboxes:\n  max: 1 # small box budget\nworkers:\n"), "{text}");
        assert!(text.ends_with("# trailing note\nreview:\n  auto: true\n"), "{text}");
        assert!(!text.contains("old"), "{text}");
        let p = profile::load(tmp.path(), "t").unwrap();
        assert_eq!(p.workers["desk"], profile::Worker { ssh: Some("mrc@desk.lan:2222".into()), root: "~/dat-worker".into(), jobs: 2, drain: true, command: None });
        assert_eq!(p.boxes.max, 1);
        assert!(p.review.auto);
        assert_eq!(saved["revision"], file_revision(&path).unwrap());
        // Only the local layer is written.
        assert_eq!(std::fs::read(tmp.path().join("profiles/t/repos.yaml")).unwrap(), repos);
        assert_eq!(std::fs::read(tmp.path().join("profiles/default/profile.yaml")).unwrap(), default);
        assert!(!tmp.path().join("profiles/t/profile.yaml").exists());
    }

    #[test]
    fn a_file_changed_since_the_form_loaded_is_not_overwritten() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
        let read = workers_read(tmp.path()).unwrap();
        let path = tmp.path().join("config/local/t/profile.yaml");
        std::fs::write(&path, "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, jobs: 1}\n").unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"revision": read["revision"], "workers": []})).unwrap_err().to_string();
        assert_eq!(e, "config/local/t/profile.yaml changed outside the app — reload");
        assert!(std::fs::read_to_string(&path).unwrap().contains("jobs: 1"));
    }

    #[test]
    fn workers_save_validates_and_keeps_workers_with_runs() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n");
        let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
        let e = format!("{:#}", workers_save(tmp.path(), &conn, json!({"revision": rev(), "workers": [worker_row("x", "nohost", "~/w")]})).unwrap_err());
        assert!(e.contains("worker x") && e.contains("user@host"), "{e}");
        let e = workers_save(tmp.path(), &conn, json!({"revision": rev(), "workers": [worker_row("x", "a@b", "~/w"), worker_row("x", "a@c", "~/v")]})).unwrap_err().to_string();
        assert!(e.contains("two workers are named x"), "{e}");
        assert!(workers_save(tmp.path(), &conn, json!({"revision": rev(), "workers": [], "extra": 1})).is_err(), "unknown fields are refused");
        conn.execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('K-1', 'IMPLEMENTING', 0, 0, '{\"worker\":\"desk\"}')", []).unwrap();
        for workers in [json!([]), json!([worker_row("desk", "mrc@desk.lan", "~/other")])] {
            let e = workers_save(tmp.path(), &conn, json!({"revision": rev(), "workers": workers})).unwrap_err().to_string();
            assert!(e.contains("worker desk has 1 unfinished run"), "{e}");
        }
        // A new address and drain are fine with runs there.
        let mut row = worker_row("desk", "mrc@10.0.0.9", "~/w");
        row["drain"] = json!(true);
        workers_save(tmp.path(), &conn, json!({"revision": rev(), "workers": [row]})).unwrap();
        let w = &profile::load(tmp.path(), "t").unwrap().workers["desk"];
        assert!(w.drain && w.ssh.as_deref() == Some("mrc@10.0.0.9"));
    }

    #[test]
    fn digest_is_fnv1a() {
        assert_eq!(crate::worker::digest(b""), "cbf29ce484222325");
        assert_eq!(crate::worker::digest(b"a"), "af63dc4c8601ec8c");
    }
```

- [ ] **Step 3: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- worker_validation_cases workers_serialize splice_replaces workers_save a_file_changed digest_is_fnv1a`
Expected: FAIL to compile: `to_yaml`, `splice_workers`, `workers_read`, `workers_save`, `file_revision` and `worker::digest` are not defined.

- [ ] **Step 4: Implement `digest`**

In `crates/dat/src/worker/mod.rs`, after `hostname`:

```rust
/// FNV-1a 64 of `bytes` as 16 hex digits: the local profile file's revision (settings) and a
/// setup context's `dat.setup` label. The same on every build and machine, unlike `DefaultHasher`.
pub fn digest(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}
```

- [ ] **Step 5: Implement `Worker::to_yaml`**

In `crates/dat/src/profile.rs`, inside `impl Worker`, after `transport_argv`:

```rust
    /// This entry as the YAML a save writes: only the fields that are set, `jobs` always.
    pub fn to_yaml(&self) -> Value {
        let mut m = serde_yaml::Mapping::new();
        if let Some(s) = &self.ssh {
            m.insert("ssh".into(), s.as_str().into());
        }
        m.insert("root".into(), self.root.as_str().into());
        m.insert("jobs".into(), Value::Number(serde_yaml::Number::from(self.jobs as u64)));
        if self.drain {
            m.insert("drain".into(), true.into());
        }
        if let Some(c) = &self.command {
            m.insert("command".into(), Value::Sequence(c.iter().map(|a| a.as_str().into()).collect()));
        }
        Value::Mapping(m)
    }
```

- [ ] **Step 6: Implement read and save**

In `crates/dat/src/settings.rs`, change the imports to:

```rust
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, io::Write, path::{Path, PathBuf}, process::Stdio};
```

Add after `fn document`:

```rust
/// One worker as Settings → Workers and `dat worker list` show it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerRow {
    pub name: String,
    #[serde(default)]
    pub ssh: Option<String>,
    pub root: String,
    pub jobs: usize,
    #[serde(default)]
    pub drain: bool,
    #[serde(default)]
    pub command: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkersSave {
    revision: String,
    workers: Vec<WorkerRow>,
}

/// Workers live only in config/local/<profile>/profile.yaml (spec §7.1).
fn workers_file(root: &Path) -> Result<(String, PathBuf)> {
    let name = profile::active_name(root);
    ensure!(identifier(&name), "invalid profile name");
    Ok((name.clone(), profile::overlay_dir(root, &name).join("profile.yaml")))
}

/// What a form loaded, so a save can tell the file changed since: the digest of its bytes.
pub fn file_revision(path: &Path) -> Result<String> {
    match std::fs::read(path) {
        Ok(b) => Ok(crate::worker::digest(&b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("none".into()),
        Err(e) => Err(e.into()),
    }
}

fn read_workers(path: &Path) -> Result<BTreeMap<String, profile::Worker>> {
    Ok(match document(path)?.get("workers") {
        Some(v) => serde_yaml::from_value(v.clone()).with_context(|| format!("{}: workers", path.display()))?,
        None => BTreeMap::new(),
    })
}

/// Held while a settings file is checked and replaced, across processes (the app, the CLI).
fn settings_lock(root: &Path) -> Result<std::fs::File> {
    let dir = root.join("data");
    std::fs::create_dir_all(&dir)?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("settings.lock"))?;
    f.lock()?;
    Ok(f)
}

pub fn workers_read(root: &Path) -> Result<Value> {
    let (name, path) = workers_file(root)?;
    let rows: Vec<WorkerRow> = read_workers(&path)?.into_iter()
        .map(|(n, w)| WorkerRow { name: n, ssh: w.ssh, root: w.root, jobs: w.jobs, drain: w.drain, command: w.command })
        .collect();
    Ok(json!({"profile": name, "file": path.display().to_string(), "exists": path.exists(),
        "revision": file_revision(&path)?, "workers": rows}))
}

/// `text` with its top-level `workers:` block replaced by `block`, or removed, and every
/// other line kept as it is. A file with no other keys (empty, comments, `{}`) gets the block
/// after its comments. A file left without keys gets `{}`, since an empty overlay would
/// replace the whole profile.
pub(crate) fn splice_workers(text: &str, block: Option<&str>) -> String {
    let block = block.unwrap_or("");
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let key = |l: &str| !l.starts_with([' ', '\t', '#']) && !l.trim().is_empty();
    let indented = |l: &str| l.starts_with([' ', '\t']) && !l.trim().is_empty();
    let is_workers = |l: &str| l.strip_prefix("workers:").is_some_and(|r| r.trim().is_empty() || r.starts_with([' ', '\t', '#']));
    let mut out = if let Some(start) = lines.iter().position(|l| is_workers(l)) {
        let mut end = start + 1;
        for (i, l) in lines.iter().enumerate().skip(start + 1) {
            if key(l) {
                break;
            }
            if indented(l) {
                end = i + 1;
            }
        }
        [lines[..start].concat(), block.to_string(), lines[end..].concat()].concat()
    } else if lines.iter().all(|l| !key(l) || l.trim() == "{}") {
        let kept: String = lines.iter().filter(|l| l.trim() != "{}").copied().collect();
        let sep = if kept.is_empty() || kept.ends_with('\n') { "" } else { "\n" };
        format!("{kept}{sep}{block}")
    } else {
        let sep = if text.ends_with('\n') { "" } else { "\n" };
        format!("{text}{sep}{block}")
    };
    if !out.lines().any(key) {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("{}\n");
    }
    out
}

/// The splice changed nothing but `workers`, and `workers` reads back as `want`.
fn verify_splice(old: &str, new: &str, want: &BTreeMap<String, profile::Worker>) -> Result<()> {
    let parse = |t: &str| -> Result<serde_yaml::Mapping> {
        match serde_yaml::from_str::<serde_yaml::Value>(t)? {
            serde_yaml::Value::Mapping(m) => Ok(m),
            serde_yaml::Value::Null => Ok(Default::default()),
            _ => bail!("the file is not a YAML mapping"),
        }
    };
    let (mut before, mut after) = (parse(old)?, parse(new)?);
    let got: BTreeMap<String, profile::Worker> = match after.remove("workers") {
        Some(v) => serde_yaml::from_value(v)?,
        None => BTreeMap::new(),
    };
    before.remove("workers");
    ensure!(before == after, "other settings in the file would change");
    ensure!(&got == want, "the workers block didn't read back as saved");
    Ok(())
}

pub fn workers_save(root: &Path, conn: &Connection, input: Value) -> Result<Value> {
    let save: WorkersSave = serde_json::from_value(input).context("workers: bad input")?;
    let (name, path) = workers_file(root)?;
    let mut want = BTreeMap::new();
    for r in save.workers {
        let w = profile::Worker { ssh: r.ssh.filter(|s| !s.is_empty()), root: r.root, jobs: r.jobs, drain: r.drain, command: r.command };
        w.check(&r.name).with_context(|| format!("worker {}", r.name))?;
        ensure!(want.insert(r.name.clone(), w).is_none(), "two workers are named {}", r.name);
    }
    let _lock = settings_lock(root)?;
    ensure!(file_revision(&path)? == save.revision, "config/local/{name}/profile.yaml changed outside the app — reload");
    for (n, old) in read_workers(&path)? {
        if want.get(&n).is_some_and(|w| w.root == old.root) {
            continue;
        }
        let unfinished: u64 = conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE state != 'DONE' AND json_extract(ctx, '$.worker') = ?1", [&n], |r| r.get(0))?;
        ensure!(unfinished == 0, "worker {n} has {unfinished} unfinished run(s): let them finish before removing it or changing its root");
    }
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let block = if want.is_empty() {
        None
    } else {
        let workers: serde_yaml::Mapping = want.iter().map(|(n, w)| (n.as_str().into(), w.to_yaml())).collect();
        let mut top = serde_yaml::Mapping::new();
        top.insert("workers".into(), serde_yaml::Value::Mapping(workers));
        Some(serde_yaml::to_string(&top)?)
    };
    let new = splice_workers(&text, block.as_deref());
    verify_splice(&text, &new, &want).context("can't change `workers:` in this file safely; edit it by hand (Open config file)")?;
    std::fs::create_dir_all(path.parent().context("profile directory")?)?;
    atomic_write(&path, new.as_bytes(), false)?;
    workers_read(root)
}
```

In `settings::apply`, add these arms before `_ => bail!("unknown settings action")`:

```rust
        "workers" => workers_read(root),
        "workers-save" => workers_save(root, conn, input),
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- worker_validation_cases workers_serialize splice_replaces workers_save a_file_changed digest_is_fnv1a`
Expected: PASS (7 tests).

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/tests/fixtures/workers/cases.json crates/dat/src/worker/mod.rs crates/dat/src/profile.rs crates/dat/src/settings.rs
git commit -m "feat(settings): read and save workers in the local layer only

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 2: The daemon answers `status`

A `{"status": StatusArgs}` message gets back `{"capacity": Capacity}` on the same connection. Nothing goes to the op store, so polling every 30 s leaves no op dirs behind. An older daemon answers `rpc: unknown message`, and the laptop turns that into "update dat on <worker>".

The worker computes the answer from facts it gathers itself: Docker, Sysbox, image tags, its own boxes, the worktrees mount, git and setsid. Its box limits come from `daemon::worker_boxes`. `jobs_max`, which no code read before this plan, gets `worker_jobs_max`; Plan 3 enforces it. Pure functions turn the facts into runnable verdicts and doctor checks, so the tests need no Docker.

**Files:**
- Create: `crates/dat/src/worker/status.rs`
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod status;`), `crates/dat/src/worker/proto.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/stack.rs` (`SYSBOX_FIX`), `crates/dat/src/settings.rs` (uses `SYSBOX_FIX`)

**Interfaces:**
- Consumes: `stack::{BoxInfo, Limits, limits, list, parse_ps, PS_FORMAT, mount_ok, MOUNT_FIX, gib, valid_key, BOX_IMAGE, EGRESS_IMAGE}`, `runner::{docker_supported, MIN_DOCKER, root_match_columns, RootMatch}`, `images::check_image_name`, `daemon::worker_boxes`.
- Produces:
  - `proto::Msg::Status(Value)` (wire `{"status": {...}}`) and `proto::Msg::Capacity(Value)` (wire `{"capacity": {...}}`).
  - `worker::status::{SETUP_IMAGES: &[&str] = ["dat/box", "dat/egress", "dat/proxy", "dat/agent-base"], MAX_REPOS = 64, MAX_PLAIN = 32, MAX_AGENT_IMAGES = 16}`.
  - `StatusArgs { agent_images: Vec<String>, repos: Vec<RepoNeeds> }`.
  - `RepoNeeds { name: String, image: Option<String>, stack: Option<StackNeeds> }`.
  - `StackNeeds { memory: u64, open: bool, plain: Vec<String> }`.
  - `Capacity { version, protocol, arch, docker: Option<String>, sysbox, boxes: BoxLoad, jobs: Jobs, ops: usize, images: BTreeMap<String, String>, repos: BTreeMap<String, Runnable>, checks: Vec<Check> }`, with `#[serde(default)]` everywhere so that Plan 3 can grow it.
  - `BoxLoad { budget: u64, used: u64, max: usize, running: usize, mine: Vec<MyBox> }`, `MyBox { key, repo, memory: u64, running: bool }`.
  - `Jobs { running: usize, mine: usize, max: Option<usize> }`.
  - `Runnable { ok: bool, why: String }`.
  - `Check { name, ok, warn, detail }`, with `Check::ok(name, detail)`, `Check::warn(..)` and `Check::fail(..)`.
  - `Facts` and `gather(docker: Option<&str>, root: &Path) -> Facts` (async).
  - `runnable(n: &RepoNeeds, agent_images: &[String], f: &Facts, budget: u64) -> Runnable`.
  - `checks(f: &Facts, worktrees: &Path) -> Vec<Check>`; image checks are named `Image <name>`.
  - `capacity(f, args, limits, jobs, ops, owners, client, worktrees) -> Capacity`, `check_args(&StatusArgs) -> Result<()>`, `tagged(image) -> String`.
  - `daemon::worker_jobs_max(root: &Path) -> Result<Option<usize>>`.
  - `stack::SYSBOX_FIX: &str`.

- [ ] **Step 1: Write the failing tests**

Add to the `tests` module of `crates/dat/src/worker/proto.rs`, inside `messages_match_the_wire_format`:

```rust
        wire(&Msg::Status(json!({"repos": []})), r#"{"status":{"repos":[]}}"#);
        wire(&Msg::Capacity(json!({"version": "0.1.0"})), r#"{"capacity":{"version":"0.1.0"}}"#);
```

Create `crates/dat/src/worker/status.rs` with only its test module for now:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GB: u64 = 1 << 30;

    fn facts() -> Facts {
        Facts {
            docker: Some("29.1.2".into()), sysbox: true, mount_ok: Some(true), git: true, setsid: true,
            tags: ["dat/agent-base:latest", "dat/proxy:latest", "dat/box:latest", "dat/egress:latest", "atlas-app:latest", "node:20"]
                .map(String::from).into(),
            ..Default::default()
        }
    }

    fn needs(stack: Option<StackNeeds>) -> RepoNeeds {
        RepoNeeds { name: "r".into(), image: Some("node:20".into()), stack }
    }

    fn st(memory: u64, open: bool, plain: &[&str]) -> Option<StackNeeds> {
        Some(StackNeeds { memory, open, plain: plain.iter().map(|s| s.to_string()).collect() })
    }

    #[test]
    fn images_get_latest_unless_tagged() {
        assert_eq!(tagged("dat/box"), "dat/box:latest");
        assert_eq!(tagged("node:20"), "node:20");
        assert_eq!(tagged("localhost:5000/x"), "localhost:5000/x:latest");
        assert_eq!(tagged("x@sha256:ab"), "x@sha256:ab");
    }

    #[test]
    fn a_repo_runs_where_its_images_and_box_needs_are() {
        let agents = vec!["dat/agent-base".to_string()];
        let why = |n: RepoNeeds, f: Facts| runnable(&n, &agents, &f, 8 * GB).why;
        assert!(runnable(&needs(None), &agents, &facts(), 8 * GB).ok);
        assert!(runnable(&needs(st(4 * GB, true, &["atlas-app"])), &agents, &facts(), 8 * GB).ok);
        assert!(why(needs(None), Facts { docker: None, ..facts() }).contains("Docker"));
        assert!(why(needs(None), Facts { tags: Default::default(), ..facts() }).contains("dat/agent-base:latest"));
        assert!(why(needs(st(4 * GB, false, &[])), Facts { sysbox: false, ..facts() }).contains("Sysbox"));
        assert!(why(needs(st(GB, false, &[])), Facts { mount_ok: Some(false), ..facts() }).contains("nosuid"));
        assert!(why(needs(st(16 * GB, false, &[])), facts()).contains("budget"));
        assert!(why(needs(st(GB, false, &["atlas-rabbit"])), facts()).contains("atlas-rabbit:latest"));
        let mut no_egress = facts();
        no_egress.tags.remove("dat/egress:latest");
        assert!(runnable(&needs(st(GB, false, &[])), &agents, &no_egress, 8 * GB).ok, "proxy boxes need no egress image");
        assert!(why(needs(st(GB, true, &[])), no_egress).contains("dat/egress"));
    }

    #[test]
    fn other_laptops_boxes_are_only_counted() {
        let b = |key: &str, memory: u64, running: bool| BoxInfo {
            key: key.into(), root: String::new(), repo: "r".into(), memory, volume: "v".into(), proxy_key: String::new(), managed: true, running,
        };
        let f = Facts { boxes: vec![b("MINE-1", 2 * GB, true), b("THEIRS-1", 4 * GB, true), b("MINE-2", GB, false)], ..facts() };
        let owners = vec![("MINE-1".to_string(), "me".to_string()), ("MINE-2".into(), "me".into()), ("THEIRS-1".into(), "them".into())];
        let c = capacity(&f, &StatusArgs::default(), &Limits { budget: 16 * GB, max: 3 }, Jobs::default(), 0, &owners, "me", Path::new("/w/data/worktrees"));
        assert_eq!((c.boxes.running, c.boxes.used, c.boxes.max, c.boxes.budget), (2, 6 * GB, 3, 16 * GB));
        assert_eq!(c.boxes.mine.iter().map(|m| m.key.as_str()).collect::<Vec<_>>(), ["MINE-1", "MINE-2"]);
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("THEIRS") && !text.contains("them"), "{text}");
        assert_eq!((c.version.as_str(), c.protocol), (env!("CARGO_PKG_VERSION"), crate::worker::proto::VERSION));
    }

    #[test]
    fn checks_print_the_exact_fix() {
        let wt = Path::new("/home/u/w/data/worktrees");
        let find = |f: Facts, name: &str| checks(&f, wt).into_iter().find(|c| c.name == name).unwrap();
        assert!(checks(&facts(), wt).iter().all(|c| c.ok), "{:?}", checks(&facts(), wt));
        let d = find(Facts { docker: None, docker_denied: true, ..facts() }, "Docker");
        assert!(!d.ok && d.detail.contains("sudo usermod -aG docker $USER"), "{}", d.detail);
        assert!(find(Facts { docker: Some("27.5.1".into()), ..facts() }, "Docker").detail.contains("28 or newer"));
        let m = find(Facts { mount_ok: Some(false), ..facts() }, "Worktrees mount");
        assert!(m.detail.contains("sudo mount --bind -o nosuid,nodev /home/u/w/data/worktrees") && m.detail.contains("/etc/fstab"), "{}", m.detail);
        assert!(find(Facts { sysbox: false, ..facts() }, "Sysbox").detail.contains("sysbox-runc"));
        assert!(!find(Facts { git: false, ..facts() }, "Git").ok);
        assert!(!find(Facts { tags: Default::default(), ..facts() }, "Image dat/box").ok);
    }

    #[test]
    fn status_questions_are_bounded() {
        let check = |v: serde_json::Value| check_args(&serde_json::from_value(v).unwrap());
        assert!(check(json!({"agent_images": ["dat/agent-base"], "repos": [
            {"name": "calc", "image": "node:20", "stack": {"memory": 1, "open": false, "plain": ["atlas-app"]}}]})).is_ok());
        assert!(check(json!({"repos": [{"name": "a/b"}]})).is_err());
        assert!(check(json!({"repos": [{"name": "x", "image": "-oops"}]})).is_err());
        assert!(check(json!({"agent_images": ["a b"]})).is_err());
        assert!(check(json!({"repos": [{"name": "x", "stack": {"memory": 1, "open": false, "plain": ["atlas-app:dev"]}}]})).is_err());
        assert!(check(json!({"repos": [{"name": "x"}, {"name": "x"}]})).is_err());
        let many: Vec<serde_json::Value> = (0..65).map(|i| json!({"name": format!("r{i}")})).collect();
        assert!(check(json!({"repos": many})).is_err());
        assert!(serde_json::from_value::<StatusArgs>(json!({"repos": [], "paths": ["/etc"]})).is_err(), "unknown fields are refused");
    }
}
```

Add to the `tests` module of `crates/dat/src/worker/daemon.rs`:

```rust
    #[tokio::test]
    async fn status_names_only_the_asking_laptops_runs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 3}\njobs_max: 4\n").unwrap();
        let _d = up(tmp.path()).await;
        let sock = socket_path(tmp.path());
        let mut a = Client::hello_as(&sock, "laptop-a").await;
        let mut job = serde_json::to_value(fake_job(&["l1", "l2", "l3", "l4"], 300)).unwrap();
        job["id"] = json!("job-of-a");
        a.send(&start("op-of-a", "agent_job", job)).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { .. })));
        let ask = json!({"agent_images": ["dat/agent-base"], "repos": [{"name": "calc", "image": "dat/agent-base"}]});
        let mut b = Client::hello_as(&sock, "laptop-b").await;
        b.send(&Msg::Status(ask.clone())).await;
        let Some(Msg::Capacity(v)) = b.recv().await else { panic!("no capacity") };
        let cap: super::super::status::Capacity = serde_json::from_value(v.clone()).unwrap();
        assert_eq!((cap.version.as_str(), cap.protocol), (env!("CARGO_PKG_VERSION"), proto::VERSION));
        assert_eq!((cap.jobs.running, cap.jobs.mine, cap.jobs.max, cap.ops), (1, 0, Some(4), 1));
        assert_eq!(cap.boxes.max, 3);
        assert!(cap.docker.is_none(), "in-process daemons never ask the host's Docker");
        assert!(!cap.repos["calc"].ok && cap.repos["calc"].why.contains("Docker"), "{:?}", cap.repos);
        let text = v.to_string();
        for private in ["job-of-a", "op-of-a", "laptop-a", "sekrit-token"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
        a.send(&Msg::Status(ask)).await;
        loop {
            match a.recv().await {
                Some(Msg::Capacity(v)) => break assert_eq!(v["jobs"]["mine"], 1),
                Some(_) => continue,
                None => panic!("closed"),
            }
        }
        b.send(&Msg::Status(json!({"repos": [{"name": "../x"}]}))).await;
        assert!(matches!(b.recv().await, Some(Msg::Error(e)) if e.starts_with("status:")));
    }

    #[test]
    fn the_worker_owner_caps_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
        std::fs::create_dir_all(tmp.path().join("config/local/worker")).unwrap();
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "boxes: {max: 1}\n").unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), None);
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 2\n").unwrap();
        assert_eq!(worker_jobs_max(tmp.path()).unwrap(), Some(2));
        std::fs::write(tmp.path().join("config/local/worker/profile.yaml"), "jobs_max: 0\n").unwrap();
        assert!(worker_jobs_max(tmp.path()).is_err());
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- messages_match images_get_latest a_repo_runs other_laptops_boxes checks_print status_questions status_names_only the_worker_owner_caps`
Expected: FAIL to compile: `Msg::Status`, the `status` module and `worker_jobs_max` don't exist yet.

- [ ] **Step 3: Add the messages**

In `crates/dat/src/worker/proto.rs`, add to `enum Msg` after `Relay { … }`:

```rust
    /// The laptop asks for the worker's status (`worker::status::StatusArgs`); not an op, so
    /// nothing is stored.
    Status(Value),
    /// The answer to `status`: a `worker::status::Capacity`.
    Capacity(Value),
```

- [ ] **Step 4: Move the Sysbox hint into `stack`**

In `crates/dat/src/stack.rs`, after `MOUNT_FIX`:

```rust
pub const SYSBOX_FIX: &str = "install Sysbox (https://github.com/nestybox/sysbox); on Fedora use the static binaries from the Ubuntu .deb and register `sysbox-runc` in /etc/docker/daemon.json";
```

In `settings::doctor`, replace the Sysbox `fail(...)` string literal with `crate::stack::SYSBOX_FIX.into()`:

```rust
        out.push(if runtimes.contains("sysbox-runc") { ok("Sysbox", "runtime registered".into()) }
            else { fail("Sysbox", crate::stack::SYSBOX_FIX.into()) });
```

- [ ] **Step 5: Write `worker/status.rs`**

Add `pub mod status;` to `crates/dat/src/worker/mod.rs`. Then put this above the test module in `crates/dat/src/worker/status.rs`:

```rust
//! Worker status (spec §7.3, §9): what `dat worker status | check | setup`, `dat doctor` and
//! `dat stack ls` learn from a worker. Plan 3 places runs with the same answer. The daemon
//! answers `{"status": StatusArgs}` with `{"capacity": Capacity}`, and nothing goes to its op
//! store. It reveals dat's version, Docker and Sysbox presence, the box budget, running boxes
//! and jobs (the asking laptop's boxes by key, other laptops' as counts), which of the asked
//! repositories can run, and doctor checks. It holds no path outside the worker root, and no
//! raw Docker error text.

use crate::stack::{BoxInfo, Limits};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

/// Images `dat worker setup` builds on a worker.
pub const SETUP_IMAGES: &[&str] = &["dat/box", "dat/egress", "dat/proxy", "dat/agent-base"];
/// Repositories one status question may name.
pub const MAX_REPOS: usize = 64;
/// Plain preload images per repository.
pub const MAX_PLAIN: usize = 32;
/// Agent images one question may name.
pub const MAX_AGENT_IMAGES: usize = 16;
const PROXY_IMAGE: &str = "dat/proxy";
/// One Docker or tool call while gathering facts, at most.
const PROBE_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {
    /// Images of the laptop's agent roles (config/agents.yaml).
    #[serde(default)]
    pub agent_images: Vec<String>,
    #[serde(default)]
    pub repos: Vec<RepoNeeds>,
}

/// What a repository needs from a worker; the laptop sends it, the worker judges it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoNeeds {
    pub name: String,
    /// The gate image (`repo.image`) of a repository without a stack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<StackNeeds>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackNeeds {
    /// `stack.memory` in bytes.
    pub memory: u64,
    /// `network: open`: needs dat/egress.
    pub open: bool,
    /// `preload_images` entries without a context: they must exist as `<image>:latest`.
    #[serde(default)]
    pub plain: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capacity {
    /// dat's package version on the worker.
    pub version: String,
    pub protocol: u32,
    pub arch: String,
    /// The Docker server's version; `None` when Docker doesn't answer this user.
    pub docker: Option<String>,
    pub sysbox: bool,
    pub boxes: BoxLoad,
    pub jobs: Jobs,
    /// Ops running on the worker, every laptop's.
    pub ops: usize,
    /// Setup images present, with their `dat.setup` label ("" when they have none).
    pub images: BTreeMap<String, String>,
    pub repos: BTreeMap<String, Runnable>,
    pub checks: Vec<Check>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoxLoad {
    pub budget: u64,
    /// `stack.memory` of the running boxes of this worker's root.
    pub used: u64,
    pub max: usize,
    pub running: usize,
    /// The asking laptop's boxes, running or not.
    pub mine: Vec<MyBox>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MyBox {
    pub key: String,
    pub repo: String,
    pub memory: u64,
    pub running: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Jobs {
    pub running: usize,
    pub mine: usize,
    /// The worker owner's `jobs_max`; Plan 3 enforces it.
    pub max: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Runnable {
    pub ok: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// A doctor row, shaped like `settings::doctor`'s.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub warn: bool,
    pub detail: String,
}

impl Check {
    pub fn ok(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: true, warn: false, detail: detail.into() }
    }
    pub fn warn(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: true, warn: true, detail: detail.into() }
    }
    pub fn fail(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: false, warn: false, detail: detail.into() }
    }
}

/// What the worker found out about itself.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub docker: Option<String>,
    /// `docker version` failed with "permission denied": the user isn't in the docker group.
    pub docker_denied: bool,
    pub sysbox: bool,
    /// `repository:tag` of every local image.
    pub tags: BTreeSet<String>,
    pub setup_labels: BTreeMap<String, String>,
    /// This root's boxes on this Docker.
    pub boxes: Vec<BoxInfo>,
    /// `None`: findmnt couldn't tell.
    pub mount_ok: Option<bool>,
    pub git: bool,
    pub setsid: bool,
}

/// `image` with `:latest` unless it names a tag or digest.
pub fn tagged(image: &str) -> String {
    let last = image.rsplit('/').next().unwrap_or(image);
    if image.contains('@') || last.contains(':') { image.to_string() } else { format!("{image}:latest") }
}

pub fn check_args(a: &StatusArgs) -> Result<()> {
    ensure!(a.repos.len() <= MAX_REPOS && a.agent_images.len() <= MAX_AGENT_IMAGES,
        "at most {MAX_REPOS} repositories and {MAX_AGENT_IMAGES} agent images");
    let image = |i: &str| -> Result<()> {
        ensure!(!i.is_empty() && i.len() <= 256 && !i.starts_with('-') && !i.chars().any(|c| c.is_whitespace() || c.is_control()),
            "{i:?} is not an image name");
        Ok(())
    };
    for i in &a.agent_images {
        image(i)?;
    }
    let mut seen = BTreeSet::new();
    for r in &a.repos {
        ensure!(crate::stack::valid_key(&r.name) && seen.insert(r.name.as_str()), "repository name {:?} is invalid or named twice", r.name);
        if let Some(i) = &r.image {
            image(i)?;
        }
        if let Some(s) = &r.stack {
            ensure!(s.plain.len() <= MAX_PLAIN, "{}: at most {MAX_PLAIN} preload images", r.name);
            for p in &s.plain {
                crate::worker::images::check_image_name(p)?;
            }
        }
    }
    Ok(())
}

async fn output(prog: &str, args: &[&str]) -> Option<Output> {
    let mut c = tokio::process::Command::new(prog);
    c.args(args).stdin(Stdio::null()).kill_on_drop(true);
    tokio::time::timeout(PROBE_LIMIT, c.output()).await.ok()?.ok()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// The facts behind a status answer. `docker` is `None` in in-process tests: they must not
/// touch the host's Docker.
pub async fn gather(docker: Option<&str>, root: &Path) -> Facts {
    let ran = |o: &Option<Output>| o.as_ref().is_some_and(|o| o.status.success());
    let mut f = Facts {
        git: ran(&output("git", &["--version"]).await),
        setsid: ran(&output("setsid", &["--version"]).await),
        ..Default::default()
    };
    let wt = root.join("data/worktrees");
    f.mount_ok = match std::fs::create_dir_all(&wt) {
        Ok(()) => crate::stack::mount_ok(&wt).ok(),
        Err(_) => None,
    };
    let Some(d) = docker else { return f };
    match output(d, &["version", "--format", "{{.Server.Version}}"]).await {
        Some(o) if o.status.success() => f.docker = Some(stdout(&o)).filter(|v| !v.is_empty()),
        Some(o) => f.docker_denied = String::from_utf8_lossy(&o.stderr).to_lowercase().contains("permission denied"),
        None => {}
    }
    if f.docker.is_none() {
        return f;
    }
    if let Some(o) = output(d, &["info", "--format", "{{json .Runtimes}}"]).await {
        f.sysbox = stdout(&o).contains("sysbox-runc");
    }
    if let Some(o) = output(d, &["images", "--format", "{{.Repository}}:{{.Tag}}"]).await {
        f.tags = stdout(&o).lines().map(|l| l.trim().to_string()).filter(|l| !l.contains("<none>")).collect();
    }
    for img in SETUP_IMAGES {
        if f.tags.contains(&tagged(img)) {
            let label = output(d, &["image", "inspect", "-f", "{{index .Config.Labels \"dat.setup\"}}", img]).await
                .map(|o| stdout(&o)).unwrap_or_default();
            f.setup_labels.insert(img.to_string(), if label == "<no value>" { String::new() } else { label });
        }
    }
    if let Some(o) = output(d, &["ps", "-a", "--filter", "label=dat.box", "--format", crate::stack::PS_FORMAT]).await {
        f.boxes = crate::stack::parse_ps(&String::from_utf8_lossy(&o.stdout)).into_iter()
            .filter(|b| crate::runner::root_match_columns(root, &b.root) == crate::runner::RootMatch::Ours)
            .collect();
    }
    f
}

/// Can repository `n` run on this worker? The first missing piece is the reason.
pub fn runnable(n: &RepoNeeds, agent_images: &[String], f: &Facts, budget: u64) -> Runnable {
    let no = |why: String| Runnable { ok: false, why };
    if f.docker.is_none() {
        return no("Docker isn't running for the worker's user".into());
    }
    let has = |img: &str| f.tags.contains(&tagged(img));
    let hint = |img: &str| if SETUP_IMAGES.contains(&img) { "`dat worker setup` builds it" } else { "build or pull it on the worker" };
    let mut need: Vec<&str> = agent_images.iter().map(String::as_str).collect();
    need.push(PROXY_IMAGE);
    if let Some(i) = &n.image {
        need.push(i);
    }
    if let Some(s) = &n.stack {
        need.push(crate::stack::BOX_IMAGE);
        if s.open {
            need.push(crate::stack::EGRESS_IMAGE);
        }
    }
    if let Some(missing) = need.iter().find(|i| !has(i)) {
        return no(format!("needs image {} ({})", tagged(missing), hint(missing)));
    }
    if let Some(s) = &n.stack {
        if !f.sysbox {
            return no("needs Sysbox for its box".into());
        }
        if f.mount_ok != Some(true) {
            return no("the worker's data/worktrees isn't on a nosuid,nodev mount".into());
        }
        if s.memory > budget {
            return no(format!("stack.memory {} is over the worker's box memory budget {}", crate::stack::gib(s.memory), crate::stack::gib(budget)));
        }
        if let Some(p) = s.plain.iter().find(|p| !has(p)) {
            return no(format!("needs preload image {p}:latest (no context to build it from: build or pull it on the worker)"));
        }
    }
    Runnable { ok: true, why: String::new() }
}

/// The worker doctor (spec §9): each requirement, with the exact fix. dat runs none of them.
pub fn checks(f: &Facts, worktrees: &Path) -> Vec<Check> {
    let mut out = vec![match (&f.docker, f.docker_denied) {
        (Some(v), _) if crate::runner::docker_supported(v) => Check::ok("Docker", v.clone()),
        (Some(v), _) => Check::fail("Docker", format!("Docker {} or newer is needed (this daemon reports {v:?}); upgrade Docker", crate::runner::MIN_DOCKER)),
        (None, true) => Check::fail("Docker", "this user can't use Docker: `sudo usermod -aG docker $USER`, then log in again"),
        (None, false) => Check::fail("Docker", "install Docker and start it: `sudo systemctl enable --now docker`"),
    }];
    out.push(if f.sysbox { Check::ok("Sysbox", "runtime registered") } else { Check::fail("Sysbox", crate::stack::SYSBOX_FIX) });
    out.push(if f.git { Check::ok("Git", "installed") } else { Check::fail("Git", "install git") });
    out.push(if f.setsid { Check::ok("setsid", "installed") } else { Check::fail("setsid", "install util-linux, whose setsid starts the daemon") });
    let dir = worktrees.display().to_string();
    out.push(match f.mount_ok {
        Some(true) => Check::ok("Worktrees mount", "nosuid,nodev"),
        Some(false) => Check::fail("Worktrees mount", crate::stack::MOUNT_FIX.replace("<dir>", &dir)),
        None => Check::fail("Worktrees mount", format!("couldn't check the mount of {dir}: install util-linux (findmnt)")),
    });
    for img in SETUP_IMAGES {
        let name = format!("Image {img}");
        out.push(if f.tags.contains(&tagged(img)) { Check::ok(&name, "present") }
            else { Check::fail(&name, "missing: run `dat worker setup <name>` on the laptop") });
    }
    out
}

/// The answer to `status` from the worker's facts. `owners` are (box key, laptop) pairs;
/// only `client`'s boxes are named.
#[allow(clippy::too_many_arguments)]
pub fn capacity(f: &Facts, args: &StatusArgs, l: &Limits, jobs: Jobs, ops: usize, owners: &[(String, String)], client: &str, worktrees: &Path) -> Capacity {
    let owner = |k: &str| owners.iter().find(|(key, _)| key == k).map(|(_, c)| c.as_str());
    let running: Vec<&BoxInfo> = f.boxes.iter().filter(|b| b.running).collect();
    let boxes = BoxLoad {
        budget: l.budget,
        max: l.max,
        running: running.len(),
        used: running.iter().map(|b| b.memory).sum(),
        mine: f.boxes.iter().filter(|b| owner(&b.key) == Some(client))
            .map(|b| MyBox { key: b.key.clone(), repo: b.repo.clone(), memory: b.memory, running: b.running })
            .collect(),
    };
    Capacity {
        version: env!("CARGO_PKG_VERSION").into(),
        protocol: super::proto::VERSION,
        arch: std::env::consts::ARCH.into(),
        docker: f.docker.clone(),
        sysbox: f.sysbox,
        boxes,
        jobs,
        ops,
        images: f.setup_labels.clone(),
        repos: args.repos.iter().map(|n| (n.name.clone(), runnable(n, &args.agent_images, f, l.budget))).collect(),
        checks: checks(f, worktrees),
    }
}
```

- [ ] **Step 6: Answer `status` in the daemon**

In `crates/dat/src/worker/daemon.rs`:

1. Add to `struct Daemon`, after `files_slots`:

```rust
    /// Status answers being prepared at once: each runs a few bounded docker calls.
    status_slots: Arc<Semaphore>,
```

2. In `serve`, add `status_slots: Arc::new(Semaphore::new(2)),` to the `Daemon { … }` literal, after `files_slots: …`.

3. After `worker_boxes`, add:

```rust
/// The worker owner's cap on agent jobs at once (spec §4.4, §9): `jobs_max` beside `boxes:`.
/// Reported in status; Plan 3 enforces it.
pub fn worker_jobs_max(root: &Path) -> Result<Option<usize>> {
    let p = root.join("config/local/worker/profile.yaml");
    if !p.exists() {
        return Ok(None);
    }
    let doc: serde_yaml::Value = serde_yaml::from_str(&std::fs::read_to_string(&p)?).with_context(|| p.display().to_string())?;
    match doc.get("jobs_max") {
        None => Ok(None),
        Some(v) => {
            let n: usize = serde_yaml::from_value(v.clone()).with_context(|| format!("{}: jobs_max", p.display()))?;
            ensure!(n >= 1, "{}: jobs_max must be at least 1", p.display());
            Ok(Some(n))
        }
    }
}
```

4. In `Daemon::handle`, add an arm before `other => …`:

```rust
            Msg::Status(args) => match self.status_slots.clone().try_acquire_owned() {
                Err(_) => me.send(Msg::Error("status: two answers are being prepared already; ask again".into())).await,
                Ok(permit) => {
                    let (this, tx, client) = (self.clone(), me.tx.clone(), me.client.clone());
                    tokio::spawn(async move {
                        let reply = match this.answer_status(&client, args).await {
                            Ok(c) => Msg::Capacity(serde_json::to_value(c).unwrap_or(Value::Null)),
                            Err(e) => Msg::Error(format!("status: {e:#}")),
                        };
                        drop(permit);
                        let _ = tx.send(reply).await;
                    });
                }
            },
```

5. In `impl Daemon`, after `owners`, add:

```rust
    /// Agent jobs running here, every laptop's, and those of `client`'s.
    fn job_counts(&self, client: &str) -> (usize, usize) {
        let ids: Vec<String> = self.live.lock().unwrap().keys().cloned().collect();
        let (mut all, mut mine) = (0, 0);
        for id in ids {
            let Ok(meta) = self.ops.meta(&id) else { continue };
            if meta.op != "agent_job" {
                continue;
            }
            all += 1;
            let owner = |j: &String| std::fs::read_to_string(self.root.join("data/jobs").join(j).join(".owner")).ok();
            if meta.job.as_ref().and_then(owner).is_some_and(|o| o == client) {
                mine += 1;
            }
        }
        (all, mine)
    }

    /// `status` for `client` (spec §7.3); a bad question is refused without echoing it.
    async fn answer_status(&self, client: &str, args: Value) -> Result<super::status::Capacity> {
        let args: super::status::StatusArgs = serde_json::from_value(args).map_err(|_| anyhow!("bad arguments"))?;
        super::status::check_args(&args)?;
        let facts = super::status::gather(self.host_docker.as_deref(), &self.root).await;
        let limits = crate::stack::limits(&worker_boxes(&self.root)?)?;
        let (running, mine) = self.job_counts(client);
        let jobs = super::status::Jobs { running, mine, max: worker_jobs_max(&self.root)? };
        let ops = self.live.lock().unwrap().len();
        Ok(super::status::capacity(&facts, &args, &limits, jobs, ops, &self.owners(), client, &self.root.join("data/worktrees")))
    }
```

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- messages_match images_get_latest a_repo_runs other_laptops_boxes checks_print status_questions status_names_only the_worker_owner_caps`
Expected: PASS (8 tests).

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src/worker/status.rs crates/dat/src/worker/mod.rs crates/dat/src/worker/proto.rs crates/dat/src/worker/daemon.rs crates/dat/src/stack.rs crates/dat/src/settings.rs
git commit -m "feat(worker): the daemon answers status without storing an op

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 3: Tool connections and `dat worker list | add | rm | drain | check | status`

`ToolConn` is a short-lived connection, unlike `RemoteExecutor`. It writes no pid, seq or pending-cancel files, so it never disturbs `dat serve`'s connection or the fault-injection scripts that use `rpc.pid`. It never reconnects, and its caller bounds it. `status_all` probes every worker in parallel, each within the limit.

The laptop-side `dat worker` commands use the laptop's root and profile. Only `daemon`, `rpc` and `relay` keep the worker rules: they need `--root`, and git runs in worker mode.

The global `--root` would clash with a subcommand's own `--root`, so `dat worker add` names the worker's root with `--worker-root`.

**Files:**
- Create: `crates/dat/src/worker/client.rs`, `crates/dat/src/worker/cli.rs`
- Modify: `crates/dat/src/worker/mod.rs`, `crates/dat/src/worker/status.rs`, `crates/dat/src/worker/remote.rs`, `crates/dat/src/profile.rs`, `crates/dat/src/main.rs`, `crates/dat/tests/worker_cli.rs`

**Interfaces:**
- Consumes: Task 1's `settings::{workers_read, workers_save, WorkerRow}`. Task 2's `status::{StatusArgs, RepoNeeds, StackNeeds, Capacity, Runnable, Check}` and `proto::Msg::{Status, Capacity}`. `proto::{check_hello_reply, read_line_capped, write_msg}`, `remote::remote_error`, `config::load_agents`.
- Produces:
  - `worker::client_id(root: &Path) -> String`.
  - `worker::client::ToolConn { pub worker: String, pub rtt: Duration }` with:
    - `open(name: &str, argv: &[String], client: &str) -> Result<ToolConn>`;
    - `over(name, r: Box<dyn AsyncRead + Send + Unpin>, w: Box<dyn AsyncWrite + Send + Unpin>, client, child: Option<Child>, stderr: Arc<Mutex<Vec<u8>>>) -> Result<ToolConn>`;
    - `status(&mut self, &StatusArgs) -> Result<Capacity>`;
    - `call(&mut self, op: &str, args: Value, data: Option<Arc<Vec<u8>>>, on_event: impl FnMut(&Value)) -> Result<Value>`. The data is sent as chunks when an event is `{"context": "send"}`.
  - `status::WorkerStatus { name, drain: bool, jobs: usize, reachable: bool, rtt_ms: Option<u64>, error: Option<String>, capacity: Option<Capacity> }`.
  - `status::laptop_needs(root: &Path, p: &Profile) -> (StatusArgs, BTreeMap<String, Runnable>)`.
  - `status::probe(name, w: &Worker, args, own, client, limit: Duration) -> WorkerStatus`.
  - `status::status_all(root, p, only: &[String], limit) -> Vec<WorkerStatus>`, in the order of `p.workers`.
  - `status::summary(&WorkerStatus) -> String`.
  - `profile::Worker::ssh_args(&self) -> Option<String>`, e.g. `"-p 2222 mrc@desk"`.
  - `worker::cli::{STATUS_TIMEOUT = 15 s, CHECK_TIMEOUT = 120 s}`.
  - `worker::cli::list(root, json)`, `add(root, conn, name, ssh, worker_root, jobs)`, `rm(root, conn, name)` and `drain(root, conn, name, on)`, each returning `Result<()>`.
  - `worker::cli::check(root, name, json) -> Result<bool>`, `check_rows(root, p, name, w, limit) -> Vec<Check>` and `status(root, names, json) -> Result<()>`.
  - The CLI: `dat --version` prints `dat <version>`, and `WorkerCmd::{List, Add, Rm, Check, Setup, Drain, Status}`. `Setup` is wired in Task 5.

- [ ] **Step 1: Write the failing tests**

Create `crates/dat/src/worker/client.rs` with only its tests for now:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::{self, socket_path};
    use crate::worker::testing::FakeExecutor;

    pub(crate) async fn unix(sock: &std::path::Path) -> ToolConn {
        let (r, w) = tokio::net::UnixStream::connect(sock).await.unwrap().into_split();
        ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap()
    }

    #[tokio::test]
    async fn a_tool_connection_measures_its_round_trip_and_asks() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = daemon::spawn(tmp.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
        let mut c = unix(&socket_path(tmp.path())).await;
        assert_eq!(c.worker, "w");
        assert!(c.rtt < Duration::from_secs(5));
        let cap = c.status(&StatusArgs::default()).await.unwrap();
        assert_eq!(cap.version, env!("CARGO_PKG_VERSION"));
        let reaped = c.call("reap", json!({"keep": ["K-1"]}), None, |_| {}).await.unwrap();
        assert!(reaped.to_string().contains("K-1"), "{reaped}");
        let e = c.call("nope", json!({}), None, |_| {}).await.unwrap_err().to_string();
        assert!(e.contains("unknown op nope"), "{e}");
    }

    #[tokio::test]
    async fn a_worker_that_never_answers_or_dies_is_an_error_not_a_hang() {
        let started = Instant::now();
        let hang = tokio::time::timeout(Duration::from_secs(1), ToolConn::open("w", &["sleep".into(), "30".into()], "laptop")).await;
        assert!(hang.is_err(), "the caller's timeout bounds it");
        let denied = ["sh", "-c", "echo 'Permission denied (publickey).' >&2; exit 255"].map(String::from);
        let e = ToolConn::open("w", &denied, "laptop").await.err().unwrap().to_string();
        assert!(e.contains("Permission denied (publickey)"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
```

Add to the `tests` module of `crates/dat/src/worker/status.rs`:

```rust
    #[tokio::test]
    async fn one_dead_worker_does_not_stall_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(),
            "workers:\n  hangs: {root: /tmp/h, command: [sleep, '30']}\n  dies: {root: /tmp/d, command: ['false']}\n", "{}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let started = std::time::Instant::now();
        let all = status_all(tmp.path(), &p, &[], Duration::from_secs(1)).await;
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert_eq!(all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["dies", "hangs"]);
        assert!(all.iter().all(|s| !s.reachable && s.capacity.is_none()));
        assert!(all[1].error.as_deref().unwrap().contains("no answer within 1 s"), "{:?}", all[1]);
        assert!(summary(&all[0]).starts_with("unreachable: "), "{}", summary(&all[0]));
    }

    #[test]
    fn setup_host_repos_stay_on_the_laptop() {
        let tmp = tempfile::tempdir().unwrap();
        crate::profile::test_bundle(tmp.path(), "{}\n",
            "calc: {vcs: local, source: /x}\nweb: {vcs: local, source: /y, commands: {setup_host: npm ci --ignore-scripts}}\n");
        let p = crate::profile::load(tmp.path(), "t").unwrap();
        let (args, own) = laptop_needs(tmp.path(), &p);
        assert_eq!(args.repos.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["calc"]);
        assert_eq!(args.agent_images, ["dat/agent-base"], "no config/agents.yaml: the default image");
        assert!(!own["web"].ok && own["web"].why.contains("setup_host"));
    }
```

Add to `crates/dat/tests/worker_cli.rs`:

```rust
/// A laptop bundle with profile `t`, whose local layer is `local`.
fn laptop(dir: &Path, local: &str) -> std::path::PathBuf {
    let l = dir.join("laptop");
    std::fs::create_dir_all(l.join("profiles/default")).unwrap();
    std::fs::write(l.join("profiles/default/profile.yaml"),
        "tracker: {kind: local, trigger_keyword: '@claude'}\nvcs_defaults: {branch: 'w-{{issue_key}}'}\nplan_review: {max_chunks: 3}\n").unwrap();
    std::fs::create_dir_all(l.join("config/local/t")).unwrap();
    std::fs::write(l.join("config/active_profile"), "t").unwrap();
    std::fs::write(l.join("config/local/t/profile.yaml"), local).unwrap();
    l
}

/// `laptop` with worker `loop`: `dat worker rpc` on `worker`, no ssh.
fn loopback(dir: &Path, worker: &Path) -> std::path::PathBuf {
    laptop(dir, &format!("workers:\n  loop:\n    root: {w}\n    command: [{DAT}, worker, rpc, --root, {w}]\n", w = worker.display()))
}

#[test]
fn dat_reports_its_version() {
    let out = Command::new(DAT).arg("--version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("dat {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn status_and_check_reach_a_loopback_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["name"], "loop");
    assert_eq!(v[0]["reachable"], true, "{v}");
    assert_eq!(v[0]["capacity"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(v[0]["capacity"]["docker"].is_null(), "the fake docker reports no server: {v}");
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "--json", "loop"]).output().unwrap();
    assert!(out.status.success(), "--json reports failures in its output: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false, "no Docker on this worker: {v}");
    assert_eq!(v["checks"][0]["name"], "Connection");
    assert_eq!(v["checks"][0]["ok"], true, "{v}");
    assert!(v["checks"].as_array().unwrap().iter().any(|c| c["name"] == "Docker" && c["ok"] == false), "{v}");
    let human = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "loop"]).output().unwrap();
    assert_eq!(human.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&human.stdout).contains("FIX  Docker"), "{}", String::from_utf8_lossy(&human.stdout));
}

#[test]
fn worker_add_drain_rm_keep_the_rest_of_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let head = "# my settings\nboxes:\n  max: 1 # one box\n";
    let l = laptop(tmp.path(), head);
    let run = |args: &[&str]| {
        let o = dat(&l, &path).env_remove("DAT_PROFILE").args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let file = || std::fs::read_to_string(l.join("config/local/t/profile.yaml")).unwrap();
    run(&["worker", "add", "desk", "--ssh", "mrc@desk.lan", "--worker-root", "~/dat-worker", "--jobs", "2"]);
    run(&["worker", "drain", "desk"]);
    assert!(file().starts_with(head), "{}", file());
    let list: serde_json::Value = serde_json::from_str(&run(&["worker", "list", "--json"])).unwrap();
    assert_eq!((list["workers"][0]["drain"].clone(), list["workers"][0]["jobs"].clone()), (serde_json::json!(true), serde_json::json!(2)));
    assert!(run(&["worker", "list"]).contains("desk"));
    let bad = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "add", "x", "--ssh", "nohost", "--worker-root", "~/w"]).output().unwrap();
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("user@host"));
    run(&["worker", "rm", "desk"]);
    assert!(file().starts_with(head) && !file().contains("desk"), "{}", file());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- a_tool_connection a_worker_that_never one_dead_worker setup_host_repos dat_reports status_and_check worker_add_drain`
Expected: FAIL to compile: `worker::client`, `status_all`, `laptop_needs` and the new CLI don't exist yet.

- [ ] **Step 3: Add `client_id` and `ssh_args`**

In `crates/dat/src/worker/mod.rs`, add `pub mod cli;` and `pub mod client;` to the module list, and after `digest`:

```rust
/// Who this laptop is to a worker (`hello`): boxes it starts there are reaped only by it.
pub fn client_id(root: &std::path::Path) -> String {
    format!("{}:{}", hostname(), root.display())
}
```

In `crates/dat/src/worker/remote.rs`, make `RemoteExecutor::client_id` use it:

```rust
    pub fn client_id(&self) -> String {
        super::client_id(&self.root)
    }
```

In `crates/dat/src/profile.rs`, inside `impl Worker`:

```rust
    /// `[-p <port>] user@host` for the fixes dat prints (`ssh-copy-id …`); `None` for `command:`.
    pub fn ssh_args(&self) -> Option<String> {
        if self.command.is_some() {
            return None;
        }
        let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
        Some(match port {
            Some(p) => format!("-p {p} {target}"),
            None => target,
        })
    }
```

- [ ] **Step 4: Write `ToolConn`**

Put this above the test module in `crates/dat/src/worker/client.rs`:

```rust
//! Short-lived connections for `dat worker status | check | setup` (spec §7.3, §9): one
//! transport process, a handshake, then questions in turn. Unlike `RemoteExecutor`, a
//! `ToolConn` keeps nothing on this machine (no pid file, seq files or pending cancels) and never
//! reconnects. Its caller bounds it with a timeout, and dropping it kills its transport.

use super::proto::{self, Line, Msg, LINE_MAX};
use super::status::{Capacity, StatusArgs};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::sync::mpsc;

/// Bytes of the transport's stderr kept for an error (ssh says why it failed there).
const STDERR_TAIL: usize = 2048;
/// Bytes per shipped chunk, as `RemoteExecutor` ships `files:`.
const CHUNK: usize = 256 * 1024;

type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

pub struct ToolConn {
    /// The worker's own name, from the handshake.
    pub worker: String,
    /// One ping's round trip, right after the handshake.
    pub rtt: Duration,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    stderr: Arc<Mutex<Vec<u8>>>,
    _child: Option<tokio::process::Child>,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for ToolConn {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl ToolConn {
    /// Starts `argv`, the worker's transport, and shakes hands as `client`.
    pub async fn open(name: &str, argv: &[String], client: &str) -> Result<ToolConn> {
        let (prog, rest) = argv.split_first().context("empty worker command")?;
        let mut child = tokio::process::Command::new(prog).args(rest)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .kill_on_drop(true).spawn().with_context(|| format!("start {prog}"))?;
        let r = child.stdout.take().context("transport stdout")?;
        let w = child.stdin.take().context("transport stdin")?;
        let mut err = child.stderr.take().context("transport stderr")?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let tail = {
            let s = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = s.lock().unwrap();
                    t.extend_from_slice(&buf[..n]);
                    let over = t.len().saturating_sub(STDERR_TAIL);
                    t.drain(..over);
                }
            })
        };
        match Self::over(name, Box::new(r), Box::new(w), client, Some(child), stderr.clone()).await {
            Ok(mut c) => {
                c.tasks.push(tail.abort_handle());
                Ok(c)
            }
            Err(e) => {
                // The transport is dead (its child dropped): its last words are in stderr.
                let _ = tokio::time::timeout(Duration::from_millis(500), tail).await;
                let said = String::from_utf8_lossy(&stderr.lock().unwrap()).trim().to_string();
                Err(if said.is_empty() { e } else { anyhow!("{e:#}: {said}") })
            }
        }
    }

    /// The handshake and a ping over any byte stream (in-process tests use the daemon socket).
    pub async fn over(name: &str, r: BoxRead, mut w: BoxWrite, client: &str, child: Option<tokio::process::Child>,
        stderr: Arc<Mutex<Vec<u8>>>) -> Result<ToolConn> {
        let mut r = BufReader::new(r);
        proto::write_msg(&mut w, &Msg::Hello { version: proto::VERSION, client: client.into() }).await
            .with_context(|| format!("worker {name}: the connection closed during the handshake"))?;
        let reply = match proto::read_line_capped(&mut r, LINE_MAX).await? {
            Line::Text(l) => l,
            Line::TooLong => bail!("worker {name}: its handshake reply is longer than {LINE_MAX} bytes"),
            Line::Eof => bail!("worker {name}: the connection closed during the handshake"),
        };
        let worker = proto::check_hello_reply(name, &proto::decode(&reply)?)?;
        let (tx, mut out) = mpsc::channel::<Msg>(64);
        let (inbox, rx) = mpsc::channel::<Msg>(256);
        let writer = tokio::spawn(async move {
            while let Some(m) = out.recv().await {
                if proto::write_msg(&mut w, &m).await.is_err() {
                    return;
                }
            }
        });
        let reader = tokio::spawn(async move {
            while let Ok(Line::Text(l)) = proto::read_line_capped(&mut r, LINE_MAX).await {
                if let Ok(m) = proto::decode(&l) {
                    if inbox.send(m).await.is_err() {
                        return;
                    }
                }
            }
        });
        let mut c = ToolConn { worker, rtt: Duration::ZERO, tx, rx, stderr, _child: child,
            tasks: vec![writer.abort_handle(), reader.abort_handle()] };
        let sent = Instant::now();
        c.send(Msg::Ping(1)).await?;
        while !matches!(c.recv().await?, Msg::Pong(1)) {}
        c.rtt = sent.elapsed();
        Ok(c)
    }

    async fn send(&self, m: Msg) -> Result<()> {
        self.tx.send(m).await.map_err(|_| self.closed())
    }

    async fn recv(&mut self) -> Result<Msg> {
        match self.rx.recv().await {
            Some(m) => Ok(m),
            None => Err(self.closed()),
        }
    }

    fn closed(&self) -> anyhow::Error {
        let said = String::from_utf8_lossy(&self.stderr.lock().unwrap()).trim().to_string();
        if said.is_empty() { anyhow!("worker {}: the connection closed", self.worker) }
        else { anyhow!("worker {}: the connection closed: {said}", self.worker) }
    }

    /// The worker's status for `args` (spec §7.3).
    pub async fn status(&mut self, args: &StatusArgs) -> Result<Capacity> {
        self.send(Msg::Status(serde_json::to_value(args)?)).await?;
        loop {
            match self.recv().await? {
                Msg::Capacity(v) => return serde_json::from_value(v).with_context(|| format!("worker {}: status reply", self.worker)),
                Msg::Error(e) if e.starts_with("rpc: unknown message") => {
                    bail!("update dat on {}: its daemon doesn't answer status (an older dat)", self.worker)
                }
                Msg::Error(e) => bail!("worker {}: {e}", self.worker),
                _ => {}
            }
        }
    }

    /// Op `op` on this connection, to its result; `on_event` sees each event. When an event
    /// is `{"context": "send"}`, `data` goes as chunks of the op.
    pub async fn call(&mut self, op: &str, args: Value, data: Option<Arc<Vec<u8>>>, mut on_event: impl FnMut(&Value)) -> Result<Value> {
        let id = crate::runner::random_key()?;
        self.send(Msg::Start { id: id.clone(), op: op.into(), args }).await?;
        self.send(Msg::Follow { id: id.clone(), from_seq: 0 }).await?;
        let mut sender: Option<tokio::task::JoinHandle<()>> = None;
        let out = loop {
            match self.recv().await? {
                Msg::Started { id: i, status, .. } if i == id => {
                    if let Some(e) = status.strip_prefix("error: ") {
                        break Err(anyhow!("worker {}: {op}: {e}", self.worker));
                    }
                }
                Msg::Event { id: i, data: ev, .. } if i == id => {
                    if ev == json!({"context": "send"}) && sender.is_none() {
                        if let Some(d) = data.clone() {
                            let (tx, id) = (self.tx.clone(), id.clone());
                            sender = Some(tokio::spawn(async move {
                                let mut seq = 0;
                                for piece in d.chunks(CHUNK) {
                                    if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                                        return;
                                    }
                                    seq += 1;
                                }
                                let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                            }));
                        }
                    }
                    on_event(&ev);
                }
                Msg::Result { id: i, ok, err } if i == id => {
                    break match err {
                        Some(e) => Err(super::remote::remote_error(&self.worker, &e)),
                        None => Ok(ok.unwrap_or(Value::Null)),
                    };
                }
                _ => {}
            }
        };
        if let Some(s) = sender {
            s.abort();
        }
        out
    }
}
```

- [ ] **Step 5: Add the laptop side of `status.rs`**

Add these imports at the top of `crates/dat/src/worker/status.rs`:

```rust
use crate::profile::{NetworkMode, PreloadImage, Profile, Worker};
use super::client::ToolConn;
```

Then add after `capacity`:

```rust
/// One worker as `dat worker status` reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkerStatus {
    pub name: String,
    pub drain: bool,
    /// The laptop's `jobs:` for this worker.
    pub jobs: usize,
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtt_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<Capacity>,
}

/// What the laptop asks a worker about its repositories, and the verdicts it gives itself:
/// a repository with `setup_host` never runs on a worker (spec §11a).
pub fn laptop_needs(root: &Path, p: &Profile) -> (StatusArgs, BTreeMap<String, Runnable>) {
    let agent_images: BTreeSet<String> = crate::config::load_agents(root)
        .map(|a| a.into_values().map(|a| a.image).collect())
        .unwrap_or_else(|_| ["dat/agent-base".to_string()].into());
    let mut args = StatusArgs { agent_images: agent_images.into_iter().take(MAX_AGENT_IMAGES).collect(), repos: vec![] };
    let mut own = BTreeMap::new();
    for (name, r) in p.repos.iter().take(MAX_REPOS) {
        if r.commands.setup_host.is_some() {
            own.insert(name.clone(), Runnable { ok: false,
                why: "`setup_host` runs with your own git and npm credentials, so this repository runs on the laptop only".into() });
            continue;
        }
        let stack = r.stack.as_ref().map(|st| StackNeeds {
            memory: crate::profile::parse_bytes(&st.memory).unwrap_or(u64::MAX),
            open: st.network == NetworkMode::Open,
            plain: st.preload_images.iter().filter_map(|e| match e { PreloadImage::Plain(i) => Some(i.clone()), _ => None }).collect(),
        });
        args.repos.push(RepoNeeds { name: name.clone(), image: stack.is_none().then(|| r.image.clone()), stack });
    }
    (args, own)
}

/// One worker's status within `limit`: reachable once the handshake works, then its answer.
pub async fn probe(name: &str, w: &Worker, args: &StatusArgs, own: &BTreeMap<String, Runnable>, client: &str, limit: Duration) -> WorkerStatus {
    let mut s = WorkerStatus { name: name.into(), drain: w.drain, jobs: w.jobs, ..Default::default() };
    let deadline = tokio::time::Instant::now() + limit;
    let late = || format!("no answer within {} s (a daemon that is just starting can take up to 90 s)", limit.as_secs());
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::open(name, &w.transport_argv(), client)).await {
        Err(_) => { s.error = Some(late()); return s; }
        Ok(Err(e)) => { s.error = Some(format!("{e:#}")); return s; }
        Ok(Ok(c)) => c,
    };
    s.reachable = true;
    s.rtt_ms = Some(c.rtt.as_millis() as u64);
    match tokio::time::timeout_at(deadline, c.status(args)).await {
        Err(_) => s.error = Some(late()),
        Ok(Err(e)) => s.error = Some(format!("{e:#}")),
        Ok(Ok(mut cap)) => {
            cap.repos.extend(own.clone());
            s.capacity = Some(cap);
        }
    }
    s
}

/// Every worker of `p` (or those in `only`), in parallel, each within `limit`.
pub async fn status_all(root: &Path, p: &Profile, only: &[String], limit: Duration) -> Vec<WorkerStatus> {
    let (args, own) = laptop_needs(root, p);
    let client = super::client_id(root);
    let mut set = tokio::task::JoinSet::new();
    let picked: Vec<(String, Worker)> = p.workers.iter().filter(|(n, _)| only.is_empty() || only.contains(n))
        .map(|(n, w)| (n.clone(), w.clone())).collect();
    for (i, (name, w)) in picked.iter().cloned().enumerate() {
        let (args, own, client) = (args.clone(), own.clone(), client.clone());
        set.spawn(async move { (i, probe(&name, &w, &args, &own, &client, limit).await) });
    }
    let mut out: Vec<Option<WorkerStatus>> = vec![None; picked.len()];
    while let Some(r) = set.join_next().await {
        if let Ok((i, s)) = r {
            out[i] = Some(s);
        }
    }
    out.into_iter().zip(picked).map(|(s, (name, w))| s.unwrap_or(WorkerStatus {
        name, drain: w.drain, jobs: w.jobs, error: Some("the status probe failed".into()), ..Default::default()
    })).collect()
}

/// One line about a worker, for `dat worker status`, setup and doctor.
pub fn summary(s: &WorkerStatus) -> String {
    let drain = if s.drain { "; draining" } else { "" };
    let Some(c) = &s.capacity else {
        return format!("{}: {}{drain}", if s.reachable { "reachable, no status" } else { "unreachable" }, s.error.as_deref().unwrap_or("?"));
    };
    let gib = crate::stack::gib;
    let docker = c.docker.as_deref().map_or("no Docker".to_string(), |v| format!("Docker {v}"));
    let mut line = format!("reachable in {} ms, dat {}, {docker}, {}, boxes {}/{} ({} of {}), jobs {}/{} from here ({} on the worker{})",
        s.rtt_ms.unwrap_or(0), c.version, if c.sysbox { "Sysbox" } else { "no Sysbox" }, c.boxes.running, c.boxes.max,
        gib(c.boxes.used), gib(c.boxes.budget), c.jobs.mine, s.jobs, c.jobs.running,
        c.jobs.max.map_or(String::new(), |m| format!(", max {m}")));
    let names = |ok: bool| c.repos.iter().filter(|(_, r)| r.ok == ok).map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    if !names(true).is_empty() {
        line += &format!("; runnable: {}", names(true));
    }
    if !names(false).is_empty() {
        line += &format!("; not runnable: {}", names(false));
    }
    let failing = c.checks.iter().filter(|x| !x.ok).count();
    if failing > 0 {
        line += &format!("; {failing} check(s) fail (`dat worker check {}`)", s.name);
    }
    line + drain
}
```

- [ ] **Step 6: Write `worker/cli.rs`**

```rust
//! The laptop's `dat worker` commands (spec §7.3): list, add, rm, drain, check, status. `setup`
//! is `worker::setup`.

use super::client::ToolConn;
use super::status::{self, Check};
use crate::profile::{self, Profile, Worker};
use crate::settings::{self, WorkerRow};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

/// `dat worker status`, `dat doctor`, `dat stack ls`: per worker, all in parallel.
pub const STATUS_TIMEOUT: Duration = Duration::from_secs(15);
/// `dat worker check`: a daemon the check starts may take 90 s to listen.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(120);

fn rows(v: &serde_json::Value) -> Result<Vec<WorkerRow>> {
    Ok(serde_json::from_value(v["workers"].clone())?)
}

pub fn list(root: &Path, json: bool) -> Result<()> {
    let v = settings::workers_read(root)?;
    if json {
        println!("{v}");
        return Ok(());
    }
    let rows = rows(&v)?;
    if rows.is_empty() {
        println!("no workers yet: `dat worker add <name> --ssh user@host --worker-root ~/dat-worker`");
    }
    for r in rows {
        println!("{:<16} {:<30} {:<24} jobs {}{}", r.name, r.ssh.unwrap_or_else(|| "(command)".into()), r.root, r.jobs,
            if r.drain { "  draining" } else { "" });
    }
    Ok(())
}

/// Read, change, save: the revision read here guards the save like the app's form.
fn edit(root: &Path, conn: &Connection, change: impl FnOnce(&mut Vec<WorkerRow>) -> Result<String>) -> Result<()> {
    let v = settings::workers_read(root)?;
    let mut rows = rows(&v)?;
    let done = change(&mut rows)?;
    settings::workers_save(root, conn, json!({"revision": v["revision"], "workers": rows}))?;
    println!("{done}");
    Ok(())
}

pub fn add(root: &Path, conn: &Connection, name: &str, ssh: &str, worker_root: &str, jobs: usize) -> Result<()> {
    edit(root, conn, |rows| {
        ensure!(!rows.iter().any(|r| r.name == name), "worker {name} exists: change it in Settings → Workers or in the file");
        rows.push(WorkerRow { name: name.into(), ssh: Some(ssh.into()), root: worker_root.into(), jobs, drain: false, command: None });
        Ok(format!("added worker {name}; next: `dat worker setup {name}`"))
    })
}

pub fn rm(root: &Path, conn: &Connection, name: &str) -> Result<()> {
    edit(root, conn, |rows| {
        let i = rows.iter().position(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
        rows.remove(i);
        Ok(format!("removed worker {name}"))
    })
}

pub fn drain(root: &Path, conn: &Connection, name: &str, on: bool) -> Result<()> {
    edit(root, conn, |rows| {
        let r = rows.iter_mut().find(|r| r.name == name).with_context(|| format!("no worker {name}"))?;
        r.drain = on;
        Ok(if on { format!("worker {name} drains: no new runs, its runs finish") } else { format!("worker {name} takes new runs again") })
    })
}

fn connection_fix(name: &str, w: &Worker, e: &str) -> String {
    let target = w.ssh_args();
    let ssh = |what: &str, cmd: &str| match &target {
        Some(t) => format!("{what}: `{cmd} {t}`"),
        None => format!("{what} (the worker's `command:` decides how)"),
    };
    let fix = if e.contains("Permission denied") { ssh("add this laptop's ssh key to the worker", "ssh-copy-id") }
        else if e.contains("Host key verification failed") { ssh("accept the worker's host key once", "ssh") }
        else if e.contains("not found") || e.contains("No such file") { format!("dat isn't on the worker's PATH for ssh commands: `dat worker setup {name}`") }
        else if e.contains("update dat on") { format!("`dat worker setup {name}`") }
        else { ssh("check that the worker is on and reachable", "ssh") };
    format!("{e}; fix: {fix}")
}

/// The worker's doctor as seen from here: connection, handshake, version, its checks, and
/// which repositories can run there.
pub async fn check_rows(root: &Path, p: &Profile, name: &str, w: &Worker, limit: Duration) -> Vec<Check> {
    let (args, own) = status::laptop_needs(root, p);
    let deadline = tokio::time::Instant::now() + limit;
    let mut c = match tokio::time::timeout_at(deadline, ToolConn::open(name, &w.transport_argv(), &super::client_id(root))).await {
        Err(_) => return vec![Check::fail("Connection", format!("no handshake within {} s", limit.as_secs()))],
        Ok(Err(e)) => return vec![Check::fail("Connection", connection_fix(name, w, &format!("{e:#}")))],
        Ok(Ok(c)) => c,
    };
    let mut rows = vec![Check::ok("Connection", format!("handshake in {} ms", c.rtt.as_millis()))];
    match tokio::time::timeout_at(deadline, c.status(&args)).await {
        Err(_) => rows.push(Check::fail("Status", format!("no answer within {} s", limit.as_secs()))),
        Ok(Err(e)) => rows.push(Check::fail("Status", connection_fix(name, w, &format!("{e:#}")))),
        Ok(Ok(mut cap)) => {
            let here = env!("CARGO_PKG_VERSION");
            rows.push(if cap.version == here { Check::ok("dat", format!("{} (protocol {})", cap.version, cap.protocol)) }
                else { Check::warn("dat", format!("{} on the worker, {here} here: `dat worker setup {name}` updates it", cap.version)) });
            rows.append(&mut cap.checks);
            cap.repos.extend(own);
            for (repo, r) in &cap.repos {
                let label = format!("Repo {repo}");
                rows.push(if r.ok { Check::ok(&label, "runnable") } else { Check::warn(&label, format!("not runnable: {}", r.why)) });
            }
        }
    }
    rows
}

/// `dat worker check`. With `json`, failures are in the output and the exit code is 0.
pub async fn check(root: &Path, name: &str, json: bool) -> Result<bool> {
    let p = profile::load(root, &profile::active_name(root))?;
    let w = p.workers.get(name).with_context(|| format!("unknown worker {name}: `dat worker list`"))?;
    let rows = check_rows(root, &p, name, w, CHECK_TIMEOUT).await;
    let ok = rows.iter().all(|r| r.ok);
    if json {
        println!("{}", json!({"name": name, "ok": ok, "checks": rows}));
    } else {
        for r in &rows {
            println!("{} {:<24} {}", if !r.ok { "FIX " } else if r.warn { "warn" } else { "ok  " }, r.name, r.detail);
        }
    }
    Ok(ok || json)
}

pub async fn status(root: &Path, names: &[String], json: bool) -> Result<()> {
    let p = profile::load(root, &profile::active_name(root))?;
    for n in names {
        ensure!(p.workers.contains_key(n), "unknown worker {n}: `dat worker list`");
    }
    let all = status::status_all(root, &p, names, STATUS_TIMEOUT).await;
    if json {
        println!("{}", serde_json::to_string(&all)?);
    } else {
        if all.is_empty() {
            println!("no workers: `dat worker add <name> --ssh user@host --worker-root ~/dat-worker`");
        }
        for s in &all {
            println!("{:<16} {}", s.name, status::summary(s));
        }
    }
    Ok(())
}
```

- [ ] **Step 7: Wire the CLI**

In `crates/dat/src/main.rs`:

1. Change the `Cli` attribute to `#[command(name = "dat", version, about = "dev-agent-team orchestrator")]`.

2. Change the `Worker` variant's doc comment to `/// LAN workers: this laptop's list, checks, setup and status; the daemon and its pipe on a worker.`

3. Replace `enum WorkerCmd` with:

```rust
#[derive(Subcommand)]
enum WorkerCmd {
    /// Serve ops on data/worker/daemon.sock; started on demand by `rpc` (on the worker).
    Daemon,
    /// Pipe stdio to the daemon socket, starting the daemon if needed (on the worker).
    Rpc,
    /// git ext:: transport helper: pipes git's protocol into a dat tunnel socket.
    #[command(hide = true)]
    Relay {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        id: String,
    },
    /// This laptop's workers (config/local/<profile>/profile.yaml).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add a worker reached over ssh.
    Add {
        name: String,
        /// user@host[:port]
        #[arg(long)]
        ssh: String,
        /// dat's folder on the worker: absolute or ~/…
        #[arg(long)]
        worker_root: String,
        /// Agent jobs at once on that worker.
        #[arg(long, default_value_t = 3)]
        jobs: usize,
    },
    /// Remove a worker (refused while unfinished runs use it).
    Rm { name: String },
    /// Reach a worker, shake hands and run its doctor.
    Check {
        name: String,
        /// JSON, with failures in the output (exit code 0).
        #[arg(long)]
        json: bool,
    },
    /// Prepare a worker over ssh: dat, images, daemon. Idempotent; never runs sudo.
    Setup {
        name: String,
        /// JSON lines: steps, build output, then {"done": true, "ok": …}.
        #[arg(long)]
        json: bool,
        /// Restart the worker's daemon after updating dat, even with ops running there.
        #[arg(long)]
        restart: bool,
        /// Also install a systemd user unit for the daemon.
        #[arg(long)]
        systemd: bool,
    },
    /// No new runs on a worker; its runs finish (`--undo` takes runs again).
    Drain {
        name: String,
        #[arg(long)]
        undo: bool,
    },
    /// Live status of the workers (all, or those named), each within 15 s, in parallel.
    Status {
        names: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

impl WorkerCmd {
    /// Runs on the worker, with the worker's root: no bundle, no profile, no DB.
    fn on_worker(&self) -> bool {
        matches!(self, WorkerCmd::Daemon | WorkerCmd::Rpc | WorkerCmd::Relay { .. })
    }
}
```

4. In `main`, replace the block that starts `if let Cmd::Worker { .. } = &cli.cmd {` (git worker mode and the root check) with:

```rust
    if let Cmd::Worker { action } = &cli.cmd {
        if action.on_worker() {
            // Git here runs on content a laptop chose: never with the worker owner's git config.
            dat_core::git::set_worker_mode();
            let Some(r) = &cli.root else { bail!("dat worker needs --root <dir> (or DAT_ROOT): the worker's dat root") };
            std::fs::create_dir_all(r)?;
        }
    }
```

and replace the block that starts `if let Cmd::Worker { action } = &cli.cmd {` with `return match action {` with:

```rust
    if let Cmd::Worker { action } = &cli.cmd {
        if action.on_worker() {
            return match action {
                WorkerCmd::Daemon => worker::daemon::run(&root).await,
                WorkerCmd::Rpc => worker::pipe::rpc(&root),
                _ => unreachable!("dispatched above"),
            };
        }
    }
```

5. In the big `match cli.cmd`, change the first arm to `Cmd::GitCredential { .. } | Cmd::PackageNew { .. } | Cmd::PackageCheck => unreachable!(),` and add:

```rust
        Cmd::Worker { action } => match action {
            WorkerCmd::List { json } => worker::cli::list(&root, json)?,
            WorkerCmd::Add { name, ssh, worker_root, jobs } => worker::cli::add(&root, &conn, &name, &ssh, &worker_root, jobs)?,
            WorkerCmd::Rm { name } => worker::cli::rm(&root, &conn, &name)?,
            WorkerCmd::Drain { name, undo } => worker::cli::drain(&root, &conn, &name, !undo)?,
            WorkerCmd::Check { name, json } => {
                if !worker::cli::check(&root, &name, json).await? {
                    std::process::exit(1);
                }
            }
            WorkerCmd::Status { names, json } => worker::cli::status(&root, &names, json).await?,
            WorkerCmd::Setup { .. } => bail!("dat worker setup comes with the next commit"),
            WorkerCmd::Daemon | WorkerCmd::Rpc | WorkerCmd::Relay { .. } => unreachable!("dispatched above"),
        },
```

- [ ] **Step 8: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- a_tool_connection a_worker_that_never one_dead_worker setup_host_repos dat_reports status_and_check worker_add_drain worker_processes_need_a_root worker_help_hides_the_relay`
Expected: PASS (9 tests).

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 9: Commit**

```bash
git add crates/dat/src/worker/client.rs crates/dat/src/worker/cli.rs crates/dat/src/worker/status.rs crates/dat/src/worker/mod.rs crates/dat/src/worker/remote.rs crates/dat/src/profile.rs crates/dat/src/main.rs crates/dat/tests/worker_cli.rs
git commit -m "feat(worker): dat worker list, add, rm, drain, check and status

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 4: Setup building blocks: the worker's shell, image contexts, the `setup_image` op

Setup needs a shell on the worker for its checks and the binary copy:
- for `ssh:`, ssh with the transport's options;
- for `command:`, the part before the command's `dat … worker rpc`. That is the ssh prefix for the PoC, and nothing for a loopback, which then runs `sh -c` locally.

Setup ships each image's build context over the RPC as a reproducible ustar file. The daemon's new `setup_image` op takes it in chunks, through the receive loop `box_files` already has (factored out here), checks its digest, and builds it as `dat.setup=<digest>`. Setup compares that label to skip images that are up to date.

**Files:**
- Create: `crates/dat/src/worker/setup.rs` (the building blocks; Task 5 adds the flow)
- Modify: `crates/dat/src/worker/mod.rs` (`pub mod setup;`), `crates/dat/src/profile.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/worker/images.rs`

**Interfaces:**
- Consumes: Task 3's `ToolConn::over`/`call`, Task 1's `worker::digest`, Task 2's `status::SETUP_IMAGES`, `testing::fake_docker_path`, `daemon::spawn_with_docker`.
- Produces:
  - `profile::Worker::worker_dat(&self) -> Option<String>`: `"dat"` over ssh, or the `command:`'s own `dat`.
  - `profile::Worker::shell_argv(&self, script: &str) -> Option<Vec<String>>`.
  - `setup::ustar(files: &[(&str, u32, &[u8])]) -> Vec<u8>`.
  - `setup::Context { pub image: String, pub tar: Vec<u8>, pub digest: String }`.
  - `setup::context_for(root: &Path, image: &str, proxy_bin: &Path) -> Result<Context>` and `setup::proxy_binary(root: &Path) -> Result<PathBuf>`.
  - `setup::shell_quote(s: &str) -> String`.
  - The daemon op `setup_image` with args `{image, size, digest}`. It emits `{"context": "send"}`, then `{"log": line}` events, and returns `{"image", "digest"}`.
  - `images::{SETUP_CONTEXT_MAX: u64 = 64 MiB, setup_build_args(image, digest, root_labels) -> Vec<String>, setup_build(docker, root, image, digest, tar, emit) -> Result<()>}`.
  - `daemon::Daemon::receive_upload(&self, id, owner, total, ask, what) -> Result<(Vec<u8>, OwnedSemaphorePermit)>` (private).

- [ ] **Step 1: Write the failing tests**

Add to the `tests` module of `crates/dat/src/profile.rs`:

```rust
    #[test]
    fn setup_runs_shell_commands_where_the_transport_goes() {
        let w: Worker = serde_yaml::from_str("{ssh: 'mrc@desk:2222', root: ~/w}").unwrap();
        assert_eq!(w.shell_argv("uname -m").unwrap(), ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-p", "2222", "--", "mrc@desk", "uname -m"]);
        assert_eq!(w.worker_dat().as_deref(), Some("dat"));
        let poc: Worker = serde_yaml::from_str("{root: /tmp/w, command: [ssh, -i, /k, -p, '2222', --, u@h, dat, --root, /tmp/w, worker, rpc]}").unwrap();
        assert_eq!(poc.shell_argv("true").unwrap(), ["ssh", "-i", "/k", "-p", "2222", "--", "u@h", "true"]);
        assert_eq!(poc.worker_dat().as_deref(), Some("dat"));
        let lo: Worker = serde_yaml::from_str("{root: /tmp/w, command: [/x/target/debug/dat, worker, rpc, --root, /tmp/w]}").unwrap();
        assert_eq!(lo.shell_argv("true").unwrap(), ["sh", "-c", "true"]);
        assert_eq!(lo.worker_dat().as_deref(), Some("/x/target/debug/dat"));
        let dx: Worker = serde_yaml::from_str("{root: /w, command: [docker, exec, -i, box, dat, worker, rpc, --root, /w]}").unwrap();
        assert_eq!(dx.shell_argv("true").unwrap(), ["docker", "exec", "-i", "box", "sh", "-c", "true"]);
        let odd: Worker = serde_yaml::from_str("{root: /w, command: [nc, host, '9000']}").unwrap();
        assert!(odd.shell_argv("true").is_none() && odd.worker_dat().is_none());
    }
```

Put this test module in `crates/dat/src/worker/setup.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_contexts_are_plain_reproducible_tars() {
        let files = [("Dockerfile", 0o644, b"FROM x\n".as_slice()), ("dat-proxy", 0o755, b"\x7fELF".as_slice())];
        let a = ustar(&files);
        assert_eq!(a, ustar(&files));
        assert_eq!(a.len() % 512, 0);
        let dir = tempfile::tempdir().unwrap();
        let tar = dir.path().join("c.tar");
        std::fs::write(&tar, &a).unwrap();
        let out = std::process::Command::new("tar").arg("-tvf").arg(&tar).output().unwrap();
        let list = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(list.contains("-rw-r--r--") && list.contains("Dockerfile") && list.contains("-rwxr-xr-x") && list.contains("dat-proxy"), "{list}");
        let x = std::process::Command::new("tar").arg("-xOf").arg(&tar).arg("Dockerfile").output().unwrap();
        assert_eq!(x.stdout, b"FROM x\n");
    }

    #[test]
    fn each_setup_image_has_a_context_from_this_checkout() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let bin = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(bin.path(), b"proxy").unwrap();
        for image in crate::worker::status::SETUP_IMAGES {
            let c = context_for(&root, image, bin.path()).unwrap();
            assert_eq!(c.digest, crate::worker::digest(&c.tar), "{image}");
            assert!(c.tar.windows(10).any(|w| w == b"Dockerfile"), "{image}");
        }
        let proxy = context_for(&root, "dat/proxy", bin.path()).unwrap();
        assert!(proxy.tar.windows(9).any(|w| w == b"dat-proxy"));
        assert!(context_for(&root, "atlas-app", bin.path()).is_err());
    }

    #[test]
    fn shell_quoting_survives_quotes() {
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote("a'b \"c\" $x"))).output().unwrap();
        assert_eq!(out.stdout, b"a'b \"c\" $x");
    }
}
```

Add to the `tests` module of `crates/dat/src/worker/daemon.rs`:

```rust
    #[tokio::test]
    async fn setup_images_are_dats_own_built_from_the_shipped_context() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        crate::worker::testing::fake_docker_path(bin.path());
        let docker = bin.path().join("docker");
        let _d = spawn_with_docker(tmp.path(), Arc::new(FakeExecutor), docker.to_str().unwrap()).await.unwrap();
        let (r, w) = tokio::net::UnixStream::connect(socket_path(tmp.path())).await.unwrap().into_split();
        let mut c = crate::worker::client::ToolConn::over("w", Box::new(r), Box::new(w), "laptop", None, Default::default()).await.unwrap();
        let tar = Arc::new(crate::worker::setup::ustar(&[("Dockerfile", 0o644, b"FROM alpine:3.20\n".as_slice())]));
        let digest = crate::worker::digest(&tar);
        let ask = |image: &str, size: usize, digest: &str| json!({"image": image, "size": size, "digest": digest});
        for (args, why) in [
            (ask("atlas-app", tar.len(), &digest), "not one of dat's images"),
            (ask("dat/box", 65 << 20, &digest), "at most 64 MiB"),
            (ask("dat/box", tar.len(), "zz"), "bad digest"),
        ] {
            let e = c.call("setup_image", args, Some(tar.clone()), |_| {}).await.unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        let e = c.call("setup_image", ask("dat/box", tar.len(), "0123456789abcdef"), Some(tar.clone()), |_| {}).await.unwrap_err().to_string();
        assert!(e.contains("doesn't match its digest"), "{e}");
        let mut asked = false;
        c.call("setup_image", ask("dat/box", tar.len(), &digest), Some(tar.clone()), |ev| asked |= ev["context"] == "send").await.unwrap();
        assert!(asked);
        let log = std::fs::read_to_string(bin.path().join("docker.log")).unwrap();
        let build = log.lines().find(|l| l.starts_with("build ")).unwrap();
        assert!(build.starts_with(&format!("build --builder default --progress=plain --label dat.setup={digest} --label dat.root=")), "{build}");
        assert!(build.ends_with(" -t dat/box -") && !build.contains("--network"), "{build}");
        let left: Vec<String> = std::fs::read_dir(tmp.path().join("data/worker/build")).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.starts_with("ctx-")).collect();
        assert!(left.is_empty(), "the context goes after the build: {left:?}");
    }
```

Add to the `tests` module of `crates/dat/src/worker/images.rs`:

```rust
    #[test]
    fn a_starting_daemon_sweeps_context_files_too() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("data/worker/build");
        std::fs::create_dir_all(dir.join("ctx-abc")).unwrap();
        std::fs::write(dir.join("ctx-setup-1.tar"), b"x").unwrap();
        std::fs::write(dir.join("dat_box.lock"), b"").unwrap();
        sweep_contexts(tmp.path());
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["dat_box.lock"]);
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- setup_runs_shell setup_contexts each_setup_image shell_quoting setup_images_are_dats a_starting_daemon_sweeps`
Expected: FAIL to compile: `shell_argv`, `worker_dat`, `worker::setup` and the `setup_image` op are missing.

- [ ] **Step 3: Add the worker shell to `profile::Worker`**

In `crates/dat/src/profile.rs`, before `impl Worker`:

```rust
/// Where the transport's `dat` sits in a `command:`: the first argument named `dat` (by file
/// name) that a later `worker` `rpc` pair follows.
fn command_dat(c: &[String]) -> Option<usize> {
    (0..c.len()).find(|&i| Path::new(&c[i]).file_name().is_some_and(|f| f == "dat")
        && c[i + 1..].windows(2).any(|p| p[0] == "worker" && p[1] == "rpc"))
}
```

Inside `impl Worker`:

```rust
    /// The `dat` the transport runs on the worker: `dat` over ssh, a `command:`'s own otherwise.
    pub fn worker_dat(&self) -> Option<String> {
        match &self.command {
            None => Some("dat".into()),
            Some(c) => command_dat(c).map(|i| c[i].clone()),
        }
    }

    /// argv that runs `script` in a shell where the transport runs `dat` (setup, spec §9): ssh
    /// with the transport's options, or a `command:`'s part before its `dat … worker rpc`. An
    /// ssh prefix takes the script as one argument; no prefix runs `sh -c` on this machine
    /// (loopback); any other prefix runs `sh -c` through it. `None` when a `command:` has no
    /// such `dat`.
    pub fn shell_argv(&self, script: &str) -> Option<Vec<String>> {
        let Some(c) = &self.command else {
            let (target, port) = parse_ssh(self.ssh.as_deref()?).ok()?;
            let mut a: Vec<String> = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"].map(String::from).to_vec();
            if let Some(p) = port {
                a.extend(["-p".into(), p.to_string()]);
            }
            a.extend(["--".into(), target, script.into()]);
            return Some(a);
        };
        let mut a = c[..command_dat(c)?].to_vec();
        match a.first() {
            Some(p) if Path::new(p).file_name().is_some_and(|f| f == "ssh") => a.push(script.into()),
            _ => a.extend(["sh".into(), "-c".into(), script.into()]),
        }
        Some(a)
    }
```

- [ ] **Step 4: Write the setup building blocks**

Add `pub mod setup;` to `crates/dat/src/worker/mod.rs`. Put this above the test module in `crates/dat/src/worker/setup.rs`:

```rust
//! `dat worker setup <name>` (spec §9), run on the laptop. It checks the worker over its shell,
//! copies this dat there when the versions differ (same arch only), starts the daemon, and
//! builds dat's images there from contexts shipped over the RPC. It never runs `sudo`; it
//! prints the fixes that need it.

use anyhow::{bail, Context as _, Result};
use std::path::{Path, PathBuf};

/// One image's build context, as the tar a worker builds it from (`dat.setup=<digest>`).
pub struct Context {
    pub image: String,
    pub tar: Vec<u8>,
    pub digest: String,
}

/// A ustar archive of plain files, reproducible: uid 0, mtime 0, entries in the given order.
/// Names are at most 99 bytes.
pub fn ustar(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
    fn octal(h: &mut [u8], at: usize, len: usize, v: u64) {
        let s = format!("{v:0w$o}\0", w = len - 1);
        h[at..at + len].copy_from_slice(s.as_bytes());
    }
    let mut out = Vec::new();
    for (name, mode, data) in files {
        assert!(name.len() < 100, "tar name {name} is too long");
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h, 100, 8, u64::from(*mode));
        octal(&mut h, 108, 8, 0);
        octal(&mut h, 116, 8, 0);
        octal(&mut h, 124, 12, data.len() as u64);
        octal(&mut h, 136, 12, 0);
        h[148..156].copy_from_slice(b"        ");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

/// This laptop's dat-proxy binary: beside the Dockerfile of a deb/rpm install, else beside dat.
pub fn proxy_binary(root: &Path) -> Result<PathBuf> {
    let beside = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat-proxy")));
    [Some(root.join("images/proxy/dat-proxy")), beside].into_iter().flatten().find(|p| p.is_file())
        .context("no dat-proxy binary in images/proxy or beside dat: `cargo build -p dat-proxy`")
}

/// The build context of setup image `image` from this checkout's `images/`. dat/proxy gets the
/// prebuilt Dockerfile and `proxy_bin`, since the worker has no Rust sources.
pub fn context_for(root: &Path, image: &str, proxy_bin: &Path) -> Result<Context> {
    let read = |p: &str| std::fs::read(root.join(p)).with_context(|| p.to_string());
    let tar = match image {
        "dat/box" => ustar(&[("Dockerfile", 0o644, &read("images/box/Dockerfile")?)]),
        "dat/egress" => ustar(&[("Dockerfile", 0o644, &read("images/egress/Dockerfile")?)]),
        "dat/agent-base" => ustar(&[("Dockerfile", 0o644, &read("images/agent-base/Dockerfile")?)]),
        "dat/proxy" => {
            let bin = std::fs::read(proxy_bin).with_context(|| proxy_bin.display().to_string())?;
            ustar(&[("Dockerfile", 0o644, &read("images/proxy/prebuilt.Dockerfile")?), ("dat-proxy", 0o755, &bin)])
        }
        other => bail!("{other} is not one of dat's images"),
    };
    Ok(Context { image: image.into(), digest: crate::worker::digest(&tar), tar })
}

/// `s` as one shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
```

- [ ] **Step 5: Share the receive loop and add `setup_image` to the daemon**

In `crates/dat/src/worker/daemon.rs`:

1. Add the args struct after `BoxFilesArgs`:

```rust
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupImageArgs {
    image: String,
    size: u64,
    digest: String,
}
```

2. Replace the body of `box_files`, from `let slot = …` through the end of the receive `loop { … }` and `drop(cleanup);`, with one call. The function becomes:

```rust
    async fn box_files(&self, id: &str, a: BoxFilesArgs, owner: Session) -> Result<Value> {
        crate::stack::check_key(&a.key)?;
        super::files::check_manifest(&a.files)?;
        ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
        self.claim(&a.key, &owner.client).await?;
        let total: u64 = a.files.iter().map(|f| f.size).sum();
        let (data, slot) = self.receive_upload(id, &owner, total, json!({"files": "send"}), "box files").await?;
        let turn = tokio::time::timeout(FILES_DEADLINE, self.turn(&a.key)).await
            .map_err(|_| anyhow!("box files: {} stayed busy with a gate or job for {} s", a.key, FILES_DEADLINE.as_secs()))?;
        let staging = self.staging_lock(&a.key).await;
        let (root, key, n) = (self.root.clone(), a.key.clone(), a.files.len());
        let files = a.files;
        // Disk work off the runtime. The locks and the slot go with it: they are held until it
        // is done, even if this op is cancelled meanwhile.
        tokio::task::spawn_blocking(move || {
            let _held = (turn, staging, slot);
            super::files::stage(&root, &key, &files, &data)
        }).await??;
        Ok(json!({"files": n, "bytes": total}))
    }

    /// Bytes a laptop ships as chunks of op `id` on `owner`'s session, at most `total`. A slot
    /// of `FILES_AT_ONCE` comes first, so a worker buffers at most that many shipments; then
    /// `ask` goes out as the op's event, and the chunks must come within `FILES_WAIT` each and
    /// `FILES_DEADLINE` in all. The slot is returned, to be held until the bytes are stored.
    async fn receive_upload(&self, id: &str, owner: &Session, total: u64, ask: Value, what: &str)
        -> Result<(Vec<u8>, tokio::sync::OwnedSemaphorePermit)> {
        let slot = tokio::time::timeout(FILES_WAIT, self.files_slots.clone().acquire_owned()).await
            .map_err(|_| anyhow!("{what}: {FILES_AT_ONCE} shipments at once already on this worker for {} s; try again later", FILES_WAIT.as_secs()))??;
        let (tx, mut rx) = mpsc::channel(super::remote::TUNNEL_CAP);
        let cleanup = TunnelCleanup { daemon: self, id: id.to_string() };
        {
            // Under the tunnels lock: `end_session` either sees this tunnel or ran before the check.
            let mut tunnels = self.tunnels.lock().unwrap();
            ensure!(self.sessions.lock().unwrap().contains_key(&owner.id), "{what}: the session is gone");
            tunnels.insert(id.to_string(), Tunnel {
                to_local: tx, from_local: None, owner: Some(owner.id), op_session: owner.id, seq_in: SeqGate::new(0),
                op: id.to_string(), budget: Some(total),
            });
        }
        self.emit(id, ask)?;
        // Grows with what arrives, never with what was declared; at most `total` bytes.
        let mut data = Vec::new();
        // Set by the first chunk: the whole transfer has `FILES_DEADLINE`, each chunk `FILES_WAIT`.
        let mut deadline: Option<tokio::time::Instant> = None;
        loop {
            let wait = deadline.map_or(FILES_WAIT, |d| d.saturating_duration_since(tokio::time::Instant::now()).min(FILES_WAIT));
            match tokio::time::timeout(wait, rx.recv()).await {
                Err(_) if deadline.is_some_and(|d| tokio::time::Instant::now() >= d) => {
                    bail!("{what}: only {} of {total} bytes arrived within {} s", data.len(), FILES_DEADLINE.as_secs())
                }
                Err(_) => bail!("{what}: nothing arrived for {} s", FILES_WAIT.as_secs()),
                Ok(None) => bail!("{what}: the shipment stopped after {} of {total} bytes", data.len()),
                Ok(Some(None)) => break,
                Ok(Some(Some(bytes))) => {
                    deadline.get_or_insert_with(|| tokio::time::Instant::now() + FILES_DEADLINE);
                    ensure!((data.len() + bytes.len()) as u64 <= total, "{what}: more than the declared {total} bytes");
                    data.extend_from_slice(&bytes);
                }
            }
        }
        drop(cleanup); // every byte is here: later chunks find the tunnel gone
        Ok((data, slot))
    }

    /// `dat worker setup`'s image builds (spec §9): one of dat's own four images, from a
    /// context the laptop ships, labelled `dat.setup=<digest>` so a later setup can skip it.
    /// The same rules as §6.2's host builds; any laptop of this worker may run it (§11a).
    async fn setup_image(self: &Arc<Self>, id: &str, a: SetupImageArgs, owner: Session) -> Result<Value> {
        ensure!(super::status::SETUP_IMAGES.contains(&a.image.as_str()), "setup_image: {:?} is not one of dat's images", a.image);
        ensure!((1..=super::images::SETUP_CONTEXT_MAX).contains(&a.size),
            "setup_image: a {} byte context; at most {} MiB", a.size, super::images::SETUP_CONTEXT_MAX >> 20);
        ensure!(a.digest.len() == 16 && a.digest.bytes().all(|b| b.is_ascii_hexdigit()), "setup_image: bad digest");
        ensure!(super::ops::valid_id(id), "invalid tunnel id {id:?}");
        let docker = self.host_docker.clone().context("setup_image: this daemon has no Docker")?;
        let (data, slot) = self.receive_upload(id, &owner, a.size, json!({"context": "send"}), "setup context").await?;
        ensure!(super::digest(&data) == a.digest, "setup_image: the context doesn't match its digest");
        let dir = self.root.join("data/worker/build");
        std::fs::create_dir_all(&dir)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let tar = tempfile::Builder::new().prefix("ctx-setup-").suffix(".tar").tempfile_in(&dir)?;
        std::fs::write(tar.path(), &data)?;
        drop((data, slot));
        let emit = self.emitter(id);
        super::images::setup_build(&docker, &self.root, &a.image, &a.digest, tar.path(), &emit).await?;
        Ok(json!({"image": a.image, "digest": a.digest}))
    }
```

3. In `run_op`, add an arm after `"box_files" => …`:

```rust
            "setup_image" => self.setup_image(&id, args(&op, a)?, owner).await?,
```

- [ ] **Step 6: Add the setup builds to `images.rs`**

In `crates/dat/src/worker/images.rs`, add after `docker_build_args`:

```rust
/// A setup context's size, at most: Dockerfiles, plus a dat-proxy binary.
pub const SETUP_CONTEXT_MAX: u64 = 64 << 20;
/// One setup image's build, at most (dat/box pulls docker:dind).
const SETUP_BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Build output lines a setup op emits, at most.
const SETUP_LOG_LINES: usize = 4000;

/// `docker build` of a setup context on stdin: §6.2's rules (default builder, no network flag,
/// no mounts, secrets or SSH), tagged as dat's own image.
pub fn setup_build_args(image: &str, digest: &str, root_labels: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["build", "--builder", "default", "--progress=plain", "--label"].map(String::from).to_vec();
    a.push(format!("dat.setup={digest}"));
    a.extend(root_labels.iter().cloned());
    a.extend(["-t".into(), image.into(), "-".into()]);
    a
}

async fn pump(r: impl tokio::io::AsyncRead + Unpin, emit: &(dyn Fn(serde_json::Value) + Send + Sync), lines: &std::sync::atomic::AtomicUsize) {
    use tokio::io::AsyncBufReadExt;
    let mut r = tokio::io::BufReader::new(r).lines();
    while let Ok(Some(line)) = r.next_line().await {
        if lines.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < SETUP_LOG_LINES {
            emit(serde_json::json!({"log": line}));
        }
    }
}

/// Builds setup image `image` from `tar`, each output line an event.
pub async fn setup_build(docker: &str, root: &Path, image: &str, digest: &str, tar: &Path,
    emit: &(dyn Fn(serde_json::Value) + Send + Sync)) -> Result<()> {
    let mut child = tokio::process::Command::new(docker).args(setup_build_args(image, digest, &crate::runner::root_labels(root)))
        .env_remove("DOCKER_CONTEXT").env_remove("BUILDX_BUILDER")
        .stdin(std::fs::File::open(tar)?).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
        .kill_on_drop(true).spawn()?;
    let (out, err) = (child.stdout.take().context("build stdout")?, child.stderr.take().context("build stderr")?);
    let lines = std::sync::atomic::AtomicUsize::new(0);
    let run = async {
        tokio::join!(pump(out, emit, &lines), pump(err, emit, &lines));
        child.wait().await
    };
    let status = tokio::time::timeout(SETUP_BUILD_TIMEOUT, run).await
        .map_err(|_| anyhow!("docker build of {image} timed out after {} min", SETUP_BUILD_TIMEOUT.as_secs() / 60))??;
    ensure!(status.success(), "docker build of {image} failed ({status}); its output is above");
    Ok(())
}
```

Make `sweep_contexts` remove files as well as directories:

```rust
pub fn sweep_contexts(root: &Path) {
    let Ok(dir) = std::fs::read_dir(root.join("data/worker/build")) else { return };
    for e in dir.flatten() {
        if e.file_name().to_string_lossy().starts_with("ctx-") {
            let p = e.path();
            let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
    }
}
```

(`Duration`, `anyhow!`, `ensure!` and `Context` are already imported in `images.rs`. If `cargo build` reports one missing, add it to the existing `use anyhow::{…}` / `use std::time::Duration` lines.)

- [ ] **Step 7: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- setup_runs_shell setup_contexts each_setup_image shell_quoting setup_images_are_dats a_starting_daemon_sweeps box_files`
Expected: PASS. The existing `box_files*` tests pass unchanged through `receive_upload`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src/worker/setup.rs crates/dat/src/worker/mod.rs crates/dat/src/profile.rs crates/dat/src/worker/daemon.rs crates/dat/src/worker/images.rs
git commit -m "feat(worker): setup_image op and the worker's shell for setup

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 5: `dat worker setup`, streamed, plus the MANUAL chapter

Setup runs these steps, each emitted as `{"step", "state", "detail"}`. With `--json` they are JSON lines; otherwise they are human lines. Build output arrives as `{"log": …}`.

1. **shell:** a probe script prints seven lines: `uname -s`, `uname -m`, `$HOME`, the resolved path of `dat`, its `--version`, the resolved root, and whether the daemon socket exists.
2. **dat:** this dat is copied when the versions differ, but only to `~/.local/bin/dat` or under the root, and only for the same arch. Otherwise setup prints how to install it.
3. **daemon:** after a copy, the old daemon is stopped when it is idle, or always with `--restart`. Then the transport connects, which starts the new daemon.
4. **The worker's checks**, from its status answer (the `Image …` rows aside).
5. **The images:** each of dat's four images whose `dat.setup` label differs from this laptop's context digest is built.
6. **systemd:** installed with `--systemd`, otherwise offered.
7. **status:** the final summary.

**Files:**
- Modify: `crates/dat/src/worker/setup.rs`, `crates/dat/src/main.rs`, `crates/dat/tests/worker_cli.rs`, `docs/MANUAL.md`, `docs/HOW_IT_WORKS.md`

**Interfaces:**
- Consumes: Task 4's `Worker::{shell_argv, worker_dat}`, `setup::{context_for, proxy_binary, shell_quote}` and the `setup_image` op. Task 3's `ToolConn`, `status::{laptop_needs, summary, WorkerStatus}` and `worker::client_id`. Task 2's `status::{StatusArgs, SETUP_IMAGES}`.
- Produces:
  - `setup::Opts { pub restart: bool, pub systemd: bool }`.
  - `setup::Probe { os, arch, home, dat_path: Option<String>, dat_version: Option<String>, root: Option<String>, socket: bool }`.
  - `setup::{probe_script(dat, root), parse_probe(out) -> Result<Probe>}`.
  - `setup::DatPlan { UpToDate, Copy(String), Refuse(String) }` and `setup::plan_dat(p, version, arch, exe) -> DatPlan`.
  - `setup::{copy_script(dest), stop_daemon_script(root), systemd_unit(dat, root), systemd_script(unit)}`.
  - `setup::run(root, p, name, opts, emit: &mut dyn FnMut(Value)) -> Result<bool>` and `setup::run_cli(root, name, json, opts) -> Result<bool>`.
  - The step states are `run | ok | warn | fail | info`. The JSON stream ends with `{"done": true, "ok": bool}`.

- [ ] **Step 1: Write the failing tests**

Add to the `tests` module of `crates/dat/src/worker/setup.rs`:

```rust
    fn probe(dat_path: Option<&str>, version: Option<&str>, arch: &str) -> Probe {
        Probe { os: "Linux".into(), arch: arch.into(), home: "/home/u".into(), dat_path: dat_path.map(String::from),
            dat_version: version.map(String::from), root: Some("/home/u/dat-worker".into()), socket: false }
    }

    #[test]
    fn the_probe_reads_seven_lines() {
        let p = parse_probe("Linux\nx86_64\n/home/u\n/home/u/.local/bin/dat\ndat 0.1.0\n/home/u/dat-worker\nsocket\n").unwrap();
        assert_eq!(p, Probe { socket: true, ..probe(Some("/home/u/.local/bin/dat"), Some("0.1.0"), "x86_64") });
        let none = parse_probe("Linux\naarch64\n/home/u\n-\n-\n-\n-\n").unwrap();
        assert_eq!((none.dat_path, none.dat_version, none.root, none.socket), (None, None, None, false));
        assert!(parse_probe("Welcome!\nLinux\n").unwrap_err().to_string().contains("login shell"));
    }

    #[test]
    fn dat_is_copied_only_to_its_own_places_and_for_the_same_arch() {
        let exe = "/laptop/dat";
        assert_eq!(plan_dat(&probe(Some("/usr/bin/dat"), Some("0.1.0"), "x86_64"), "0.1.0", "x86_64", exe), DatPlan::UpToDate);
        assert_eq!(plan_dat(&probe(None, None, "x86_64"), "0.1.0", "x86_64", exe), DatPlan::Copy("/home/u/.local/bin/dat".into()));
        assert_eq!(plan_dat(&probe(Some("/home/u/.local/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe),
            DatPlan::Copy("/home/u/.local/bin/dat".into()));
        assert_eq!(plan_dat(&probe(Some("/home/u/dat-worker/bin/dat"), None, "x86_64"), "0.1.0", "x86_64", exe),
            DatPlan::Copy("/home/u/dat-worker/bin/dat".into()));
        let DatPlan::Refuse(why) = plan_dat(&probe(Some("/usr/bin/dat"), Some("0.0.9"), "x86_64"), "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("/usr/bin/dat") && why.contains("doesn't replace it"), "{why}");
        let DatPlan::Refuse(why) = plan_dat(&probe(None, None, "aarch64"), "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("aarch64") && why.contains("x86_64"), "{why}");
        let DatPlan::Refuse(why) = plan_dat(&Probe { home: String::new(), ..probe(None, None, "x86_64") }, "0.1.0", "x86_64", exe) else { panic!() };
        assert!(why.contains("$HOME"), "{why}");
    }

    #[test]
    fn setup_scripts_never_run_sudo() {
        let unit = systemd_unit("/home/u/.local/bin/dat", "/home/u/dat-worker");
        assert!(unit.contains("ExecStart=/home/u/.local/bin/dat --root /home/u/dat-worker worker daemon"), "{unit}");
        for s in [probe_script("dat", "~/w"), copy_script("/home/u/.local/bin/dat"), stop_daemon_script("~/w"), systemd_script(&unit)] {
            assert!(!s.contains("sudo"), "{s}");
        }
    }

    #[test]
    fn the_copy_lands_atomically_with_the_exec_bit() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::write(&src, b"#!/bin/sh\necho hi\n").unwrap();
        let dest = tmp.path().join("bin dir/dat");
        let out = std::process::Command::new("sh").arg("-c").arg(copy_script(dest.to_str().unwrap()))
            .stdin(std::fs::File::open(&src).unwrap()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), std::fs::read(&src).unwrap());
        assert_eq!(std::fs::read_dir(dest.parent().unwrap()).unwrap().count(), 1, "no temp file is left");
    }

    #[test]
    fn the_probe_script_runs_in_a_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("w");
        std::fs::create_dir_all(&root).unwrap();
        let dat = crate::worker::testing::test_dat_exe();
        let out = std::process::Command::new("sh").arg("-c").arg(probe_script(dat.to_str().unwrap(), root.to_str().unwrap())).output().unwrap();
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(p.os, "Linux");
        assert_eq!(p.arch, std::env::consts::ARCH);
        assert_eq!(p.dat_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(p.root.as_deref(), Some(std::fs::canonicalize(&root).unwrap().to_str().unwrap()));
        assert!(!p.socket);
    }
```

Add to `crates/dat/tests/worker_cli.rs`:

```rust
#[test]
fn setup_reaches_a_loopback_worker_and_says_what_it_cannot_fix() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "setup", "--json", "loop"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = |step: &str| lines.iter().rev().find(|v| v["step"] == step).unwrap_or_else(|| panic!("no {step} in {text}")).clone();
    assert_eq!(last("shell")["state"], "ok", "{text}");
    assert_eq!(last("dat")["state"], "ok", "the loopback runs this very dat: {text}");
    assert_eq!(last("daemon")["state"], "ok", "{text}");
    assert_eq!(last("Docker")["state"], "fail", "{text}");
    assert_eq!(last("images")["state"], "fail", "{text}");
    assert_eq!(last("systemd")["state"], "info", "{text}");
    assert_eq!(lines.last().unwrap(), &serde_json::json!({"done": true, "ok": false}));
    assert!(w.join("data/worker/daemon.pid").exists(), "setup started the daemon");
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- the_probe_reads dat_is_copied setup_scripts_never the_copy_lands the_probe_script_runs setup_reaches_a_loopback`
Expected: FAIL to compile: `Probe`, `parse_probe`, `plan_dat` and the scripts are missing. The CLI test fails with "dat worker setup comes with the next commit".

- [ ] **Step 3: Write the setup flow**

In `crates/dat/src/worker/setup.rs`, change the imports to:

```rust
use super::client::ToolConn;
use super::status::{StatusArgs, WorkerStatus, SETUP_IMAGES};
use crate::profile::{self, Profile, Worker};
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
```

and add after `shell_quote`:

```rust
const SHELL_TIMEOUT: Duration = Duration::from_secs(60);
const COPY_TIMEOUT: Duration = Duration::from_secs(600);
/// Connecting may start a daemon, which can take 90 s to listen.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const BUILD_TIMEOUT: Duration = Duration::from_secs(45 * 60);

pub struct Opts {
    pub restart: bool,
    pub systemd: bool,
}

/// What the probe script learned about the worker.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub os: String,
    pub arch: String,
    pub home: String,
    /// `command -v <dat>`, resolved.
    pub dat_path: Option<String>,
    /// Its `--version`, without the `dat ` prefix.
    pub dat_version: Option<String>,
    /// The worker root, resolved; `None` before it exists.
    pub root: Option<String>,
    /// The daemon's socket exists (a daemon may run).
    pub socket: bool,
}

/// Seven lines; `-` for what isn't there. `dat` and `root` are already shell-safe: `root`
/// passed `Worker::check`, and `dat` is quoted here.
pub fn probe_script(dat: &str, root: &str) -> String {
    let d = shell_quote(dat);
    format!("uname -s; uname -m; echo \"$HOME\"; \
        p=$(command -v {d} 2>/dev/null) && readlink -f \"$p\" || echo -; \
        v=$({d} --version 2>/dev/null) && echo \"$v\" | head -n 1 || echo -; \
        (cd {root} 2>/dev/null && pwd -P) || echo -; \
        test -S {root}/data/worker/daemon.sock && echo socket || echo -")
}

pub fn parse_probe(out: &str) -> Result<Probe> {
    let l: Vec<&str> = out.lines().map(str::trim).collect();
    ensure!(l.len() == 7, "the worker answered {} lines where 7 were expected: does its login shell print something for ssh commands?", l.len());
    let opt = |s: &str| (s != "-" && !s.is_empty()).then(|| s.to_string());
    Ok(Probe {
        os: l[0].into(), arch: l[1].into(), home: l[2].into(), dat_path: opt(l[3]),
        dat_version: opt(l[4]).map(|v| v.strip_prefix("dat ").unwrap_or(&v).to_string()),
        root: opt(l[5]), socket: l[6] == "socket",
    })
}

#[derive(Debug, PartialEq)]
pub enum DatPlan {
    UpToDate,
    /// Copy this laptop's dat to this path on the worker.
    Copy(String),
    /// Setup can't; the text says what to do.
    Refuse(String),
}

/// dat at `version` on the worker: copied only for the same `arch`, and only to
/// `~/.local/bin/dat` or under the worker root (spec §9).
pub fn plan_dat(p: &Probe, version: &str, arch: &str, exe: &str) -> DatPlan {
    if p.dat_version.as_deref() == Some(version) {
        return DatPlan::UpToDate;
    }
    let have = p.dat_version.as_deref().map_or("no dat".to_string(), |v| format!("dat {v}"));
    if p.arch != arch {
        return DatPlan::Refuse(format!("the worker has {have} and is {}, this laptop's dat {version} is {arch}: install dat {version} for {} on the worker yourself", p.arch, p.arch));
    }
    if !p.home.starts_with('/') {
        return DatPlan::Refuse("the worker's $HOME is not set for ssh commands, so setup has nowhere to put dat".into());
    }
    let local_bin = format!("{}/.local/bin/", p.home.trim_end_matches('/'));
    let under_root = |path: &str| p.root.as_ref().is_some_and(|r| path.starts_with(&format!("{}/", r.trim_end_matches('/'))));
    match &p.dat_path {
        None => DatPlan::Copy(format!("{local_bin}dat")),
        Some(path) if path.starts_with(&local_bin) || under_root(path) => DatPlan::Copy(path.clone()),
        Some(path) => DatPlan::Refuse(format!("the worker has {have} at {path}, outside ~/.local/bin and the worker root, so setup doesn't replace it: \
            install dat {version} there yourself (this laptop's is {exe})")),
    }
}

/// stdin to `dest`, mode 0755, renamed into place.
pub fn copy_script(dest: &str) -> String {
    let d = shell_quote(dest);
    format!("set -e; t={d}.dat-setup.$$; mkdir -p \"$(dirname {d})\"; cat > \"$t\"; chmod 755 \"$t\"; mv -f \"$t\" {d}")
}

/// Stops the root's daemon if its pid file names one whose command line has the root.
pub fn stop_daemon_script(root: &str) -> String {
    format!("r=$(cd {root} 2>/dev/null && pwd -P) || exit 0; p=$(cat \"$r/data/worker/daemon.pid\" 2>/dev/null) || exit 0; \
        case $p in ''|*[!0-9]*) exit 0;; esac; tr '\\0' '\\n' < /proc/$p/cmdline 2>/dev/null | grep -qxF -- \"$r\" || exit 0; \
        kill \"$p\"; for i in 1 2 3 4 5 6 7 8 9 10; do kill -0 \"$p\" 2>/dev/null || exit 0; sleep 1; done; \
        echo 'the old daemon did not stop within 10 s' >&2; exit 1")
}

pub fn systemd_unit(dat: &str, root: &str) -> String {
    format!("[Unit]\nDescription=dat worker daemon for {root}\n\n[Service]\nExecStart={dat} --root {root} worker daemon\nRestart=on-failure\n\n[Install]\nWantedBy=default.target\n")
}

/// Installs `unit` as ~/.config/systemd/user/dat-worker.service unless a different one is there.
pub fn systemd_script(unit: &str) -> String {
    format!("set -e; command -v systemctl >/dev/null || {{ echo 'no systemctl on the worker' >&2; exit 1; }}; \
        d=\"$HOME/.config/systemd/user\"; mkdir -p \"$d\"; f=\"$d/dat-worker.service\"; n=$(mktemp); printf '%s' {u} > \"$n\"; \
        if [ -e \"$f\" ] && ! cmp -s \"$n\" \"$f\"; then rm -f \"$n\"; echo \"$f exists and differs; remove it or edit it by hand\" >&2; exit 1; fi; \
        mv -f \"$n\" \"$f\"; systemctl --user daemon-reload; systemctl --user enable --now dat-worker.service", u = shell_quote(unit))
}

/// `script` in the worker's shell; stdout, or stderr's last lines as the error.
async fn sh(w: &Worker, script: &str, stdin: Option<&Path>, limit: Duration) -> Result<String> {
    let argv = w.shell_argv(script).context("this worker's `command:` gives setup no shell")?;
    let (prog, rest) = argv.split_first().context("empty shell command")?;
    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(rest).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    match stdin {
        Some(p) => cmd.stdin(std::fs::File::open(p)?),
        None => cmd.stdin(Stdio::null()),
    };
    let out = tokio::time::timeout(limit, cmd.output()).await.map_err(|_| anyhow!("no answer within {} s", limit.as_secs()))??;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().rev().take(5).collect::<Vec<_>>().into_iter().rev().collect();
        bail!("{} ({})", if tail.is_empty() { "failed".to_string() } else { tail.join(" / ") }, out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The steps as they happen; `ok` turns false at the first `fail`.
struct Steps<'a> {
    emit: &'a mut dyn FnMut(Value),
    ok: bool,
}

impl Steps<'_> {
    fn put(&mut self, step: &str, state: &str, detail: &str) {
        if state == "fail" {
            self.ok = false;
        }
        (self.emit)(json!({"step": step, "state": state, "detail": detail}));
    }
    fn run(&mut self, step: &str, d: &str) { self.put(step, "run", d) }
    fn ok(&mut self, step: &str, d: &str) { self.put(step, "ok", d) }
    fn warn(&mut self, step: &str, d: &str) { self.put(step, "warn", d) }
    fn fail(&mut self, step: &str, d: &str) { self.put(step, "fail", d) }
    fn info(&mut self, step: &str, d: &str) { self.put(step, "info", d) }
}

fn unit_word(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'))
}

/// `dat worker setup <name>`; true when no step failed.
pub async fn run(root: &Path, p: &Profile, name: &str, opts: &Opts, emit: &mut dyn FnMut(Value)) -> Result<bool> {
    let w = p.workers.get(name).with_context(|| format!("unknown worker {name}: `dat worker list`"))?;
    let mut s = Steps { emit, ok: true };
    let here = env!("CARGO_PKG_VERSION");
    let client = super::client_id(root);
    // 1. A shell on the worker.
    let Some(dat) = w.worker_dat() else {
        s.fail("shell", "this worker's `command:` has no `dat … worker rpc` in it, so setup can't run commands there: set it up by hand (docs/MANUAL.md, LAN workers)");
        return Ok(false);
    };
    s.run("shell", "probing the worker");
    let probed = sh(w, &probe_script(&dat, &w.root), None, SHELL_TIMEOUT).await.and_then(|o| parse_probe(&o));
    let probe = match probed {
        Ok(pr) => pr,
        Err(e) => {
            let fix = match w.ssh_args() {
                Some(t) => format!("check `ssh {t} true` works without a password (`ssh-copy-id {t}`)"),
                None => "check that the worker's `command:` works".into(),
            };
            s.fail("shell", &format!("{e:#}; {fix}"));
            return Ok(false);
        }
    };
    if probe.os != "Linux" {
        s.fail("shell", &format!("workers run Linux; this one runs {}", probe.os));
        return Ok(false);
    }
    s.ok("shell", &format!("{} {}", probe.os, probe.arch));
    // 2. dat at this laptop's version.
    let exe = std::env::current_exe()?;
    let mut copied = false;
    match plan_dat(&probe, here, std::env::consts::ARCH, &exe.display().to_string()) {
        DatPlan::UpToDate => s.ok("dat", &format!("dat {here} at {}", probe.dat_path.as_deref().unwrap_or("?"))),
        DatPlan::Refuse(why) => {
            s.fail("dat", &why);
            return Ok(false);
        }
        DatPlan::Copy(dest) => {
            s.run("dat", &format!("copying dat {here} to {dest}"));
            if let Err(e) = sh(w, &copy_script(&dest), Some(&exe), COPY_TIMEOUT).await {
                s.fail("dat", &format!("copying to {dest} failed: {e:#}"));
                return Ok(false);
            }
            let again = sh(w, &probe_script(&dat, &w.root), None, SHELL_TIMEOUT).await.and_then(|o| parse_probe(&o))?;
            if again.dat_version.as_deref() != Some(here) {
                s.fail("dat", &format!("copied dat to {dest}, but `{dat}` on the worker is still {}: put ~/.local/bin on the PATH of ssh commands \
                    (in ~/.bashrc, above its interactive check), or set the worker's `command:` to the full path",
                    again.dat_version.as_deref().map_or("missing".to_string(), |v| format!("dat {v}"))));
                return Ok(false);
            }
            copied = true;
            s.ok("dat", &format!("dat {here} copied to {dest}"));
        }
    }
    // 3. The daemon: a new dat needs a new one.
    if copied && probe.socket {
        let idle = opts.restart || {
            let asked = tokio::time::timeout(Duration::from_secs(30), async {
                let mut c = ToolConn::open(name, &w.transport_argv(), &client).await?;
                c.status(&StatusArgs::default()).await
            }).await;
            match asked {
                Ok(Ok(cap)) if cap.ops == 0 => true,
                Ok(Ok(cap)) => {
                    s.warn("daemon", &format!("the daemon still runs the old dat, with {} op(s): `dat worker setup {name} --restart` restarts it \
                        (its running ops fail, and their laptops redo those jobs)", cap.ops));
                    false
                }
                _ => {
                    s.warn("daemon", &format!("the daemon still runs the old dat and doesn't answer this one: `dat worker setup {name} --restart` restarts it"));
                    false
                }
            }
        };
        if idle {
            match sh(w, &stop_daemon_script(&w.root), None, SHELL_TIMEOUT).await {
                Ok(_) => s.ok("daemon", "stopped the old daemon"),
                Err(e) => s.warn("daemon", &format!("couldn't stop the old daemon: {e:#}")),
            }
        }
    }
    s.run("daemon", "connecting (this starts the daemon if it isn't running)");
    let mut conn = match tokio::time::timeout(CONNECT_TIMEOUT, ToolConn::open(name, &w.transport_argv(), &client)).await {
        Err(_) => {
            s.fail("daemon", &format!("no handshake within {} s; see data/worker/daemon.log in the worker root", CONNECT_TIMEOUT.as_secs()));
            return Ok(false);
        }
        Ok(Err(e)) => {
            s.fail("daemon", &format!("{e:#}"));
            return Ok(false);
        }
        Ok(Ok(c)) => c,
    };
    s.ok("daemon", &format!("running; {} ms round trip", conn.rtt.as_millis()));
    // 4. The worker's own checks (images come next).
    let (args, own) = super::status::laptop_needs(root, p);
    let cap = match tokio::time::timeout(CONNECT_TIMEOUT, conn.status(&args)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            s.fail("status", &format!("{e:#}"));
            return Ok(false);
        }
        Err(_) => {
            s.fail("status", "no answer within 120 s");
            return Ok(false);
        }
    };
    for c in cap.checks.iter().filter(|c| !c.name.starts_with("Image ")) {
        s.put(&c.name, if !c.ok { "fail" } else if c.warn { "warn" } else { "ok" }, &c.detail);
    }
    // 5. dat's images, built on the worker from this laptop's contexts.
    if !cap.docker.as_deref().is_some_and(crate::runner::docker_supported) {
        s.fail("images", "skipped: Docker isn't usable on the worker (see above)");
    } else {
        for image in SETUP_IMAGES {
            let step = format!("image {image}");
            let ctx = if *image == "dat/proxy" && probe.arch != std::env::consts::ARCH {
                Err(anyhow!("this laptop's dat-proxy is {}, the worker is {}: build dat/proxy there from a dat checkout \
                    (`docker build -f images/proxy/Dockerfile -t dat/proxy .`)", std::env::consts::ARCH, probe.arch))
            } else {
                proxy_binary(root).or_else(|e| if *image == "dat/proxy" { Err(e) } else { Ok(PathBuf::new()) })
                    .and_then(|bin| context_for(root, image, &bin))
            };
            let ctx = match ctx {
                Ok(c) => c,
                Err(e) => {
                    s.fail(&step, &format!("{e:#}"));
                    continue;
                }
            };
            if cap.images.get(*image).is_some_and(|l| *l == ctx.digest) {
                s.ok(&step, "up to date");
                continue;
            }
            s.run(&step, &format!("building on the worker ({} KiB context)", ctx.tar.len() >> 10));
            let args = json!({"image": image, "size": ctx.tar.len(), "digest": ctx.digest});
            let emit = &mut s.emit;
            let built = tokio::time::timeout(BUILD_TIMEOUT, conn.call("setup_image", args, Some(Arc::new(ctx.tar)), |ev| {
                if let Some(l) = ev["log"].as_str() {
                    emit(json!({"log": l}));
                }
            })).await;
            match built {
                Err(_) => s.fail(&step, &format!("the build took over {} min", BUILD_TIMEOUT.as_secs() / 60)),
                Ok(Err(e)) => s.fail(&step, &format!("{e:#}")),
                Ok(Ok(_)) => s.ok(&step, "built"),
            }
        }
    }
    // 6. A systemd user unit, if asked for.
    if opts.systemd {
        let now = sh(w, &probe_script(&dat, &w.root), None, SHELL_TIMEOUT).await.and_then(|o| parse_probe(&o))?;
        match (now.dat_path, now.root) {
            (Some(d), Some(r)) if unit_word(&d) && unit_word(&r) => match sh(w, &systemd_script(&systemd_unit(&d, &r)), None, SHELL_TIMEOUT).await {
                Ok(_) => s.ok("systemd", "dat-worker.service enabled; `loginctl enable-linger` on the worker keeps it running after you log out"),
                Err(e) => s.fail("systemd", &format!("{e:#}")),
            },
            _ => s.fail("systemd", "dat's or the root's path has characters a unit file can't take; write the unit by hand"),
        }
    } else {
        s.info("systemd", &format!("optional: `dat worker setup {name} --systemd` runs the daemon as a systemd user unit; \
            `loginctl enable-linger` on the worker keeps it running after you log out"));
    }
    // 7. Where the worker stands now.
    let mut cap = match tokio::time::timeout(CONNECT_TIMEOUT, conn.status(&args)).await {
        Ok(Ok(c)) => c,
        _ => cap,
    };
    cap.repos.extend(own);
    let st = WorkerStatus { name: name.into(), drain: w.drain, jobs: w.jobs, reachable: true,
        rtt_ms: Some(conn.rtt.as_millis() as u64), error: None, capacity: Some(cap) };
    s.put("status", if s.ok { "ok" } else { "warn" }, &super::status::summary(&st));
    Ok(s.ok)
}

/// `dat worker setup` on the terminal, or as JSON lines ending with `{"done": true, "ok": …}`.
pub async fn run_cli(root: &Path, name: &str, json: bool, opts: Opts) -> Result<bool> {
    let p = profile::load(root, &profile::active_name(root))?;
    let mut print = |v: Value| {
        use std::io::Write;
        let mut out = std::io::stdout().lock();
        if json {
            let _ = writeln!(out, "{v}");
        } else if let Some(l) = v["log"].as_str() {
            let _ = writeln!(out, "      {l}");
        } else {
            let tag = match v["state"].as_str() { Some("ok") => "ok  ", Some("fail") => "FIX ", Some("warn") => "warn", Some("run") => "... ", _ => "    " };
            let _ = writeln!(out, "{tag} {:<22} {}", v["step"].as_str().unwrap_or_default(), v["detail"].as_str().unwrap_or_default());
        }
        let _ = out.flush();
    };
    let ok = run(root, &p, name, &opts, &mut print).await?;
    if json {
        println!("{}", json!({"done": true, "ok": ok}));
    }
    Ok(ok || json)
}
```

- [ ] **Step 4: Wire `Setup` in `main.rs`**

Replace the placeholder arm `WorkerCmd::Setup { .. } => bail!(…),` with:

```rust
            WorkerCmd::Setup { name, json, restart, systemd } => {
                if !worker::setup::run_cli(&root, &name, json, worker::setup::Opts { restart, systemd }).await? {
                    std::process::exit(1);
                }
            }
```

- [ ] **Step 5: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- the_probe_reads dat_is_copied setup_scripts_never the_copy_lands the_probe_script_runs setup_reaches_a_loopback`
Expected: PASS (6 tests).

- [ ] **Step 6: Write the MANUAL chapter and the HOW_IT_WORKS section**

In `docs/MANUAL.md`, rename `## 8. Troubleshooting` to `## 9. Troubleshooting`, and insert before it:

````markdown
## 8. LAN workers

A worker is another Linux PC on your network that runs a ticket's agent jobs, gates and
box for this laptop. The laptop keeps the tracker, the database, your git credentials, the
push and the pull request. The worker gets no clone of your project and no credentials.

### Add a worker

Workers are yours only. They live in `config/local/<profile>/profile.yaml`, never in a team
profile:

```yaml
workers:
  desk-pc:
    ssh: mrc@desk-pc.lan        # user@host[:port]; your ssh key must log in without a password
    root: ~/dat-worker          # dat's folder on the worker
    jobs: 3                     # agent jobs at once there
    drain: false                # true: no new runs; runs already there finish
```

You can also run `dat worker add desk-pc --ssh mrc@desk-pc.lan --worker-root ~/dat-worker`,
or use Settings → Workers in the app.

### Set it up

`dat worker setup desk-pc` does this over ssh, and running it again is safe:

1. It checks the worker: Linux, Docker 28 or newer usable by your user, Sysbox, git,
   setsid, and `<root>/data/worktrees` on a `nosuid,nodev` mount.
2. It copies this laptop's `dat` to the worker when the versions differ. It copies only for
   the same CPU architecture, and only to `~/.local/bin/dat` or into the worker root. A `dat`
   anywhere else stays as it is, and setup tells you what to install.
3. It starts the worker's daemon. After updating `dat` it restarts the old daemon, but only
   when no ops are running there; `--restart` restarts it regardless.
4. It builds `dat/box`, `dat/egress`, `dat/proxy` and `dat/agent-base` on the worker from
   this laptop's `images/`. Images that are already up to date are skipped.
5. With `--systemd`, it installs `~/.config/systemd/user/dat-worker.service`. To keep the
   service running after you log out, run `loginctl enable-linger` on the worker.

Setup never runs `sudo`. When something needs it, setup prints the exact command, for example:

- `sudo usermod -aG docker $USER`, then log in again;
- the Sysbox install;
- `sudo mount --bind -o nosuid,nodev <root>/data/worktrees <root>/data/worktrees`, plus
  its `/etc/fstab` line.

`dat worker check desk-pc` runs the same checks without changing anything. `dat doctor`
has a line per worker.

The worker's owner decides how much of their PC dat may use, in
`<root>/config/local/worker/profile.yaml` on the worker. The laptop can't raise these limits:

```yaml
boxes:
  memory_budget: 16g
  max: 2
jobs_max: 2   # reported by `dat worker status`; enforced once runs are placed automatically
```

### Commands

| Command | What it does |
|---|---|
| `dat worker list` | the configured workers |
| `dat worker add <name> --ssh user@host --worker-root ~/dat-worker [--jobs N]` | adds one |
| `dat worker rm <name>` | removes one (refused while unfinished runs use it) |
| `dat worker check <name>` | connection, handshake and the worker's doctor |
| `dat worker setup <name> [--restart] [--systemd]` | prepares the worker (see above) |
| `dat worker drain <name> [--undo]` | no new runs there; runs already there finish |
| `dat worker status [<name>…] [--json]` | live status, at most 15 s per worker, all at once |

`dat start <KEY> --on desk-pc` runs a ticket there. `dat status` and `dat stack ls` show
each run's and each box's machine. `dat stack ls` lists only your own boxes on a worker,
plus its budget line.

A repository with `setup_host` runs on the laptop only, because `setup_host` uses your own
git and npm credentials.

A worker with a `command:` instead of `ssh:` works too: setup runs its shell commands
through the part of `command:` before `dat … worker rpc`.
````

In `docs/HOW_IT_WORKS.md`, insert before `## Claude subscriptions and quota`:

```markdown
## LAN workers

A run can be pinned to a worker (`ctx.worker`). Its executor is then a `RemoteExecutor`,
which speaks JSON lines over `ssh <worker> dat worker rpc` to the worker's daemon (spec
`docs/superpowers/specs/2026-10-27-lan-workers-design.md`).

The CLI and the app use short `ToolConn` connections that leave no state on the laptop:

- `dat worker status` sends a non-durable `status` message and gets back a `capacity`
  answer: dat's version, Docker, Sysbox, boxes, jobs, runnable repositories and doctor
  checks. The asking laptop's boxes appear by name, other laptops' only as counts.
- `dat worker setup` checks the worker through its shell, copies `dat` when the versions
  differ, and ships dat's image contexts to the `setup_image` op.

Workers are configured only in `config/local/<profile>/profile.yaml`. Settings → Workers
rewrites just the `workers:` block of that file, and refuses to save over a file that changed
since the form loaded.
```

- [ ] **Step 7: Run all tests**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 8: Commit**

```bash
git add crates/dat/src/worker/setup.rs crates/dat/src/main.rs crates/dat/tests/worker_cli.rs docs/MANUAL.md docs/HOW_IT_WORKS.md
git commit -m "feat(worker): dat worker setup checks, copies dat, builds images

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 6: `dat doctor` Workers section and the `dat stack ls` machine column

These changes add:

- **doctor rows:** a row per worker, plus a repos row when some repositories can't run there. An unreachable worker is a warning, since a PC that is off is not misconfigured; a failing check is a fail.
- **local boxes in `dat stack ls`:** a machine column, `local` for this root's boxes and `other-root` for another root's on the same Docker (a worker daemon sharing it, as in the PoC).
- **worker rows in `dat stack ls`:** this laptop's boxes on each worker, plus that worker's budget line. All of it comes from the bounded status calls.

**Files:**
- Modify: `crates/dat/src/worker/status.rs`, `crates/dat/src/settings.rs`, `crates/dat/src/stack.rs`, `crates/dat/src/main.rs`, `crates/dat/tests/worker_cli.rs`

**Interfaces:**
- Consumes: Task 3's `status::{status_all, summary, WorkerStatus}` and `worker::cli::STATUS_TIMEOUT`.
- Produces:
  - `status::doctor_rows(s: &WorkerStatus) -> Vec<Value>`, in `settings::doctor` row shape.
  - `status::ls_lines(s: &WorkerStatus) -> Vec<String>`.
  - `settings::doctor_workers(root: &Path) -> Result<Vec<Value>>` (async).
  - `stack::machine(root: &Path, b: &BoxInfo) -> &'static str` and `stack::ls_line(machine: &str, b: &BoxInfo) -> String`.

- [ ] **Step 1: Write the failing tests**

In `crates/dat/src/stack.rs` tests, replace the first lines of `ls_marks_manual_boxes_and_prints_the_budget` with:

```rust
        let mut b = info("K-1", "r", 2, "v0");
        assert_eq!(ls_line("local", &b), "local\tK-1\tr\t2.0 GiB\tv0\trunning");
        b.managed = false;
        assert!(ls_line("local", &b).ends_with("\t(manual: `dat stack down K-1`)"), "{}", ls_line("local", &b));
```

and add:

```rust
    #[test]
    fn boxes_of_another_root_on_this_docker_say_so() {
        let tmp = tempfile::tempdir().unwrap();
        let mut b = info("K-1", "r", 2, "v0");
        b.root = String::new();
        assert_eq!(machine(tmp.path(), &b), "local");
        b.root = format!("<no value>\t{}", tmp.path().display());
        assert_eq!(machine(tmp.path(), &b), "local");
        b.root = "someone-else\t/elsewhere".into();
        assert_eq!(machine(tmp.path(), &b), "other-root");
    }
```

Add to the `tests` module of `crates/dat/src/worker/status.rs`:

```rust
    fn seen(cap: Option<Capacity>, error: Option<&str>) -> WorkerStatus {
        WorkerStatus { name: "desk".into(), jobs: 3, reachable: cap.is_some(), rtt_ms: Some(4), error: error.map(String::from), capacity: cap, drain: false }
    }

    #[test]
    fn doctor_warns_about_an_unreachable_worker_and_fails_a_broken_one() {
        let r = doctor_rows(&seen(None, Some("no answer within 15 s")));
        assert_eq!((r.len(), r[0]["ok"].clone(), r[0]["warn"].clone()), (1, json!(true), json!(true)), "{r:?}");
        assert!(r[0]["detail"].as_str().unwrap().contains("dat worker check desk"));
        let mut cap = Capacity { version: "0.1.0".into(), docker: Some("29.1.2".into()), ..Default::default() };
        cap.checks = vec![Check::ok("Docker", "29.1.2"), Check::fail("Sysbox", crate::stack::SYSBOX_FIX)];
        cap.repos.insert("calc".into(), Runnable { ok: true, why: String::new() });
        cap.repos.insert("atlas".into(), Runnable { ok: false, why: "needs image atlas-app:latest".into() });
        let r = doctor_rows(&seen(Some(cap), None));
        assert_eq!((r[0]["name"].clone(), r[0]["ok"].clone()), (json!("Worker desk"), json!(false)));
        assert!(r[0]["detail"].as_str().unwrap().starts_with("Sysbox: install Sysbox"), "{r:?}");
        assert_eq!((r[1]["name"].clone(), r[1]["warn"].clone()), (json!("Worker desk repos"), json!(true)));
        assert_eq!(r[1]["detail"], "atlas: needs image atlas-app:latest; runnable: calc");
    }

    #[test]
    fn stack_ls_lists_only_this_laptops_boxes_on_a_worker() {
        let mut cap = Capacity::default();
        cap.boxes = BoxLoad { budget: 16 * GB, used: 6 * GB, max: 2, running: 2,
            mine: vec![MyBox { key: "K-1".into(), repo: "atlas".into(), memory: 6 * GB, running: true }] };
        assert_eq!(ls_lines(&seen(Some(cap), None)), [
            "desk\tK-1\tatlas\t6.0 GiB\t-\trunning".to_string(),
            "desk: budget 16.0 GiB, used 6.0 GiB, boxes 2/2 (1 this laptop's)".to_string(),
        ]);
        assert_eq!(ls_lines(&seen(None, Some("down"))), ["desk: unreachable: down"]);
    }
```

Add to `crates/dat/tests/worker_cli.rs`:

```rust
#[test]
fn doctor_and_stack_ls_include_the_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let doc = dat(&l, &path).env_remove("DAT_PROFILE").arg("doctor").output().unwrap();
    let out = String::from_utf8_lossy(&doc.stdout);
    assert!(out.contains("Worker loop"), "{out}{}", String::from_utf8_lossy(&doc.stderr));
    let ls = dat(&l, &path).env_remove("DAT_PROFILE").args(["stack", "ls"]).output().unwrap();
    assert!(ls.status.success(), "{}", String::from_utf8_lossy(&ls.stderr));
    assert!(String::from_utf8_lossy(&ls.stdout).lines().any(|l| l.starts_with("loop: budget ")), "{}", String::from_utf8_lossy(&ls.stdout));
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- ls_marks_manual boxes_of_another_root doctor_warns stack_ls_lists doctor_and_stack_ls`
Expected: FAIL to compile: `machine`, the new `ls_line` signature, `doctor_rows` and `ls_lines` are missing.

- [ ] **Step 3: Implement the `stack` pieces**

In `crates/dat/src/stack.rs`, replace `ls_line` with:

```rust
/// `dat stack ls`'s machine column for a box on this Docker: this root's (or unlabelled) is
/// `local`; another root's (a worker daemon sharing this Docker) is `other-root`.
pub fn machine(root: &Path, b: &BoxInfo) -> &'static str {
    match crate::runner::root_match_columns(root, &b.root) {
        crate::runner::RootMatch::Theirs => "other-root",
        _ => "local",
    }
}

/// One `dat stack ls` row.
pub fn ls_line(machine: &str, b: &BoxInfo) -> String {
    format!("{machine}\t{}\t{}\t{}\t{}\t{}{}", b.key, b.repo, gib(b.memory), b.volume, if b.running { "running" } else { "stopped" },
        if b.managed { String::new() } else { format!("\t(manual: `dat stack down {}`)", b.key) })
}
```

- [ ] **Step 4: Implement the status rows**

Add `use serde_json::{json, Value};` to the imports of `crates/dat/src/worker/status.rs`, and after `summary`:

```rust
/// `dat doctor`'s Workers section for one worker (spec §9).
pub fn doctor_rows(s: &WorkerStatus) -> Vec<Value> {
    let name = format!("Worker {}", s.name);
    let Some(c) = &s.capacity else {
        return vec![json!({"name": name, "ok": true, "warn": true,
            "detail": format!("{}; `dat worker check {}` says more", s.error.as_deref().unwrap_or("unreachable"), s.name)})];
    };
    let failing: Vec<&Check> = c.checks.iter().filter(|x| !x.ok).collect();
    let mut rows = vec![match failing.first() {
        Some(f) => json!({"name": name, "ok": false, "detail": format!("{}: {} ({} check(s) fail; `dat worker setup {}` fixes what it can)",
            f.name, f.detail, failing.len(), s.name)}),
        None => json!({"name": name, "ok": true, "detail": summary(s)}),
    }];
    let no: Vec<String> = c.repos.iter().filter(|(_, r)| !r.ok).map(|(n, r)| format!("{n}: {}", r.why)).collect();
    if !no.is_empty() {
        let yes: Vec<&str> = c.repos.iter().filter(|(_, r)| r.ok).map(|(n, _)| n.as_str()).collect();
        let tail = if yes.is_empty() { String::new() } else { format!("; runnable: {}", yes.join(", ")) };
        rows.push(json!({"name": format!("{name} repos"), "ok": true, "warn": true, "detail": no.join("; ") + &tail}));
    }
    rows
}

/// `dat stack ls` rows for a worker: this laptop's boxes there, then its budget line.
pub fn ls_lines(s: &WorkerStatus) -> Vec<String> {
    let Some(c) = &s.capacity else {
        return vec![format!("{}: unreachable: {}", s.name, s.error.as_deref().unwrap_or("?"))];
    };
    let gib = crate::stack::gib;
    let mut out: Vec<String> = c.boxes.mine.iter()
        .map(|b| format!("{}\t{}\t{}\t{}\t-\t{}", s.name, b.key, b.repo, gib(b.memory), if b.running { "running" } else { "stopped" }))
        .collect();
    out.push(format!("{}: budget {}, used {}, boxes {}/{} ({} this laptop's)", s.name, gib(c.boxes.budget), gib(c.boxes.used),
        c.boxes.running, c.boxes.max, c.boxes.mine.len()));
    out
}
```

- [ ] **Step 5: Wire doctor and `stack ls`**

In `crates/dat/src/settings.rs`, after `doctor`:

```rust
/// The Workers section of `dat doctor` (spec §9): per worker, whether it is reachable, its
/// version, its health and which repositories can run there; each at most
/// `worker::cli::STATUS_TIMEOUT`, all at once.
pub async fn doctor_workers(root: &Path) -> Result<Vec<Value>> {
    let p = profile::load(root, &profile::active_name(root))?;
    if p.workers.is_empty() {
        return Ok(vec![]);
    }
    let all = crate::worker::status::status_all(root, &p, &[], crate::worker::cli::STATUS_TIMEOUT).await;
    Ok(all.iter().flat_map(crate::worker::status::doctor_rows).collect())
}
```

and change the `"doctor"` arm of `apply` to:

```rust
        "doctor" => {
            let mut rows = doctor(root)?;
            rows.extend(doctor_workers(root).await?);
            Ok(json!(rows))
        }
```

In `crates/dat/src/main.rs`, change `Cmd::Doctor`'s first line to:

```rust
            let mut checks = settings::doctor(&root)?;
            checks.extend(settings::doctor_workers(&root).await?);
```

and replace the `StackCmd::Ls` arm with:

```rust
                StackCmd::Ls => {
                    let boxes = stack::list()?;
                    for b in &boxes { println!("{}", stack::ls_line(stack::machine(&root, b), b)); }
                    println!("{}", stack::budget_line(&boxes, &stack::limits(&profile.boxes)?));
                    for s in worker::status::status_all(&root, &profile, &[], worker::cli::STATUS_TIMEOUT).await {
                        for line in worker::status::ls_lines(&s) { println!("{line}"); }
                    }
                }
```

- [ ] **Step 6: Run the tests to verify they pass**

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat -- ls_marks_manual boxes_of_another_root doctor_warns stack_ls_lists doctor_and_stack_ls`
Expected: PASS (5 tests).

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat`
Expected: every `test result: ok.`, `0 failed`.

- [ ] **Step 7: Commit**

```bash
git add crates/dat/src/worker/status.rs crates/dat/src/settings.rs crates/dat/src/stack.rs crates/dat/src/main.rs crates/dat/tests/worker_cli.rs
git commit -m "feat(worker): doctor's Workers section and a stack ls machine column

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 7: The app: Settings → Workers, the run's machine, and the Tauri bridge

The bridge gains four commands, calling dat as `settings` and `chat` already do:

- `worker_status` runs `dat worker status --json`;
- `worker_check` runs `dat worker check --json -- <name>`;
- `worker_setup` streams `dat worker setup --json -- <name>` into a Channel, one setup per worker at a time;
- `open_config` creates the local file if it's missing, as a comment and `{}`, and opens it with the Tauri opener's `open_path`.

The Workers tab follows the Repositories table: inline inputs, an Add button, and Remove marking the form dirty. It has its own Save, because it saves a different file revision. Validation comes from `workers.ts`, which mirrors `Worker::check` and runs the same cases as Rust. Status refreshes every 30 s while the tab is mounted.

**Files:**
- Create: `app/src/workers.ts`, `app/scripts/workers-check.mjs`, `app/src/Workers.tsx`
- Modify: `app/src-tauri/src/main.rs`, `app/src/Settings.tsx`, `app/src/IssueDetail.tsx`, `app/src/styles.css`, `app/package.json`, `docs/MANUAL.md`

**Interfaces:**
- Consumes: the `dat settings --action workers` and `--action workers-save` JSON (Task 1); `dat worker status --json`, with `WorkerStatus` as in Task 3; `dat worker check --json` (`{name, ok, checks}`); and the `dat worker setup --json` lines (Task 5).
- Produces:
  - The Tauri commands `worker_status() -> Value`, `worker_check(name) -> Value`, `worker_setup(name, on_event: Channel<Value>) -> Value` (the final `{"done": true, "ok": …}`) and `open_config() -> String` (the file path). `settings_action` now also accepts `workers` and `workers-save`.
  - In TS: `WorkerRow`, `parseSsh(s) -> string | null` and `checkWorker(name, w) -> string | null`.

- [ ] **Step 1: Write the failing frontend check**

Create `app/scripts/workers-check.mjs`:

```js
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { checkWorker } from "../.check/workers.mjs";

// The cases Rust's profile::Worker::check runs too (crates/dat/src/profile.rs).
const cases = JSON.parse(readFileSync(new URL("../../crates/dat/tests/fixtures/workers/cases.json", import.meta.url), "utf8"));
for (const c of cases) {
  const w = { ssh: null, command: null, jobs: 3, drain: false, ...c.worker };
  const got = checkWorker(c.name, w);
  if (c.error === null) assert.equal(got, null, JSON.stringify(c));
  else assert.ok(got && got.includes(c.error), `${JSON.stringify(c)}: ${got}`);
}
console.log("workers ok", cases.length);
```

In `app/package.json`, append the workers check to the `check` script, and add `esbuild` to `devDependencies`:

```json
    "check": "esbuild src/QuotaChart.tsx --bundle --format=esm --platform=node --outfile=.check/q.mjs --log-level=error && node scripts/quota-check.mjs && esbuild src/markdown.ts --bundle --format=esm --platform=node --outfile=.check/md.mjs --log-level=error && node scripts/markdown-check.mjs && esbuild src/workers.ts --bundle --format=esm --platform=node --outfile=.check/workers.mjs --log-level=error && node scripts/workers-check.mjs"
```

```json
    "esbuild": "0.28.2",
```

Run: `cd app && pnpm install --offline`
Expected: `node_modules/.bin/esbuild` exists. If the store lacks it offline, run `pnpm install`.

- [ ] **Step 2: Run the check to verify it fails**

Run: `cd app && pnpm run check`
Expected: the quota and markdown checks pass. Then `esbuild` fails with `Could not resolve "src/workers.ts"`.

- [ ] **Step 3: Write `app/src/workers.ts`**

```ts
// Mirrors profile::Worker::check and parse_ssh in crates/dat/src/profile.rs. Both run the cases
// in crates/dat/tests/fixtures/workers/cases.json (app/scripts/workers-check.mjs, and the Rust
// test worker_validation_cases_shared_with_the_app); the save checks again in dat.
export interface WorkerRow {
  name: string;
  ssh: string | null;
  root: string;
  jobs: number;
  drain: boolean;
  command: string[] | null;
}

const validId = (s: string) => s.length >= 1 && s.length <= 128 && /^[A-Za-z0-9_-]+$/.test(s);
const q = (s: string) => JSON.stringify(s);

/** `user@host[:port]`, or the error dat gives. */
export function parseSsh(s: string): string | null {
  const usage = `\`ssh\` ${q(s)}: use user@host[:port]`;
  if (!s || s.startsWith("-") || /[\s\p{Cc}]/u.test(s)) return usage;
  const at = s.indexOf("@");
  if (at < 0) return usage;
  const user = s.slice(0, at);
  const rest = s.slice(at + 1);
  const colon = rest.lastIndexOf(":");
  let host = rest;
  if (colon >= 0) {
    host = rest.slice(0, colon);
    const port = rest.slice(colon + 1);
    if (!/^\+?[0-9]+$/.test(port) || Number(port) < 1 || Number(port) > 65535) return `\`ssh\` ${q(s)}: bad port`;
  }
  const plain = (t: string, extra: string) => t.length > 0 && [...t].every((c) => /[A-Za-z0-9.-]/.test(c) || c === extra);
  if (!(plain(user, "_") && plain(host, ".") && !host.startsWith("-") && !user.startsWith("-"))) return usage;
  return null;
}

/** The first problem with worker `name`, as dat words it; `null` when it is valid. */
export function checkWorker(name: string, w: WorkerRow): string | null {
  if (!validId(name)) return `worker name ${q(name)}: use letters, digits, \`-\` and \`_\``;
  if (w.ssh !== null) {
    const e = parseSsh(w.ssh);
    if (e) return e;
  }
  if (w.command !== null) {
    if (!w.command[0]) return "`command` must not be empty";
  } else if (w.ssh === null) return "set `ssh: user@host[:port]`";
  const r = w.root;
  const parts = r.split("/");
  const ok = (r.startsWith("/") || r.startsWith("~/")) && /^[A-Za-z0-9/._~-]*$/.test(r) && !parts.includes("..")
    && parts.slice(1).some((c) => c !== "" && c !== ".");
  if (!ok) return `\`root\` must be a directory below \`/\` or \`~/\`, without spaces or shell characters: ${q(r)}`;
  if (!Number.isInteger(w.jobs) || w.jobs < 1) return "`jobs` must be at least 1";
  return null;
}
```

Run: `cd app && pnpm run check`
Expected: `quota ok …`, `markdown ok …`, `workers ok 37`.

- [ ] **Step 4: Write the failing Tauri test**

Add to `mod tests` in `app/src-tauri/src/main.rs`:

```rust
    #[test]
    fn worker_names_are_checked_before_they_reach_dat() {
        assert!(worker_name("desk-pc_2").is_ok());
        for bad in ["", "a b", "a/b", "x;y", &"x".repeat(129)] {
            assert!(worker_name(bad).is_err(), "{bad:?}");
        }
        assert!(local_profile_file(std::path::Path::new("/r"), "a/b").is_err());
        assert_eq!(local_profile_file(std::path::Path::new("/r"), "e2e").unwrap(), std::path::Path::new("/r/config/local/e2e/profile.yaml"));
    }
```

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat-app -- worker_names`
Expected: FAIL to compile: `worker_name` and `local_profile_file` are not defined.

- [ ] **Step 5: Add the Tauri commands**

In `app/src-tauri/src/main.rs`, change the `settings_action` allowlist to:

```rust
    if !matches!(action.as_str(), "save" | "profile" | "reset" | "doctor" | "secret" | "install" | "remove" | "workers" | "workers-save") {
```

Add after `settings_action`:

```rust
/// Worker names reach dat as argv after `--`; this keeps them to dat's own rule.
fn worker_name(name: &str) -> Result<(), String> {
    if (1..=128).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { Ok(()) }
    else { Err(format!("invalid worker name {name:?}")) }
}

/// config/local/<profile>/profile.yaml: where workers live (spec §7.1).
fn local_profile_file(root: &std::path::Path, profile: &str) -> Result<PathBuf, String> {
    if profile.is_empty() || !profile.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("invalid profile name".into());
    }
    Ok(root.join("config/local").join(profile).join("profile.yaml"))
}

/// Live status of every worker (`dat worker status --json`): each within 15 s, in parallel.
#[tauri::command]
async fn worker_status() -> Result<Value, String> {
    serde_json::from_str(&dat(vec!["worker".into(), "status".into(), "--json".into()]).await?).map_err(|e| e.to_string())
}

/// Test connection: `dat worker check --json`, failures in the result.
#[tauri::command]
async fn worker_check(name: String) -> Result<Value, String> {
    worker_name(&name)?;
    serde_json::from_str(&dat(vec!["worker".into(), "check".into(), "--json".into(), "--".into(), name]).await?).map_err(|e| e.to_string())
}

/// Streams `dat worker setup --json` into `on_event`; one setup per worker at a time.
#[tauri::command]
async fn worker_setup(name: String, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    worker_name(&name)?;
    static RUNNING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    {
        let mut running = RUNNING.lock().unwrap();
        if running.contains(&name) {
            return Err(format!("{name} is already being set up"));
        }
        running.push(name.clone());
    }
    let n = name.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        use std::io::{BufRead, Read};
        use std::process::{Command, Stdio};
        let root = root();
        let mut child = Command::new(dat_bin(&root)).arg("--root").arg(&root).args(["worker", "setup", "--json", "--"]).arg(&n)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        let mut done = Value::Null;
        for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
            let Ok(e) = serde_json::from_str::<Value>(&line) else { continue };
            if e["done"] == true { done = e; } else { let _ = on_event.send(e); }
        }
        let mut err = String::new();
        let _ = child.stderr.take().unwrap().read_to_string(&mut err);
        let ok = child.wait().map_err(|e| e.to_string())?.success();
        if ok && !done.is_null() { Ok(done) } else { Err(err.trim().trim_start_matches("Error: ").to_string()) }
    }).await.map_err(|e| e.to_string());
    RUNNING.lock().unwrap().retain(|x| x != &name);
    result?
}

/// Open config file: the active profile's local file in the system editor, made first if
/// missing (as `{}`: an empty overlay would replace the whole profile).
#[tauri::command]
fn open_config(app: AppHandle) -> Result<String, String> {
    let root = root();
    let profile = std::env::var("DAT_PROFILE").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| {
        std::fs::read_to_string(root.join("config/active_profile")).map(|s| s.trim().to_string()).unwrap_or_else(|_| "default".into())
    });
    let file = local_profile_file(&root, &profile)?;
    if !file.exists() {
        std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&file, format!("# Your settings for profile {profile}, on top of profiles/{profile}/profile.yaml; not in Git.\n{{}}\n"))
            .map_err(|e| e.to_string())?;
    }
    app.opener().open_path(file.display().to_string(), None::<&str>).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}
```

Add `worker_status, worker_check, worker_setup, open_config` to `tauri::generate_handler![…]`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat-app`
Expected: PASS (`transcript_entries`, `worker_names_are_checked_before_they_reach_dat`).

- [ ] **Step 6: Write `app/src/Workers.tsx`**

```tsx
import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { Channel, invoke } from "@tauri-apps/api/core";
import { checkWorker, type WorkerRow } from "./workers";

interface WorkersData { profile: string; file: string; exists: boolean; revision: string; workers: WorkerRow[] }
interface Check { name: string; ok: boolean; warn?: boolean; detail: string }
interface Capacity {
  version: string; protocol: number; arch: string; docker: string | null; sysbox: boolean;
  boxes: { budget: number; used: number; max: number; running: number; mine: { key: string; repo: string; memory: number; running: boolean }[] };
  jobs: { running: number; mine: number; max: number | null }; ops: number;
  images: Record<string, string>; repos: Record<string, { ok: boolean; why?: string }>; checks: Check[];
}
interface WorkerStatus { name: string; drain: boolean; jobs: number; reachable: boolean; rtt_ms?: number; error?: string; capacity?: Capacity }
interface CheckReport { name: string; ok: boolean; checks: Check[] }
type SetupLine = { step: string; state: "run" | "ok" | "warn" | "fail" | "info"; detail: string } | { log: string };

const gib = (b: number) => `${(b / 2 ** 30).toFixed(1)} GiB`;
const blank = (): WorkerRow => ({ name: "", ssh: null, root: "~/dat-worker", jobs: 3, drain: false, command: null });
const MARK = { run: "…", ok: "✓", warn: "!", fail: "✗", info: "·" } as const;

function StatusCell({ s }: { s?: WorkerStatus }) {
  if (!s) return <span className="muted">Checking…</span>;
  if (!s.capacity) return <div className="settings-worker-status">
    <div><span className="dot down" />{s.reachable ? "Reachable, no status" : "Unreachable"}</div>
    <div className="muted small">{s.error}</div>
  </div>;
  const c = s.capacity;
  const failing = c.checks.filter((x) => !x.ok);
  return <div className="settings-worker-status">
    <div><span className="dot up" />Reachable · {s.rtt_ms} ms · dat {c.version}</div>
    <div className="muted">{c.docker ? `Docker ${c.docker}` : "No Docker"} · {c.sysbox ? "Sysbox" : "no Sysbox"} · boxes {c.boxes.running}/{c.boxes.max} ({gib(c.boxes.used)} of {gib(c.boxes.budget)}) · jobs {c.jobs.mine}/{s.jobs}{c.jobs.running > c.jobs.mine ? ` (${c.jobs.running} on the worker)` : ""}</div>
    {Object.keys(c.repos).length > 0 && <div>{Object.entries(c.repos).map(([n, r]) =>
      <span key={n} className={r.ok ? "settings-configured" : "settings-warning"} title={r.why}>{r.ok ? "✓" : "✗"} {n} </span>)}</div>}
    {failing.length > 0 && <div className="settings-warning">Needs setup: {failing.map((x) => x.name).join(", ")}</div>}
  </div>;
}

export default function Workers() {
  const [data, setData] = useState<WorkersData | null>(null);
  const [rows, setRows] = useState<WorkerRow[]>([]);
  const [dirty, setDirty] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState("");
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState<Record<string, WorkerStatus>>({});
  const [checks, setChecks] = useState<Record<string, CheckReport | string | null>>({});
  const [setup, setSetup] = useState<{ name: string; lines: SetupLine[]; done: boolean; ok?: boolean } | null>(null);
  const polling = useRef(false);
  const dirtyRef = useRef(false);
  dirtyRef.current = dirty;

  const load = useCallback(async () => {
    try {
      const d = await invoke<WorkersData>("settings_action", { action: "workers", input: {} });
      setData(d); setRows(d.workers); setDirty(false); setError(null);
    } catch (e) { setError(String(e)); }
  }, []);
  const refresh = useCallback(async () => {
    if (polling.current) return;
    polling.current = true;
    try {
      const all = await invoke<WorkerStatus[]>("worker_status");
      setStatus(Object.fromEntries(all.map((s) => [s.name, s])));
    } catch (e) { setError(String(e)); }
    finally { polling.current = false; }
  }, []);
  useEffect(() => { load(); }, [load]);
  // Live status while this tab is open; `dat worker status` bounds each worker to 15 s.
  useEffect(() => { refresh(); const t = window.setInterval(refresh, 30_000); return () => window.clearInterval(t); }, [refresh]);
  // Other tabs' saves rewrite the same file: take them in unless this form has edits.
  useEffect(() => {
    const reload = () => { if (!dirtyRef.current) load(); };
    window.addEventListener("settings-changed", reload);
    return () => window.removeEventListener("settings-changed", reload);
  }, [load]);

  const problems = rows.map((r, i) => checkWorker(r.name, r)
    ?? (rows.findIndex((o) => o.name === r.name) !== i ? `two workers are named ${r.name}` : null));
  const edit = (i: number, fields: Partial<WorkerRow>) => { setRows(rows.map((r, n) => n === i ? { ...r, ...fields } : r)); setDirty(true); };
  const saved = (name: string) => !!data?.workers.some((w) => w.name === name);
  const save = async (next: WorkerRow[], message: string) => {
    if (!data) return;
    setBusy(true); setError(null); setNotice("");
    try {
      const d = await invoke<WorkersData>("settings_action", { action: "workers-save", input: { revision: data.revision, workers: next } });
      setData(d); setRows(d.workers); setDirty(false); setNotice(message);
      window.dispatchEvent(new Event("settings-changed"));
      refresh();
    } catch (e) { setError(String(e)); }
    finally { setBusy(false); }
  };
  const test = async (name: string) => {
    setChecks((c) => ({ ...c, [name]: null }));
    try { const r = await invoke<CheckReport>("worker_check", { name }); setChecks((c) => ({ ...c, [name]: r })); }
    catch (e) { setChecks((c) => ({ ...c, [name]: String(e) })); }
  };
  const runSetup = async (name: string) => {
    const onEvent = new Channel<SetupLine>();
    onEvent.onmessage = (line) => setSetup((s) => s && s.name === name ? { ...s, lines: [...s.lines, line] } : s);
    setSetup({ name, lines: [], done: false });
    try {
      const r = await invoke<{ ok: boolean }>("worker_setup", { name, onEvent });
      setSetup((s) => s && { ...s, done: true, ok: r.ok });
    } catch (e) {
      setSetup((s) => s && { ...s, done: true, ok: false, lines: [...s.lines, { step: "setup", state: "fail", detail: String(e) }] });
    }
    refresh();
  };
  const openFile = async () => {
    try { await invoke("open_config"); if (!dirtyRef.current) load(); }
    catch (e) { setError(String(e)); }
  };

  if (!data) return <section className="card"><h3>Workers</h3>
    {error ? <div role="alert" className="error">{error}</div> : <p className="muted">Loading workers…</p>}
    <button onClick={openFile}>Open config file</button>
  </section>;
  const setupRunning = setup !== null && !setup.done;
  return <section className="card settings-workers">
    <div className="toolbar"><h3>Workers</h3>
      <div className="settings-row">
        <button onClick={openFile}>Open config file</button>
        <button onClick={refresh}>Refresh status</button>
        <button className="primary" disabled={busy || !dirty || problems.some(Boolean)}
          onClick={() => save(rows, "Workers saved. `dat serve` picks them up after its current steps.")}>{dirty ? "Save workers" : "Saved"}</button>
      </div>
    </div>
    <p>Other Linux PCs on your network that run issue-track jobs and boxes for this laptop. They are saved for you only, in <code>config/local/{data.profile}/profile.yaml</code>; the rest of that file stays as it is.</p>
    {error && <div role="alert" className="error">{error} {error.includes("reload") && <button onClick={load}>Reload</button>}</div>}
    {notice && <p role="status" className="settings-notice">{notice}</p>}
    <table>
      <thead><tr><th>Name</th><th>SSH target</th><th>Root</th><th>Jobs</th><th>Status</th><th></th></tr></thead>
      <tbody>{rows.map((r, i) => {
        const report = checks[r.name];
        return <Fragment key={i}>
          <tr>
            <td><input aria-label="Worker name" value={r.name} onChange={(e) => edit(i, { name: e.target.value })} /></td>
            <td>{r.command
              ? <span className="muted" title={r.command.join(" ")}>custom <code>command:</code></span>
              : <input aria-label="SSH target" placeholder="user@host[:port]" value={r.ssh ?? ""} onChange={(e) => edit(i, { ssh: e.target.value || null })} />}</td>
            <td><input aria-label="Worker root" value={r.root} onChange={(e) => edit(i, { root: e.target.value })} /></td>
            <td><input className="jobs" aria-label="Jobs at once" type="number" min={1} value={r.jobs} onChange={(e) => edit(i, { jobs: Number(e.target.value) })} /></td>
            <td>{r.drain && <div className="settings-warning">Draining</div>}
              {saved(r.name) && !dirty ? <StatusCell s={status[r.name]} /> : <span className="muted">Save to see its status</span>}</td>
            <td className="nowrap">
              <button disabled={dirty || !saved(r.name)} onClick={() => test(r.name)}>Test connection</button>{" "}
              <button disabled={dirty || !saved(r.name) || setupRunning} onClick={() => runSetup(r.name)}>Set up</button>{" "}
              <button disabled={dirty || busy || !saved(r.name)} onClick={() => save(rows.map((w, n) => n === i ? { ...w, drain: !w.drain } : w),
                r.drain ? `${r.name} takes new runs again.` : `${r.name} is draining: no new runs; its runs finish.`)}>{r.drain ? "Undrain" : "Drain"}</button>{" "}
              <button onClick={() => { setRows(rows.filter((_, n) => n !== i)); setDirty(true); }}>Remove</button>
            </td>
          </tr>
          {problems[i] && <tr><td colSpan={6} className="settings-field-error">{problems[i]}</td></tr>}
          {report !== undefined && <tr><td colSpan={6}>{report === null ? <span className="muted">Testing {r.name}…</span>
            : typeof report === "string" ? <span className="error">{report}</span>
            : <table><tbody>{report.checks.map((x) => <tr key={x.name}>
                <td className="nowrap">{x.name}</td>
                <td><span className={!x.ok ? "error" : x.warn ? "settings-warning" : "settings-configured"}>{!x.ok ? "Needs setup" : x.warn ? "Warning" : "OK"}</span></td>
                <td className={x.ok && !x.warn ? "muted" : ""}>{x.detail}</td>
              </tr>)}</tbody></table>}</td></tr>}
        </Fragment>;
      })}</tbody>
    </table>
    <div className="settings-row">
      <button onClick={() => { setRows([...rows, blank()]); setDirty(true); }}>Add worker</button>
      {dirty && <span className="muted">Save before testing or setting up a worker.</span>}
    </div>
    {setup && <div className="settings-worker-setup">
      <h4>Set up {setup.name} {setup.done ? (setup.ok ? <span className="settings-configured">done</span> : <span className="error">needs attention</span>) : <span className="muted">running…</span>}</h4>
      <pre className="settings-worker-log">{setup.lines.map((l) => "log" in l ? `    ${l.log}` : `${MARK[l.state]} ${l.step}: ${l.detail}`).join("\n")}</pre>
    </div>}
    <p className="muted">Set up checks a worker over SSH, copies this laptop’s dat when the versions differ, builds dat’s images there and starts its daemon. It never runs sudo: it prints the commands that need it. A drained worker takes no new runs; the runs already there finish.</p>
  </section>;
}
```

- [ ] **Step 7: Add the tab, the machine row and the styles**

In `app/src/Settings.tsx`:

1. Add `import Workers from "./Workers";` after the `Package` import.
2. Add `["workers", "Workers"]` to the tab list, after `["repositories", "Repositories"]`.
3. Wrap the toolbar's primary Save button so it is hidden on the Workers tab, which has its own Save:

```tsx
      {section !== "workers" && <button className="primary" disabled={busy || !dirty} onClick={save}>{busy ? "Working…" : dirty ? "Save changes" : "Saved"}</button>}
```

4. Add before the closing `</fieldset>`:

```tsx
      {section === "workers" && <Workers />}
```

In `app/src/IssueDetail.tsx`, add after the `Worktree` row:

```tsx
        <dt>Machine</dt><dd>{ctx.worker ? <>worker <code>{ctx.worker}</code></> : "this laptop"}</dd>
```

In `app/src/styles.css`, add after the `.settings-used-by > div` rule:

```css
.settings-workers td { vertical-align: top; }
.settings-workers input.jobs { width: 64px; }
.settings-worker-status { font-size: 12.5px; display: flex; flex-direction: column; gap: 2px; }
.settings-worker-status .dot { display: inline-block; width: 8px; height: 8px; border-radius: 50%; margin-right: 6px; background: var(--muted); }
.settings-worker-status .dot.up { background: #16a34a; }
.settings-worker-status .dot.down { background: var(--warn); }
.settings-field-error { color: var(--warn); font-size: 12px; padding-top: 0; }
.settings-worker-setup h4 { margin: 12px 0 6px; }
.settings-worker-log { white-space: pre-wrap; font: 12px/1.4 ui-monospace, monospace; background: var(--bg); border: 1px solid var(--line); padding: 8px; border-radius: 6px; max-height: 320px; overflow: auto; margin: 0; }
```

- [ ] **Step 8: Type-check and build**

Run: `cd app && pnpm run check && pnpm run build`
Expected: `workers ok 37`; `tsc` reports no errors; `vite build` writes `dist/`.

Run: `CARGO_HOME=/tmp/dat-cargo-home cargo test -q -p dat-app`
Expected: `test result: ok.`, `0 failed`.

- [ ] **Step 9: Screenshot with the dat-ui-screenshot skill**

Follow `.claude/skills/dat-ui-screenshot/SKILL.md`. In a scratch dir, run `mkdir -p /tmp/pw && cd /tmp/pw && npm i playwright-core`, then write `/tmp/pw/workers-sample.json`:

```json
{
  "workers": {"profile": "e2e", "file": "/x/config/local/e2e/profile.yaml", "exists": true, "revision": "0123456789abcdef", "workers": [
    {"name": "desk-pc", "ssh": "mrc@desk-pc.lan", "root": "~/dat-worker", "jobs": 3, "drain": false, "command": null},
    {"name": "lab", "ssh": "mrc@10.0.0.5:2222", "root": "/srv/dat", "jobs": 1, "drain": true, "command": null}]},
  "status": [
    {"name": "desk-pc", "drain": false, "jobs": 3, "reachable": true, "rtt_ms": 4, "capacity": {"version": "0.1.0", "protocol": 1, "arch": "x86_64", "docker": "29.1.2", "sysbox": true,
      "boxes": {"budget": 17179869184, "used": 6442450944, "max": 2, "running": 1, "mine": []}, "jobs": {"running": 1, "mine": 1, "max": null}, "ops": 2,
      "images": {}, "repos": {"calc": {"ok": true}, "atlas": {"ok": false, "why": "needs image atlas-app:latest"}}, "checks": [{"name": "Docker", "ok": true, "detail": "29.1.2"}]}},
    {"name": "lab", "drain": true, "jobs": 1, "reachable": false, "error": "no answer within 15 s (a daemon that is just starting can take up to 90 s)"}],
  "check": {"name": "desk-pc", "ok": false, "checks": [
    {"name": "Connection", "ok": true, "detail": "handshake in 4 ms"}, {"name": "dat", "ok": true, "detail": "0.1.0 (protocol 1)"},
    {"name": "Worktrees mount", "ok": false, "detail": "box repos need the worktrees folder on a nosuid,nodev mount: sudo mount --bind -o nosuid,nodev /home/mrc/dat-worker/data/worktrees …"}]}
}
```

and `/tmp/pw/workers-shot.mjs`:

```js
import { chromium } from "playwright-core";
import { readFileSync, readdirSync } from "node:fs";

const [, , dataFile, outDir = "/tmp"] = process.argv;
const data = JSON.parse(readFileSync(dataFile, "utf8"));
const base = `${process.env.HOME}/.cache/ms-playwright`;
const chrome = readdirSync(base).filter((d) => d.startsWith("chromium-")).sort().map((d) => `${base}/${d}/chrome-linux64/chrome`).pop();
const mock = (data) => {
  window.__cbs = {};
  let n = 0;
  window.__TAURI_INTERNALS__ = {
    transformCallback(cb) { const id = ++n; window.__cbs[id] = cb; return id; },
    unregisterCallback() {},
    async invoke(cmd, args) {
      if (cmd === "app_packages") return { coding: true, reviews: false, chat: false };
      if (cmd === "settings") return { profile: data.workers.profile, profiles: [data.workers.profile], profile_from_env: false, app_packages: ["coding"],
        tracker: { kind: "local", base_url: "", backlog_jql: "", jql: "", trigger_keyword: "@claude" }, review_auto: false, repos: [], overrides: true,
        secrets: [], packages: [], package_errors: [] };
      if (cmd === "settings_action" && args.action === "workers") return data.workers;
      if (cmd === "worker_status") return data.status;
      if (cmd === "worker_check") return data.check;
      if (cmd === "cached") return null;
      return [];
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
};
const browser = await chromium.launch({ executablePath: chrome });
for (const colorScheme of ["dark", "light"]) {
  const page = await browser.newPage({ viewport: { width: 1100, height: 760 }, colorScheme });
  await page.addInitScript(mock, data);
  await page.goto("http://localhost:5199/");
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("tab", { name: "Workers" }).click();
  await page.getByText("Reachable ·").first().waitFor();
  await page.getByRole("button", { name: "Test connection" }).first().click();
  await page.getByText("Connection", { exact: true }).first().waitFor();
  await page.screenshot({ path: `${outDir}/workers-${colorScheme}.png`, fullPage: true });
  await page.close();
}
await browser.close();
```

Run `npx vite --port 5199 --strictPort` in `app/` in the background, then: `node /tmp/pw/workers-shot.mjs /tmp/pw/workers-sample.json /tmp`
Expected: `/tmp/workers-dark.png` and `/tmp/workers-light.png`. Read both PNGs and check them:

- the table shows two rows;
- desk-pc has a green dot, "Reachable · 4 ms · dat 0.1.0", ✓ calc and ✗ atlas;
- lab shows "Draining", "Unreachable" and its error;
- the check table under desk-pc shows a red "Needs setup" for Worktrees mount;
- both schemes are readable.

Stop vite by the PID from `ss -ltnp | grep 5199`, never with `pkill -f`.

- [ ] **Step 10: Document the app's side in the MANUAL**

In `docs/MANUAL.md`, in chapter 8, add before `### Commands`:

```markdown
### In the app

Settings → Workers lists your workers. You can add, edit and remove them in place, and
**Save workers** writes only the `workers:` block of your local file. If that file changed on
disk since the tab loaded (an editor, or `dat worker add`), the save is refused with
"changed outside the app — reload". **Open config file** opens the file itself, for anything
the form doesn't cover.

While the tab is open, each worker's status refreshes every 30 seconds: reachable (and the
round trip), dat's version, Docker, Sysbox, boxes and jobs, and which repositories can run
there. Each row has these actions:

- **Test connection** runs `dat worker check` and shows its results under the row.
- **Set up** runs `dat worker setup` and streams it into a panel.
- **Drain** or **Undrain** saves the worker's `drain:` flag.

The run detail shows each run's machine: this laptop, or a worker.
```

- [ ] **Step 11: Commit**

```bash
git add app/src/workers.ts app/scripts/workers-check.mjs app/src/Workers.tsx app/src/Settings.tsx app/src/IssueDetail.tsx app/src/styles.css app/package.json app/pnpm-lock.yaml app/src-tauri/src/main.rs docs/MANUAL.md
git commit -m "feat(app): Settings → Workers with live status, check, setup and drain

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

### Task 8: Acceptance on the `dat-poc-worker` container (opt-in)

This task runs the real thing against the PoC worker over its `command:` transport:

- **check, setup and status:** `dat worker check`, `dat worker setup` twice (the second run must find everything up to date), and `dat worker status`;
- **stack ls and doctor:** the worker must appear in both;
- **screenshots:** Settings → Workers, fed with the JSON these commands just printed.

It costs no Claude quota. The container shares this machine's Docker, so setup's builds retag `dat/box`, `dat/egress`, `dat/proxy` and `dat/agent-base` here too, from the same Dockerfiles; earlier images stay by id. For that reason it runs only with `DAT_WORKER_SETUP=1`.

**Files:**
- Create: `scripts/worker-setup-acceptance.sh`
- Modify: `.claude/skills/dat-sandbox-e2e/SKILL.md`

**Interfaces:**
- Consumes: Tasks 1–7. The PoC: container `dat-poc-worker`, sshd on 127.0.0.1:2222, key `/tmp/dat-poc/id_poc`, known_hosts `/tmp/dat-poc/known_hosts`, worker root `/tmp/dat-poc-worker`, this checkout's `target/debug` at `/opt/dat`. The scratch screenshot script `/tmp/pw/workers-shot.mjs` (Step 1).
- Produces: `scripts/worker-setup-acceptance.sh`, which prints `ok:` lines and ends `PASS`. It writes its JSON and PNGs to `$DAT_WORKER_SETUP_OUT` (default `/tmp/dat-worker-setup`).

- [ ] **Step 1: Make sure the scratch screenshot script exists**

It lives outside the repo (dat-ui-screenshot skill). If Task 7 ran in this session, it is at `/tmp/pw/workers-shot.mjs`. Otherwise, run `mkdir -p /tmp/pw && cd /tmp/pw && npm i playwright-core` and write `/tmp/pw/workers-shot.mjs` with exactly this content:

```js
import { chromium } from "playwright-core";
import { readFileSync, readdirSync } from "node:fs";

const [, , dataFile, outDir = "/tmp"] = process.argv;
const data = JSON.parse(readFileSync(dataFile, "utf8"));
const base = `${process.env.HOME}/.cache/ms-playwright`;
const chrome = readdirSync(base).filter((d) => d.startsWith("chromium-")).sort().map((d) => `${base}/${d}/chrome-linux64/chrome`).pop();
const mock = (data) => {
  window.__cbs = {};
  let n = 0;
  window.__TAURI_INTERNALS__ = {
    transformCallback(cb) { const id = ++n; window.__cbs[id] = cb; return id; },
    unregisterCallback() {},
    async invoke(cmd, args) {
      if (cmd === "app_packages") return { coding: true, reviews: false, chat: false };
      if (cmd === "settings") return { profile: data.workers.profile, profiles: [data.workers.profile], profile_from_env: false, app_packages: ["coding"],
        tracker: { kind: "local", base_url: "", backlog_jql: "", jql: "", trigger_keyword: "@claude" }, review_auto: false, repos: [], overrides: true,
        secrets: [], packages: [], package_errors: [] };
      if (cmd === "settings_action" && args.action === "workers") return data.workers;
      if (cmd === "worker_status") return data.status;
      if (cmd === "worker_check") return data.check;
      if (cmd === "cached") return null;
      return [];
    },
  };
  window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener() {} };
};
const browser = await chromium.launch({ executablePath: chrome });
for (const colorScheme of ["dark", "light"]) {
  const page = await browser.newPage({ viewport: { width: 1100, height: 760 }, colorScheme });
  await page.addInitScript(mock, data);
  await page.goto("http://localhost:5199/");
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("tab", { name: "Workers" }).click();
  await page.getByText("Reachable ·").first().waitFor();
  await page.getByRole("button", { name: "Test connection" }).first().click();
  await page.getByText("Connection", { exact: true }).first().waitFor();
  await page.screenshot({ path: `${outDir}/workers-${colorScheme}.png`, fullPage: true });
  await page.close();
}
await browser.close();
```

- [ ] **Step 2: Write the script**

Create `scripts/worker-setup-acceptance.sh` (mode 0755):

```bash
#!/usr/bin/env bash
# LAN workers, Plan 4 acceptance (spec 2026-10-27-lan-workers-design.md §7.3, §9): `dat worker
# check`, `setup` (twice: the second finds everything up to date) and `status` against the
# dat-poc-worker container over real ssh (127.0.0.1:2222, a `command:` transport); `dat stack ls`
# and `dat doctor` naming it; and screenshots of Settings → Workers fed with the JSON these
# commands printed (the app's bridge mocked, per the dat-ui-screenshot skill). No agent jobs.
# The container shares this machine's Docker: setup's builds retag dat/box, dat/egress,
# dat/proxy and dat/agent-base here too (same Dockerfiles; the previous images stay by id).
# So it runs only with DAT_WORKER_SETUP=1.
#
# The laptop side is a temp root (/tmp/dat-setup-laptop.*) with links to this checkout's bundle
# and its own config/local/e2e (worker `poc`). This checkout's config/, DB and `dat serve` are
# not touched. The worker (controller-owned): container dat-poc-worker, sshd on 127.0.0.1:2222,
# this checkout's target/debug at /opt/dat (`dat` on PATH), the Docker socket, and /tmp/dat-poc-worker
# at the same path inside, on a nosuid,nodev mount.
set -euo pipefail
if [ "${DAT_WORKER_SETUP:-}" != 1 ]; then
  echo "skipped: set DAT_WORKER_SETUP=1 (dat worker setup on the dat-poc-worker container; rebuilds dat's four images on this machine's Docker)"
  exit 0
fi
cd "$(dirname "$0")/.."
ROOT=$PWD
unset DAT_ROOT
export CARGO_HOME=${CARGO_HOME:-/tmp/dat-cargo-home} DAT_PROFILE=e2e
DAT=$ROOT/target/debug/dat
W=${DAT_WORKER_ROOT:-/tmp/dat-poc-worker}
POC=${DAT_POC_DIR:-/tmp/dat-poc}
SSH_HOST=${DAT_WORKER_SSH_HOST:-$(id -un)@127.0.0.1}
SSH_PORT=${DAT_WORKER_SSH_PORT:-2222}
SSH=(ssh -i "$POC/id_poc" -o "UserKnownHostsFile=$POC/known_hosts" -o BatchMode=yes -o ConnectTimeout=10 -p "$SSH_PORT" -- "$SSH_HOST")
SHOT=${DAT_PW_SHOT:-/tmp/pw/workers-shot.mjs}
OUT=${DAT_WORKER_SETUP_OUT:-/tmp/dat-worker-setup}
L='' VITE='' DAEMON_BEFORE=''

die() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }
wssh() { "${SSH[@]}" "$@"; }
py() { python3 -I -c "$1" "${@:2}"; }
# The worker's daemon, signalled over ssh only if its command line names $W.
stop_daemon() {
  wssh "p=\$(cat '$W/data/worker/daemon.pid' 2>/dev/null) && case \$p in *[!0-9]*|'') exit 1;; esac \
    && tr '\\0' '\\n' < /proc/\$p/cmdline 2>/dev/null | grep -qxF -- '$W' && kill \$p" 2>/dev/null || true
}
cleanup() {
  if [ -n "$VITE" ]; then kill "$VITE" 2>/dev/null || true; fi
  # Only a daemon this run started goes.
  if [ "$DAEMON_BEFORE" = no ]; then stop_daemon; fi
  if [ -n "$L" ]; then rm -rf "$L"; fi
}
trap cleanup EXIT

[ "$W" = /tmp/dat-poc-worker ] || die "DAT_WORKER_ROOT=$W is not the PoC's /tmp/dat-poc-worker"
[ -r "$POC/id_poc" ] && [ -r "$POC/known_hosts" ] || die "$POC/id_poc and $POC/known_hosts (the PoC's key and host key) are missing"
wssh true || die "ssh -p $SSH_PORT $SSH_HOST failed: is dat-poc-worker running?"
[ -f "$SHOT" ] || die "$SHOT is missing: write it as plan 2026-10-27-lan-workers-4-app-cli.md, Task 8 Step 1 shows (scratch, not in the repo)"
[ -d "$(dirname "$SHOT")/node_modules/playwright-core" ] || die "playwright-core is missing: cd $(dirname "$SHOT") && npm i playwright-core"
ls "$HOME"/.cache/ms-playwright/chromium-*/chrome-linux64/chrome >/dev/null 2>&1 || die "no Playwright Chromium in ~/.cache/ms-playwright"
! ss -ltn | grep -q ':5199 ' || die "port 5199 is taken"
if wssh "test -e '$W/data/worker/daemon.pid'"; then DAEMON_BEFORE=yes; else DAEMON_BEFORE=no; fi
mkdir -p "$OUT"
rm -f "$OUT"/*.json "$OUT"/*.jsonl "$OUT"/*.png
IDS_BEFORE=$(for i in dat/box dat/egress dat/proxy dat/agent-base; do echo "$i $(docker image inspect -f '{{.Id}}' "$i" 2>/dev/null || echo -)"; done)

cargo build -q -p dat -p dat-proxy
HERE=$("$DAT" --version)
[ "$(wssh 'dat --version')" = "$HERE" ] || die "the worker's dat isn't this build ($HERE): its /opt/dat must be this checkout's target/debug"

L=$(mktemp -d /tmp/dat-setup-laptop.XXXXXX)
for d in profiles prompts schemas packages images; do ln -s "$ROOT/$d" "$L/$d"; done
mkdir -p "$L/config/local/e2e"
cp "$ROOT/config/agents.yaml" "$L/config/agents.yaml"
echo e2e > "$L/config/active_profile"
cat > "$L/config/local/e2e/profile.yaml" <<EOF
# Plan 4 acceptance: the PoC worker over a command: transport.
workers:
  poc:
    root: $W
    jobs: 2
    command: [ssh, -i, $POC/id_poc, -o, UserKnownHostsFile=$POC/known_hosts, -o, BatchMode=yes, -o, ConnectTimeout=10, -p, "$SSH_PORT", --, $SSH_HOST, dat, --root, $W, worker, rpc]
EOF
d() { "$DAT" --root "$L" "$@"; }

# 1. Test connection.
d worker check --json poc > "$OUT/check.json"
py 'import json,sys; v=json.load(open(sys.argv[1])); c={x["name"]: x for x in v["checks"]}
assert c["Connection"]["ok"], c["Connection"]; assert c["dat"]["ok"] and not c["dat"].get("warn"), c["dat"]' "$OUT/check.json" \
  || die "check: $(cat "$OUT/check.json")"
ok "dat worker check: connection and dat $HERE"

# 2. Set up, then again: the second run changes nothing.
d worker setup --json poc > "$OUT/setup-1.jsonl" || true
py 'import json,sys; L=[json.loads(l) for l in open(sys.argv[1])]
fails=[x for x in L if x.get("state")=="fail"]; assert L[-1]=={"done": True, "ok": True}, fails
assert not any("sudo " in json.dumps(x) for x in L if x.get("state") in ("run","ok"))' "$OUT/setup-1.jsonl" \
  || die "setup: $(grep '"fail"' "$OUT/setup-1.jsonl" || tail -n 3 "$OUT/setup-1.jsonl")"
ok "dat worker setup: every step ok"
d worker setup --json poc > "$OUT/setup-2.jsonl" || true
py 'import json,sys; L=[json.loads(l) for l in open(sys.argv[1])]
last={x["step"]: x for x in L if "step" in x}
assert L[-1]=={"done": True, "ok": True}
for i in ["dat/box","dat/egress","dat/proxy","dat/agent-base"]: assert last["image "+i]["detail"]=="up to date", last["image "+i]
assert last["dat"]["state"]=="ok" and "copied" not in last["dat"]["detail"], last["dat"]
assert not any("log" in x for x in L), "nothing was built again"' "$OUT/setup-2.jsonl" \
  || die "setup is not idempotent: $(cat "$OUT/setup-2.jsonl")"
ok "dat worker setup again: everything up to date"

# 3. Live status.
d worker status --json > "$OUT/status.json"
py 'import json,sys; v=json.load(open(sys.argv[1]))[0]; c=v["capacity"]
assert v["name"]=="poc" and v["reachable"] and v["rtt_ms"] is not None, v
assert c["docker"] and c["sysbox"], c
assert set(c["images"])=={"dat/box","dat/egress","dat/proxy","dat/agent-base"} and all(c["images"].values()), c["images"]
assert all(x["ok"] for x in c["checks"]), [x for x in c["checks"] if not x["ok"]]' "$OUT/status.json" \
  || die "status: $(cat "$OUT/status.json")"
ok "dat worker status: $(d worker status | cut -c1-160)"

# 4. stack ls and doctor name the worker.
d stack ls > "$OUT/stack-ls.txt"
grep -q '^poc: budget ' "$OUT/stack-ls.txt" || die "stack ls: $(cat "$OUT/stack-ls.txt")"
d doctor > "$OUT/doctor.txt" || true
grep -Eq '^ok +Worker poc ' "$OUT/doctor.txt" || die "doctor: $(grep 'Worker' "$OUT/doctor.txt" || cat "$OUT/doctor.txt")"
ok "stack ls and doctor list worker poc"

# 5. Settings → Workers with this live data (the app's bridge mocked with it).
echo '{}' | d settings --action workers > "$OUT/workers.json"
py 'import json,sys; o=sys.argv[1]
json.dump({"workers": json.load(open(o+"/workers.json")), "status": json.load(open(o+"/status.json")), "check": json.load(open(o+"/check.json"))}, open(o+"/ui.json","w"))' "$OUT"
(cd "$ROOT/app" && exec npx vite --port 5199 --strictPort) > "$OUT/vite.log" 2>&1 &
for _ in $(seq 60); do ss -ltn | grep -q ':5199 ' && break; sleep 1; done
VITE=$(ss -ltnp | grep ':5199 ' | sed -n 's/.*pid=\([0-9]*\).*/\1/p' | head -n1)
[ -n "$VITE" ] || die "vite did not listen on 5199: $(tail -n 5 "$OUT/vite.log")"
node "$SHOT" "$OUT/ui.json" "$OUT"
[ -s "$OUT/workers-dark.png" ] && [ -s "$OUT/workers-light.png" ] || die "no screenshots"
ok "screenshots: $OUT/workers-dark.png $OUT/workers-light.png (read them: poc reachable, its checks under the row)"

echo "images before setup (by id; setup retagged these names here):"
echo "$IDS_BEFORE"
echo "PASS"
```

- [ ] **Step 3: Verify the script skips without opting in**

Run: `bash scripts/worker-setup-acceptance.sh`
Expected: `skipped: set DAT_WORKER_SETUP=1 (dat worker setup on the dat-poc-worker container; rebuilds dat's four images on this machine's Docker)`, exit 0.

Run: `bash -n scripts/worker-setup-acceptance.sh`
Expected: no output, exit 0.

- [ ] **Step 4: Run it (opt-in)**

Run: `DAT_WORKER_SETUP=1 bash scripts/worker-setup-acceptance.sh`
Expected: these `ok:` lines, then `PASS`:

- `dat worker check: connection and dat 0.1.0`;
- `dat worker setup: every step ok`;
- `dat worker setup again: everything up to date`;
- `dat worker status: reachable in … ms, dat 0.1.0, Docker …, Sysbox, …`;
- `stack ls and doctor list worker poc`;
- `screenshots: …`.

Read `/tmp/dat-worker-setup/workers-dark.png` and `workers-light.png`. Expected: row `poc` with a custom `command:` badge, a green dot, "Reachable · N ms · dat 0.1.0", Docker and Sysbox, and the check table with all-green rows.

If a precondition fails, the script names the fix and runs no `sudo` itself:
- `Worktrees mount`: the controller mounts `/tmp/dat-poc-worker` `nosuid,nodev` as in Plan 2;
- the container is stopped: the controller starts `dat-poc-worker`.

- [ ] **Step 5: Document it in the sandbox skill**

Append to `.claude/skills/dat-sandbox-e2e/SKILL.md`:

```markdown
## LAN worker setup acceptance

`DAT_WORKER_SETUP=1 scripts/worker-setup-acceptance.sh`: `dat worker check`, `setup` (twice) and
`status` against the `dat-poc-worker` container over its `command:` ssh transport
(127.0.0.1:2222, `/tmp/dat-poc/id_poc`, root `/tmp/dat-poc-worker`); `dat stack ls` and
`dat doctor` must list worker `poc`. It then screenshots Settings → Workers through a mocked
bridge fed with that JSON (`/tmp/pw/workers-shot.mjs`, scratch; see plan
`2026-10-27-lan-workers-4-app-cli.md`, Task 8). No Claude quota, but setup rebuilds `dat/box`,
`dat/egress`, `dat/proxy` and `dat/agent-base` on this machine's Docker (the container shares
it). Output and PNGs: `/tmp/dat-worker-setup/`.
```

- [ ] **Step 6: Commit**

```bash
git add scripts/worker-setup-acceptance.sh .claude/skills/dat-sandbox-e2e/SKILL.md
git commit -m "test(worker): opt-in setup, status and UI acceptance on the PoC worker

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

---

## Self-review

**Spec coverage:**
- **§7.3, the table:** config columns plus live status (reachable with RTT, version, Docker, Sysbox, box budget, running boxes and jobs, runnable repos) refreshed every 30 s while the tab is mounted: Tasks 2, 3, 7.
- **§7.3, editing:** inline add, edit and remove with validation (`Worker::check`, mirrored and tested on the shared cases): Tasks 1, 7. `workers-save` through stdin, local layer only, and the stale-file refusal: Task 1.
- **§7.3, row actions:** Test connection (Tasks 3, 7), Set up streaming (Tasks 5, 7), Drain/Undrain (Tasks 3, 7). Open config file through `open_path`: Task 7. CLI `list | add | rm | check | setup | drain | status`: Tasks 3, 5.
- **§9, requirements:** checks with exact fixes (Task 2's `checks`), never sudo (scripts tested, Task 5).
- **§9, dat:** binary copy only for the same arch and to `~/.local/bin` or the root (Task 5, `plan_dat`, with `uname -m` from the probe).
- **§9, images and daemon:** images built from shipped contexts (Task 4), the daemon started, the systemd user unit offered or installed (Task 5).
- **§9, worker settings:** `boxes:` already read; `jobs_max` reported (Task 2).
- **§9, laptop doctor:** the Workers section (Task 6).
- **§3.2 and §11a:** the run detail machine (Task 7); the `dat stack ls` machine column (Task 6). `dat status` already has one.
- **§11a, `setup_host`:** doctor and status say why such a repository can't run on a worker (Task 3, `laptop_needs`; Task 6).
- **§10 docs:** the MANUAL chapter for setup and the app (Tasks 5, 7) and HOW_IT_WORKS (Task 5). "Moving runs" belongs with Plan 3.
- **Acceptance:** the PoC over `command:` (Task 8). `ssh:` workers are covered by the `shell_argv` and `transport_argv` tests (Tasks 3, 4) and by the MANUAL.

**Placeholder scan:** none. The only interim text is `bail!("dat worker setup comes with the next commit")` in Task 3, which Task 5 Step 4 replaces.

**Type consistency:**
- `WorkerRow` is the same in `settings.rs`, `cli.rs` and `workers.ts`.
- `Capacity`, `BoxLoad`, `Jobs`, `Runnable`, `Check` and `WorkerStatus` field names match `Workers.tsx` and the screenshot JSON.
- `setup_image` args are `{image, size, digest}` on both sides.
- `ToolConn::call(op, args, data, on_event)` is used the same way in Tasks 3, 4 and 5.
- `ls_line(machine, b)` has the new signature at its only caller (`main.rs`).
