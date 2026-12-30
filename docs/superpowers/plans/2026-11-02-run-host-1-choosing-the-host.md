# Run host selection, Plan 1: choosing the host — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every Flow run records which machine it runs on (this laptop or a LAN worker), picked from a per-repo or profile default or chosen when the run starts. A run whose worker can't be reached waits in `WAITING_HOST` instead of escalating, and can be moved to another machine until it has a worktree.

**Architecture:** A new module `crates/dat/src/host.rs` holds `Host`, `HostChoice`, `set_host` (the only writer of `ctx.worker`) and the upgrade of old records. Every enqueue path goes through `flow::start_run`, which stores the choice and sets an explicit host at once. The stepper resolves a `Default` choice once the repo is known (`App::resolve_host`), checks that the worker answers before each step that needs it, and parks the run in `WAITING_HOST` when it doesn't. Moves are rows in a new `move_requests` table that the stepper applies between steps, as it does with `stop_requests`. The app gets a Host dropdown in the shared start dialog, a `host_wait` Inbox card and a Host row in the run detail.

**Tech Stack:** Rust (tokio, rusqlite, serde, clap), React/TS app (`app/src`), Tauri commands (`app/src-tauri`), the shared host API (`crates/api`) and the phone dispatcher (`crates/remote`).

**Spec:** `docs/superpowers/specs/2026-11-02-run-host-selection-design.md` §3 (delivery row "Plan 1" in §8). Read §3 in full before starting. §1, §2 and §9 give the context.

## Global Constraints

- Host values are `local` or the name of a configured worker. `local` is reserved and can't be a worker name.
- `run_on` lives only in the local layer (`config/local/<profile>/profile.yaml` and `config/local/<profile>/repos.yaml`). It's refused in `profiles/default/profile.yaml`, `profiles/<name>/profile.yaml` and `profiles/<name>/repos.yaml`.
- `ctx.worker` is written only by `host::set_host` (and `host::unset_host`). Every other reader of `ctx.worker` (`recover`, the box reaper, `stop_crashed_shells`, `settings::workers_save`) keeps working unchanged.
- New defaults never apply to runs that already exist: old records are upgraded to an explicit host.
- Each placement writes a `placed` event `{machine, reason}` with reason `--on`, `repo default`, `profile default`, `upgrade` or `reviews stay local`. Each move writes `moved {from, to}`.
- Nothing ever falls back silently to another machine. A run whose worker is down or draining waits (`WAITING_HOST`), then goes to the Inbox.
- PR reviews stay on this machine in Plan 1. Workers can't take them until Plan 2 (`host::REVIEWS_ON_WORKERS = false`), and every refusal says so.
- The reachability probe is one handshake with a 10 s limit, run at most once a minute per waiting run. It never goes through `RemoteExecutor::conn`'s 15-minute retry.
- `host_wait` defaults to 15 minutes.
- Older phones (Android app) that call `start_review` without `host` keep working: a missing argument means `Default`.
- Out of scope: §4 to §6, and §5.6's `cleanup` table (Plan 2), automatic placement and `run_on: any|workers` (Plan 3).
- Commands: `cargo test -p dat`, `cargo test -p dat-api -p dat-remote -p dat-app`, `cargo clippy --workspace` (no new warnings), `cd app && pnpm check && pnpm build`.
- Commits: conventional style, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.

## File structure

| File | Change |
|---|---|
| `crates/dat/src/host.rs` (new) | `Host`, `HostChoice`, `set_host`/`unset_host`, `choose`, `placed_event`, `upgrade_runs`, `REVIEWS_ON_WORKERS`; later `HostWait`, `HostUnavailable`, `wait_cause`. |
| `crates/dat/src/main.rs` (module list) | `mod host;` next to `mod flow;`. |
| `crates/dat/src/db.rs` | `open` runs `host::upgrade_runs`; `request_move`. |
| `crates/core/src/schema.rs` | `move_requests` table. |
| `crates/core/src/model.rs` | `IssueState::WaitingHost`. |
| `crates/dat/src/profile.rs` | `run_on` on `Profile` and `Repo`, team-layer refusal, validation, `default_host`, `host_wait`; `Worker::check` reserves `local`. |
| `crates/dat/tests/fixtures/workers/cases.json`, `app/src/workers.ts` | The reserved name, in both validators. |
| `crates/dat/src/settings.rs` | `workers_save` refuses removing a worker a `run_on` names (`run_on_refs`). |
| `crates/dat/src/flow.rs` | Ctx fields; `start_run` replaces `start_manual`/`start_on`/`pin_worker`; `resolve_host`, `run_host`, `hosts_json`; `WAITING_HOST` (`check_host`, `wait_for_host`, `waiting_host`, `worker_free`); `has_work`, `move_run`, `apply_move`; worktree creation intent. |
| `crates/dat/src/review.rs` | `enqueue_review_with_package` takes the choice; `poll_reviews` goes through `start_run`; `WaitingHost` in the closed-PR check. |
| `crates/dat/src/worker/remote.rs` | `RemoteExecutor::probe`. |
| `crates/dat/src/main.rs` | `--on` on `start`, `start-chat`, `review`; `dat hosts`; `dat move`; the Host column in `dat status`. |
| `crates/api/src/cli.rs` | `host` on the three starts; `hosts`, `move_run`. |
| `app/src-tauri/src/desktop.rs`, `app/src-tauri/src/commands.rs`, `crates/remote/src/lib.rs`, `crates/remote/src/server/dispatch.rs` | The new arguments and commands, on desktop and phone. |
| `app/src/Packages.tsx`, `Reviews.tsx`, `App.tsx`, `IssueDetail.tsx`, `Workflows.tsx` | Host dropdown, `host_wait` card, Host row and Move, the new state. |
| `docs/MANUAL.md` §8, `docs/ARCHITECTURE.md` §3 | `run_on`, `--on`, `dat move`, `WAITING_HOST`. |

Line numbers below are from `origin/main` at ca18c50. Find code by name, not by line.

---

### Task 1: `Host`, `HostChoice` and the upgrade of old runs

**Files:**
- Create: `crates/dat/src/host.rs`
- Modify: `crates/dat/src/main.rs` (module list: `mod host;` beside `mod flow;`)
- Modify: `crates/dat/src/flow.rs` (`Ctx`, `pin_worker`)
- Modify: `crates/dat/src/db.rs` (`open`)

**Interfaces:**
- Produces:
  - `host::LOCAL: &str = "local"`
  - `host::Host { Local, Worker(String) }`, serde snake_case (`"local"`, `{"worker":"desk"}`), with `Host::parse(&str) -> Host`, `Host::name(&self) -> &str`, `Host::worker(&self) -> Option<&str>`
  - `host::HostChoice { Explicit(Host), Default }` (`#[default] Default`), serde snake_case (`"default"`, `{"explicit":"local"}`), with `HostChoice::from_on(Option<&str>) -> HostChoice`
  - `host::set_host(ctx: &mut Ctx, host: Host)`, `host::unset_host(ctx: &mut Ctx)`
  - `host::placed_event(c: &Connection, key: &str, host: &Host, reason: &str) -> Result<()>` writes `placed {machine, reason}`
  - `host::upgrade_runs(c: &Connection) -> Result<usize>`
  - `Ctx.host: Option<Host>`, `Ctx.host_choice: HostChoice`

- [ ] **Step 1: write the failing tests** in `host.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::Ctx;
    use serde_json::json;

    #[test]
    fn set_host_is_the_only_way_to_the_worker_field() {
        let mut ctx = Ctx::default();
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host_choice"], "default");
        set_host(&mut ctx, Host::Worker("desk".into()));
        assert_eq!(ctx.worker.as_deref(), Some("desk"));
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host"], json!({"worker": "desk"}));
        set_host(&mut ctx, Host::Local);
        assert_eq!(ctx.worker, None);
        assert_eq!(serde_json::to_value(&ctx).unwrap()["host"], "local");
        unset_host(&mut ctx);
        assert_eq!((ctx.host.clone(), ctx.worker.clone()), (None, None));
        assert_eq!(Host::parse("local"), Host::Local);
        assert_eq!(Host::parse("desk").name(), "desk");
        assert_eq!(HostChoice::from_on(None), HostChoice::Default);
        assert_eq!(HostChoice::from_on(Some("local")), HostChoice::Explicit(Host::Local));
        let explicit: HostChoice = serde_json::from_value(json!({"explicit": {"worker": "desk"}})).unwrap();
        assert_eq!(explicit, HostChoice::Explicit(Host::Worker("desk".into())));
    }

    #[test]
    fn old_runs_are_upgraded_once_to_an_explicit_host() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.db");
        let conn = crate::db::open(&path).unwrap();
        conn.execute_batch(r#"
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('A-1', 'PLANNING', '{"worker":"desk","repo":"calc"}', 0, 0);
            INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('A-2', 'DONE', '{}', 0, 0);"#).unwrap();
        drop(conn);
        for _ in 0..2 {
            let conn = crate::db::open(&path).unwrap(); // the upgrade runs on open
            let ctx = |k: &str| -> Ctx {
                serde_json::from_str(&conn.query_row("SELECT ctx FROM issues WHERE key = ?1", [k], |r| r.get::<_, String>(0)).unwrap()).unwrap()
            };
            let desk = Host::Worker("desk".into());
            assert_eq!((ctx("A-1").host, ctx("A-1").host_choice), (Some(desk.clone()), HostChoice::Explicit(desk)));
            assert_eq!(ctx("A-1").repo.as_deref(), Some("calc"), "the rest of ctx is kept");
            assert_eq!((ctx("A-2").host, ctx("A-2").host_choice), (Some(Host::Local), HostChoice::Explicit(Host::Local)));
            let placed: u32 = conn.query_row(
                "SELECT COUNT(*) FROM events WHERE kind = 'placed' AND json_extract(json, '$.reason') = 'upgrade'", [], |r| r.get(0)).unwrap();
            assert_eq!(placed, 2, "once per run, not once per open");
        }
    }
}
```

- [ ] **Step 2:** `cargo test -p dat host::` fails to compile (`host` doesn't exist).
- [ ] **Step 3: implement.** `host.rs`:

```rust
//! Which machine a Flow run is on: this one or a LAN worker
//! (docs/superpowers/specs/2026-11-02-run-host-selection-design.md §3).

use crate::flow::Ctx;
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The name that always means this machine; no worker may take it.
pub const LOCAL: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Host {
    Local,
    Worker(String),
}

impl Host {
    /// `local`, or a worker's name, as `--on` and `run_on` take it.
    pub fn parse(s: &str) -> Host {
        if s == LOCAL { Host::Local } else { Host::Worker(s.into()) }
    }

    pub fn name(&self) -> &str {
        match self {
            Host::Local => LOCAL,
            Host::Worker(w) => w,
        }
    }

    pub fn worker(&self) -> Option<&str> {
        match self {
            Host::Local => None,
            Host::Worker(w) => Some(w),
        }
    }
}

/// What whoever started the run asked for. `Default` is resolved once the repo is known.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostChoice {
    Explicit(Host),
    #[default]
    Default,
}

impl HostChoice {
    pub fn from_on(on: Option<&str>) -> HostChoice {
        on.map_or(HostChoice::Default, |s| HostChoice::Explicit(Host::parse(s)))
    }
}

/// Sets the run's machine. The only writer of `ctx.worker`, which executor selection,
/// recovery and the settings checks still read.
pub fn set_host(ctx: &mut Ctx, host: Host) {
    ctx.worker = host.worker().map(String::from);
    ctx.host = Some(host);
}

/// The run's machine is not decided (a `Default` choice whose repo changed before any work).
pub fn unset_host(ctx: &mut Ctx) {
    ctx.worker = None;
    ctx.host = None;
}

pub fn placed_event(c: &Connection, key: &str, host: &Host, reason: &str) -> Result<()> {
    crate::db::event(c, Some(key), None, "placed", &json!({"machine": host.name(), "reason": reason}))
}

/// Runs saved before hosts existed (no `host_choice` in ctx) get the machine they were on,
/// as an explicit choice, so new defaults never move them. Idempotent; one transaction.
pub fn upgrade_runs(c: &Connection) -> Result<usize> {
    let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
    let rows: Vec<(String, String)> = tx
        .prepare("SELECT key, ctx FROM issues WHERE json_type(ctx, '$.host_choice') IS NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (key, raw) in &rows {
        let mut ctx: Ctx = serde_json::from_str(raw)?;
        let host = ctx.worker.clone().map_or(Host::Local, Host::Worker);
        set_host(&mut ctx, host.clone());
        ctx.host_choice = HostChoice::Explicit(host.clone());
        tx.execute("UPDATE issues SET ctx = ?2 WHERE key = ?1", params![key, serde_json::to_string(&ctx)?])?;
        placed_event(&tx, key, &host, "upgrade")?;
    }
    tx.commit()?;
    Ok(rows.len())
}
```

  - `Ctx` (flow.rs): add after `worker`:
    ```rust
    /// The run's machine (spec §3.2); `None` until decided. Set only through `host::set_host`.
    pub host: Option<crate::host::Host>,
    /// What the starter asked for: an explicit machine, or the repo/profile default.
    pub host_choice: crate::host::HostChoice,
    ```
    and reword the `worker` doc: "Written only by `host::set_host`, from `host`."
  - `pin_worker`: replace `ctx.worker = Some(worker.into());` with `crate::host::set_host(&mut ctx, Host::Worker(worker.into())); ctx.host_choice = HostChoice::Explicit(...)`. Task 4 removes the function. Keep its event as it is for now.
  - `db::open`: after the `ALTER TABLE` lines, add `crate::host::upgrade_runs(&conn)?;`.
- [ ] **Step 4:** `cargo test -p dat host::` passes. Then the whole `cargo test -p dat`. Tests that insert a ctx after `db::open` aren't upgraded and keep reading `ctx.worker`, which still works.
- [ ] **Step 5: commit** `feat(flow): record each run's host and upgrade old runs to it`.

### Task 2: `run_on` in the local layer

**Files:**
- Modify: `crates/dat/src/profile.rs` (`Profile`, `Repo`, `load`, tests)

**Interfaces:**
- Consumes: `host::{Host, LOCAL}` (Task 1).
- Produces: `Profile.run_on: Option<String>`, `Repo.run_on: Option<String>`, `Profile::default_host(&self, repo: Option<&str>) -> (Host, &'static str)`. The reason is `"repo default"` or `"profile default"` (also used when nothing is set and the answer is local).

- [ ] **Step 1: failing test** in `profile.rs` tests:

```rust
#[test]
fn run_on_is_personal_and_names_a_machine() {
    use crate::host::Host;
    let tmp = tempfile::tempdir().unwrap();
    let workers = "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\n";
    test_bundle(tmp.path(), &format!("{workers}run_on: desk\n"), "atlas: {vcs: local}\ncalc: {vcs: local}\n");
    let local_repos = tmp.path().join("config/local/t/repos.yaml");
    std::fs::write(&local_repos, "atlas: {run_on: lab}\n").unwrap();
    let p = load(tmp.path(), "t").unwrap();
    assert_eq!(p.default_host(Some("atlas")), (Host::Worker("lab".into()), "repo default"));
    assert_eq!(p.default_host(Some("calc")), (Host::Worker("desk".into()), "profile default"));
    assert_eq!(p.default_host(None), (Host::Worker("desk".into()), "profile default"));
    std::fs::write(&local_repos, "atlas: {run_on: local}\n").unwrap();
    assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("atlas")), (Host::Local, "repo default"));

    // The team layers never name machines.
    let team = tmp.path().join("profiles/t/profile.yaml");
    std::fs::write(&team, "run_on: desk\n").unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/t/profile.yaml: run_on belongs in config/local/t/profile.yaml"), "{e}");
    std::fs::remove_file(&team).unwrap();
    let team_repos = tmp.path().join("profiles/t/repos.yaml");
    std::fs::write(&team_repos, "atlas: {vcs: local, run_on: desk}\ncalc: {vcs: local}\n").unwrap();
    let e = load(tmp.path(), "t").unwrap_err().to_string();
    assert!(e.contains("profiles/t/repos.yaml: atlas.run_on belongs in config/local/t/repos.yaml"), "{e}");
    std::fs::write(&team_repos, "atlas: {vcs: local}\ncalc: {vcs: local}\n").unwrap();

    // Only `local` or a configured worker.
    std::fs::write(&local_repos, "atlas: {run_on: gone}\n").unwrap();
    let e = format!("{:#}", load(tmp.path(), "t").unwrap_err());
    assert!(e.contains("repository atlas") && e.contains("run_on gone") && e.contains("`local`, desk, lab"), "{e}");

    // Nothing set: this machine.
    std::fs::write(&local_repos, "{}\n").unwrap();
    std::fs::write(tmp.path().join("config/local/t/profile.yaml"), workers).unwrap();
    assert_eq!(load(tmp.path(), "t").unwrap().default_host(Some("atlas")), (Host::Local, "profile default"));
}
```

- [ ] **Step 2:** `cargo test -p dat run_on_is_personal` fails (no `default_host`).
- [ ] **Step 3: implement.**
  - `Profile`: `#[serde(default)] pub run_on: Option<String>`, with doc "Where runs go by default: `local` or a worker. Only in config/local/<profile>/profile.yaml." `Repo`: the same field, documented "Overrides the profile's `run_on` for this repository; only in config/local/<profile>/repos.yaml."
  - `load`: in the existing team-layer loop, add `anyhow::ensure!(layer.get("run_on").is_none(), "{file}: run_on belongs in config/local/{name}/profile.yaml");`. Then, before the repos are parsed, refuse the team repos layer:
    ```rust
    let (team_repos, repos) = layered(root, name, "repos.yaml")?;
    if let Some(m) = team_repos.as_mapping() {
        for (repo, v) in m {
            anyhow::ensure!(v.get("run_on").is_none(),
                "profiles/{name}/repos.yaml: {}.run_on belongs in config/local/{name}/repos.yaml", repo.as_str().unwrap_or("?"));
        }
    }
    p.repos = serde_yaml::from_value(repos).context("repos.yaml")?;
    ```
  - Validation after the repos loop, with one helper:
    ```rust
    /// `run_on` names this machine or a configured worker.
    fn check_run_on(workers: &BTreeMap<String, Worker>, v: &str) -> Result<()> {
        anyhow::ensure!(v == crate::host::LOCAL || workers.contains_key(v), "run_on {v}: no such worker; use {}",
            std::iter::once("`local`".to_string()).chain(workers.keys().cloned()).collect::<Vec<_>>().join(", "));
        Ok(())
    }
    ```
    Call it with `.context("profile.yaml")` for `p.run_on` and `.with_context(|| format!("repository {name}"))` for each repo's `run_on`.
  - `impl Profile`:
    ```rust
    /// Where a run with a `Default` choice goes (spec §3.3 step 2): the repo's `run_on`, else
    /// the profile's, else this machine.
    pub fn default_host(&self, repo: Option<&str>) -> (crate::host::Host, &'static str) {
        use crate::host::Host;
        if let Some(v) = repo.and_then(|r| self.repos.get(r)).and_then(|r| r.run_on.as_deref()) {
            return (Host::parse(v), "repo default");
        }
        (self.run_on.as_deref().map_or(Host::Local, Host::parse), "profile default")
    }
    ```
- [ ] **Step 4:** the new test and the rest of `profile::tests` pass (`workers_belong_in_the_local_layer`, `remote_settings_are_personal`).
- [ ] **Step 5: commit** `feat(profile): run_on defaults in the local layer only`.

### Task 3: `local` is reserved; a worker a default names can't be removed

**Files:**
- Modify: `crates/dat/src/profile.rs` (`Worker::check`)
- Modify: `crates/dat/tests/fixtures/workers/cases.json`
- Modify: `app/src/workers.ts` (`checkWorker`)
- Modify: `crates/dat/src/settings.rs` (`workers_save`, tests)

**Interfaces:**
- Consumes: `host::LOCAL` (Task 1), `Repo.run_on`/`Profile.run_on` (Task 2).
- Produces: `settings::run_on_refs(root: &Path, profile: &str, local_profile: &str) -> Result<BTreeMap<String, Vec<String>>>`, which maps each worker name to the places naming it (`"config/local/t/profile.yaml"`, `"config/local/t/repos.yaml: atlas"`). **Plan 2 hook:** the pending-cleanup check (§5.6) goes in the same loop in `workers_save`.

- [ ] **Step 1: failing tests.**
  - `cases.json`: add `{"name": "local", "worker": {"ssh": "mrc@desk", "root": "~/w"}, "error": "is reserved for this machine"}`. Both `worker_validation_cases_shared_with_the_app` and `pnpm check` (`scripts/workers-check.mjs`) now fail.
  - `settings.rs` tests:
    ```rust
    #[test]
    fn a_worker_a_run_on_default_names_stays() {
        let (tmp, conn) = workers_bundle("workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\nrun_on: desk\n");
        let rev = || workers_read(tmp.path()).unwrap()["revision"].clone();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
        assert!(e.contains("worker desk is the run_on default in config/local/t/profile.yaml"), "{e}");
        std::fs::write(tmp.path().join("config/local/t/profile.yaml"), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n").unwrap();
        std::fs::write(tmp.path().join("profiles/t/repos.yaml"), "atlas: {vcs: local}\n").unwrap();
        std::fs::write(tmp.path().join("config/local/t/repos.yaml"), "atlas: {run_on: desk}\n").unwrap();
        let e = workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": []})).unwrap_err().to_string();
        assert!(e.contains("config/local/t/repos.yaml: atlas"), "{e}");
        // A new address is fine: only removal is refused.
        workers_save(tmp.path(), &conn, json!({"profile": "t", "revision": rev(), "workers": [worker_row("desk", "mrc@10.0.0.9", "~/w")]})).unwrap();
    }
    ```
- [ ] **Step 2:** `cargo test -p dat worker_validation_cases a_worker_a_run_on` fails.
- [ ] **Step 3: implement.**
  - `Worker::check`, right after the `valid_id` check:
    `anyhow::ensure!(name != crate::host::LOCAL, "worker name \"local\" is reserved for this machine: rename the worker (and any run_on that names it)");`
    `profile::load` already wraps it as `profile.yaml: workers.local`, which gives the rename hint at load.
  - `workers.ts` `checkWorker`: after the `validId` line, `if (name === "local") return 'worker name "local" is reserved for this machine: rename the worker (and any run_on that names it)';`.
  - `run_on_refs`: parse `local_profile` (the text `workers_save` already read under the lock) for a top-level `run_on`, and `profile::overlay_dir(root, profile).join("repos.yaml")` (missing means empty) for each repo's `run_on`. Values equal to `local` are skipped.
  - `workers_save`: in the loop over old workers, for a name missing from `want`:
    ```rust
    if !want.contains_key(&n) {
        if let Some(refs) = refs.get(&n) {
            bail!("worker {n} is the run_on default in {}: change that first", refs.join(", "));
        }
    }
    ```
    `refs` is computed once, before the loop. Keep the unfinished-runs check as it is.
- [ ] **Step 4:** `cargo test -p dat settings:: profile::` and `cd app && pnpm check` pass.
- [ ] **Step 5: commit** `feat(workers): reserve the name local; keep workers a run_on names`.

### Task 4: one enqueue helper for every new run (step 1 of resolution)

**Files:**
- Modify: `crates/dat/src/flow.rs` (`enqueue`, `enqueue_with_package`, `start_manual`, `start_on`, `pin_worker`, `poll`, tests)
- Modify: `crates/dat/src/review.rs` (`enqueue_review`, `enqueue_review_with_package`, `poll_reviews`)
- Modify: `crates/dat/src/host.rs` (`choose`, `REVIEWS_ON_WORKERS`)
- Modify: `crates/dat/src/main.rs` (the `Start`, `StartChat` and `Review` arms call the new signatures with `HostChoice::from_on(on.as_deref())`, where `on` is still only on `Start`; Task 6 adds the flag elsewhere)

**Interfaces:**
- Consumes: Task 1's `Host`, `HostChoice`, `set_host`, `placed_event`; `check_worker`, `check_run_key` (unchanged).
- Produces:
  - `host::REVIEWS_ON_WORKERS: bool = false`, with the doc "Plan 2 turns it on". It's read by every place that refuses or skips a worker for a review.
  - `host::choose(ctx: &mut Ctx, choice: &HostChoice)` sets `host_choice`, and for `Explicit` also `set_host`.
  - `flow::start_run(root: &Path, profile_name: &str, c: &Connection, choice: &HostChoice, enqueue: impl FnOnce(&Connection) -> Result<String>) -> Result<String>`
  - `flow::enqueue_with_package(c, issue, via, package, instructions, choice: &HostChoice) -> Result<()>`
  - `review::enqueue_review_with_package(c, repo, info, via, package, instructions, choice: &HostChoice) -> Result<String>`
  - `flow::enqueue(c, issue, via)` and `review::enqueue_review(c, repo, info, via)` keep their signatures and pass `&HostChoice::Default`.
  - Removed: `start_manual`, `start_on`, `pin_worker`.

- [ ] **Step 1: failing tests** in `flow.rs` tests. They replace `start_on_enqueues_pins_and_places_together`, `start_on_rechecks_the_worker_under_the_settings_lock` and `a_drained_worker_takes_no_new_runs`, and keep what each one checked:

```rust
fn ctx_of(c: &Connection, key: &str) -> Ctx {
    serde_json::from_str(&c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get::<_, String>(0)).unwrap()).unwrap()
}

fn placed(c: &Connection, key: &str) -> Vec<(String, String)> {
    c.prepare("SELECT json_extract(json, '$.machine'), json_extract(json, '$.reason') FROM events WHERE kind = 'placed' AND team_id = ?1 ORDER BY seq")
        .unwrap().query_map([key], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

#[test]
fn every_new_run_records_its_host_choice() {
    use crate::host::{Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/dat-worker}\n  off: {ssh: mrc@off.lan, root: ~/w, drain: true}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let pkg = || Some(crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false });
    let start = |k: &str, choice: HostChoice| {
        let issue: Issue = serde_json::from_value(json!({"key": k, "summary": "t"})).unwrap();
        start_run(tmp.path(), "t", &conn, &choice, |c| { enqueue_with_package(c, &issue, "manual", pkg(), None, &choice)?; Ok(k.to_string()) })
    };
    start("H-1", HostChoice::Default).unwrap();
    assert_eq!((ctx_of(&conn, "H-1").host, ctx_of(&conn, "H-1").host_choice), (None, HostChoice::Default));
    assert!(placed(&conn, "H-1").is_empty(), "decided once the repo is known");
    start("H-2", HostChoice::Explicit(Host::Local)).unwrap();
    assert_eq!(ctx_of(&conn, "H-2").host, Some(Host::Local));
    start("H-3", HostChoice::Explicit(Host::Worker("desk".into()))).unwrap();
    assert_eq!(ctx_of(&conn, "H-3").worker.as_deref(), Some("desk"));
    assert_eq!(placed(&conn, "H-3"), [("desk".to_string(), "--on".to_string())]);
    let e = start("H-4", HostChoice::Explicit(Host::Worker("lab".into()))).unwrap_err().to_string();
    assert!(e.contains("unknown worker lab"), "{e}");
    let e = start("H-5", HostChoice::Explicit(Host::Worker("off".into()))).unwrap_err().to_string();
    assert!(e.contains("worker off is draining") && e.contains("dat worker drain off --undo"), "{e}");
    let e = start("H.6", HostChoice::Explicit(Host::Worker("desk".into()))).unwrap_err().to_string();
    assert!(e.contains("can't run on worker desk"), "{e}");
    assert!(conn.query_row("SELECT 1 FROM issues WHERE key IN ('H-4','H-5','H.6')", [], |_| Ok(())).is_err(), "a refused start writes nothing");
    // A failed start (already with the team) writes no second placement.
    assert!(start("H-3", HostChoice::Explicit(Host::Worker("desk".into()))).is_err());
    assert_eq!(placed(&conn, "H-3").len(), 1);
    // Reviews stay on this machine in Plan 1.
    let info = crate::vcs::PrInfo { id: 7, state: "OPEN".into(), head: "h".into(), ..Default::default() };
    let desk = HostChoice::Explicit(Host::Worker("desk".into()));
    let e = start_run(tmp.path(), "t", &conn, &desk, |c| crate::review::enqueue_review_with_package(c, "calc", &info, "manual", None, None, &desk))
        .unwrap_err().to_string();
    assert!(e.contains("PR reviews can't run on a worker yet"), "{e}");
    let local = HostChoice::Explicit(Host::Local);
    let key = start_run(tmp.path(), "t", &conn, &local, |c| crate::review::enqueue_review_with_package(c, "calc", &info, "manual", None, None, &local)).unwrap();
    assert_eq!(ctx_of(&conn, &key).host, Some(Host::Local));
}
```

  Keep the two concurrency checks, rewritten for `start_run`:
  - `start_run_waits_for_a_writer_instead_of_failing_busy`: the body of `start_on_enqueues_pins_and_places_together` up to the `COMMIT`, with `start_run(.., &HostChoice::Explicit(Host::Worker("desk".into())), ..)` on a bundle that has `desk`. Assert `DETECTED` and one `placed`.
  - `start_run_rechecks_the_worker_under_the_settings_lock`: the body of `start_on_rechecks_the_worker_under_the_settings_lock`, with `start_run`.
  - `runs_pinned_to_a_worker_use_its_executor`: replace `pin_worker(&conn, "W-1", "desk")` with `start_run` and an explicit `desk`.

- [ ] **Step 2:** `cargo test -p dat every_new_run_records` fails to compile.
- [ ] **Step 3: implement.**
  - `host.rs`:
    ```rust
    /// PR reviews check out on this machine until worker reviews ship (spec §5, Plan 2).
    pub(crate) const REVIEWS_ON_WORKERS: bool = false;
    pub(crate) const REVIEWS_STAY_LOCAL: &str =
        "PR reviews can't run on a worker yet: start it without --on, or with --on local";

    pub fn choose(ctx: &mut Ctx, choice: &HostChoice) {
        ctx.host_choice = choice.clone();
        if let HostChoice::Explicit(h) = choice {
            set_host(ctx, h.clone());
        }
    }
    ```
  - `flow.rs`:
    ```rust
    /// Every new run goes into the queue through here (spec §3.3 step 1). An explicit worker is
    /// checked under the settings lock (the one `dat worker rm` saves under) against a fresh
    /// profile read, and the run is written in one IMMEDIATE transaction, so `dat serve` never
    /// sees it without its machine. A `Default` choice has nothing to check, so no lock.
    pub fn start_run(root: &Path, profile_name: &str, c: &Connection, choice: &HostChoice,
        enqueue: impl FnOnce(&Connection) -> Result<String>) -> Result<String> {
        let worker = match choice { HostChoice::Explicit(Host::Worker(w)) => Some(w.as_str()), _ => None };
        let _lock = match worker {
            Some(w) => {
                let lock = crate::settings::settings_lock(root)?;
                check_worker(&profile::load(root, profile_name)?, w)?;
                Some(lock)
            }
            None => None,
        };
        let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
        let key = enqueue(&tx)?;
        if let Some(w) = worker {
            check_run_key(&key, w)?;
        }
        tx.commit()?;
        Ok(key)
    }
    ```
    `enqueue_with_package(.., choice)`: build `ctx`, call `crate::host::choose(&mut ctx, choice)`, insert as today, and after the `detected` event, `if let HostChoice::Explicit(h) = choice { host::placed_event(c, &issue.key, h, "--on")?; }`. Also `DELETE FROM move_requests` once Task 8 adds that table; there's nothing to delete yet.
  - `review.rs` `enqueue_review_with_package(.., choice)`: first,
    `anyhow::ensure!(crate::host::REVIEWS_ON_WORKERS || !matches!(choice, HostChoice::Explicit(Host::Worker(_))), crate::host::REVIEWS_STAY_LOCAL);`
    then the same `choose` and `placed_event` as above.
  - Every enqueue path goes through `start_run`:
    - `poll` (flow.rs, the `None => ...enqueue(c, &issue, "trigger comment")` arm, which also covers tracker pickup): `self.db(|c| start_run(&self.root, &self.profile.name, c, &HostChoice::Default, |c| { enqueue(c, &issue, "trigger comment")?; Ok(issue.key.clone()) }))?`.
    - `poll_reviews` (review.rs): the same, around `enqueue_review(c, &name, &info, "auto")`.
    - `main.rs` `Start`: `flow::start_run(&root, &profile.name, &conn, &choice, |c| { flow::enqueue_with_package(c, &issue, "manual", Some(selection), instructions, &choice)?; Ok(issue.key.clone()) })?`. Remove the separate `check_worker` call; `start_run` does it. `StartChat` and `Review` do the same with `HostChoice::Default` for now.
  - Delete `start_manual`, `start_on`, `pin_worker`.
- [ ] **Step 4:** `cargo test -p dat` is green.
- [ ] **Step 5: commit** `feat(flow): every enqueue path records the host choice`.

### Task 5: resolve `Default` once the repo is known (step 2)

**Files:**
- Modify: `crates/dat/src/flow.rs` (`handle`, `executor`, `settle_remote`, `triage`, tests)

**Interfaces:**
- Consumes: `Profile::default_host` (Task 2); `set_host`, `unset_host`, `placed_event`, `REVIEWS_ON_WORKERS` (Tasks 1 and 4).
- Produces:
  - `App::run_host(&self, ctx: &Ctx) -> Host`: `ctx.host`, else a legacy `ctx.worker`, else the profile default. Before the repo is known, jobs (the refiner) run here.
  - `App::resolve_host(&self, key: &str, ctx: &mut Ctx) -> Result<()>`: does nothing when the host is set or the repo unknown. Otherwise it sets the host, saves ctx and writes `placed`.
  - `App::executor` and `App::settle_remote` go through `run_host`.

- [ ] **Step 1: failing tests** in `flow.rs`:

```rust
#[tokio::test]
async fn a_default_host_is_resolved_once_the_repo_is_known() {
    use crate::host::{set_host, Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(),
        "workers:\n  desk: {ssh: mrc@desk-pc.lan, root: ~/w}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\nrun_on: desk\n",
        "atlas: {vcs: local}\ncalc: {vcs: local}\n");
    std::fs::write(tmp.path().join("config/local/t/repos.yaml"), "atlas: {run_on: lab}\n").unwrap();
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    // Before the repo is known, jobs run on the profile default; nothing is decided.
    let mut ctx = Ctx::default();
    assert_eq!(app.executor(&ctx).unwrap().worker(), Some("desk"));
    app.resolve_host("K-0", &mut ctx).unwrap();
    assert_eq!(ctx.host, None);
    for (key, repo, want, reason) in [("K-1", "atlas", "lab", "repo default"), ("K-2", "calc", "desk", "profile default")] {
        let mut ctx = Ctx { repo: Some(repo.into()), ..Default::default() };
        app.resolve_host(key, &mut ctx).unwrap();
        assert_eq!((ctx.host.clone(), ctx.worker.as_deref()), (Some(Host::Worker(want.into())), Some(want)));
        app.resolve_host(key, &mut ctx).unwrap(); // once only
        app.db(|c| { assert_eq!(placed(c, key), [(want.to_string(), reason.to_string())]); Ok(()) }).unwrap();
    }
    // An explicit host is never re-resolved.
    let mut ctx = Ctx { repo: Some("atlas".into()), host_choice: HostChoice::Explicit(Host::Local), ..Default::default() };
    set_host(&mut ctx, Host::Local);
    app.resolve_host("K-3", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Local));
    // A review run whose default is a worker stays here, and says why.
    let mut ctx = Ctx { repo: Some("atlas".into()), review: Some(Default::default()), ..Default::default() };
    app.resolve_host("K-4", &mut ctx).unwrap();
    assert_eq!(ctx.host, Some(Host::Local));
    app.db(|c| { assert_eq!(placed(c, "K-4"), [("local".to_string(), "reviews stay local".to_string())]); Ok(()) }).unwrap();
}

#[tokio::test]
async fn the_first_step_of_a_review_places_it() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let info = crate::vcs::PrInfo { id: 7, state: "OPEN".into(), head: "h".into(), ..Default::default() };
    let key = app.db(|c| crate::review::enqueue_review(c, "calc", &info, "test")).unwrap();
    app.step(&key).await.unwrap();
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!((state, ctx.host), (IssueState::ReviewContext, Some(crate::host::Host::Local)));
}
```

  Also extend `untouched_reads_the_synced_commit_on_a_worker`, or add a test next to it: a re-triage onto another repo with a `Default` choice and no work calls `unset_host`, so the next step resolves again.

- [ ] **Step 2:** `cargo test -p dat a_default_host_is_resolved the_first_step_of_a_review` fails.
- [ ] **Step 3: implement.**
  ```rust
  /// The machine this run's jobs use now (spec §3.3): its host, else (a record from before
  /// hosts, in tests) its worker, else, while the repo is unknown, the profile default.
  pub(crate) fn run_host(&self, ctx: &Ctx) -> Host {
      ctx.host.clone()
          .or_else(|| ctx.worker.clone().map(Host::Worker))
          .unwrap_or_else(|| self.profile.default_host(None).0)
  }

  /// Spec §3.3 step 2: a `Default` choice becomes the repo's `run_on`, else the profile's,
  /// else this machine, before the run's first worktree.
  pub(crate) fn resolve_host(&self, key: &str, ctx: &mut Ctx) -> Result<()> {
      // A legacy record with only `worker` (an older binary, a test) keeps that machine.
      if ctx.host.is_some() || ctx.worker.is_some() || ctx.repo.is_none() {
          return Ok(());
      }
      let (mut host, mut reason) = self.profile.default_host(ctx.repo.as_deref());
      if ctx.review.is_some() && host.worker().is_some() && !crate::host::REVIEWS_ON_WORKERS {
          (host, reason) = (Host::Local, "reviews stay local");
      }
      if let Some(w) = host.worker() {
          check_worker(&self.profile, w)?; // Task 7 turns "draining" into a wait
          check_run_key(key, w)?;
      }
      crate::host::set_host(ctx, host.clone());
      self.save_ctx(key, ctx)?;
      self.db(|c| crate::host::placed_event(c, key, &host, reason))
  }
  ```
  - `handle`: the first line becomes `self.resolve_host(key, ctx)?;`, before `settle_remote`.
  - `executor`: `match self.run_host(ctx) { Host::Local => Ok(Arc::new(LocalExecutor::new(..))), Host::Worker(name) => Ok(self.remote(&name)?) }`.
  - `settle_remote`: replace `if ctx.worker.is_none()` with `if self.run_host(ctx).worker().is_none()`. A remote refiner op left by a crash is then followed even before the host is resolved.
  - `WorkerRun::started` (tests): build the ctx with `crate::host::set_host(&mut ctx, Host::Worker("w".into()))` and `host_choice: HostChoice::Explicit(..)` instead of `worker: Some("w")`.
  - `triage`: in the branch that forgets an untouched worktree of the old repo, add `if ctx.host_choice == HostChoice::Default { crate::host::unset_host(ctx); }` after `ctx.synced_sha = None;`.
- [ ] **Step 4:** the new tests and the whole of `cargo test -p dat` pass. The worker tests (`a_worker_run_*`) still construct `Ctx { worker: Some("w") }`; `run_host` honours that.
- [ ] **Step 5: commit** `feat(flow): resolve a run's default host once its repo is known`.

### Task 6: `--on` on every start, `dat hosts`, the Host column

**Files:**
- Modify: `crates/dat/src/main.rs` (`Cmd::Start`, `StartChat`, `Review`, new `Hosts`, `Status`; tests)
- Modify: `crates/dat/src/flow.rs` (`hosts_json`)
- Modify: `docs/MANUAL.md` §8 (new "Choosing the machine" subsection)

**Interfaces:**
- Consumes: `start_run`, `HostChoice::from_on`, `Profile::default_host`, `REVIEWS_ON_WORKERS`.
- Produces:
  - `dat start <key> [--on <host>]`, `dat start-chat --summary … [--on <host>]` and `dat review <repo> <id> [--on <host>]`. `<host>` is `local` or a worker.
  - `dat hosts --json [--repo <name>] [--review]` prints `{"default": {"host", "reason"}, "hosts": [{"name", "drain", "reviews"}]}`, with `local` first.
  - `flow::hosts_json(profile: &Profile, repo: Option<&str>, review: bool) -> serde_json::Value`

- [ ] **Step 1: failing tests.**
  - `main.rs` tests:
    ```rust
    #[test]
    fn every_start_takes_on() {
        for argv in [
            &["dat", "start", "T-1", "--on", "desk"][..],
            &["dat", "start-chat", "--summary", "s", "--on", "local"],
            &["dat", "review", "calc", "7", "--on", "desk"],
        ] {
            Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
        let cli = Cli::try_parse_from(["dat", "hosts", "--json", "--repo", "calc", "--review"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Hosts { json: true, repo: Some(ref r), review: true } if r == "calc"));
    }
    ```
  - `flow.rs` tests:
    ```rust
    #[test]
    fn hosts_lists_this_machine_first_with_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        profile::test_bundle(tmp.path(),
            "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w, drain: true}\n  lab: {ssh: mrc@lab.lan, root: ~/w}\nrun_on: lab\n", "calc: {vcs: local}\n");
        let p = profile::load(tmp.path(), "t").unwrap();
        assert_eq!(hosts_json(&p, None, false), json!({
            "default": {"host": "lab", "reason": "profile default"},
            "hosts": [{"name": "local", "drain": false, "reviews": true},
                      {"name": "desk", "drain": true, "reviews": false},
                      {"name": "lab", "drain": false, "reviews": false}]}));
        assert_eq!(hosts_json(&p, Some("calc"), true)["default"], json!({"host": "local", "reason": "reviews stay local"}));
    }
    ```
- [ ] **Step 2:** `cargo test -p dat every_start_takes_on hosts_lists` fails.
- [ ] **Step 3: implement.**
  - `Start.on` doc: "Run on this machine (`local`) or a LAN worker (`workers:` in config/local/<profile>/profile.yaml). Without it, the repo's or profile's `run_on` applies." Add the same `#[arg(long)] on: Option<String>` to `StartChat` and `Review`.
  - The three arms build `let choice = HostChoice::from_on(on.as_deref());` and pass it to `start_run` and the enqueue function, as in Task 4. Print the placement with a shared helper:
    `fn placement(choice: &HostChoice) -> String`: `""` for `Default`, `" on this machine"` for `Local`, `" on {w}"` for a worker. `start-chat` still prints only the key (the app reads it).
  - `Hosts { #[arg(long)] json: bool, #[arg(long)] repo: Option<String>, #[arg(long)] review: bool }`. With `--json` it prints `hosts_json`; without it, one line per host with ` (default)` and ` (draining)` marks.
  - `hosts_json`: `default` is `profile.default_host(repo)`, with the same review override as `resolve_host`. The `hosts` entries are `local` (`drain: false, reviews: true`) followed by `profile.workers` in name order (`reviews: REVIEWS_ON_WORKERS`).
  - `Status`: select `COALESCE(json_extract(ctx, '$.worker'), CASE WHEN json_type(ctx, '$.host') IS NULL OR json_type(ctx, '$.host') = 'null' THEN '-' ELSE 'local' END)` for the machine column. An undecided run shows `-`.
  - `docs/MANUAL.md` §8, new subsection "Choosing the machine". Show `run_on` in `config/local/<profile>/profile.yaml` and in `repos.yaml`, with the precedence (repo, then profile, then local). Say that the team files refuse it, list the `--on` flags and `dat hosts`, and say that PR reviews stay on this machine for now.
- [ ] **Step 4:** `cargo test -p dat` is green. Manually, `cargo run -p dat -- --root <sandbox> hosts --json` prints the shape above.
- [ ] **Step 5: commit** `feat(cli): --on for start, start-chat and review; dat hosts`.

### Task 7: `WAITING_HOST`

**Files:**
- Modify: `crates/core/src/model.rs` (`IssueState::WaitingHost`)
- Modify: `crates/dat/src/worker/remote.rs` (`RemoteExecutor::probe`)
- Modify: `crates/dat/src/host.rs` (`HostWait`, `HostUnavailable`, `wait_cause`)
- Modify: `crates/dat/src/profile.rs` (`host_wait`)
- Modify: `crates/dat/src/flow.rs` (`Ctx.host_wait`, `step`, `handle`, `settle_remote`, `resolve_host`, new `worker_free`, `check_host`, `waiting_host`, tests)
- Modify: `docs/ARCHITECTURE.md` §3 ("Any state can go to …")

**Interfaces:**
- Consumes: `run_host`, `resolve_host` (Task 5); `worker::{WorkerLost, VersionMismatch}`.
- Produces:
  - `IssueState::WaitingHost`, which serializes as `"WAITING_HOST"`.
  - `RemoteExecutor::probe(&self, limit: Duration) -> Result<()>`
  - `host::HostWait { resume_state: IssueState, wait_started_at: i64, next_probe: i64, why: String }`, stored as `Ctx.host_wait: Option<HostWait>`.
  - `host::HostUnavailable { host: String, why: String }` (an error type)
  - `host::wait_cause(e: &anyhow::Error) -> Option<(String, String)>` returns `(host, why)`.
  - `flow::worker_free(state: IssueState) -> bool`
  - `Profile.host_wait: u64` (minutes, default 15) and `Profile::host_wait_secs(&self) -> i64`
  - Inbox kind `host_wait`, with body `{host, reason, resume_state, waited_secs, can_move, move_blocked, how}`. Answers are `retry` and `stop`. A move goes through Task 8.
  - **Plan 2 hook:** `worker_free` is the "never contact the worker" set of §5.6's `settle_remote` table (`MY_REVIEW`, `REVIEW_WATCH`, `WAITING_HOST`).

- [ ] **Step 1: failing tests.**
  - `flow.rs` (pure):
    ```rust
    #[test]
    fn laptop_only_states_never_need_the_worker() {
        use IssueState::*;
        for s in [MyReview, ReviewWatch, WaitingHost, WaitingQuota, NeedsInfo, PlanReview, LocalReview, Escalated, Done, CiWait, Uat, PrReady, PrMonitor, Detected] {
            assert!(worker_free(s), "{s:?}");
        }
        for s in [Triage, Planning, Chunks, CodeReview, Verify, PrDraft, ReviewContext, ReviewLoop] {
            assert!(!worker_free(s), "{s:?}");
        }
        let lost = anyhow::Error::new(crate::worker::WorkerLost { worker: "w".into(), secs: 900, last: "refused".into() });
        assert_eq!(crate::host::wait_cause(&lost).map(|c| c.0), Some("w".into()));
        let mismatch = anyhow::Error::new(crate::worker::VersionMismatch { worker: "w".into(), theirs: 0 });
        assert!(crate::host::wait_cause(&mismatch).is_none(), "a protocol mismatch escalates at once");
        assert!(crate::host::wait_cause(&anyhow::anyhow!("run key")).is_none());
    }
    ```
  - `flow.rs` worker tests (`WorkerRun`), next to `a_lost_worker_keeps_the_op_and_the_retry_follows_it`:
    ```rust
    #[tokio::test]
    async fn a_probe_answers_within_its_limit() {
        let w = WorkerRun::new().await;
        let app = w.app();
        let r = app.remote("w").unwrap();
        r.probe(std::time::Duration::from_secs(5)).await.unwrap();
        let hidden = w.worker.path().join("hidden.sock");
        std::fs::rename(w.socket(), &hidden).unwrap();
        r.drop_connection();
        let t = std::time::Instant::now();
        assert!(r.probe(std::time::Duration::from_millis(300)).await.is_err());
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "no reconnect loop");
        std::fs::rename(&hidden, w.socket()).unwrap();
        r.probe(std::time::Duration::from_secs(5)).await.unwrap();
    }

    #[tokio::test]
    async fn an_unreachable_worker_makes_the_run_wait_then_resume_where_it_was() {
        let w = WorkerRun::new().await;
        let app = w.app_giving_up_after(300);
        let ctx = w.started(&app).await; // W-1 on w, with a worktree
        app.save("W-1", IssueState::Detected, IssueState::Chunks, Some(IssueState::Planning), &ctx).unwrap();
        let hidden = w.worker.path().join("hidden.sock");
        std::fs::rename(w.socket(), &hidden).unwrap();
        app.remote("w").unwrap().drop_connection();
        app.step("W-1").await.unwrap();
        let (state, _, ctx) = app.load("W-1").unwrap();
        assert_eq!(state, IssueState::WaitingHost);
        let wait = ctx.host_wait.clone().unwrap();
        assert_eq!(wait.resume_state, IssueState::Chunks);
        assert!(ctx.note.unwrap().contains("waiting for w"));
        // Within the minute: no probe, nothing changes.
        app.step("W-1").await.unwrap();
        assert_eq!(app.load("W-1").unwrap().2.host_wait.unwrap().next_probe, wait.next_probe);
        // After host_wait: the Inbox, and no picker (the run has a worktree there).
        let mut ctx = app.load("W-1").unwrap().2;
        ctx.host_wait = Some(crate::host::HostWait { wait_started_at: db::now() - 16 * 60, next_probe: 0, ..wait.clone() });
        app.save_ctx("W-1", &ctx).unwrap();
        app.step("W-1").await.unwrap();
        let ctx = app.load("W-1").unwrap().2;
        let id = ctx.inbox.clone().expect("a host_wait card");
        let (kind, body): (String, String) = app.db(|c| Ok(c.query_row("SELECT kind, body_json FROM inbox WHERE id = ?1", [&id], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!((kind.as_str(), body["can_move"].as_bool(), body["move_blocked"].as_str()), ("host_wait", Some(false), Some("already has work on w")));
        // Retry: a new wait, which resumes exactly CHUNKS (not prev_state PLANNING) once w answers.
        app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json='retry' WHERE id=?1", [&id])?; Ok(()) }).unwrap();
        std::fs::rename(&hidden, w.socket()).unwrap();
        app.step("W-1").await.unwrap();
        let (state, _, ctx) = app.load("W-1").unwrap();
        assert_eq!((state, ctx.host_wait, ctx.inbox), (IssueState::Chunks, None, None));
    }
    ```
  - `flow.rs` (no worker): `a_draining_default_waits_without_a_host`. Use a bundle with `run_on: desk` and `desk` draining, and a run with `repo: calc` and choice `Default` in `PLANNING`. One `step` gives `WAITING_HOST`, `ctx.host == None` and a `why` that contains `draining`. Then set `ctx.host_wait.next_probe = 0` and make the profile not draining (rebuild `App` from a reloaded profile, as a settings reload does). One more `step` gives `PLANNING` with `host == Some(Worker("desk"))`.
  - Answer `stop` on the card, and the run goes to `DONE`. Assert it in the same draining test.
- [ ] **Step 2:** `cargo test -p dat laptop_only a_probe an_unreachable a_draining_default` fails.
- [ ] **Step 3: implement.**
  - `model.rs`: add `WaitingHost` after `WaitingQuota`, with the doc "The run's machine can't be reached or takes no new runs (run host spec §3.5)." Fix every exhaustive `match` the compiler flags.
  - `remote.rs`:
    ```rust
    /// One handshake within `limit`, outside `conn`'s reconnect loop (run host spec §3.5). A
    /// live connection answers at once; a new one is kept for the next call. Never waits for
    /// another caller's reconnect: that one reports for itself.
    pub async fn probe(&self, limit: Duration) -> Result<()> {
        if self.live_conn().is_some() {
            return Ok(());
        }
        let _one = self.connecting.try_lock().map_err(|_| anyhow::anyhow!("worker {}: reconnecting", self.name))?;
        let c = tokio::time::timeout(limit, self.open()).await
            .map_err(|_| anyhow::anyhow!("worker {}: no handshake within {} s", self.name, limit.as_secs()))??;
        *self.lost_since.lock().unwrap() = None;
        *self.current.lock().unwrap() = Some(c.clone());
        self.resend_pending_cancels(&c);
        Ok(())
    }
    ```
  - `host.rs`:
    ```rust
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct HostWait {
        /// The state the run left; a resumed wait goes back to exactly this one.
        pub resume_state: dat_core::model::IssueState,
        pub wait_started_at: i64,
        pub next_probe: i64,
        pub why: String,
    }

    /// The run's machine takes no new runs, or didn't answer the probe: the run waits.
    #[derive(Debug)]
    pub struct HostUnavailable { pub host: String, pub why: String }
    impl std::fmt::Display for HostUnavailable {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result { write!(f, "{}: {}", self.host, self.why) }
    }
    impl std::error::Error for HostUnavailable {}

    /// `(host, why)` when `e` means "wait for the machine" rather than "escalate".
    pub fn wait_cause(e: &anyhow::Error) -> Option<(String, String)> {
        if let Some(u) = e.downcast_ref::<HostUnavailable>() {
            return Some((u.host.clone(), u.why.clone()));
        }
        e.downcast_ref::<crate::worker::WorkerLost>().map(|l| (l.worker.clone(), l.to_string()))
    }
    ```
  - `Profile`: `#[serde(default = "fifteen")] pub host_wait: u64` (minutes before a waiting run goes to the Inbox), and `pub fn host_wait_secs(&self) -> i64 { self.host_wait as i64 * 60 }`.
  - `flow.rs`:
    - Constants `PROBE_LIMIT: Duration = 10 s` and `PROBE_EVERY: i64 = 60`.
    - `worker_free(state)`: `matches!(state, Detected | NeedsInfo | PlanReview | LocalReview | Escalated | WaitingQuota | WaitingHost | Done | CiWait | Uat | PrReady | PrMonitor | MyReview | ReviewWatch)`. `settle_remote`'s `waiting` becomes `worker_free(state)`.
    - `resolve_host`: replace `check_worker(&self.profile, w)?` with a drain check that returns `HostUnavailable { host: w, why: "draining: it takes no new runs" }` and leaves the host unset. An unknown worker still fails `check_worker`, which can't happen after a successful load.
    - `check_host(&self, state, ctx) -> Result<()>`: for `!worker_free(state)` with `run_host(ctx)` on a worker, call `self.remote(w)?.probe(PROBE_LIMIT).await.map_err(|e| HostUnavailable { host: w.into(), why: format!("{e:#}") })?`.
    - `handle`:
      ```rust
      if state == WaitingHost {
          return self.waiting_host(key, ctx).await;
      }
      self.resolve_host(key, ctx)?;
      self.check_host(state, ctx).await?;
      self.settle_remote(key, state, ctx).await?;
      ```
      Add `WaitingHost` to the closed-PR check list (`ReviewLoop | MyReview | WaitingQuota | Escalated`) and to the "waiting states remain usable" list. Add the match arm `WaitingHost => unreachable!()`, or fold it into the early return.
    - `step`, a new error arm before the generic escalation:
      ```rust
      Err(e) if crate::host::wait_cause(&e).is_some() => {
          let (host, why) = crate::host::wait_cause(&e).unwrap();
          let now = db::now();
          ctx.host_wait = Some(HostWait { resume_state: state, wait_started_at: now, next_probe: now + PROBE_EVERY, why: why.clone() });
          ctx.note = Some(format!("waiting for {host}: {why}"));
          self.save(key, state, IssueState::WaitingHost, Some(state), &ctx)
      }
      ```
    - `waiting_host(&self, key, ctx) -> Result<IssueState>`:
      1. Take `ctx.host_wait` (missing means error "WAITING_HOST without its wait").
      2. If `ctx.inbox` is set and unanswered, stay; the Inbox has it. `stop` means `host_wait = None` and `Done`. Any other answer (`retry`) means `inbox = None` and a new wait: `wait_started_at = now`, `next_probe = now`.
      3. If `now < next_probe`, stay.
      4. Probe. With `ctx.host` and `ctx.worker` both unset, call `resolve_host`. Otherwise use `run_host(ctx)`: `Local` is always OK, and a worker gets `remote(w)?.probe(PROBE_LIMIT)`.
      5. On OK: `host_wait = None`, `note = None`, return `resume_state`.
      6. On error: set `why`, `next_probe = now + PROBE_EVERY`. If `now - wait_started_at >= profile.host_wait_secs()` and there's no card yet, `ctx.inbox = Some(inbox_add(key, "host_wait", "{key}: {host} isn't answering", body))`. The body has `can_move = has_work(ctx).is_none()` and `move_blocked = has_work(ctx).map(|h| format!("already has work on {h}"))`. `has_work` arrives in Task 8; until then, inline `ctx.worktree.is_some().then(|| self.run_host(ctx).name().to_string())`. Stay.
    - `ctx.host_wait` is cleared by `enqueue_*` (a fresh `Ctx`), so a re-run never inherits a wait.
  - `docs/ARCHITECTURE.md` §3: "Any state can go to `ESCALATED` …, `WAITING_QUOTA` (see §8) or `WAITING_HOST` (the run's worker isn't answering, or takes no new runs; run host spec §3.5). All three resume to the state they left; `WAITING_HOST` resumes exactly that state, and goes to the Inbox after `host_wait` minutes."
- [ ] **Step 4:** `cargo test -p dat` is green, including the existing `a_lost_worker_keeps_the_op_and_the_retry_follows_it` (it calls `agent` directly, not `step`).
- [ ] **Step 5: commit** `feat(flow): WAITING_HOST while a run's worker is unreachable`.

### Task 8: `move_requests` and `dat move`

**Files:**
- Modify: `crates/core/src/schema.rs` (`move_requests`)
- Modify: `crates/dat/src/db.rs` (`request_move`)
- Modify: `crates/dat/src/flow.rs` (`Ctx.worktree_intent`, `ensure_worktree`, `triage`, `enqueue_with_package`, `step`, `waiting_host`, new `has_work`, `move_run`, `apply_move`, tests)
- Modify: `crates/dat/src/review.rs` (`enqueue_review_with_package` clears `move_requests`)
- Modify: `crates/dat/src/main.rs` (`Cmd::Move`)

**Interfaces:**
- Consumes: `set_host`, `HostChoice`, `REVIEWS_ON_WORKERS`, `check_worker`, `check_run_key`, `worker_free`, `HostWait`.
- Produces:
  - The table `move_requests (key TEXT PRIMARY KEY, host TEXT NOT NULL, requested_at INTEGER NOT NULL)`.
  - `Ctx.worktree_intent: Option<Host>`: set before `prepare_worktree` is sent, and cleared when the result is certain.
  - `flow::has_work(ctx: &Ctx) -> Option<String>`: the host name when a worktree exists or its creation is in flight.
  - `db::request_move(c: &Connection, key: &str, host: &str) -> Result<()>`
  - `flow::move_run(root: &Path, profile_name: &str, c: &Connection, key: &str, on: &str) -> Result<()>`
  - `App::apply_move(&self, key: &str, state: IssueState, ctx: &mut Ctx) -> Result<()>`
  - `dat move <key> --on <host>`
  - Events `moved {from, to}` and `move_refused {to, reason}`.
  - **Plan 2 hook:** the review pass's `prepare_worktree` (§5.2 step 5) sets `worktree_intent` the same way.

- [ ] **Step 1: failing tests** in `flow.rs`:

```rust
#[tokio::test]
async fn a_move_is_applied_between_steps() {
    use crate::host::{Host, HostChoice};
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\nrun_on: desk\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let issue: Issue = serde_json::from_value(json!({"key": "M-1", "summary": "t"})).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    // Waiting for my answer, a refiner op on desk left by a crash.
    let mut ctx = app.load("M-1").unwrap().2;
    ctx.inbox = Some(app.inbox_add("M-1", "needs_info", "q", json!({})).unwrap());
    ctx.remote_op = Some(RemoteOp { op: "op1".into(), job: "M-1-refiner-x".into(), role: "refiner".into(), ..Default::default() });
    app.save("M-1", IssueState::Detected, IssueState::NeedsInfo, None, &ctx).unwrap();
    app.db(|c| move_run(tmp.path(), "t", c, "M-1", "local")).unwrap();
    app.step("M-1").await.unwrap();
    let (state, _, ctx) = app.load("M-1").unwrap();
    assert_eq!(state, IssueState::NeedsInfo, "a move doesn't change state");
    assert_eq!((ctx.host, ctx.host_choice, ctx.remote_op.is_none()), (Some(Host::Local), HostChoice::Explicit(Host::Local), true));
    app.db(|c| {
        let moved: String = c.query_row("SELECT json FROM events WHERE kind = 'moved'", [], |r| r.get(0))?;
        assert_eq!(serde_json::from_str::<Value>(&moved)?, json!({"from": "desk", "to": "local"}));
        let err: String = c.query_row("SELECT json_extract(json, '$.error') FROM events WHERE kind = 'job_finished' AND job_id = 'M-1-refiner-x'", [], |r| r.get(0))?;
        assert_eq!(err, "moved to local");
        assert_eq!(c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get::<_, u32>(0))?, 0);
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn a_run_with_work_on_its_host_stays_there() {
    use crate::host::Host;
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "workers:\n  desk: {ssh: mrc@desk.lan, root: ~/w}\n", "calc: {vcs: local}\n");
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let issue: Issue = serde_json::from_value(json!({"key": "M-2", "summary": "t"})).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let mut ctx = app.load("M-2").unwrap().2;
    crate::host::set_host(&mut ctx, Host::Worker("desk".into()));
    ctx.worktree_intent = Some(Host::Worker("desk".into())); // prepare_worktree sent, result unknown
    ctx.inbox = Some(app.inbox_add("M-2", "needs_info", "q", json!({})).unwrap());
    app.save("M-2", IssueState::Detected, IssueState::NeedsInfo, None, &ctx).unwrap();
    let e = app.db(|c| move_run(tmp.path(), "t", c, "M-2", "local")).unwrap_err().to_string();
    assert!(e.contains("M-2 already has work on desk"), "{e}");
    // A request that got in before the intent was stored is refused when applied.
    app.db(|c| { c.execute("INSERT INTO move_requests (key, host, requested_at) VALUES ('M-2', 'local', 0)", [])?; Ok(()) }).unwrap();
    app.step("M-2").await.unwrap();
    let ctx = app.load("M-2").unwrap().2;
    assert_eq!(ctx.host, Some(Host::Worker("desk".into())));
    assert!(ctx.note.unwrap().contains("already has work on desk"));
    app.db(|c| {
        assert_eq!(c.query_row("SELECT COUNT(*) FROM move_requests", [], |r| r.get::<_, u32>(0))?, 0);
        assert_eq!(c.query_row("SELECT COUNT(*) FROM events WHERE kind = 'move_refused'", [], |r| r.get::<_, u32>(0))?, 1);
        Ok(())
    }).unwrap();
    // Done runs and unknown hosts are refused at once.
    let e = app.db(|c| move_run(tmp.path(), "t", c, "M-2", "lab")).unwrap_err().to_string();
    assert!(e.contains("unknown worker lab"), "{e}");
}
```

  Add one more test, `a_move_ends_a_host_wait`. A run in `WAITING_HOST` (no worktree, host `desk`, a `host_wait` card open) gets `move_run(.., "local")`. One `step` applies the move, which resets the wait (`next_probe = 0`) and closes the card. The next `step` resumes `resume_state` (local needs no probe).

  In the `WorkerRun` tests, add `a_lost_prepare_counts_as_work`. Hide the socket with `app_giving_up_after(300)`. `ensure_worktree` fails with `WorkerLost`, and the saved ctx has `worktree_intent == Some(Worker("w"))`. After the socket is restored, `ensure_worktree` succeeds, `worktree` is set and `worktree_intent` is `None`. Check also that `started()` (a clean prepare) leaves `worktree_intent == None`.

  In `main.rs` tests: `Cli::try_parse_from(["dat", "move", "T-1", "--on", "local"])` gives `Cmd::Move { key: "T-1", on: "local" }`, and parsing without `--on` is an error.

- [ ] **Step 2:** `cargo test -p dat a_move a_run_with_work a_lost_prepare` fails.
- [ ] **Step 3: implement.**
  - `schema.rs`: `CREATE TABLE IF NOT EXISTS move_requests (key TEXT PRIMARY KEY, host TEXT NOT NULL, requested_at INTEGER NOT NULL);` after `stop_requests`.
  - `flow.rs`:
    ```rust
    /// The machine a run already has work on (a worktree, or one being made), where it must
    /// stay (spec §3.6).
    pub fn has_work(ctx: &Ctx) -> Option<String> {
        ctx.worktree_intent.as_ref().map(|h| h.name().to_string())
            .or_else(|| ctx.worktree.as_ref().map(|_| ctx.host.as_ref().map_or(crate::host::LOCAL, |h| h.name()).to_string()))
    }
    ```
    - `db::request_move(c, key, host)`: read state and ctx. Refuse `DONE` ("{key} is done"). If `flow::has_work` returns a host, refuse with "{key} already has work on {h}". Otherwise `INSERT OR REPLACE INTO move_requests (key, host, requested_at)`.
    - `move_run(root, profile_name, c, key, on)`: `let host = Host::parse(on);`. For a worker: take the settings lock, `check_worker(&profile::load(..)?, w)?` and `check_run_key(key, w)?`. Refuse a worker for a review run (`json_type(ctx, '$.review') = 'object'`) with `REVIEWS_STAY_LOCAL` unless `REVIEWS_ON_WORKERS`. Then `db::request_move` in an IMMEDIATE transaction.
    - `apply_move(key, state, ctx)`. It's called in `step` right after `ctx.note = None;`, before reviews are taken:
      1. `SELECT host FROM move_requests WHERE key = ?1`. Return if there's none.
      2. `let to = Host::parse(&row);`. A refusal is any of these: `has_work(ctx)` ("already has work on {h}"), a worker failing `check_worker`/`check_run_key`, or a review run on a worker. On refusal, set `ctx.note`, write `move_refused {to, reason}`, delete the row, save ctx and return.
      3. If `ctx.remote_op.take()` gives `r`: on the old host's executor (`self.executor(ctx)?`, before `set_host`), call `exec.cancel(&r.op).await` (never waits; deferred until reconnect), then `exec.ack(&r.op)` (a missing seq file is fine). When `r.outcome.is_none()`, write `job_finished {role, error: "moved to {to}"}` for `r.job`.
      4. `self.settled.lock().unwrap().remove(key); ctx.synced_sha = None;`
      5. `let from = self.run_host(ctx).name().to_string(); set_host(ctx, to.clone()); ctx.host_choice = HostChoice::Explicit(to.clone());`
      6. If `state == WaitingHost`, reset the wait (`wait_started_at = now`, `next_probe = 0`), close the `host_wait` card (`UPDATE inbox SET state='closed' WHERE id = ?`), and set `ctx.inbox = None`.
      7. In one `self.db` closure: update ctx, `DELETE FROM move_requests WHERE key`, and write `moved {from, to}`.
    - `ensure_worktree`: before `exec.prepare_worktree`, set `ctx.worktree_intent = Some(self.run_host(ctx)); self.save_ctx(key, ctx)?;`. On `Ok`, clear it with the existing `save_ctx`. On `Err(e)`, if `crate::worker::settled_err(&e)` (a definite answer), clear the intent and save, then return `e`. `WorkerLost` keeps it.
    - `triage`'s forget branch: `ctx.worktree_intent = None;` too.
    - `enqueue_with_package` and `review::enqueue_review_with_package`: `DELETE FROM move_requests WHERE key=?1` next to the `stop_requests` delete. `step_cancellable` also deletes the run's `move_requests` row when it stops a run.
    - `waiting_host`'s card body now uses `has_work`.
  - `main.rs`: `/// Move a run to another machine before it has a worktree there. Move { key: String, #[arg(long)] on: String }`. It calls `flow::move_run(&root, &profile.name, &conn, &key, &on)?` and prints "Move of {key} to {on} requested; `dat serve` applies it between steps".
- [ ] **Step 4:** `cargo test -p dat` is green.
- [ ] **Step 5: commit** `feat(flow): move a run to another machine before it has a worktree`.

### Task 9: the host in the app's API, on desktop and phone

**Files:**
- Modify: `crates/api/src/cli.rs` (`start_review`, `start_ticket`, `start_chat`, new `hosts`, `move_run`, tests)
- Modify: `app/src-tauri/src/desktop.rs` (`start_ticket`, `start_chat`)
- Modify: `app/src-tauri/src/commands.rs` (`remote_commands!`: `start_review` gains `host`; new `hosts`, `move_run`)
- Modify: `crates/remote/src/lib.rs` (`REMOTE_COMMANDS`)
- Modify: `crates/remote/src/server/dispatch.rs` (`start_review`, `hosts`, `move_run`, tests)

**Interfaces:**
- Consumes: the CLI from Tasks 6 and 8.
- Produces (`dat_api::Host`; `host` is `None` or `""` for Default):
  - `start_ticket(key, package, subagents, instructions, host: Option<String>)`
  - `start_chat(summary, conversation, package, subagents, instructions, host: Option<String>) -> Result<String, String>`
  - `start_review(repo, id, package, subagents, claude, codex, instructions, host: Option<String>)`
  - `hosts(repo: Option<String>, review: Option<bool>) -> Result<Value, String>` (the `dat hosts --json` shape)
  - `move_run(key: String, host: String) -> Result<(), String>`
  - Tauri and phone command names: `start_ticket`, `start_chat`, `start_review` (each with an optional `host`), `hosts`, `move_run`.

- [ ] **Step 1: failing tests.**
  - `cli.rs` `start_ticket_passes_its_options`: add `host` to every call. Blank and `None` add nothing. Add `t.host.start_ticket("T-1".into(), None, None, None, Some("desk".into()))` expecting `["start", "--package=team", "--on=desk", "--", "T-1"]`, and the same for `start_review` (`--on=local` before `--`) and `start_chat` (`--on=desk` after `--instructions`). New lines:
    ```rust
    t.host.hosts(Some("calc".into()), Some(true)).await.unwrap_err(); // the fake prints nothing
    assert_eq!(t.argv(), ["hosts", "--json", "--review", "--repo=calc"]);
    t.host.move_run("--help".into(), "local".into()).await.unwrap();
    assert_eq!(t.argv(), ["move", "--on=local", "--", "--help"]);
    ```
    Add `option_like_values_stay_data`: `start_ticket(.., Some("--help".into()))` gives `--on=--help`.
  - `dispatch.rs` tests: a `fake_dat` asserting `review --package=team --on=local -- calc 7` for `dispatch(host, "start_review", json!({"repo": "calc", "id": 7, "host": "local"}))`. The same call without `"host"` still gives no `--on`, which is the old-phone case. Add `move_run` giving `move --on=desk -- T-1`.
  - `commands.rs` `the_shared_commands_are_the_remote_ones_but_log_ui_error` fails until both lists have `hosts` and `move_run`.
- [ ] **Step 2:** `cargo test -p dat-api -p dat-remote -p dat-app` fails.
- [ ] **Step 3: implement.**
  - `cli.rs`: `fn on_arg(host: Option<String>) -> Option<String> { host.filter(|h| !h.trim().is_empty()).map(|h| format!("--on={h}")) }`, extended into each start's args before `--`. `hosts` uses `self.dat_json(["hosts", "--json"] + ["--review"] if review + [format!("--repo={r}")] if repo)`. `move_run` uses `self.dat(["move", on_arg(Some(host)), "--", key])`.
  - `desktop.rs`: add `host: Option<String>` to `start_ticket` and `start_chat`, and pass it through.
  - `commands.rs` `remote_commands!`: `start_review(..., instructions: Option<String>, host: Option<String>);`, `hosts(repo: Option<String>, review: Option<bool>);`, `move_run(key: String, host: String);`.
  - `REMOTE_COMMANDS`: add `"hosts"` and `"move_run"` after `"start_review"`. In `dispatch.rs`, `start_review` gets `arg(&args, "host")?`; a missing key deserializes as `None`. Add `"hosts" => json(host.hosts(arg(&args, "repo")?, arg(&args, "review")?).await?)` and a `"move_run"` arm that returns `Value::Null`.
- [ ] **Step 4:** `cargo test -p dat-api -p dat-remote -p dat-app` and `cargo clippy --workspace` pass.
- [ ] **Step 5: commit** `feat(api): host choice and moves for the app and the phone`.

### Task 10: Host dropdowns, the `host_wait` card, Move in the run detail

**Files:**
- Modify: `app/src/Packages.tsx` (`Selection.host`, new `HostSelect`, `StartButton` gains `repo?` and renders it)
- Modify: `app/src/Reviews.tsx` (pass `repo={r.repo}` to `StartButton`)
- Modify: `app/src/App.tsx` (the inbox card, kind `host_wait`)
- Modify: `app/src/IssueDetail.tsx` (Host fact, Move control)
- Modify: `app/src/Workflows.tsx` (`ANY` and its sentence)
- Modify: `app/src/styles.css` (only if the new controls need spacing; reuse `.package-select` and `.actions`)

**Interfaces:**
- Consumes: `hosts`, `move_run`, and `start_*` with `host` (Task 9). `Tickets.tsx` and `Chat.tsx` already spread `...selection` into `start_ticket`/`start_chat`, so they send `host` unchanged.
- Produces: `export interface HostRow { name: string; drain: boolean; reviews: boolean }`, `export interface Hosts { default: { host: string; reason: string }; hosts: HostRow[] }`, `export function HostSelect({ capability, repo, value, onChange, disabled })`, `export function useHosts(repo?: string, review?: boolean)`.

- [ ] **Step 1: Host dropdown.** In `Packages.tsx`:
  - `Selection` gains `host?: string`, and `EMPTY.host = ""`. `""` means Default, and an empty value sends no `--on`.
  - `useHosts(repo, review)` calls `invoke<Hosts>("hosts", { repo: repo ?? null, review: !!review })` with an error state, like `usePackages`.
  - `HostSelect` renders `<label>Host <select>`. The first option is `value=""` with label `Default (${default.host})`, and `title={default.reason}`. The other options come from `hosts`: `local` is labelled "This machine (local)". A worker with `drain` is disabled and labelled "desk (draining)". A worker with `!reviews` under `capability === "review"` is disabled and labelled "desk (reviews run here for now)". A `hosts` error shows `<div className="error">Hosts: …</div>` and keeps Default selectable.
  - `StartButton` takes `repo?: string` and renders `<HostSelect capability={capability} repo={repo} …/>` under `PackageSelect`. The selection, and with it `host`, already goes to `onStart`.
  - Hide the dropdown when only `local` exists (no workers): one option has nothing to choose from.
- [ ] **Step 2: Reviews.** `Reviews.tsx` passes `repo={r.repo}` to its `StartButton`. Tickets and chat have no repo before triage, so their default shows the profile default.
- [ ] **Step 3: `host_wait` card** in `App.tsx`'s inbox card:
  - No textarea and no Send for `host_wait`: add it to the `item.kind !== "pr_ready" && …` conditions.
  - Actions: **Retry** (`send("retry")`) and **Stop** (`send("stop")`). With `b.can_move`, show `<HostSelect capability="ticket" …/>` (its Default entry hidden: a move needs a machine) and a **Move** button that calls `invoke("move_run", { key: item.issue, host })`, then `onDone()`. Otherwise show `<span className="muted">{b.move_blocked}</span>`.
  - `{b.reason && <pre>…</pre>}` already shows the cause. Add `<p className="muted small">Waiting {Math.round(b.waited_secs / 60)} min for {b.host}; resumes {b.resume_state}.</p>`.
- [ ] **Step 4: run detail** (`IssueDetail.tsx`):
  - In `facts`, after Repo: `<dt>Host</dt><dd>{ctx.host ? hostName(ctx.host) : <span className="muted">default, not decided yet</span>}{ctx.host_choice === "default" ? "" : " · chosen"}</dd>`, where `hostName = (h) => h === "local" ? "this machine" : h.worker`.
  - While `d.state !== "DONE"` and the run has no work (`!ctx.worktree && !ctx.worktree_intent`): a small Move control (the `HostSelect` without Default, plus a **Move** button) that calls `move_run`. Errors go to a `role="alert"` div, as `stopError` does. With work, show `<span className="muted">stays on {name}: it has a worktree there</span>`.
  - `d.state === "WAITING_HOST"` gets the existing state badge (`s-waiting_host`); add a colour next to `s-waiting_quota` in `styles.css` if one exists.
- [ ] **Step 5: Workflows.** `ANY = ["ESCALATED", "WAITING_QUOTA", "WAITING_HOST"]`. The sentence reads: "… or <b>WAITING_HOST</b> (its worker isn't answering)".
- [ ] **Step 6: verify.** Run `cd app && pnpm check && pnpm build` (`tsc`), and `pnpm build:mobile` for the phone bundle. Then the `dat-ui-screenshot` skill takes four screenshots: the start dialog with two workers (one draining), the Reviews start dialog with workers disabled, a `host_wait` card with and without the picker, and the run detail Host row.
- [ ] **Step 7: commit** `feat(app): choose the host when starting a run; move or retry a waiting one`.

---

## Hooks left for Plans 2 and 3

- `host::REVIEWS_ON_WORKERS` (`false`) is the one switch Plan 2 flips. Every refusal and fallback reads it: `enqueue_review_with_package`, `resolve_host`, `move_run`, `apply_move` and `hosts_json` (`reviews`).
- `flow::worker_free` is §5.6's "never contact the worker" set. Plan 2's state table for `settle_remote` builds on it.
- `Ctx.worktree_intent`: Plan 2's detached `prepare_worktree` for a review pass sets and clears it the same way `ensure_worktree` does.
- `settings::workers_save`: the removal loop is where Plan 2 adds "or it has pending cleanup" from the `cleanup` table.
- `Profile::default_host` and `Host::parse` are where Plan 3 adds `run_on: any|workers`. Plan 1 doesn't reserve those names.
- Roles with MCP still refuse workers (`flow.rs`, "role {role} uses MCP servers"). A refiner with prefetch on a profile-default worker escalates until Plan 3a.

## Open questions / decisions taken

1. **`dat run move` → `dat move <key> --on <host>`.** `dat run <role>` already exists (it runs one agent job, and its positional `role` would swallow `move`). The spec's command is renamed rather than adding a subcommand under it.
2. **PR reviews stay on this machine in Plan 1.** `review_context` checks out on the laptop until Plan 2, so a worker host would break the run. Explicit `--on <worker>` for reviews (and moves) is refused with a clear message. A worker default resolves to local with the `placed` reason `reviews stay local`, which is recorded, not silent. The app disables workers in the Reviews dialog.
3. **Draining only blocks placement.** §3.5 lists "unreachable or draining" as wait triggers, but also says runs already placed on a draining worker keep going. So draining refuses explicit choices and moves at once, and turns a `Default` resolution into `WAITING_HOST` with no host set. Placed runs never wait for draining.
4. **After `host_wait`, the run stays in `WAITING_HOST`** with an Inbox card (kind `host_wait`) instead of going to `ESCALATED`. That way Retry can resume exactly `resume_state` without touching `waiting_for_me`'s generic-predecessor logic. Probing pauses while the card is open. Retry starts a new wait, which resumes once the worker answers.
5. **A probe before each step that needs the worker.** Without one, a down worker would only be noticed after `conn`'s 15-minute retry inside a call, and that wait would add to `host_wait`. A live connection answers at once, so the probe costs nothing in the normal case. A `WorkerLost` from inside a call still enters `WAITING_HOST`.
6. **"Workflows" has no start button** on `main`: `Workflows.tsx` only lists packages and draws the state diagram. The Host dropdown goes into the shared `StartButton` (My tickets, Reviews, chat "Build & PR"), and Workflows only gets the new state.
7. **`run_on` in a team layer is a load error**, like `workers:` and `remote:` today, not a silent ignore. A teammate's commit fails loudly with "belongs in config/local/…", instead of an "unknown worker" error that would be hard to place.
8. **The upgrade runs in `db::open`** for every row without `host_choice`, `DONE` rows included (they can be resumed by requested changes). It's idempotent, so `dat` CLI calls and `dat serve` can all run it.
9. **The settings lock is taken only for an explicit worker.** A `Default` or `local` choice has nothing that `dat worker rm` could invalidate, so poll paths don't contend for the lock every 5 minutes. The IMMEDIATE transaction applies to every path.
10. **`run_host` falls back on a legacy `ctx.worker`** when `host` is unset. This covers records written after `db::open` by tests or by an older binary running alongside.
11. **Re-triage onto another repo** with a `Default` choice and no work unsets the host, so the new repo's default applies. An explicit choice is kept.
12. **`host_wait` is minutes** in `profile.yaml` (default 15), and any layer may set it: it names no machine.
13. **Moving away from a pending remote op cancels it** (deferred cancel, never waiting) instead of settling it. A move is typically requested because the old worker is unreachable, and settling would block on it. A refiner job is cheap to redo.
14. **The phone gets `hosts` and `move_run`**, so the shared Inbox card and start dialog work there too. Old phones keep working, since `host` is optional everywhere.
15. **Not reserved:** `any` and `workers` (Plan 3's possible `run_on` values) stay valid worker names for now. Plan 3 has to reserve them, with a rename hint like `local`'s.
