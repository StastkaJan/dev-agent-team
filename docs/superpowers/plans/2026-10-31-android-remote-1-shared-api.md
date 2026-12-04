# Android remote, Plan 1: shared host API (`crates/api`)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Move all host-side logic behind the desktop app's Tauri commands into a new Tauri-free crate `dat-api`, so `dat remote serve` (Plan 2) and the desktop run the same code.

**Architecture:** `crates/api` exposes `Host { root, bin }` with one method per command (same names, args and serialized types as today's commands). `app/src-tauri/src/main.rs` keeps the Tauri parts only (tray, notifications, opener, window) and turns every command into a one-line wrapper over a process-wide `Host`. Streaming commands take a callback instead of a `tauri::ipc::Channel`. The inbox watcher loop becomes `InboxWatch::poll`, which returns what changed, and the desktop decides how to notify.

**Tech Stack:** Rust 2021, rusqlite (bundled), tokio (`spawn_blocking`), serde_json, tempfile for tests. Tauri 2 in the app only.

**Spec:** `docs/superpowers/specs/2026-10-31-android-remote-design.md` (§3.1, phase 1 in §8).

**Plan series:** 1 shared API (this) → 2 `dat remote serve` → 3 host terminals → 4 Android app. Each later plan is written once the previous one has landed, against the code as it is then.

## Global Constraints

- **No behavior change.** Command names, argument names, return JSON shapes and error strings stay byte-identical, because the frontend (`app/src`) is not touched in this plan.
- `crates/api` must not depend on `tauri` (Android and `dat remote` use it without a webview).
- `crates/api` is a workspace **default member**, so its tests run in plain `cargo test`.
- The app crate stops depending on `rusqlite` and `dat-core` directly (Plan 4 builds it for Android).
- Match the surrounding code style: short doc comments, `Result<_, String>` errors at the command boundary, no new abstractions beyond the ones named here.
- Commands: `cargo test` (workspace default members), `cargo build -p dat-app`, `cd app && pnpm check && pnpm build`.

## File structure

| File | Responsibility |
|---|---|
| `crates/core/src/schema.rs` (new) | `pub const SCHEMA`: the SQLite schema, moved from `crates/dat/src/db.rs` so tests outside `dat` can create a real DB. |
| `crates/api/Cargo.toml` (new) | crate `dat-api`; feature `testing` exposes `testing::TestHost` to other crates' tests. |
| `crates/api/src/lib.rs` | `Host` (root/bin detection, `open`, `dat`, `dat_input`, `dat_json`, `active_profile`), `now`, module list, re-exports. |
| `crates/api/src/testing.rs` | `TestHost`: temp root with the real schema and a scriptable fake `dat`. |
| `crates/api/src/db.rs` | DB reads and writes: inbox, answer, issues, creds, issue_detail, findings, submit_review, usage, usage_actions, usage_series, quota_series. |
| `crates/api/src/job.rs` | Transcript parsing (`entries`, `tool_title`, `clip`) and `job`. |
| `crates/api/src/cli.rs` | Commands backed by the `dat` CLI: settings, workers, tickets, review requests, start/stop, packages, chat, the cache, `log_ui_error`, the local config file, local PR pages. |
| `crates/api/src/review.rs` | `review` (branch diff for in-app review). |
| `crates/api/src/watch.rs` | `InboxWatch` and `hint`. |
| `app/src-tauri/src/main.rs` | Tauri only: wrappers, `open_url`, `open_config`, tray, notifications, watcher loop. |

---

### Task 1: Schema into `dat-core`

**Files:**
- Create: `crates/core/src/schema.rs`
- Modify: `crates/core/src/lib.rs`, `crates/dat/src/db.rs:8-40,48`

**Interfaces:**
- Produces: `dat_core::schema::SCHEMA: &str` (the exact text currently in `crates/dat/src/db.rs`).

- [ ] **Step 1: Move the constant.** Cut the `const SCHEMA: &str = r#"…"#;` block (lines 8–40) from `crates/dat/src/db.rs` into the new file `crates/core/src/schema.rs`, unchanged except for the visibility and a doc line:

```rust
//! The orchestrator's SQLite schema (`dat` creates it; the app and tests read it).

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS issues (
… (the exact table definitions from db.rs, unchanged) …
"#;
```

- [ ] **Step 2: Wire it.** Add `pub mod schema;` to `crates/core/src/lib.rs`. In `crates/dat/src/db.rs`, change line 48 to `conn.execute_batch(dat_core::schema::SCHEMA)?;`.

- [ ] **Step 3: Verify.** Run `cargo test -p dat` and expect it to PASS with the same test count as before the change (check with `git stash` if unsure).

- [ ] **Step 4: Commit.**

```bash
git add crates/core/src/schema.rs crates/core/src/lib.rs crates/dat/src/db.rs
git commit -m "refactor: SQLite schema lives in dat-core"
```

---

### Task 2: `crates/api` skeleton: `Host`, `dat` runner, `TestHost`

**Files:**
- Create: `crates/api/Cargo.toml`, `crates/api/src/lib.rs`, `crates/api/src/testing.rs`
- Modify: `Cargo.toml` (workspace members and default-members)

**Interfaces:**
- Consumes: `dat_core::schema::SCHEMA`, `dat_core::install::installed_root`.
- Produces:
  - `pub struct Host { pub root: PathBuf, pub bin: PathBuf }`
  - `Host::detect() -> Host`: the app's current root resolution (`DAT_ROOT`, the installed root, the checkout the exe sits in, the checkout it was built from) with `bin = dat_bin(&root)`.
  - `Host::new(root: PathBuf) -> Host` (bin = `dat_bin(&root)`), and `Host::with_bin(root, bin) -> Host`.
  - `Host::open(&self) -> Result<rusqlite::Connection, String>`
  - `async Host::dat(&self, args: Vec<String>) -> Result<String, String>`
  - `async Host::dat_input(&self, args: Vec<String>, input: Option<String>) -> Result<String, String>`
  - `async Host::dat_json(&self, args: Vec<String>) -> Result<serde_json::Value, String>`
  - `Host::active_profile(&self) -> String`
  - `pub fn now() -> i64`
  - `testing::TestHost { dir: TempDir, host: Host }` with `new()`, `fake_dat(&self, script: &str)` and `sql(&self, sql: &str)`. Available under `cfg(test)` or feature `testing`.

- [ ] **Step 1: Create the crate manifest** `crates/api/Cargo.toml`:

```toml
[package]
name = "dat-api"
version = "0.1.0"
edition = "2021"

[features]
# TestHost for other crates' tests (dat remote, Plan 2).
testing = ["dep:tempfile"]

[dependencies]
dat-core = { path = "../core" }
rusqlite = { workspace = true }
serde = { workspace = true }
serde_json = { workspace = true }
tokio = { workspace = true }
tempfile = { workspace = true, optional = true }

[dev-dependencies]
tempfile = { workspace = true }
```

In the root `Cargo.toml`, add `"crates/api"` to both `members` and `default-members`.

- [ ] **Step 2: Write the failing tests.** Create `crates/api/src/testing.rs`:

```rust
//! Temp roots for tests here and in `dat remote`: a state.db with the real schema and a
//! scriptable fake `dat`.

use crate::Host;

pub struct TestHost {
    pub dir: tempfile::TempDir,
    pub host: Host,
}

impl TestHost {
    pub fn new() -> TestHost {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        rusqlite::Connection::open(dir.path().join("data/state.db")).unwrap()
            .execute_batch(dat_core::schema::SCHEMA).unwrap();
        let host = Host::with_bin(dir.path().to_path_buf(), dir.path().join("fake-dat"));
        TestHost { dir, host }
    }

    /// `dat` becomes a sh script running `script`; it gets `--root <root>` and then the args.
    pub fn fake_dat(&self, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.dir.path().join("fake-dat");
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    pub fn sql(&self, sql: &str) {
        self.host.open().unwrap().execute_batch(sql).unwrap();
    }
}
```

Create `crates/api/src/lib.rs` with only the test module first:

```rust
//! Host-side logic behind the app's commands, shared by the desktop app and `dat remote`.

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod tests {
    use super::*;
    use testing::TestHost;

    #[test]
    fn a_missing_db_says_serve_has_not_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = Host::with_bin(dir.path().into(), "dat".into()).open().unwrap_err();
        assert!(e.contains("has `dat serve` run yet?"), "{e}");
    }

    #[tokio::test]
    async fn dat_gets_the_root_and_args_and_reports_stderr() {
        let t = TestHost::new();
        t.fake_dat(r#"[ "$1" = --root ] || exit 9; shift 2
if [ "$1" = fail ]; then echo "Error: nope" >&2; exit 1; fi
if [ "$1" = stdin ]; then cat; exit 0; fi
echo "$@""#);
        assert_eq!(t.host.dat(vec!["a".into(), "b c".into()]).await.unwrap(), "a b c\n");
        assert_eq!(t.host.dat(vec!["fail".into()]).await.unwrap_err(), "nope");
        assert_eq!(t.host.dat_input(vec!["stdin".into()], Some("hi".into())).await.unwrap(), "hi");
        assert_eq!(t.host.dat_json(vec!["1".into()]).await.unwrap(), serde_json::json!(1));
    }

    #[test]
    fn active_profile_comes_from_the_root() {
        let t = TestHost::new();
        assert_eq!(t.host.active_profile(), "default");
        std::fs::create_dir_all(t.dir.path().join("config")).unwrap();
        std::fs::write(t.dir.path().join("config/active_profile"), "e2e\n").unwrap();
        assert_eq!(t.host.active_profile(), "e2e");
    }
}
```

(`active_profile` reads `DAT_PROFILE` first. Leave it unset in the test environment, as it is in CI and in `cargo test` here.)

- [ ] **Step 3: Run them to verify they fail.** Run `cargo test -p dat-api` and expect compile errors (`Host` not found).

- [ ] **Step 4: Implement `Host`.** Add the following to `crates/api/src/lib.rs` above the test module. The bodies are moved from `app/src-tauri/src/main.rs` (`root` at :22, `open` at :36, `now` at :44, `dat_bin` at :549, `dat`/`dat_input` at :557–580). The profile lookup is the one in `cache_path` at :865, so `open_config` and the cache share it.

```rust
use std::path::{Path, PathBuf};
use std::time::Duration;

/// One dat root on this machine, and the `dat` binary that serves it.
pub struct Host {
    pub root: PathBuf,
    pub bin: PathBuf,
}

impl Host {
    /// Bundle root: DAT_ROOT, else ~/.local/share/dev-agent-team for a deb/rpm install, else
    /// the checkout this binary sits in (target/release/…), else the checkout it was built from.
    pub fn detect() -> Host {
        let root = std::env::var_os("DAT_ROOT").map(PathBuf::from)
            .or_else(dat_core::install::installed_root)
            .or_else(|| std::env::current_exe().ok()?.ancestors().find(|d| d.join("profiles/default/profile.yaml").is_file()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")));
        Host::new(root)
    }

    pub fn new(root: PathBuf) -> Host {
        let bin = dat_bin(&root);
        Host { root, bin }
    }

    pub fn with_bin(root: PathBuf, bin: PathBuf) -> Host {
        Host { root, bin }
    }

    pub fn open(&self) -> Result<rusqlite::Connection, String> {
        let path = self.root.join("data/state.db");
        let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("{}: {e} (has `dat serve` run yet?)", path.display()))?;
        c.busy_timeout(Duration::from_secs(5)).map_err(|e| e.to_string())?;
        Ok(c)
    }

    /// Run the orchestrator CLI; it holds the tracker credentials, the app doesn't.
    pub async fn dat(&self, args: Vec<String>) -> Result<String, String> {
        self.dat_input(args, None).await
    }

    pub async fn dat_input(&self, args: Vec<String>, input: Option<String>) -> Result<String, String> {
        let (root, bin) = (self.root.clone(), self.bin.clone());
        let writes_settings = input.is_some() && args.first().is_some_and(|a| a == "settings");
        let out = tokio::task::spawn_blocking(move || {
            use std::io::Write;
            use std::process::{Command, Stdio};
            static SETTINGS_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = if writes_settings { Some(SETTINGS_WRITE.lock().unwrap()) } else { None };
            let mut child = Command::new(bin).arg("--root").arg(root).args(args)
                .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
                .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
            if let Some(input) = input {
                child.stdin.take().unwrap().write_all(input.as_bytes())?;
            }
            child.wait_with_output()
        }).await.map_err(|e| e.to_string())?.map_err(|e: std::io::Error| e.to_string())?;
        if out.status.success() { Ok(String::from_utf8_lossy(&out.stdout).into_owned()) }
        else { Err(String::from_utf8_lossy(&out.stderr).trim().trim_start_matches("Error: ").to_string()) }
    }

    /// `dat` whose stdout is one JSON value.
    pub async fn dat_json(&self, args: Vec<String>) -> Result<serde_json::Value, String> {
        serde_json::from_str(&self.dat(args).await?).map_err(|e| e.to_string())
    }

    /// DAT_PROFILE, else config/active_profile, else `default`.
    pub fn active_profile(&self) -> String {
        std::env::var("DAT_PROFILE").ok().filter(|p| !p.is_empty())
            .or_else(|| std::fs::read_to_string(self.root.join("config/active_profile")).ok())
            .unwrap_or_else(|| "default".into())
            .trim().to_string()
    }
}

fn dat_bin(root: &Path) -> PathBuf {
    // A deb/rpm install puts dat next to dat-app in /usr/bin.
    let sibling = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("dat")));
    ["target/release/dat", "target/debug/dat"].iter().map(|p| root.join(p)).chain(sibling)
        .find(|p| p.exists()).unwrap_or_else(|| PathBuf::from("dat"))
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}
```

- [ ] **Step 5: Run the tests to verify they pass.** Run `cargo test -p dat-api` and expect 3 passed.

- [ ] **Step 6: Commit.**

```bash
git add Cargo.toml Cargo.lock crates/api
git commit -m "feat: dat-api crate with Host and the dat CLI runner"
```

---

### Task 3: DB commands move to `dat-api`

**Files:**
- Create: `crates/api/src/db.rs`
- Modify: `crates/api/src/lib.rs` (add `mod db; pub use db::*;`), `app/src-tauri/Cargo.toml`, `app/src-tauri/src/main.rs`

**Interfaces:**
- Consumes: `Host::open`, `now`, `dat_core::quota::load`.
- Produces (all `pub`, all fields `pub`, `#[derive(Serialize)]` exactly as today):
  - types `InboxItem`, `Issue`, `Cred`, `Event`, `IssueDetail`, `Finding`, `ModelUsage`, `ActionUsage`, `UsagePoint`, `QuotaSample`;
  - `Host::inbox(&self) -> Result<Vec<InboxItem>, String>`
  - `Host::answer(&self, id: String, text: String) -> Result<(), String>`
  - `Host::issues(&self) -> Result<Vec<Issue>, String>`
  - `Host::creds(&self) -> Result<Vec<Cred>, String>`
  - `Host::issue_detail(&self, key: String) -> Result<IssueDetail, String>`
  - `Host::submit_review(&self, key: String, verdict: String, summary: String, comments: Value) -> Result<(), String>`
  - `Host::findings(&self, key: Option<String>) -> Result<Vec<Finding>, String>`
  - `Host::usage(&self, since: i64) -> Result<Vec<ModelUsage>, String>`
  - `Host::usage_actions(&self, since: i64) -> Result<Vec<ActionUsage>, String>`
  - `Host::usage_series(&self, since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String>`
  - `Host::quota_series(&self, since: i64) -> Result<Vec<QuotaSample>, String>`
  - `pub fn open_inbox(c: &Connection) -> rusqlite::Result<Vec<InboxItem>>` (used by `watch.rs` in Task 6).

- [ ] **Step 1: Write the failing tests** at the bottom of the new `crates/api/src/db.rs`:

```rust
#[cfg(test)]
mod tests {
    use crate::testing::TestHost;
    use serde_json::json;

    #[test]
    fn answering_closes_the_item_once() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at)
                 VALUES ('q1', 'T-1', 'needs_info', 'T-1: questions', '{"q":1}', 'open', 5)"#);
        let items = t.host.inbox().unwrap();
        assert_eq!((items.len(), items[0].issue.as_str(), items[0].body["q"].as_i64()), (1, "T-1", Some(1)));
        t.host.answer("q1".into(), "  yes \n".into()).unwrap();
        assert!(t.host.inbox().unwrap().is_empty());
        assert_eq!(t.host.answer("q1".into(), "again".into()).unwrap_err(), "q1 is no longer open");
        let c = t.host.open().unwrap();
        let a: String = c.query_row("SELECT answer_json FROM inbox WHERE id = 'q1'", [], |r| r.get(0)).unwrap();
        let via: String = c.query_row("SELECT json_extract(json, '$.via') FROM events WHERE kind = 'inbox_answered'", [], |r| r.get(0)).unwrap();
        assert_eq!((a.as_str(), via.as_str()), ("yes", "app"));
    }

    #[test]
    fn issues_sum_their_finished_jobs() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, repo, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'app', 'CHUNKS', 1, 2, '{"issue":{"summary":"Fix it"}}'),
                   ('R-1', 'app', 'REVIEWING', 1, 3, '{"review":{"info":{"title":"PR 7"}}}');
                 INSERT INTO events (ts, team_id, job_id, kind, json) VALUES
                   (2, 'T-1', 'j1', 'job_finished', '{"cost_usd":0.5,"tokens":{"input":10,"output":5}}'),
                   (2, 'T-1', 'j2', 'job_finished', '{"cost_usd":0.25,"tokens":{"cache_read":1}}');"#);
        let i = t.host.issues().unwrap();
        assert_eq!((i[0].key.as_str(), i[0].kind.as_str(), i[0].summary.as_deref()), ("R-1", "review", Some("PR 7")));
        assert_eq!((i[1].summary.as_deref(), i[1].cost_usd, i[1].tokens, i[1].package.as_str()), (Some("Fix it"), 0.75, 16, "team"));
        let d = t.host.issue_detail("T-1".into()).unwrap();
        assert_eq!((d.cost_usd, d.tokens["total"].as_i64(), d.events.len()), (0.75, Some(16), 2));
        assert!(t.host.issue_detail("NOPE".into()).unwrap_err().starts_with("NOPE: "));
    }

    #[test]
    fn a_review_needs_a_known_verdict() {
        let t = TestHost::new();
        assert_eq!(t.host.submit_review("T-1".into(), "lgtm".into(), "".into(), json!([])).unwrap_err(), "unknown verdict lgtm");
        t.host.submit_review("T-1".into(), "approve".into(), "ok".into(), json!([{"line": 3}])).unwrap();
        let (kind, state, answer): (String, String, String) = t.host.open().unwrap()
            .query_row("SELECT kind, state, answer_json FROM inbox", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!((kind.as_str(), state.as_str()), ("review", "answered"));
        assert_eq!(answer, json!({"verdict": "approve", "summary": "ok", "comments": [{"line": 3}]}));
    }

    #[test]
    fn usage_groups_by_model() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO events (ts, team_id, job_id, kind, json) VALUES
                   (100, 'T-1', 'j1', 'job_finished', '{"models":{"opus":{"input":1,"output":2,"cache_read":0,"cache_write":0,"cost_usd":0.5}}}'),
                   (50, 'T-1', 'j0', 'job_finished', '{"models":{"opus":{"input":9,"output":9,"cache_read":0,"cache_write":0,"cost_usd":9}}}');"#);
        let u = t.host.usage(60).unwrap();
        assert_eq!((u.len(), u[0].model.as_str(), u[0].jobs, u[0].cost_usd), (1, "opus", 1, 0.5));
        assert_eq!(t.host.usage_series(60, 3600, 0).unwrap()[0].tokens, 3);
        assert!(t.host.findings(None).unwrap().is_empty() && t.host.creds().unwrap().is_empty() && t.host.quota_series(0).unwrap().is_empty());
    }
}
```

Add `mod db; pub use db::*;` to `lib.rs`.

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-api db::` and expect compile errors (the methods don't exist yet).

- [ ] **Step 3: Move the code.** Put the following at the top of `db.rs`:

```rust
//! The app's reads and writes on the orchestrator's state.db (WAL makes that safe on one machine).

use crate::{now, Host};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::Value;
```

Then move these items from `app/src-tauri/src/main.rs`:
- the structs `InboxItem` (:48), `Issue` (:58), `Cred` (:72), `Event` (:84), `IssueDetail` (:111), `Finding` (:488), `ModelUsage` (:706), `ActionUsage` (:748), `UsagePoint` (:791) and `QuotaSample` (:825);
- the free fns `open_inbox` (:128, make it `pub`) and `issue_models` (:303, private);
- the command bodies `inbox`, `answer`, `issues`, `creds`, `issue_detail`, `submit_review`, `findings`, `usage`, `usage_actions`, `usage_series` and `quota_series`.

Apply exactly these edits while moving:
1. Make every moved struct and every field `pub`. Keep the existing doc comments and `#[derive(Serialize)]`.
2. Wrap the command fns in `impl Host { … }`, drop `#[tauri::command]`, make them `pub fn name(&self, …)`, and replace each `open()?` with `self.open()?`. Nothing else in the bodies changes.

- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-api` and expect 7 passed.

- [ ] **Step 5: Rewire the desktop.** In `app/src-tauri/Cargo.toml`, add `dat-api = { path = "../../crates/api" }`. In `main.rs`, delete the moved items and add:

```rust
use dat_api::{Host, InboxItem, Issue, Cred, IssueDetail, Finding, ModelUsage, ActionUsage, UsagePoint, QuotaSample};

/// The dat root this app serves.
fn host() -> &'static Host {
    static HOST: std::sync::OnceLock<Host> = std::sync::OnceLock::new();
    HOST.get_or_init(Host::detect)
}

#[tauri::command]
fn inbox() -> Result<Vec<InboxItem>, String> { host().inbox() }

/// Same effect as `dat answer`: the orchestrator picks it up on its next tick.
#[tauri::command]
fn answer(id: String, text: String) -> Result<(), String> { host().answer(id, text) }

#[tauri::command]
fn issues() -> Result<Vec<Issue>, String> { host().issues() }

#[tauri::command]
fn creds() -> Result<Vec<Cred>, String> { host().creds() }

#[tauri::command]
fn issue_detail(key: String) -> Result<IssueDetail, String> { host().issue_detail(key) }

/// Picked up by `dat serve` before the issue's next step (§ in-app review).
#[tauri::command]
fn submit_review(key: String, verdict: String, summary: String, comments: Value) -> Result<(), String> { host().submit_review(key, verdict, summary, comments) }

#[tauri::command]
fn findings(key: Option<String>) -> Result<Vec<Finding>, String> { host().findings(key) }

#[tauri::command]
fn usage(since: i64) -> Result<Vec<ModelUsage>, String> { host().usage(since) }

#[tauri::command]
fn usage_actions(since: i64) -> Result<Vec<ActionUsage>, String> { host().usage_actions(since) }

#[tauri::command]
fn usage_series(since: i64, bucket: i64, offset: i64) -> Result<Vec<UsagePoint>, String> { host().usage_series(since, bucket, offset) }

#[tauri::command]
fn quota_series(since: i64) -> Result<Vec<QuotaSample>, String> { host().quota_series(since) }
```

The remaining code in `main.rs` that still calls the old free `open()`, `root()` or `open_inbox` (job, review, cache, watch_inbox and others) keeps compiling against the old `root`/`open`/`now` fns. They stay in `main.rs` until Tasks 4–6 remove them. `watch_inbox` calls `issues()` (the wrapper, still fine) and `open_inbox`, which it now imports from `dat_api::open_inbox`.

- [ ] **Step 6: Build the app.** Run `cargo build -p dat-app` and expect it to finish without errors or warnings about unused items in the moved code.

- [ ] **Step 7: Commit.**

```bash
git add crates/api app/src-tauri Cargo.lock
git commit -m "refactor: app DB commands live in dat-api"
```

---

### Task 4: Job transcripts, UI error log and the list cache

**Files:**
- Create: `crates/api/src/job.rs`
- Modify: `crates/api/src/lib.rs` (`mod job; pub use job::*;`), `app/src-tauri/src/main.rs`

**Interfaces:**
- Produces:
  - types `Entry`, `JobView` (pub, fields pub);
  - `Host::job(&self, id: String, from: usize) -> Result<JobView, String>`;
  - `Host::log_ui_error(&self, message: String)`;
  - `Host::cached(&self, name: String) -> Option<Value>`;
  - `Host::save_cache(&self, name: &str, v: &Value)` (pub(crate), used by `cli.rs` in Task 5);
  - `fn entries(line: &str) -> Vec<Entry>` (pub(crate)).

- [ ] **Step 1: Move the existing tests and add the new ones.** Move `codex_transcript_shows_progress` and `transcript_entries` from `main.rs`'s test module into a `#[cfg(test)] mod tests { use super::*; … }` at the bottom of `job.rs`. They don't change. Add:

```rust
    #[test]
    fn job_reads_the_transcript_from_a_line() {
        let t = crate::testing::TestHost::new();
        let dir = t.dir.path().join("data/jobs/j1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.json"), r#"{"role":"scout"}"#).unwrap();
        std::fs::write(dir.join("stream.jsonl"), concat!(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"a"}]}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"b"}]}}"#, "\n")).unwrap();
        let v = t.host.job("j1".into(), 1).unwrap();
        assert_eq!((v.input["role"].as_str(), v.entries.len(), v.entries[0].body.as_str(), v.next), (Some("scout"), 1, "b", 2));
        assert!(v.finished.is_null());
        assert_eq!(t.host.job("../x".into(), 0).unwrap_err(), "bad job id");
    }

    #[test]
    fn only_known_lists_are_cached() {
        let t = crate::testing::TestHost::new();
        t.host.save_cache("tickets", &serde_json::json!([1]));
        assert_eq!(t.host.cached("tickets".into()), Some(serde_json::json!([1])));
        assert_eq!(t.host.cached("../etc".into()), None);
        assert!(t.dir.path().join("data/cache/default/tickets.json").is_file());
    }
```

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-api job::` and expect compile errors.

- [ ] **Step 3: Move the code.** Into `job.rs` move `Entry` (:92), `JobView` (:101), `MAX_BODY`, `clip`, `tool_title`, `entries` and the body of `job` (:394), as `impl Host { pub fn job(&self, …) }`. Make `root()` → `self.root` and `open()?` → `self.open()?`.

Put `log_ui_error` (:527), `cache_path` (:863), `save_cache` and `cached` in `job.rs` too, at the end. They're small enough not to need a module of their own, and `cli.rs` takes the cache over in Task 5. `cache_path` now uses the shared profile lookup:

```rust
impl Host {
    /// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
    pub fn log_ui_error(&self, message: String) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.root.join("data/app-ui-errors.log")) {
            let _ = writeln!(f, "[{}] {}", crate::now(), message.trim());
        }
    }

    /// Last result of a slow list (tickets, review requests), so tabs open instantly.
    fn cache_path(&self, name: &str) -> std::path::PathBuf {
        let profile = self.active_profile();
        if profile.is_empty() || !profile.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return self.root.join("data/cache/invalid-profile.json");
        }
        self.root.join("data/cache").join(profile).join(format!("{name}.json"))
    }

    pub(crate) fn save_cache(&self, name: &str, v: &Value) {
        let p = self.cache_path(name);
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, v.to_string());
    }

    pub fn cached(&self, name: String) -> Option<Value> {
        if !matches!(name.as_str(), "tickets" | "review_requests") {
            return None;
        }
        serde_json::from_str(&std::fs::read_to_string(self.cache_path(&name)).ok()?).ok()
    }
}
```

`save_cache` is `pub(crate)`. The desktop's `tickets` and `review_requests` still call their own `save_cache` until Task 5 moves them, so leave the old `cache_path` and `save_cache` in `main.rs` for now, and move only `cached` behind a wrapper.

- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-api` and expect 11 passed.

- [ ] **Step 5: Rewire the desktop.** Delete the moved items (and the two moved tests) from `main.rs` and add these wrappers:

```rust
/// A job's input, outcome and transcript from line `from` on (poll while running).
#[tauri::command]
fn job(id: String, from: usize) -> Result<dat_api::JobView, String> { host().job(id, from) }

/// Front-end errors land in data/app-ui-errors.log (the webview has no visible console).
#[tauri::command]
fn log_ui_error(message: String) { host().log_ui_error(message) }

#[tauri::command]
fn cached(name: String) -> Option<Value> { host().cached(name) }
```

Run `cargo build -p dat-app` and expect it to finish without errors.

- [ ] **Step 6: Commit.**

```bash
git add crates/api app/src-tauri
git commit -m "refactor: job transcripts and the list cache live in dat-api"
```

---

### Task 5: CLI-backed commands and the review diff

**Files:**
- Create: `crates/api/src/cli.rs`, `crates/api/src/review.rs`
- Modify: `crates/api/src/lib.rs` (`mod cli; mod review; pub use cli::*; pub use review::*;`), `crates/api/src/job.rs` (the cache fns move to `cli.rs`), `app/src-tauri/src/main.rs`

**Interfaces:**
- Consumes: `Host::dat`, `Host::dat_input`, `Host::dat_json`, `Host::save_cache`, `Host::open`.
- Produces, all on `impl Host`, all `pub async` unless noted:
  - `settings(&self) -> Result<Value, String>`
  - `settings_action(&self, action: String, input: Value) -> Result<Value, String>`
  - `worker_status(&self) -> Result<Value, String>`
  - `worker_check(&self, name: String) -> Result<Value, String>`
  - `worker_setup(&self, name: String, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String>`
  - `refresh_creds(&self) -> Result<(), String>`
  - `tickets(&self) -> Result<Value, String>`, `ticket(&self, key: String) -> Result<Value, String>`
  - `review_requests(&self) -> Result<Value, String>`
  - `start_review(&self, repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>) -> Result<(), String>`
  - `stop_action(&self, key: String) -> Result<(), String>`
  - `start_ticket(&self, key: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<(), String>`
  - `start_chat(&self, summary: String, conversation: String, package: Option<String>, subagents: Option<bool>, instructions: Option<String>) -> Result<String, String>`
  - `chat_providers(&self) -> Result<Value, String>`
  - `chat(&self, request: Value, on_event: impl Fn(Value) + Send + 'static) -> Result<Value, String>`
  - `chat_stop(&self)` (sync)
  - `app_packages(&self) -> Result<Value, String>`, `packages(&self) -> Result<Value, String>`
  - `review(&self, key: String) -> Result<Review, String>` (type `Review`, pub)
  - `local_profile_file_ensured(&self) -> Result<PathBuf, String>` (sync): the active profile's local file, created as `{}` if it's missing
  - `local_pr_page(&self, url: &str) -> Result<PathBuf, String>` (sync): the path behind `local://<repo>/pr/<id>`

- [ ] **Step 1: Move the existing tests and add the new ones.** Move `worker_names_are_checked_before_they_reach_dat` and `a_setup_without_a_result_says_why` from `main.rs` to a test module in `cli.rs`, unchanged. Add:

```rust
    use crate::testing::TestHost;

    #[tokio::test]
    async fn start_ticket_passes_its_options() {
        let t = TestHost::new();
        // The fake fails unless it got exactly the expected argv; blank instructions are dropped.
        t.fake_dat(r#"shift 2; [ "$*" = "start T-1 --package team --subagents" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        t.host.start_ticket("T-1".into(), None, Some(true), Some("  ".into())).await.unwrap();
        t.fake_dat(r#"shift 2; [ "$*" = "start T-1 --package qa --subagents --instructions be brief" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        t.host.start_ticket("T-1".into(), Some("qa".into()), Some(true), Some("be brief".into())).await.unwrap();
        t.fake_dat(r#"shift 2; [ "$*" = "review app 7 --package team --codex --no-claude" ] || { echo "Error: got $*" >&2; exit 1; }"#);
        t.host.start_review("app".into(), 7, None, None, Some(false), Some(true), None).await.unwrap();
    }

    #[tokio::test]
    async fn worker_setup_streams_until_done() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{"step":"ssh"}'; echo 'noise'; echo '{"done":true,"ok":true}'"#);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let s = seen.clone();
        let done = t.host.worker_setup("tower".into(), move |e| s.lock().unwrap().push(e)).await.unwrap();
        assert_eq!(done, serde_json::json!({"done": true, "ok": true}));
        assert_eq!(*seen.lock().unwrap(), vec![serde_json::json!({"step": "ssh"})]);
        t.fake_dat(r#"echo "Error: no such worker" >&2; exit 1"#);
        let e = t.host.worker_setup("tower".into(), |_| {}).await.unwrap_err();
        assert!(e.ends_with(": no such worker"), "{e}");
        assert!(t.host.worker_setup("a b".into(), |_| {}).await.unwrap_err().contains("invalid worker name"));
    }

    #[tokio::test]
    async fn tickets_are_cached() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '[{"key":"T-1"}]'"#);
        assert_eq!(t.host.tickets().await.unwrap()[0]["key"], "T-1");
        assert_eq!(t.host.cached("tickets".into()).unwrap()[0]["key"], "T-1");
    }

    #[test]
    fn the_local_profile_file_is_made_once() {
        let t = TestHost::new();
        let f = t.host.local_profile_file_ensured().unwrap();
        assert_eq!(f, t.dir.path().join("config/local/default/profile.yaml"));
        assert!(std::fs::read_to_string(&f).unwrap().ends_with("{}\n"));
        std::fs::write(&f, "mine: 1\n").unwrap();
        t.host.local_profile_file_ensured().unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "mine: 1\n");
    }

    #[test]
    fn local_pr_pages_resolve_inside_the_root() {
        let t = TestHost::new();
        let page = t.dir.path().join("data/local/prs/app/3.html");
        std::fs::create_dir_all(page.parent().unwrap()).unwrap();
        std::fs::write(&page, "").unwrap();
        assert_eq!(t.host.local_pr_page("local://app/pr/3").unwrap(), page);
        assert!(t.host.local_pr_page("local://app/pr/4").unwrap_err().starts_with("no review page"));
        assert!(t.host.local_pr_page("ftp://x").unwrap_err().starts_with("can't open"));
    }
```

Add this test module to `review.rs`:

```rust
#[cfg(test)]
mod tests {
    use crate::testing::TestHost;

    #[tokio::test]
    async fn review_needs_a_local_worktree() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'CHUNKS', 1, 1, '{}'),
                   ('T-2', 'CHUNKS', 1, 1, '{"worktree":"/w","base_sha":"abc","worker":"tower"}');"#);
        assert!(t.host.review("T-1".into()).await.unwrap_err().starts_with("no code yet"));
        assert_eq!(t.host.review("T-2".into()).await.unwrap_err(), "this run's worktree is on worker tower; review it there");
    }
}
```

- [ ] **Step 2: Run them to verify they fail.** Run `cargo test -p dat-api` and expect compile errors.

- [ ] **Step 3: Move the code into `cli.rs`.**
- Move `worker_name` and `local_profile_file` (both private free fns, unchanged), `setup_failure` (unchanged), the `CHAT` static and the bodies of `settings`, `settings_action`, `worker_status`, `worker_check`, `worker_setup`, `refresh_creds`, `tickets`, `ticket`, `review_requests`, `start_review`, `stop_action`, `start_ticket`, `start_chat`, `chat_providers`, `chat`, `chat_stop`, `app_packages` and `packages` into `impl Host`.
- Also move `cache_path`, `save_cache` and `cached` from `job.rs` into `cli.rs` (and that file's test `only_known_lists_are_cached`), because the cache belongs to the lists filled here.
- Edits while moving:
  1. Change `dat(…)` to `self.dat(…)` and `dat_input(…)` to `self.dat_input(…)`. Where a body is `serde_json::from_str(&dat(x).await?).map_err(|e| e.to_string())`, use `self.dat_json(x).await` instead.
  2. Change `tauri::async_runtime::spawn_blocking` to `tokio::task::spawn_blocking`. Inside the closures, replace `let root = root();` and `dat_bin(&root)` with values cloned before the closure: `let (root, bin) = (self.root.clone(), self.bin.clone());`, then use `Command::new(&bin).arg("--root").arg(&root)`.
  3. For `worker_setup` and `chat`, change the `on_event: tauri::ipc::Channel<Value>` parameter to `on_event: impl Fn(Value) + Send + 'static`, and each `let _ = on_event.send(e);` to `on_event(e);`.
  4. Add the two path helpers that `open_config`/`open_url` used inline:

```rust
    /// Open config file: the active profile's local file, made first if missing (as `{}`: an
    /// empty overlay would replace the whole profile).
    pub fn local_profile_file_ensured(&self) -> Result<PathBuf, String> {
        let profile = self.active_profile();
        let file = local_profile_file(&self.root, &profile)?;
        if !file.exists() {
            use std::io::Write;
            std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
            // create_new: never clobber a file a save wrote in between.
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
                Ok(mut f) => f.write_all(format!("# Your settings for profile {profile}, on top of profiles/{profile}/profile.yaml; not in Git.\n{{}}\n").as_bytes())
                    .map_err(|e| e.to_string())?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(file)
    }

    /// `local://<repo>/pr/<id>` → the sandbox PR's review page.
    pub fn local_pr_page(&self, url: &str) -> Result<PathBuf, String> {
        let rest = url.strip_prefix("local://").ok_or_else(|| format!("can't open {url}"))?;
        let (repo, id) = rest.split_once("/pr/").ok_or_else(|| format!("unexpected local url {url}"))?;
        let page = self.root.join("data/local/prs").join(repo).join(format!("{id}.html"));
        if !page.exists() {
            return Err(format!("no review page for {url} (created when the PR is opened or updated)"));
        }
        Ok(page)
    }
```

Move `Review` (:420) and the `review` body (:435) into `review.rs` as `impl Host { pub async fn review(&self, key: String) … }`, replacing `open()?` with `self.open()?` and `settings().await?` with `self.settings().await?`.

- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-api` and expect 19 passed.

- [ ] **Step 5: Rewire the desktop.** Delete the moved items, the old free `root`, `open`, `now`, `dat_bin`, `dat`, `dat_input`, `cache_path` and `save_cache`, and the two moved tests from `main.rs`. Add one wrapper per moved command, keeping each one's doc comment from today. The non-trivial ones:

```rust
#[tauri::command]
async fn worker_setup(name: String, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().worker_setup(name, move |e| { let _ = on_event.send(e); }).await
}

/// Streams a chat reply's deltas to `on_event`; dat holds the tokens and API keys, the app doesn't.
#[tauri::command]
async fn chat(request: Value, on_event: tauri::ipc::Channel<Value>) -> Result<Value, String> {
    host().chat(request, move |e| { let _ = on_event.send(e); }).await
}

#[tauri::command]
fn chat_stop() { host().chat_stop() }

#[tauri::command]
async fn review(key: String) -> Result<dat_api::Review, String> { host().review(key).await }

/// http(s) → browser; `local://<repo>/pr/<id>` → the sandbox PR's review page.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("http://") {
        return app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string());
    }
    let page = host().local_pr_page(&url)?;
    app.opener().open_path(page.display().to_string(), None::<&str>).map_err(|e| e.to_string())
}

/// Open config file: the active profile's local file in the system editor, made first if missing.
#[tauri::command]
fn open_config(app: AppHandle) -> Result<String, String> {
    let file = host().local_profile_file_ensured()?;
    app.opener().open_path(file.display().to_string(), None::<&str>).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}
```

The rest follow the same one-line pattern. For example:

```rust
#[tauri::command]
async fn start_review(repo: String, id: u64, package: Option<String>, subagents: Option<bool>, claude: Option<bool>, codex: Option<bool>, instructions: Option<String>) -> Result<(), String> {
    host().start_review(repo, id, package, subagents, claude, codex, instructions).await
}
```

Write the wrapper for each of: `settings`, `settings_action`, `worker_status`, `worker_check`, `refresh_creds`, `tickets`, `ticket`, `review_requests`, `stop_action`, `start_ticket`, `start_chat`, `chat_providers`, `app_packages` and `packages`. Keep their parameter names exactly, because the frontend passes args by name.

`watch_inbox` now calls `tauri::async_runtime::block_on(host().app_packages())`, and its `open()` becomes `host().open()`. Task 6 replaces it.

Run `cargo build -p dat-app` and expect it to finish without errors or warnings.

- [ ] **Step 6: Commit.**

```bash
git add crates/api app/src-tauri
git commit -m "refactor: CLI-backed app commands and the review diff live in dat-api"
```

---

### Task 6: `InboxWatch`, desktop cleanup and the full check

**Files:**
- Create: `crates/api/src/watch.rs`
- Modify: `crates/api/src/lib.rs` (`mod watch; pub use watch::*;`), `app/src-tauri/src/main.rs`, `app/src-tauri/Cargo.toml`

**Interfaces:**
- Consumes: `Host::app_packages`, `Host::issues`, `Host::open`, `open_inbox`.
- Produces (Plan 2 broadcasts `inbox-changed` from the same poll):

```rust
#[derive(Default)]
pub struct InboxWatch { seen: Option<HashSet<String>> }

pub struct InboxPoll {
    /// Open items of the features this install has on (coding → issues, reviews → reviews).
    pub open: Vec<InboxItem>,
    /// Items that weren't open last poll; empty on the first poll.
    pub new: Vec<InboxItem>,
    /// First successful poll (show one summary instead of a burst for the backlog).
    pub first: bool,
    /// The set of open ids differs from last poll (always true on the first poll).
    pub changed: bool,
}

impl InboxWatch { pub async fn poll(&mut self, host: &Host) -> Result<InboxPoll, String> }
pub fn hint(kind: &str) -> &'static str
```

- [ ] **Step 1: Write the failing test** in `watch.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestHost;

    #[tokio::test]
    async fn polls_report_new_items_of_enabled_features() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{"coding":true,"reviews":false}'"#);
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES
                   ('T-1', 'NEEDS_INFO', 1, 1, '{}'), ('R-1', 'PR_REVIEW', 1, 1, '{"review":{}}');
                 INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES
                   ('a', 'T-1', 'needs_info', 'A', '{}', 'open', 1), ('r', 'R-1', 'pr_review', 'R', '{}', 'open', 1);"#);
        let mut w = InboxWatch::default();
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.first, p.changed, p.open.len(), p.new.len()), (true, true, 1, 0));
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.first, p.changed, p.new.len()), (false, false, 0));
        t.sql("INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('b', 'T-1', 'escalation', 'B', '{}', 'open', 2)");
        let p = w.poll(&t.host).await.unwrap();
        assert_eq!((p.changed, p.new.len(), p.new[0].id.as_str(), hint(&p.new[0].kind)), (true, 1, "b", "Agents are stuck and need direction"));
        t.fake_dat("exit 1");
        assert!(w.poll(&t.host).await.is_err());
    }
}
```

- [ ] **Step 2: Run it to verify it fails.** Run `cargo test -p dat-api watch::` and expect compile errors.

- [ ] **Step 3: Implement it.** This is the loop body of today's `watch_inbox` (`main.rs:1011`), minus the Tauri calls:

```rust
//! What changed in the inbox since the last poll; the desktop notifies, `dat remote` broadcasts.

use crate::{open_inbox, Host, InboxItem};
use std::collections::HashSet;

impl InboxWatch {
    pub async fn poll(&mut self, host: &Host) -> Result<InboxPoll, String> {
        let features = host.app_packages().await?;
        let coding = features["coding"].as_bool() == Some(true);
        let reviews = features["reviews"].as_bool() == Some(true);
        let mut open = open_inbox(&host.open()?).map_err(|e| e.to_string())?;
        let visible: HashSet<String> = host.issues().unwrap_or_default().into_iter()
            .filter(|issue| if issue.kind == "review" { reviews } else { coding })
            .map(|issue| issue.key).collect();
        open.retain(|item| visible.contains(&item.issue));
        let ids: HashSet<String> = open.iter().map(|i| i.id.clone()).collect();
        let new = match &self.seen {
            Some(old) => open.iter().filter(|i| !old.contains(&i.id)).cloned().collect(),
            None => vec![],
        };
        let poll = InboxPoll { first: self.seen.is_none(), changed: self.seen.as_ref() != Some(&ids), open, new };
        self.seen = Some(ids);
        Ok(poll)
    }
}
```

Add the struct definitions from **Interfaces**. Move `hint` from `main.rs` here as `pub fn`. Add `Clone` to `InboxItem`'s derive in `db.rs`.

- [ ] **Step 4: Run the tests to verify they pass.** Run `cargo test -p dat-api` and expect 20 passed.

- [ ] **Step 5: Replace the desktop watcher.** In `main.rs`, replace `watch_inbox` with:

```rust
/// Notify on every new inbox item, keep the tray tooltip at the open count.
fn watch_inbox(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut watch = dat_api::InboxWatch::default();
        loop {
            if let Ok(p) = watch.poll(host()).await {
                if p.first && !p.open.is_empty() {
                    let _ = app.notification().builder().title("dev-agent-team")
                        .body(format!("{} item(s) waiting for you", p.open.len())).show();
                }
                for item in &p.new {
                    let _ = app.notification().builder().title(&item.title).body(dat_api::hint(&item.kind)).show();
                }
                if p.changed {
                    let _ = app.emit("inbox-changed", p.open.len());
                    if let Some(tray) = app.tray_by_id("main") {
                        let _ = tray.set_tooltip(Some(format!("dev-agent-team: {} waiting", p.open.len())));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}
```

In `app/src-tauri/Cargo.toml`, remove `rusqlite` and `dat-core` and add `tokio = { workspace = true }`. Remove the unused imports from `main.rs` (`rusqlite`, `HashSet`, `PathBuf`, `serde::Serialize`) and update its module doc to:

```rust
//! Desktop app: tray, inbox notifications, and the Tauri side of the commands in dat-api
//! (ARCHITECTURE.md §12).
```

Delete the now-empty test module from `main.rs`, if one is left.

- [ ] **Step 6: Full verification.** Run all of these and check the output of each:
  - `cargo test` should PASS, including the 20 `dat-api` tests and the unchanged `dat`/`dat-core` counts.
  - `cargo build -p dat-app` should finish with no errors or warnings.
  - `cargo clippy -p dat-api -p dat-app -- -D warnings` should report no warnings (if clippy is installed).
  - `cd app && pnpm check && pnpm build` should PASS (the frontend is unchanged, which confirms nothing else broke).
  - `grep -n "rusqlite\|fn open()\|fn root()" app/src-tauri/src/main.rs` should find nothing.

- [ ] **Step 7: Smoke-test the real app.** With the user's `dat serve` running, run `target/debug/dat-app` (or `cd app && pnpm tauri dev`) and check each of these: the Inbox lists items, an issue opens with its events and a job transcript, Reviews loads, Settings → Workers loads, and an inbox notification appears when an item arrives (or check that the tray tooltip count matches). If no display is available to the agent, ask the user to run this step and report back.

- [ ] **Step 8: Commit.**

```bash
git add crates/api app/src-tauri Cargo.lock
git commit -m "refactor: inbox watch lives in dat-api; the app crate is Tauri-only"
```

---

## Self-review notes

- **Spec coverage (§3.1, phase 1):**
  - reads: Task 3 and Task 4;
  - actions: Task 3 and Task 5;
  - the inbox watcher with a callback-free poll: Task 6;
  - helpers and transcript parsing: Tasks 2 and 4;
  - existing tests moved: Tasks 4 and 5;
  - desktop wrappers: every task.

  `chat`, `usage`, `settings` and the workers commands move too, because they're host logic. Plan 2's allowlist decides what's remote.
- **The callback instead of `Channel`** is what lets Plan 2 stream `worker_setup`/`chat` style calls as `{"id","chunk"}` messages.
- **Test counts are cumulative:** 3 (Task 2) → 7 (Task 3) → 11 (Task 4) → 19 (Task 5: two tests moved from the app, six new) → 20 (Task 6).
