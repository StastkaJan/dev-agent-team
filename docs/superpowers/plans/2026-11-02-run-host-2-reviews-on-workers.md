# Run host selection, Plan 2: reviews on workers — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A PR review, and the self-review of an issue run, run on whichever machine the run is placed on (this laptop or a LAN worker). Payloads larger than the worker RPC's 4 MiB line travel as checked blobs.

**Architecture:**
- **Blobs.** The worker RPC gets blobs (`blob_put`, `blob_get`, and results over 1 MiB stored as `{"$blob": …}`) and protocol version 2. A large `JobSpec.input` goes up first, and a large `GitOut` comes back as a blob.
- **Review passes.** A PR review pass is pinned on the laptop first: `git::fetch_pr` writes `refs/dat/<key>/<gen>/{head,base,since}` and records a pending `Pass`. Then the run's machine syncs those commits and makes a detached checkout at the pinned head, and the pass becomes the current one.
- **Diffs.** Every PR diff (team loop, light review, posting anchors, the app's Code review pane) comes from the laptop through `review_snapshot`, built from the pinned SHAs. No diff is read from the worker.
- **Self-review.** It reads head, diff and changed files through the run's executor (`GitOp::ChangedFiles`).
- **Cleanup.** A finished review leaves a row in a `cleanup` table, in the same transaction as its end state. A loop forgets the checkout and drops the refs. A reused key finishes its old cleanup before the new checkout is made.

**Tech Stack:** Rust (tokio, rusqlite, serde, `sha2` 0.11 already in `Cargo.lock` via `dat-relay`), React/TS (`app/src`), `crates/api`, `crates/core`, bash for the e2e script.

**Spec:** `docs/superpowers/specs/2026-11-02-run-host-selection-design.md`: §4 and §5, delivery row "Plan 2" in §8, tests in §9. §6 (MCP) is Plan 3. Plan 1's plan, `docs/superpowers/plans/2026-11-02-run-host-1-choosing-the-host.md`, explains `Host`, `set_host`, `WAITING_HOST`, `worktree_intent` and `move_requests`, which this plan builds on (see "Hooks left for Plans 2 and 3" there).

## Global Constraints

- **Lock order.** The settings lock comes before `App::db`, never the other way: no `settings_lock` call inside a `self.db(|c| …)` closure.
- **Transactions.** Every read-then-write SQLite transaction is IMMEDIATE (`rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)`, or `flow::write_tx` once #24 is in). A plain `unchecked_transaction` that SELECTs and then writes is a bug: it fails with `SQLITE_BUSY_SNAPSHOT` under WAL.
- **Host writes.** They go only through `host::set_host`, with their event in the same transaction. This plan writes no new host.
- **Worker ops.** Each is recorded with its worker (`RemoteOp.worker`); nothing here changes that.
- **One worktree per run, on `ctx.host`.** Worker runs never get a laptop worktree. PR diffs are read on the laptop from pinned commits only.
- **Blobs.** At most 256 MiB each. Op arguments and results above 1 MiB travel as blobs. Credentials never go into blob names, metadata or op results.
- **Protocol.** `proto::VERSION` becomes 2, once, in Task 1. Tasks 2 and 4 add to version 2 before any release (see Open questions 1).
- **Pass refs.** `refs/dat/<key>/<gen>/head`, `/base` and `/since` (only when `since` exists). `gen` never repeats for a key, across reuses.
- **PR-review roles are never writable** (`code_reviewer`, `gap_hunter`, `verifier`, `codex_reviewer`).
- **Laptop-only states never contact the worker:** `MY_REVIEW`, `REVIEW_WATCH`, `WAITING_HOST` and `DONE`. Posting and the Code review pane work with the worker gone.
- **Issue runs keep their worktree at `DONE`.** Automatic cleanup is for PR reviews only.
- **Commands:** `cargo test -p dat`, `cargo test -p dat-api -p dat-core -p dat-remote -p dat-app`, `cargo clippy --workspace` (no new warnings), `cd app && pnpm check && pnpm build`.
- **Commits:** conventional style, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. No pushes from executors.

## Sequencing with PR #24 (`fix/review-stale-head`)

PR #24 (stacked on `fix/review-submissions`; final local head a832ef3 in the worktree `review-posting-fixes`) changes `review.rs` posting:
- `post_review` takes the submission's `head`, refuses stale submissions (`refuse_stale`) and calls `vcs.post_comment(…, &r.head, …)` and `set_review(…, &r.head, …)`;
- `Review.carried` and `Review.verdict_set`;
- `draft_ready` computes the anchors of carried comments from `git::diff(&Self::wt(ctx)?, &r.merge_base, false)`;
- `flow::write_tx` and `write_state`, and `finish_review` closes a submission and saves the state in one transaction;
- `crates/api/src/review.rs` gets `Review.head` (the PR head the pane shows).

**Order.** Tasks 1 and 2 don't touch posting. Before starting **Task 3**:
1. If #24 (and the PR it is stacked on) is merged, rebase `feat/run-host-reviews` onto `main`. Rebase `feat/run-host-selection` first if Plan 1 merged in the meantime.
2. If it isn't merged, go on. Whoever rebases later applies the resolutions below; each is mechanical.

**Conflict resolutions, written so Plan 2 is compatible with #24's per-head posting:**
- **Diff reads.** Every `git::diff(&Self::wt(ctx)?, &r.merge_base, false)` in `review.rs` becomes `Self::snapshot(ctx)?.full.diff`. That covers #24's `draft_ready` carried anchors and `post_review` anchors. The anchors stay the full PR diff of the **current** pass, as in #24.
- **Heads.** `r.head` keeps its meaning: the **current** (activated) pass's head. A pending pass never changes `r.head`, so a submission made in the app before activation names the old head, and #24's `post_review` refuses it as stale and carries its comments. Pass activation (Task 5) must not touch `carried` or `verdict_set`.
- **Cleanup intent.** Task 8 puts it into `App::save` on this branch. After the rebase it moves into #24's `write_state`, so `finish_review` (which can save `DONE` when `review_closed` fires during posting) writes it too. The transaction is #24's `write_tx`.
- **`crates/api/src/review.rs`.** Both add `head: Option<String>` with the same meaning (`ctx.review.head` for PR reviews, `None` otherwise). Keep one copy. Task 7's `scope`, `since` and `checkpoint` are new fields beside it.
- **Transaction helper.** After the rebase, replace the inline `Transaction::new_unchecked(c, Immediate)` calls added here with `write_tx(c)`.

## File structure

| File | Change |
|---|---|
| `crates/dat/Cargo.toml` | `sha2 = "0.11.1"` (already locked through `dat-relay`). |
| `crates/dat/src/worker/proto.rs` | `VERSION = 2`; `BLOB_INLINE_MAX`, `BLOB_MAX`, `BlobRef`, `sha256_hex`, `blob_result`, `as_blob_result`. |
| `crates/dat/src/worker/blobs.rs` (new) | The worker's blob store: `Incoming` (streamed, digest-checked), `take`, `sweep`. |
| `crates/dat/src/worker/mod.rs` | `pub mod blobs;` |
| `crates/dat/src/worker/ops.rs` | `OpStore::blob_path`; `write_atomic_bytes`. |
| `crates/dat/src/worker/daemon.rs` | `blob_put`, `blob_get` ops; results over 1 MiB spilled; `agent_job` reads `input_blob`; `GitOp::ChangedFiles` check; detached `prepare_worktree`; blob sweep. |
| `crates/dat/src/worker/remote.rs` | `put_blob`, `get_blob`, `inline`; `agent_job` uploads a large input. |
| `crates/dat/src/worker/testing.rs` | `FakeExecutor`: big diff and input echo; `ScriptedExecutor`: reviewer, verifier output and Read lines, `agent.txt` only for writable roles. |
| `crates/dat/src/executor.rs` | `JobSpec.input_blob`; `GitOp::ChangedFiles`, `GitOut::Files`, `dyn Executor::changed_files`; `WorktreeSpec.detached`. |
| `crates/dat/src/git.rs` | `changed_files_refs`, `PrPins`, `fetch_pr`, `prepare_detached`, `drop_review_refs`; `checkout_pr` deleted. |
| `crates/dat/src/review_snapshot.rs` (new) | `Snapshot`, `Part`, `take`. |
| `crates/dat/src/main.rs` | `mod review_snapshot;`; the `dat review --on` refusal goes. |
| `crates/dat/src/review.rs` | `Pass`, `Review.gen`, `Review.pending`; `review_context` in pending passes; snapshot reads; `self_review` through the executor; inputs get `revisions`. |
| `crates/dat/src/flow.rs` | `Ctx.source`; `settle_remote` review rows; `drop_stale_op`; `prepare_review_checkout`; writable guard; `save` writes the cleanup intent; cleanup loop and `finish_cleanups`. |
| `crates/dat/src/host.rs` | `REVIEWS_ON_WORKERS`, `REVIEWS_STAY_LOCAL` and `check_review_host` deleted; `default_for` loses the review override. |
| `crates/dat/src/config.rs` | `load_agents` refuses writable PR-review roles. |
| `crates/dat/src/db.rs`, `crates/core/src/schema.rs` | `cleanup` table; `db::Cleanup`, `add_cleanup`, `due_cleanups`, `last_review_gen`. |
| `crates/dat/src/settings.rs` | `workers_save` refuses removing a worker, or changing its root, while it has pending cleanup. |
| `crates/core/src/git.rs` | `range_diff_cmd` (hardened `git diff base...head` in a checkout or bare repo). |
| `crates/api/src/review.rs` | PR reviews from `ctx.source` and the pinned pass; worker issue runs from `synced_sha`; `scope`, `head`, `since`, `checkpoint`. |
| `app/src/ReviewView.tsx`, `app/src/hosts.ts` | The scope label; workers allowed for reviews. |
| `prompts/code_reviewer.md`, `prompts/gap_hunter.md`, `prompts/verifier.md`, `packages/opus-light/review.md` | One line about `revisions` and shallow history (§5.7). |
| `scripts/worker-review-loopback-e2e.sh` (new) | The PR review track on a loopback worker. |
| `.claude/skills/dat-sandbox-e2e/SKILL.md`, `docs/MANUAL.md`, `docs/ARCHITECTURE.md` | Reviews on workers, blobs, cleanup. |

Line numbers are from this branch at 9da4d28. Find code by name, not by line.

---

### Task 1: blob transfer and protocol version 2

**Files:**
- Modify: `crates/dat/Cargo.toml`, `crates/dat/src/worker/proto.rs`, `crates/dat/src/worker/mod.rs`, `crates/dat/src/worker/ops.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/worker/remote.rs`, `crates/dat/src/worker/testing.rs`, `crates/dat/src/executor.rs`
- Create: `crates/dat/src/worker/blobs.rs`

**Interfaces:**
- Produces:
  - `proto::VERSION: u32 = 2`, `proto::BLOB_INLINE_MAX: usize = 1 << 20`, `proto::BLOB_MAX: u64 = 256 << 20`
  - `proto::BlobRef { id: String, size: u64, sha256: String }` (serde; `BlobRef::of(id, &[u8])`, `BlobRef::check(&self) -> Result<()>`)
  - `proto::sha256_hex(&[u8]) -> String`, `proto::blob_result(&BlobRef) -> Value` (`{"$blob": ref}`), `proto::as_blob_result(&Value) -> Option<BlobRef>`
  - `blobs::Incoming::{create(root, &BlobRef, owner) -> Result<Incoming>, write(&mut self, &[u8]) -> Result<()>, finish(self) -> Result<()>}`, `blobs::take(root, &BlobRef, owner) -> Result<Vec<u8>>`, `blobs::sweep(root, now: i64)`
  - `OpStore::blob_path(&self, id) -> Result<PathBuf>` (`<op dir>/result.blob`)
  - Daemon ops `blob_put` (args: a `BlobRef`; emits `{"blob":"send"}`; result `{"blob": id}`) and `blob_get` (args `{"op": <op id>}`; chunks on the op's id; result `{"size": n}`)
  - `RemoteExecutor::put_blob(&self, Arc<Vec<u8>>) -> Result<BlobRef>`, `RemoteExecutor::get_blob(&self, &BlobRef) -> Result<Vec<u8>>`
  - `JobSpec.input_blob: Option<proto::BlobRef>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`)
  - `testing::BIG_DIFF_BASE: &str` (40 × `b`): `FakeExecutor`'s `Diff` with that base returns 5 MiB

- [ ] **Step 1: write the failing tests.**

In `proto.rs` tests:

```rust
#[test]
fn blob_refs_check_their_fields() {
    let r = BlobRef::of("b1", b"hello");
    assert_eq!(r.sha256, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
    r.check().unwrap();
    assert!(BlobRef { size: BLOB_MAX + 1, ..r.clone() }.check().is_err(), "over 256 MiB");
    assert!(BlobRef { id: "../x".into(), ..r.clone() }.check().is_err(), "ids are plain names");
    assert!(BlobRef { sha256: "ABC".into(), ..r.clone() }.check().is_err(), "64 lowercase hex digits");
    let v = blob_result(&r);
    assert_eq!(as_blob_result(&v), Some(r));
    assert_eq!(as_blob_result(&json!({"$blob": 1, "other": 2})), None, "only the exact wrapper is a blob");
    assert_eq!(VERSION, 2);
}
```

In the new `blobs.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::proto::BlobRef;

    #[test]
    fn a_blob_is_taken_once_by_its_owner_with_its_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b1", b"payload");
        let mut inc = Incoming::create(tmp.path(), &r, "laptop-a").unwrap();
        inc.write(b"pay").unwrap();
        inc.write(b"load").unwrap();
        inc.finish().unwrap();
        assert!(take(tmp.path(), &r, "laptop-b").unwrap_err().to_string().contains("not yours"));
        assert_eq!(take(tmp.path(), &r, "laptop-a").unwrap(), b"payload");
        assert!(take(tmp.path(), &r, "laptop-a").is_err(), "taken once");
    }

    #[test]
    fn a_wrong_digest_or_size_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef { sha256: "0".repeat(64), ..BlobRef::of("b2", b"abc") };
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"abc").unwrap();
        assert!(inc.finish().unwrap_err().to_string().contains("digest"));
        let r = BlobRef::of("b3", b"abc");
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        assert!(inc.write(b"abcd").is_err(), "more than declared");
        drop(inc);
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"ab").unwrap();
        drop(inc); // a dropped connection: the op is aborted mid-upload
        assert_eq!(std::fs::read_dir(dir(tmp.path())).unwrap().count(), 0, "no part, no blob");
    }

    #[test]
    fn sweep_drops_hour_old_blobs_and_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let r = BlobRef::of("b4", b"x");
        let mut inc = Incoming::create(tmp.path(), &r, "l").unwrap();
        inc.write(b"x").unwrap();
        inc.finish().unwrap();
        sweep(tmp.path(), crate::db::now() + 30);
        assert!(dir(tmp.path()).join("b4").exists(), "fresh");
        sweep(tmp.path(), crate::db::now() + 3601);
        assert_eq!(std::fs::read_dir(dir(tmp.path())).unwrap().count(), 0);
    }
}
```

In `daemon.rs` tests (raw protocol client, as `box_files_take_exactly_the_manifest` does):

```rust
#[tokio::test]
async fn blob_put_checks_the_digest_and_a_dropped_session_leaves_no_part() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let mut c = Client::hello(&sock).await;
    let bad = crate::worker::proto::BlobRef { sha256: "0".repeat(64), ..crate::worker::proto::BlobRef::of("blob1", b"abc") };
    c.send(&start("p1", "blob_put", serde_json::to_value(&bad).unwrap())).await;
    files_asked_for(&mut c, "p1", "blob").await;
    c.send(&Msg::chunk("p1", 0, b"abc")).await;
    c.send(&Msg::chunk_eof("p1", 1)).await;
    let (_, res) = c.follow_to_end("p1").await;
    assert!(res.unwrap_err().contains("digest"));
    // A second upload stops halfway when its connection drops.
    let good = crate::worker::proto::BlobRef::of("blob2", b"abcdef");
    let mut c2 = Client::hello(&sock).await;
    c2.send(&start("p2", "blob_put", serde_json::to_value(&good).unwrap())).await;
    files_asked_for(&mut c2, "p2", "blob").await;
    c2.send(&Msg::chunk("p2", 0, b"abc")).await;
    drop(c2);
    let blobs = tmp.path().join("data/worker/blobs");
    for _ in 0..100 {
        if std::fs::read_dir(&blobs).map_or(0, |d| d.count()) == 0 { break; }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(std::fs::read_dir(&blobs).map_or(0, |d| d.count()), 0, "nothing is left of either upload");
    let mut c3 = Client::hello(&sock).await;
    let huge = crate::worker::proto::BlobRef { size: crate::worker::proto::BLOB_MAX + 1, ..good };
    assert!(c3.run("p3", "blob_put", serde_json::to_value(&huge).unwrap()).await.unwrap_err().contains("256 MiB"));
}
```

`files_asked_for(c, id, key)` is `files_asked` generalised: it waits for the op's event `{key: "send"}`. Rename the existing helper and update its callers.

In `remote.rs` tests:

```rust
#[tokio::test]
async fn a_job_input_over_the_line_cap_goes_up_as_a_blob() {
    let (laptop, worker, _d, r) = pair().await;
    let mut spec = job(&lines(1), 0);
    spec.input["pad"] = json!("x".repeat(5 << 20));
    let exec: &dyn Executor = &r;
    let out = exec.agent_job(spec, "op-big", &mut |_, _| {}, Arc::new(|_, _| {})).await.unwrap();
    assert_eq!(out.output.unwrap()["pad_len"], json!(5 << 20), "the worker's job saw the whole input");
    assert_eq!(std::fs::read_dir(worker.path().join("data/worker/blobs")).unwrap().count(), 0, "consumed");
    drop(laptop);
}

#[tokio::test]
async fn a_git_result_over_the_line_cap_comes_back_as_a_blob() {
    let (_laptop, worker, _d, r) = pair().await;
    let wt = worker.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let exec: &dyn Executor = &r;
    let diff = exec.diff(&wt, crate::worker::testing::BIG_DIFF_BASE, false).await.unwrap();
    assert_eq!(diff.len(), 5 << 20);
    assert!(diff.bytes().all(|b| b == b'x'));
}
```

- [ ] **Step 2: run them.** `cargo test -p dat blob` fails to compile (no `BlobRef`, no `blobs`).

- [ ] **Step 3: proto.** Add `sha2 = "0.11.1"` to `[dependencies]` in `crates/dat/Cargo.toml`. In `proto.rs`:

```rust
/// Protocol version; laptop and worker must match. 2: blobs (`blob_put`, `blob_get`, results
/// over `BLOB_INLINE_MAX` as `{"$blob": …}`), `GitOp::ChangedFiles`, detached `prepare_worktree`.
pub const VERSION: u32 = 2;
/// Op arguments and results above this many bytes of JSON travel as blobs (spec §4).
pub const BLOB_INLINE_MAX: usize = 1 << 20;
/// Largest blob either way.
pub const BLOB_MAX: u64 = 256 << 20;

/// A blob: its name on the worker, length and SHA-256. Never a credential: ids are random.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub id: String,
    pub size: u64,
    pub sha256: String,
}

impl BlobRef {
    pub fn of(id: &str, bytes: &[u8]) -> BlobRef {
        BlobRef { id: id.into(), size: bytes.len() as u64, sha256: sha256_hex(bytes) }
    }

    pub fn check(&self) -> Result<()> {
        ensure!(crate::worker::ops::valid_id(&self.id), "blob: invalid id {:?}", self.id);
        ensure!(self.size <= BLOB_MAX, "blob of {} bytes is over the 256 MiB limit", self.size);
        ensure!(self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "blob: sha256 must be 64 lowercase hex digits");
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn blob_result(r: &BlobRef) -> Value {
    json!({"$blob": r})
}

/// The blob a `{"$blob": …}` result stands for; any other value is a plain result.
pub fn as_blob_result(v: &Value) -> Option<BlobRef> {
    let o = v.as_object().filter(|o| o.len() == 1)?;
    serde_json::from_value(o.get("$blob")?.clone()).ok()
}
```

Update `messages_match_the_wire_format`: the `Hello` line keeps `"version":1`, because it tests encoding, not the constant.

- [ ] **Step 4: the worker's blob store** (`crates/dat/src/worker/blobs.rs`, plus `pub mod blobs;` in `worker/mod.rs`):

```rust
//! Blobs a laptop uploads to this worker (spec §4): `data/worker/blobs/<id>` and `<id>.meta`
//! (`{owner, size, sha256}`), `<id>.part` while it arrives. A result too large for one RPC line
//! is stored in its op's dir instead (`OpStore::blob_path`) and goes with the op.

use crate::worker::proto::BlobRef;
use anyhow::{anyhow, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

/// A finished blob nobody took, or a part nobody finished, goes after this long.
const STALE_SECS: i64 = 3600;

pub fn dir(root: &Path) -> PathBuf {
    root.join("data/worker/blobs")
}

/// A blob arriving: streamed to `<id>.part` (0600), counted and hashed. Dropped unfinished, the
/// part goes: a dropped connection or a stalled laptop leaves nothing.
pub struct Incoming {
    want: BlobRef,
    owner: String,
    part: PathBuf,
    file: std::fs::File,
    hasher: Sha256,
    got: u64,
    done: bool,
}

impl Incoming {
    pub fn create(root: &Path, want: &BlobRef, owner: &str) -> Result<Incoming> {
        want.check()?;
        let d = dir(root);
        std::fs::create_dir_all(&d)?;
        let part = d.join(format!("{}.part", want.id));
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&part)
            .with_context(|| format!("blob {}: already arriving or present", want.id))?;
        Ok(Incoming { want: want.clone(), owner: owner.into(), part, file, hasher: Sha256::new(), got: 0, done: false })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.got += bytes.len() as u64;
        ensure!(self.got <= self.want.size, "blob {}: more than the declared {} bytes", self.want.id, self.want.size);
        self.hasher.update(bytes);
        self.file.write_all(bytes)?;
        Ok(())
    }

    /// Complete and digest-checked: renamed into place with its meta.
    pub fn finish(mut self) -> Result<()> {
        ensure!(self.got == self.want.size, "blob {}: {} of {} bytes", self.want.id, self.got, self.want.size);
        let digest: String = std::mem::take(&mut self.hasher).finalize().iter().map(|b| format!("{b:02x}")).collect();
        ensure!(digest == self.want.sha256, "blob {}: digest mismatch", self.want.id);
        self.file.sync_all()?;
        let d = self.part.parent().expect("in the blob dir").to_path_buf();
        let meta = serde_json::json!({"owner": self.owner, "size": self.want.size, "sha256": self.want.sha256});
        crate::worker::ops::write_atomic(&d.join(format!("{}.meta", self.want.id)), &meta.to_string())?;
        std::fs::rename(&self.part, d.join(&self.want.id))?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

/// Blob `r`'s bytes for `owner`, checked again, then deleted: a job input is read once.
pub fn take(root: &Path, r: &BlobRef, owner: &str) -> Result<Vec<u8>> {
    r.check()?;
    let d = dir(root);
    let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.join(format!("{}.meta", r.id)))
        .map_err(|_| anyhow!("blob {}: not on this worker (expired or never finished)", r.id))?)?;
    ensure!(meta["owner"] == owner, "blob {}: not yours", r.id);
    let bytes = std::fs::read(d.join(&r.id))?;
    ensure!(bytes.len() as u64 == r.size && crate::worker::proto::sha256_hex(&bytes) == r.sha256, "blob {}: digest mismatch", r.id);
    let _ = std::fs::remove_file(d.join(&r.id));
    let _ = std::fs::remove_file(d.join(format!("{}.meta", r.id)));
    Ok(bytes)
}

/// Hourly, and at daemon start with `now = i64::MAX`: parts and unclaimed blobs older than an hour.
pub fn sweep(root: &Path, now: i64) {
    let Ok(rd) = std::fs::read_dir(dir(root)) else { return };
    for e in rd.flatten() {
        let old = e.metadata().ok().and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|t| now.saturating_sub(t.as_secs() as i64) > STALE_SECS);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}
```

In `ops.rs`:

```rust
/// A result too large for one RPC line, stored with its op (deleted with the op dir).
pub fn blob_path(&self, id: &str) -> Result<PathBuf> {
    Ok(self.path(id)?.join("result.blob"))
}
```

- [ ] **Step 5: the daemon.**
  - **Generalise `receive_upload`** into `receive_chunks(&self, id, owner, total, ask, what, deadline: Duration, sink: &mut (dyn FnMut(&[u8]) -> Result<()> + Send)) -> Result<()>`, same loop. `box_files` passes a `Vec` sink and `FILES_DEADLINE`, and keeps its `files_slots` permit as before.
  - **Add `const BLOB_DEADLINE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 600 })`**, plus a `blob_slots: Arc<Semaphore>` of 4 on `Daemon`. Blobs stream to disk, so they don't share the 8 MiB-in-RAM `files_slots`.
  - **New arms in `run_op`:**

```rust
"blob_put" => {
    let r: crate::worker::proto::BlobRef = args(&op, a)?;
    r.check()?;
    ensure!(super::ops::valid_id(&id), "invalid tunnel id {id:?}");
    let _slot = tokio::time::timeout(FILES_WAIT, self.blob_slots.clone().acquire_owned()).await
        .map_err(|_| anyhow!("blob: 4 uploads at once already on this worker; try again later"))??;
    let mut inc = super::blobs::Incoming::create(&self.root, &r, &owner.client)?;
    self.receive_chunks(&id, &owner, r.size, json!({"blob": "send"}), "blob", BLOB_DEADLINE, &mut |b| inc.write(b)).await?;
    inc.finish()?;
    json!({"blob": r.id})
}
"blob_get" => {
    #[derive(Deserialize)]
    struct GetArgs { op: String }
    let g: GetArgs = args(&op, a)?;
    let path = self.ops.blob_path(&g.op)?;
    let file = tokio::fs::File::open(&path).await.map_err(|_| anyhow!("op {} has no stored result blob", g.op))?;
    let size = file.metadata().await?.len();
    tunnel::pump_out(id.clone(), file, owner.tx.clone()).await;
    json!({"size": size})
}
```

  - **`agent_job` arm of `run_op`**, after the spec is parsed and before `self.agent_job`:

```rust
let mut spec = spec;
if let Some(r) = spec.input_blob.take() {
    ensure!(spec.input.is_null(), "agent_job: input and input_blob both given");
    spec.input = serde_json::from_slice(&super::blobs::take(&self.root, &r, &owner.client)?)
        .map_err(|_| anyhow!("agent_job: input blob is not JSON"))?;
}
```

  - **Spill large results.** In `start`, in the spawned task, before `ops.finish`:

```rust
let result = match result {
    Ok(v) => this.spill(&task_id, v),
    e => e,
};
```

```rust
/// A result over `BLOB_INLINE_MAX` goes to the op's `result.blob`; the op's result names it.
fn spill(&self, id: &str, v: Value) -> OpResult {
    let bytes = serde_json::to_vec(&v).map_err(|e| e.to_string())?;
    if bytes.len() <= proto::BLOB_INLINE_MAX {
        return Ok(v);
    }
    if bytes.len() as u64 > proto::BLOB_MAX {
        return Err(format!("the result of {} bytes is over the 256 MiB limit", bytes.len()));
    }
    let path = self.ops.blob_path(id).map_err(|e| format!("{e:#}"))?;
    std::fs::write(&path, &bytes).map_err(|e| format!("storing the result: {e}"))?;
    Ok(proto::blob_result(&proto::BlobRef::of(id, &bytes)))
}
```

  - **Sweep.** `serve` calls `super::blobs::sweep(root, i64::MAX)` once at start (a crashed daemon's parts), and `run`'s hourly loop calls `super::blobs::sweep(root, crate::db::now())`.

- [ ] **Step 6: the laptop.** In `executor.rs`, add to `JobSpec`:

```rust
/// Worker runs: the input, uploaded first because it's over `BLOB_INLINE_MAX`; `input` is null.
#[serde(default, skip_serializing_if = "Option::is_none")]
pub input_blob: Option<crate::worker::proto::BlobRef>,
```

Fill `input_blob: None` everywhere a `JobSpec` is built (`flow.rs` `agent_job`, `testing::fake_job`). In `remote.rs`:

```rust
/// `v`, or the value a `{"$blob": …}` result stands for, fetched and checked.
async fn inline(&self, v: Value) -> Result<Value> {
    match proto::as_blob_result(&v) {
        None => Ok(v),
        Some(r) => Ok(serde_json::from_slice(&self.get_blob(&r).await?)?),
    }
}

/// Uploads `data` as a new blob (three attempts, each a new blob id); its ref.
pub async fn put_blob(&self, data: Arc<Vec<u8>>) -> Result<proto::BlobRef> {
    ensure!(data.len() as u64 <= proto::BLOB_MAX, "worker {}: {} bytes is over the 256 MiB blob limit", self.name, data.len());
    let mut last = None;
    for _ in 0..3 {
        let r = proto::BlobRef::of(&runner::random_key()?, &data);
        let op = runner::random_key()?;
        let mut sender = AbortOnDrop(None);
        let res = self.call_once(&op, "blob_put", &serde_json::to_value(&r)?, |conn, ev| {
            if let Some(e) = ev.get("tunnel_error") {
                return Err(Transient(format!("worker {}: the blob tunnel failed: {}", self.name, e["error"].as_str().unwrap_or_default())).into());
            }
            if ev["blob"] == "send" {
                ensure!(sender.0.is_none(), "worker {}: asked for the blob twice", self.name);
                let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                sender.0 = Some(tokio::spawn(async move {
                    let mut seq = 0;
                    for piece in data.chunks(FILES_CHUNK) {
                        if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() { return; }
                        seq += 1;
                    }
                    let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                }).abort_handle());
            }
            Ok(())
        }).await;
        drop(sender);
        match res {
            Ok(_) => return Ok(r),
            Err(e) if e.downcast_ref::<Transient>().is_none() => return Err(e),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("three attempts").context(format!("worker {}: uploading a blob failed three times", self.name)))
}

/// A stored result blob, through a tunnel named by a new op; size and digest checked.
pub async fn get_blob(&self, r: &proto::BlobRef) -> Result<Vec<u8>> {
    r.check()?;
    let mut last = None;
    for _ in 0..3 {
        let conn = self.conn().await?;
        let id = runner::random_key()?;
        let (tx, mut rx) = mpsc::channel(TUNNEL_CAP);
        conn.tunnels.lock().unwrap().insert(id.clone(), tx);
        let size = r.size;
        let collect = async move {
            let mut out = Vec::new();
            while let Some(Some(b)) = rx.recv().await {
                ensure!((out.len() + b.len()) as u64 <= size, "more bytes than the blob's {size}");
                out.extend_from_slice(&b);
            }
            Ok::<_, anyhow::Error>(out)
        };
        let mut gate = SeqGate::new(0);
        let run = self.call_on(&conn, &id, "blob_get", &json!({"op": r.id}), &mut gate, None, &mut |_, _| Ok(None));
        let (bytes, verdict) = tokio::join!(tokio::time::timeout(Duration::from_secs(600), collect), run);
        conn.close_tunnel(&id);
        match (verdict?, bytes) {
            (Some(Verdict::Ok(_)), Ok(Ok(b))) if b.len() as u64 == r.size && proto::sha256_hex(&b) == r.sha256 => return Ok(b),
            (Some(Verdict::Err(e)), _) => return Err(remote_error(&self.name, &e)),
            (None, _) => { conn.kill(); last = Some(anyhow::anyhow!("worker {}: the connection dropped during blob_get", self.name)); }
            _ => last = Some(anyhow::anyhow!("worker {}: blob {} arrived incomplete or changed", self.name, r.id)),
        }
    }
    Err(last.expect("three attempts"))
}
```

Then:
- **`call_inner`:** the verdict paths become `return self.inline(self.verdict(v)?).await;` (both the stored-result early return and the fresh one).
- **`call_once`:** same change.
- **`follow_job`'s early return:** `serde_json::from_value(self.inline(self.verdict(v)?).await?)`.
- **`agent_job`**, before `let args = serde_json::to_value(&spec)?;`:

```rust
let input = serde_json::to_vec(&spec.input)?;
if input.len() > proto::BLOB_INLINE_MAX {
    // Uploaded before the op starts: the job starts only with a complete, checked input. A retry
    // before launch uploads again (a new op); a resume after launch never does (the op is known).
    spec.input_blob = Some(self.put_blob(Arc::new(input)).await?);
    spec.input = Value::Null;
}
```

- [ ] **Step 7: the test doubles** (`testing.rs`):

```rust
/// `FakeExecutor`'s `Diff` from this base returns 5 MiB, over the RPC line cap.
pub(crate) const BIG_DIFF_BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
```

- In `FakeExecutor::git`: `GitOp::Diff { base, .. } if base == BIG_DIFF_BASE => GitOut::Text("x".repeat(5 << 20)),` before the generic `Diff` arm.
- In `FakeExecutor::agent_job`, after `let mut output = …`: `if let Some(p) = spec.input["pad"].as_str() { output["pad_len"] = json!(p.len()); }`.

- [ ] **Step 8: run** `cargo test -p dat worker::` and `cargo test -p dat blob`. Expected: all pass, the existing worker tests included (they all negotiate version 2 now).

- [ ] **Step 9: commit** `feat(worker): blobs for job inputs and results over 1 MiB; protocol 2`.

---

### Task 2: `GitOp::ChangedFiles`; self-review through the run's executor

**Files:**
- Modify: `crates/dat/src/executor.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/worker/testing.rs`, `crates/dat/src/review.rs` (`self_review`), `crates/dat/src/flow.rs` (tests: `WorkerRun` helpers)

**Interfaces:**
- Consumes: Task 1's blob results (a large `Diff` comes back through `get_blob`).
- Produces:
  - `GitOp::ChangedFiles { base: String }` and `GitOut::Files(Vec<String>)`
  - `impl dyn Executor { pub async fn changed_files(&self, wt: &Path, base: &str) -> Result<Vec<String>> }`
  - `testing::SCRIPTED_FINDINGS: &str = "scripted-findings"` (a file in the worker root that makes `ScriptedExecutor`'s reviewers report one `major` finding and its verifier keep it)
  - `WorkerRun::app` registers `code_reviewer`, `gap_hunter` and `verifier` (`mode: ro`) with prompt and schema files in the laptop root

- [ ] **Step 1: write the failing tests.**

In `executor.rs`, extend `git_ops_round_trip_as_json` with `GitOp::ChangedFiles { base: "b".into() }`. In `local_executor_runs_the_worktree_git_of_a_run`, after the commit of `b.txt`, add `assert_eq!(exec.changed_files(&wt, &base).await.unwrap(), vec!["b.txt".to_string()]);`.

In `daemon.rs`, extend `the_worker_guards_its_own_trust_boundary` (or add a test beside it) so that `git` with `{"op": {"changed_files": {"base": "--output=/tmp/x"}}}` on a real worktree is refused with `not a commit id`.

In `flow.rs` tests, next to `a_worker_run_syncs_code_runs_a_job_and_fetches_it_back`:

```rust
#[tokio::test]
async fn self_review_on_a_worker_reads_through_the_executor_and_goes_back_to_planning_once() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let app = w.app();
    let mut ctx = w.started(&app).await;
    // The lead commits on the worker (agent.txt); the laptop has only the fetched-back ref.
    app.agent("W-1", &mut ctx, "lead", json!({})).await.unwrap();
    app.save("W-1", IssueState::Planning, IssueState::CodeReview, None, &ctx).unwrap();
    let next = app.self_review("W-1", &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::Planning, "a major finding goes back once");
    let sr = ctx.self_review.clone().unwrap();
    assert_eq!(sr.head, ctx.synced_sha.clone().unwrap(), "the head the worker reported");
    assert_eq!((sr.auto_fixes, sr.findings.len()), (1, 1));
    // The reviewers' input diff came from the worker's worktree.
    let job = app.db(|c| Ok(c.query_row("SELECT job_id FROM events WHERE kind='job_started' AND json_extract(json,'$.role')='code_reviewer' LIMIT 1", [], |r| r.get::<_, String>(0))?)).unwrap();
    let input: Value = serde_json::from_str(&std::fs::read_to_string(w.laptop.path().join("data/jobs").join(&job).join("input.json")).unwrap()).unwrap();
    assert!(input["diff"].as_str().unwrap().contains("agent.txt"), "{input}");
    assert_eq!(input["changed_files"], json!(["agent.txt"]));
    // Same head, findings still blocking: the one automatic fix is spent, so it waits for me.
    let next = app.self_review("W-1", &mut ctx).await.unwrap();
    assert_eq!(next, IssueState::LocalReview);
}

#[tokio::test]
async fn a_failed_read_keeps_the_self_review_state() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let kept = crate::review::SelfReview { head: "h".into(), auto_fixes: 1, ..Default::default() };
    ctx.self_review = Some(kept.clone());
    ctx.pushed_sha = Some("not-a-sha".into()); // the worker refuses this base
    assert!(app.self_review("W-1", &mut ctx).await.is_err());
    assert_eq!(ctx.self_review.as_ref().map(|s| (s.head.clone(), s.auto_fixes)), Some((kept.head, 1)), "nothing taken before the reads");
}

#[tokio::test]
async fn a_self_review_diff_over_four_mib_comes_back_from_the_worker() {
    let w = WorkerRun::new().await;
    let app = w.app();
    let mut ctx = w.started(&app).await;
    let wt = ctx.worktree.clone().unwrap();
    std::fs::write(wt.join("big.txt"), "y\n".repeat(3 << 20)).unwrap(); // 6 MiB of diff
    let exec = app.executor(&ctx).unwrap();
    exec.commit_all(&wt, "big").await.unwrap();
    let diff = exec.diff(&wt, ctx.base_sha.as_deref().unwrap(), false).await.unwrap();
    assert!(diff.len() > 6 << 20 && diff.contains("+++ b/big.txt"));
    assert_eq!(exec.changed_files(&wt, ctx.base_sha.as_deref().unwrap()).await.unwrap(), ["big.txt"]);
}
```

The `big.txt` write runs on the worker's filesystem directly: worker and laptop share this machine in the test.

- [ ] **Step 2: run** `cargo test -p dat self_review`. It fails (no `ChangedFiles`; `self_review` skips worker runs).

- [ ] **Step 3: implement.** In `executor.rs`:

```rust
/// `git::changed_files`: the names in `base...HEAD`.
ChangedFiles { base: String },
```

Add `Files(Vec<String>)` to `GitOut`. In `git_op`: `GitOp::ChangedFiles { base } => GitOut::Files(git::changed_files(wt, &base)?),`. Then:

```rust
pub async fn changed_files(&self, wt: &Path, base: &str) -> Result<Vec<String>> {
    match self.git(wt, GitOp::ChangedFiles { base: base.into() }).await? {
        GitOut::Files(f) => Ok(f),
        other => bail!("git changed_files: unexpected {other:?}"),
    }
}
```

In `daemon.rs` `run_op` `"git"`: `GitOp::Diff { base, .. } | GitOp::Squash { base, .. } | GitOp::ChangedFiles { base } => commit_id(base)?,`.

In `testing.rs` `FakeExecutor::git`: `GitOp::ChangedFiles { .. } => GitOut::Files(vec!["a.txt".into()]),`. Then `ScriptedExecutor::agent_job`:

```rust
pub(crate) const SCRIPTED_FINDINGS: &str = "scripted-findings";
```

```rust
// Only a role that writes leaves agent.txt: a reviewer's checkout stays clean.
if let (Some(wt), true) = (&spec.worktree, spec.agent.workspace.mode == "rw") {
    std::fs::write(wt.join("agent.txt"), &spec.id)?;
}
let role = spec.agent.role.as_str();
if matches!(role, "code_reviewer" | "gap_hunter") {
    // Opens every changed file, as `files_read` counts them, so rounds stop at `min_rounds`.
    for f in spec.input["changed_files"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let line = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read",
            "input": {"file_path": format!("/work/{f}")}}]}}).to_string();
        on_line(&line, &dat_core::stream::parse_line(&line));
    }
}
let finds = self.0.root.join(SCRIPTED_FINDINGS).exists();
let output = match role {
    "code_reviewer" | "gap_hunter" if finds => json!({"status": "done", "summary": "scripted", "payload": {"findings": [
        {"claim": "f can overflow", "file": "f", "line": 1, "severity": "major", "evidence": "e", "suggestion": "s"}]}}),
    "verifier" if finds => json!({"status": "done", "summary": "scripted", "payload": {
        "real": true, "relevant": true, "severity": "major", "comment": "f can overflow", "reason": "checked"}}),
    _ => json!({"status": "done", "summary": "scripted"}),
};
```

The existing step-line loop stays, and the function returns `Outcome { output: Some(output), .. }`. In `WorkerRun::app` (flow tests), after `lead`:

```rust
for role in ["code_reviewer", "gap_hunter", "verifier"] {
    std::fs::write(self.laptop.path().join(format!("prompts/{role}.md")), "Review.").unwrap();
    let mut a = crate::worker::testing::agent();
    a.role = role.into();
    a.workspace.mode = "ro".into();
    a.prompt = self.laptop.path().join(format!("prompts/{role}.md"));
    a.output_schema = self.laptop.path().join("lead.json");
    app.agents.insert(role.into(), a);
}
```

In `review.rs` `self_review`, replace the head of the function, up to the `changed` line:

```rust
if !self.profile.review.self_review {
    return self.before_pr(key, ctx);
}
let wt = Self::wt(ctx)?;
// After a push, only what came since it, as in the Code review tab.
let Some(base) = ctx.pushed_sha.clone().or(ctx.base_sha.clone()) else {
    return self.before_pr(key, ctx);
};
// Every read first, on the machine that has the worktree: a failed RPC loses no state.
let exec = self.executor(ctx)?;
let head = exec.head(&wt).await?;
let diff = exec.diff(&wt, &base, false).await?;
let changed: Vec<String> = exec.changed_files(&wt, &base).await?.into_iter().filter(|f| !ignored(f)).collect();
let mut sr = ctx.self_review.take().unwrap_or_default();
if sr.head != head {
    sr = SelfReview { head: head.clone(), auto_fixes: sr.auto_fixes, ..Default::default() };
}
if sr.done || diff.trim().is_empty() {
    ctx.self_review = Some(sr);
    return self.after_self_review(key, ctx);
}
```

The rest of the function is unchanged. (The old `changed` line and the `ctx.worker` skip go.)

- [ ] **Step 4: run** `cargo test -p dat self_review executor:: worker::`. Expected: pass.
- [ ] **Step 5: commit** `feat(review): self-review on any host through the run's executor`.

---

### Task 3: `review_snapshot`: PR diffs on the laptop, used by local runs first

**Rebase checkpoint:** read "Sequencing with PR #24" before starting.

**Files:**
- Create: `crates/dat/src/review_snapshot.rs`
- Modify: `crates/dat/src/main.rs` (`mod review_snapshot;` beside `mod review;`), `crates/dat/src/git.rs` (`changed_files_refs`), `crates/dat/src/flow.rs` (`Ctx.source`), `crates/dat/src/review.rs` (`App::snapshot`; `review_context` records `ctx.source`; `review_loop_rounds`, `light_review` and `post_review` read the snapshot)

**Interfaces:**
- Produces:
  - `git::changed_files_refs(repo: &Path, base: &str, head: &str) -> Result<Vec<String>>`
  - `review_snapshot::Part { base: String, diff: String, changed: Vec<String> }`
  - `review_snapshot::Snapshot { full: Part, incremental: Option<Part> }` with `Snapshot::pass(&self) -> &Part` (the incremental part when there is one)
  - `review_snapshot::take(repo: &Path, head: &str, merge_base: &str, since: Option<&str>) -> Result<Snapshot>`
  - `Ctx.source: Option<PathBuf>`: this machine's checkout of the run's repository, where the run's pinned refs live
  - `App::snapshot(ctx: &Ctx) -> Result<review_snapshot::Snapshot>` (associated fn): `take` in `ctx.source`, else `ctx.worktree` (runs from before Plan 2)

- [ ] **Step 1: write the failing tests** in `review_snapshot.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::testing::git;

    /// origin: main (base) → fork (two commits, `refs/pull/7/head`); `clone` of it. Returns
    /// (clone, base, first fork commit, fork head).
    fn pr_repo(tmp: &Path) -> (std::path::PathBuf, String, String, String) {
        let origin = tmp.join("origin");
        let base = crate::worker::testing::repo_with_commits(&origin, 1);
        git(&origin, &["checkout", "-qb", "fork"]);
        std::fs::write(origin.join("a.txt"), "one\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "one"]);
        let first = git(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(origin.join("b.txt"), "two\n").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-qm", "two"]);
        let head = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["update-ref", "refs/pull/7/head", &head]);
        git(&origin, &["checkout", "-q", "master"]);
        let clone = tmp.join("clone");
        git(tmp, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        git(&clone, &["fetch", "-q", "origin", "+refs/pull/7/head:refs/dat/t/head"]);
        (clone, base, first, head)
    }

    #[test]
    fn the_snapshot_matches_a_checkouts_triple_dot_diffs() {
        let tmp = tempfile::tempdir().unwrap();
        let (clone, base, first, head) = pr_repo(tmp.path());
        let wt = tmp.path().join("wt");
        git(&clone, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap(), &head]);
        let s = take(&clone, &head, &base, Some(&first)).unwrap();
        assert_eq!(s.full.diff, git(&wt, &["diff", "--no-ext-diff", "--no-textconv", &format!("{base}...HEAD")]));
        assert_eq!(s.full.changed, ["a.txt", "b.txt"]);
        let inc = s.incremental.as_ref().unwrap();
        assert_eq!(inc.diff, git(&wt, &["diff", "--no-ext-diff", "--no-textconv", &format!("{first}...HEAD")]));
        assert_eq!((inc.changed.as_slice(), s.pass().base.as_str()), (&["b.txt".to_string()][..], first.as_str()));
        // A bare clone (dat's managed checkouts) gives the same.
        let bare = tmp.path().join("bare.git");
        git(tmp.path(), &["clone", "-q", "--bare", clone.to_str().unwrap(), bare.to_str().unwrap()]);
        git(&bare, &["fetch", "-q", clone.to_str().unwrap(), "+refs/dat/t/head:refs/dat/t/head"]);
        assert_eq!(take(&bare, &head, &base, None).unwrap().full.diff, s.full.diff);
        assert!(take(&clone, "HEAD", &base, None).is_err(), "only commit ids");
    }
}
```

- [ ] **Step 2: run** `cargo test -p dat review_snapshot`. It fails to compile.

- [ ] **Step 3: implement.** In `git.rs`:

```rust
/// Names in `base...head`, from any checkout or bare clone of the repo.
pub fn changed_files_refs(repo: &Path, base: &str, head: &str) -> Result<Vec<String>> {
    Ok(git(repo, &["diff", "--no-ext-diff", "--no-textconv", "--name-only", &format!("{base}...{head}")])?
        .lines().map(String::from).collect())
}
```

The new module:

```rust
//! A PR review pass's diffs, read on this machine from pinned commits (spec §5.3): the team
//! loop, light review, posting anchors and the app's Code review pane read the same bytes,
//! whichever machine has the checkout. Filtering stays with each caller.

use crate::git;
use anyhow::{ensure, Result};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub base: String,
    pub diff: String,
    pub changed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// `merge_base...head`: what posting anchors to.
    pub full: Part,
    /// `since...head`, when this pass looks only at what came after my last review.
    pub incremental: Option<Part>,
}

impl Snapshot {
    /// What this pass reviews.
    pub fn pass(&self) -> &Part {
        self.incremental.as_ref().unwrap_or(&self.full)
    }
}

pub fn take(repo: &Path, head: &str, merge_base: &str, since: Option<&str>) -> Result<Snapshot> {
    for sha in [Some(head), Some(merge_base), since].into_iter().flatten() {
        ensure!(git::valid_sha(sha), "review snapshot: {sha:?} is not a commit id");
    }
    let part = |base: &str| -> Result<Part> {
        Ok(Part { base: base.into(), diff: git::diff_refs(repo, base, head)?, changed: git::changed_files_refs(repo, base, head)? })
    };
    Ok(Snapshot { full: part(merge_base)?, incremental: since.map(part).transpose()? })
}
```

In `flow.rs` `Ctx`, beside `worktree`:

```rust
/// This machine's checkout of the run's repository (a managed bare clone or the configured
/// one), where its pinned refs live: `refs/dat/<key>/<gen>/*` (reviews), `refs/dat/run/<key>`.
pub source: Option<PathBuf>,
```

In `review.rs`:

```rust
/// This pass's diffs, from this machine (spec §5.3).
pub(crate) fn snapshot(ctx: &Ctx) -> Result<crate::review_snapshot::Snapshot> {
    let r = ctx.review.as_ref().context("not a review")?;
    let repo = ctx.source.clone().or_else(|| ctx.worktree.clone()).context("no checkout of this review on this machine")?;
    crate::review_snapshot::take(&repo, &r.head, &r.merge_base, r.since.as_deref())
}
```

Then:
- **`review_context`:** set `ctx.source = Some(source.clone());` next to `ctx.worktree = Some(wt);`.
- **`review_loop_rounds`:** drop `let wt = Self::wt(ctx)?;`. In the loop, replace the `base`, `diff` and `changed` lines with:

```rust
let snap = Self::snapshot(ctx)?;
let diff = snap.pass().diff.clone();
let mut changed: Vec<String> = snap.pass().changed.iter().filter(|f| !ignored(f)).cloned().collect();
```

- **`light_review`:** `let snap = Self::snapshot(ctx)?; let diff = snap.pass().diff.clone(); let changed = snap.pass().changed.clone();`. It stays unfiltered, as today.
- **`post_review`:** `let anchors = new_side_lines(&Self::snapshot(ctx)?.full.diff);`, and the `wt` line goes. After the #24 rebase, #24's `draft_ready` carried anchors use `Self::snapshot(ctx)?.full.diff` too.

- [ ] **Step 4: run** `cargo test -p dat review` and `cargo test -p dat closed_prs_finish_resumed_reviews_without_jobs_or_posts`. Expected: pass. The closed-PR test doesn't need a snapshot: it finishes before any read.
- [ ] **Step 5: commit** `feat(review): read PR diffs on this machine from the pinned pass`.

---

### Task 4: `fetch_pr`, detached `prepare_worktree`

**Files:**
- Modify: `crates/dat/src/git.rs`, `crates/dat/src/executor.rs`, `crates/dat/src/worker/daemon.rs`, `crates/dat/src/flow.rs` (`WorktreeSpec` literals get `detached: false`)

**Interfaces:**
- Produces:
  - `git::PrPins { head: String, merge_base: String, since: Option<String> }`
  - `git::fetch_pr(source: &Path, key: &str, gen: u32, provider_ref: &str, dest: &str, last_reviewed: Option<&str>) -> Result<PrPins>`, which writes `refs/dat/<key>/<gen>/head`, `/base` and, when it applies, `/since`
  - `git::prepare_detached(source: &Path, wt: &Path, sha: &str) -> Result<()>`: creates or moves the checkout, cleans it, asserts that HEAD is `sha`
  - `git::drop_review_refs(source: &Path, key: &str, below: u32) -> Result<()>`: drops `refs/dat/<key>/<g>/*` for every `g < below`, and the pre-Plan-2 `refs/dat/<key>/head` and `/base`
  - `WorktreeSpec.detached: bool` (`#[serde(default)]`): `start` is a commit id, `branch` is empty, and nothing contacts the forge

- [ ] **Step 1: write the failing tests** in `git.rs` (reuse the fixture style of `checkout_pr_fetches_provider_head_refs`):

```rust
fn pr_origin(tmp: &Path) -> (PathBuf, String) {
    let origin = tmp.join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]).unwrap();
    git(&origin, &["config", "user.email", "test@example.invalid"]).unwrap();
    git(&origin, &["config", "user.name", "Test"]).unwrap();
    std::fs::write(origin.join("file"), "base").unwrap();
    let base = commit_all(&origin, "base").unwrap().unwrap();
    (origin, base)
}

fn push_pr(origin: &Path, content: &str) -> String {
    git(origin, &["checkout", "-qB", "fork-branch"]).unwrap();
    std::fs::write(origin.join("file"), content).unwrap();
    let head = commit_all(origin, content).unwrap().unwrap();
    git(origin, &["update-ref", "refs/pull/7/head", &head]).unwrap();
    git(origin, &["checkout", "-q", "main"]).unwrap();
    head
}

#[test]
fn fetch_pr_pins_each_generation_apart() {
    let tmp = tempfile::tempdir().unwrap();
    let (origin, base) = pr_origin(tmp.path());
    let h1 = push_pr(&origin, "one");
    let source = tmp.path().join("clone");
    git(tmp.path(), &["clone", "-q", origin.to_str().unwrap(), source.to_str().unwrap()]).unwrap();
    let p1 = fetch_pr(&source, "repo-pr7", 1, "refs/pull/7/head", "main", None).unwrap();
    assert_eq!((p1.head.as_str(), p1.merge_base.as_str(), p1.since.as_deref()), (h1.as_str(), base.as_str(), None));
    // Force-pushed: generation 2 has the new head, generation 1 keeps the old one.
    git(&origin, &["branch", "-qD", "fork-branch"]).unwrap();
    let h2 = push_pr(&origin, "rewritten");
    let p2 = fetch_pr(&source, "repo-pr7", 2, "refs/pull/7/head", "main", Some(&h1)).unwrap();
    assert_eq!(p2.head, h2);
    assert_eq!(p2.since, None, "the old head is no ancestor after a force-push");
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/1/head").unwrap(), h1);
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/2/head").unwrap(), h2);
    // A plain push on top: `since` is pinned too.
    git(&origin, &["checkout", "-q", "fork-branch"]).unwrap();
    std::fs::write(origin.join("file2"), "more").unwrap();
    let h3 = commit_all(&origin, "more").unwrap().unwrap();
    git(&origin, &["update-ref", "refs/pull/7/head", &h3]).unwrap();
    git(&origin, &["checkout", "-q", "main"]).unwrap();
    let p3 = fetch_pr(&source, "repo-pr7", 3, "refs/pull/7/head", "main", Some(&h2)).unwrap();
    assert_eq!(p3.since.as_deref(), Some(h2.as_str()));
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/since").unwrap(), h2);
    drop_review_refs(&source, "repo-pr7", 3).unwrap();
    assert!(rev_parse(&source, "refs/dat/repo-pr7/1/head").is_err() && rev_parse(&source, "refs/dat/repo-pr7/2/base").is_err());
    assert_eq!(rev_parse(&source, "refs/dat/repo-pr7/3/head").unwrap(), h3);
}

#[test]
fn fetch_pr_works_without_an_origin() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, base) = pr_origin(tmp.path());
    let head = push_pr(&repo, "one");
    let p = fetch_pr(&repo, "calc-pr1", 1, "fork-branch", "main", None).unwrap();
    assert_eq!((p.head, p.merge_base), (head.clone(), base));
    assert_eq!(rev_parse(&repo, "refs/dat/calc-pr1/1/head").unwrap(), head);
}

#[test]
fn a_detached_prepare_moves_an_existing_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, base) = pr_origin(tmp.path());
    let head = push_pr(&repo, "one");
    let wt = tmp.path().join("data/worktrees/calc-pr1");
    prepare_detached(&repo, &wt, &base).unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "base");
    std::fs::write(wt.join("stray"), "x").unwrap();
    std::fs::write(wt.join("file"), "dirty").unwrap();
    prepare_detached(&repo, &wt, &head).unwrap();
    assert_eq!(head_of(&wt), head);
    assert_eq!(std::fs::read_to_string(wt.join("file")).unwrap(), "one");
    assert!(!wt.join("stray").exists());
    assert!(prepare_detached(&repo, &wt, "main").is_err(), "a commit id, never a branch to fetch");
}

fn head_of(wt: &Path) -> String {
    super::head(wt).unwrap()
}
```

In `executor.rs` tests, extend `git_ops_round_trip_as_json`: a `WorktreeSpec` without `detached` in its JSON deserializes with `detached == false`. In `daemon.rs` tests:

```rust
#[tokio::test]
async fn a_detached_prepare_takes_only_a_commit_id() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let ok = c.run("d1", "prepare_worktree", json!({"key": "calc-pr1", "repo_name": "calc", "branch": "", "start": "a".repeat(40), "detached": true})).await;
    assert!(ok.is_ok(), "{ok:?}");
    let e = c.run("d2", "prepare_worktree", json!({"key": "calc-pr2", "repo_name": "calc", "branch": "", "start": "main", "detached": true})).await.unwrap_err();
    assert!(e.contains("commit id"), "{e}");
    let e = c.run("d3", "prepare_worktree", json!({"key": "calc-pr3", "repo_name": "calc", "branch": "x", "start": "a".repeat(40), "detached": true})).await.unwrap_err();
    assert!(e.contains("detached"), "{e}");
}
```

- [ ] **Step 2: run** `cargo test -p dat fetch_pr detached`. It fails to compile.

- [ ] **Step 3: implement** in `git.rs`:

```rust
/// A review pass's commits, pinned on this machine (spec §5.2).
#[derive(Debug, Clone, PartialEq)]
pub struct PrPins {
    pub head: String,
    pub merge_base: String,
    pub since: Option<String>,
}

/// Fetches PR `provider_ref` and its destination `dest` into `source` and pins them as
/// `refs/dat/<key>/<gen>/head` and `/base`; with `last_reviewed` an ancestor of the new head
/// (and not it), that as `/since` too. No origin (a local fixture): the names are local refs.
pub fn fetch_pr(source: &Path, key: &str, gen: u32, provider_ref: &str, dest: &str, last_reviewed: Option<&str>) -> Result<PrPins> {
    let pin = |what: &str| format!("refs/dat/{key}/{gen}/{what}");
    let (head_ref, base_ref) = (pin("head"), pin("base"));
    check_own_ref(&head_ref)?;
    check_branch(dest)?;
    let has_origin = git(source, &["remote"])?.lines().any(|r| r == "origin");
    if has_origin {
        let branch = if provider_ref.starts_with("refs/") { provider_ref.to_string() } else { check_branch(provider_ref)?; format!("refs/heads/{provider_ref}") };
        git(source, &["fetch", "-q", "origin", &format!("+{branch}:{head_ref}"), &format!("+refs/heads/{dest}:{base_ref}")])?;
    } else {
        ensure!(!provider_ref.starts_with('-'), "invalid PR ref {provider_ref:?}");
        update_ref(source, &head_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("{provider_ref}^{{commit}}")])?)?;
        update_ref(source, &base_ref, &git(source, &["rev-parse", "--verify", "-q", &format!("refs/heads/{dest}^{{commit}}")])?)?;
    }
    let head = git(source, &["rev-parse", &head_ref])?;
    let merge_base = git(source, &["merge-base", &base_ref, &head])?;
    let since = last_reviewed.filter(|s| valid_sha(s) && *s != head && is_ancestor(source, s, &head)).map(String::from);
    if let Some(s) = &since {
        update_ref(source, &pin("since"), s)?;
    }
    Ok(PrPins { head, merge_base, since })
}

/// A detached checkout of `sha`, which `source` already has: made, or an existing one moved
/// (forced, untracked files cleaned). Never fetches.
pub fn prepare_detached(source: &Path, wt: &Path, sha: &str) -> Result<()> {
    check_run_worktree(wt)?;
    ensure!(valid_sha(sha), "{sha:?} is not a commit id");
    if existing(wt)? {
        git(wt, &["checkout", "-q", "-f", "--detach", sha])?;
        git(wt, &["clean", "-qfd"])?;
    } else {
        std::fs::create_dir_all(wt.parent().context("worktree parent")?)?;
        clear_stale(source, wt)?;
        git(source, &["worktree", "add", "-q", "--detach", &wt.display().to_string(), sha])?;
        pin_new(wt)?;
    }
    let at = head(wt)?;
    ensure!(at == sha, "the checkout is at {at}, not {sha}");
    Ok(())
}

/// Drops review `key`'s pinned refs of generations below `below`, and the flat ones a review
/// made before passes had generations.
pub fn drop_review_refs(source: &Path, key: &str, below: u32) -> Result<()> {
    let prefix = format!("refs/dat/{key}/");
    check_own_ref(&prefix)?;
    for name in git(source, &["for-each-ref", "--format=%(refname)", &prefix])?.lines() {
        let rest = &name[prefix.len()..];
        let old = match rest.split_once('/') {
            Some((g, _)) => g.parse::<u32>().is_ok_and(|g| g < below),
            None => rest == "head" || rest == "base",
        };
        if old {
            delete_ref(source, name)?;
        }
    }
    Ok(())
}
```

In `executor.rs`, `WorktreeSpec` gets:

```rust
/// A PR review's checkout: `start` is a commit this machine has, `branch` is empty, and the
/// worktree is detached there (spec §5.2). Nothing is fetched.
#[serde(default)]
pub detached: bool,
```

`LocalExecutor::prepare_worktree`: `if spec.detached { git::prepare_detached(&source, &wt, &spec.start)?; } else { git::prepare(&source, &wt, &spec.branch, &spec.start)?; }`. In `daemon.rs` `run_op` `"prepare_worktree"`:

```rust
if spec.detached {
    ensure!(spec.branch.is_empty(), "a detached checkout names no branch");
} else {
    crate::git::check_branch(&spec.branch)?;
}
commit_id(&spec.start)?;
```

`FakeExecutor` needs no change. Add `detached: false` to every existing `WorktreeSpec { … }` literal (`flow.rs` `ensure_worktree`, the tests).

- [ ] **Step 4: run** `cargo test -p dat git:: executor:: worker::daemon`. Expected: pass.
- [ ] **Step 5: commit** `feat(git): pin PR passes per generation; detached worktree prepare`.

---

### Task 5: pending review passes in `review_context`

**Files:**
- Modify: `crates/dat/src/review.rs` (`Pass`, `Review.gen`, `Review.pending`, `review_context`), `crates/dat/src/flow.rs` (`prepare_review_checkout`, `drop_stale_op`, `settle_remote`), `crates/dat/src/git.rs` (delete `checkout_pr` and its test)

**Interfaces:**
- Consumes: `git::fetch_pr`, `git::prepare_detached` through `WorktreeSpec { detached: true }`, `git::drop_review_refs` (Task 4); `App::snapshot` (Task 3); `Ctx.source`.
- Produces:
  - `review::Pass { gen: u32, head: String, merge_base: String, since: Option<String>, dest: String }` (serde, `Default`)
  - `Review.gen: u32`: the last generation used for this key (carried across key reuse in Task 8)
  - `Review.pending: Option<Pass>`: a pass pinned and recorded, not yet active
  - `App::prepare_review_checkout(&self, key, ctx, exec: &dyn Executor, repo_name: &str, source: &Path, head: &str) -> Result<PathBuf>`
  - `App::drop_stale_op(&self, key, ctx, why: &str) -> Result<()>`
  - Event `review_pass {head, gen, incremental, ci}` (`gen` is new)

- [ ] **Step 1: write the failing tests** in `flow.rs` tests. Add a local-host review fixture:

```rust
/// A laptop root whose repo `calc` (local VCS, no origin) has PR 1 from branch `feature`
/// (one commit on master's 3). Returns (root, src, PR head).
fn review_root() -> (tempfile::TempDir, PathBuf, String) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 3);
    let g = |a: &[&str]| crate::worker::testing::git(&src, a);
    g(&["checkout", "-qb", "feature"]);
    std::fs::write(src.join("f"), "pr change").unwrap();
    g(&["commit", "-qam", "pr"]);
    let head = g(&["rev-parse", "HEAD"]);
    g(&["checkout", "-q", "master"]);
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
        &format!("calc: {{vcs: local, source: '{}', base: master}}\n", src.display()));
    let prs = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&prs).unwrap();
    std::fs::write(prs.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "t", "body": "b",
        "branch": "feature", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}).to_string()).unwrap();
    (tmp, src, head)
}

async fn enqueue_pr(app: &App, choice: &HostChoice) -> String {
    let repo = app.profile.repos["calc"].clone();
    let info = crate::vcs::Vcs::for_repo(&app.root, &repo).unwrap().pr_info(&repo, "calc", 1).await.unwrap();
    app.db(|c| start_run(&app.root, &app.profile.name, c, choice, |c| crate::review::enqueue_review_with_package(c, "calc", &info, "test", None, None, choice))).unwrap()
}

#[tokio::test]
async fn a_review_pass_is_pinned_then_checked_out_detached_then_activated() {
    let (tmp, src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap(); // DETECTED → REVIEW_CONTEXT
    app.step(&key).await.unwrap(); // the pass
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!(state, IssueState::ReviewLoop);
    let r = ctx.review.clone().unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.pending.is_none()), (1, head.as_str(), true));
    assert_eq!(crate::worker::testing::git(&src, &["rev-parse", &format!("refs/dat/{key}/1/head")]), head);
    let wt = ctx.worktree.clone().unwrap();
    assert_eq!(git::head(&wt).unwrap(), head);
    assert!(crate::worker::testing::git(&wt, &["status", "--porcelain", "--branch"]).contains("HEAD (no branch)"), "detached");
    assert_eq!(ctx.source.as_deref(), Some(src.as_path()));
    assert!(ctx.worktree_intent.is_none());
    let pass: Value = app.db(|c| Ok(c.query_row("SELECT json FROM events WHERE kind='review_pass'", [], |r| r.get::<_, String>(0))?))
        .map(|s| serde_json::from_str(&s).unwrap()).unwrap();
    assert_eq!((pass["gen"].as_u64(), pass["head"].as_str()), (Some(1), Some(head.as_str())));
}

#[tokio::test]
async fn a_retry_finishes_the_same_pending_pass() {
    let (tmp, src, head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    app.step(&key).await.unwrap();
    // A non-git directory where the checkout goes: prepare fails after the pass is recorded.
    let wt = tmp.path().join("data/worktrees").join(&key);
    std::fs::create_dir_all(&wt).unwrap();
    let (state, _, mut ctx) = app.load(&key).unwrap();
    assert!(app.review_context(&key, &mut ctx).await.is_err());
    let pending = app.load(&key).unwrap().2.review.unwrap().pending.unwrap();
    assert_eq!((pending.gen, pending.head.as_str()), (1, head.as_str()));
    // The PR moves meanwhile; the retry still finishes generation 1 at the pinned head.
    let g = |a: &[&str]| crate::worker::testing::git(&src, a);
    g(&["checkout", "-q", "feature"]);
    std::fs::write(src.join("f"), "moved").unwrap();
    g(&["commit", "-qam", "moved"]);
    g(&["checkout", "-q", "master"]);
    std::fs::remove_dir(&wt).unwrap();
    let (_, _, mut ctx) = app.load(&key).unwrap();
    assert_eq!(app.review_context(&key, &mut ctx).await.unwrap(), IssueState::ReviewLoop);
    let r = ctx.review.unwrap();
    assert_eq!((r.gen, r.head.as_str()), (1, head.as_str()), "a pass never mixes heads");
    assert_eq!(state, IssueState::ReviewContext);
}
```

Settle table, worker side: add `a_restarted_serve_leaves_a_review_checkout_as_it_is` to the worker tests. It places a review on `w` (Task 6 adds the end-to-end version), plants `marker.txt` in its worker checkout, makes a fresh `App` and calls `settle_remote` in `ReviewLoop`. It asserts that no `head`/`reset_to` git op ran (the marker is still there) and that the key is in `app.settled`. Reviewers are read-only, and the next detached prepare forces the checkout anyway.

- [ ] **Step 2: run** `cargo test -p dat review_pass retry_finishes`. It fails (no `gen`/`pending`; the checkout isn't detached through the executor).

- [ ] **Step 3: implement** in `review.rs`:

```rust
/// One review pass's pinned commits (spec §5.2): recorded before anything else of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pass {
    pub gen: u32,
    pub head: String,
    pub merge_base: String,
    pub since: Option<String>,
    pub dest: String,
}
```

Add to `Review`: `/// Last pass generation used for this key; never reused, even by a new run of the key.` `pub gen: u32,` and `/// Pinned and recorded, not yet the current pass: a retry finishes this one.` `pub pending: Option<Pass>,`. Then `review_context`:

```rust
pub(crate) async fn review_context(&self, key: &str, ctx: &mut Ctx) -> Result<IssueState> {
    let repo = self.repo(ctx)?.clone();
    let name = ctx.repo.clone().unwrap_or_default();
    let vcs = Vcs::for_repo(&self.root, &repo)?;
    let info = vcs.pr_info(&repo, &name, Self::rv(ctx)?.info.id).await?;
    if info.state != "OPEN" {
        ctx.note = Some(format!("PR is {}", info.state));
        ctx.inbox = None;
        Self::rv(ctx)?.info = info;
        return Ok(IssueState::Done);
    }
    let source = repo.ensure_source(&self.root, &name).await?;
    // 1-2: pinned on this machine and recorded first; a retry finishes this same pass.
    let pass = match Self::rv(ctx)?.pending.clone() {
        Some(p) => p,
        None => {
            let gen = Self::rv(ctx)?.gen + 1;
            let last = Self::rv(ctx)?.last_reviewed.clone();
            let pins = git::fetch_pr(&source, key, gen, &vcs.fetch_ref(info.id, &info.branch), &info.dest, last.as_deref())?;
            let p = Pass { gen, head: pins.head, merge_base: pins.merge_base, since: pins.since, dest: info.dest.clone() };
            let r = Self::rv(ctx)?;
            r.gen = gen;
            r.pending = Some(p.clone());
            ctx.source = Some(source.clone());
            self.save_ctx(key, ctx)?;
            p
        }
    };
    // 3: an op of the previous pass, settled by `settle_remote`, never stands in for this one.
    self.drop_stale_op(key, ctx, "stale: a new review pass").await?;
    let exec = self.executor(ctx)?;
    // 4: the run's machine gets the pinned commits (nothing to do here).
    if let Some(w) = exec.worker() {
        crate::flow::check_run_key(key, w)?;
        crate::flow::check_remote_repo(&name, &repo, w)?;
        let mut wants = vec![pass.head.clone(), pass.merge_base.clone()];
        wants.extend(pass.since.clone());
        wants.dedup();
        let depth = repo.stack.as_ref().and_then(|s| s.history_depth).unwrap_or(crate::executor::DEFAULT_HISTORY_DEPTH);
        exec.sync_code(&crate::executor::SyncSpec {
            repo: name.clone(), wants, depth, author_name: None, author_email: None,
            export: String::new(), source: source.clone(), branches: None,
        }).await?;
    }
    // 5: detached at the pinned head, on the run's machine.
    self.prepare_review_checkout(key, ctx, &*exec, &name, &source, &pass.head).await?;
    // 6: the remaining network reads, then the pass becomes the current one.
    let mut ticket = Self::rv(ctx)?.ticket.clone();
    if ticket.is_none() {
        if let Some(k) = ticket_key(&info.branch).or_else(|| ticket_key(&info.title)) {
            ticket = self.tracker.get(&k).await.ok();
        }
    }
    let ci = match vcs.ci(&repo, &name, &pass.head).await? {
        Ci::Success => "green".into(),
        Ci::Pending => "running".into(),
        Ci::None => "no status".into(),
        Ci::Failed { url } => format!("failed: {url}"),
    };
    let r = Self::rv(ctx)?;
    r.info = info;
    r.ticket = ticket;
    r.ci = ci;
    if !r.posted.is_empty() {
        r.previous = std::mem::take(&mut r.posted);
    }
    // `carried` and `verdict_set` (#24) are left alone: they belong to my submissions.
    r.head = pass.head.clone();
    r.merge_base = pass.merge_base.clone();
    r.since = pass.since.clone();
    r.pending = None;
    r.round = 0;
    r.stage.clear();
    r.job_idx = 0;
    r.saturated = false;
    r.candidates.clear();
    r.findings.clear();
    r.rejected.clear();
    r.read.clear();
    r.new_per_round.clear();
    r.unread.clear();
    let r = r.clone();
    ctx.lead_output = None;
    ctx.base_sha = Some(pass.merge_base.clone());
    ctx.pr = Some(Pr { id: r.info.id, url: r.info.url.clone() });
    ctx.pr_body = Some(r.info.description.clone());
    self.event(key, "review_pass", json!({"head": r.head, "gen": pass.gen, "incremental": r.since.is_some(), "ci": r.ci}))?;
    // Older generations are no longer read: `since` is pinned under this one.
    if let Err(e) = git::drop_review_refs(&source, key, pass.gen) {
        eprintln!("{key}: dropping old review refs: {e:#}");
    }
    Ok(IssueState::ReviewLoop)
}
```

In `flow.rs`:

```rust
/// A PR review's checkout at `head` on the run's machine (spec §5.2 step 5). The intent is
/// stored first, as `ensure_worktree` does, so a lost answer counts as work there.
pub(crate) async fn prepare_review_checkout(&self, key: &str, ctx: &mut Ctx, exec: &dyn Executor, repo_name: &str,
    source: &Path, head: &str) -> Result<PathBuf> {
    ctx.worktree_intent = Some(self.run_host(ctx));
    self.save_ctx(key, ctx)?;
    let made = exec.prepare_worktree(&WorktreeSpec {
        key: key.into(), repo_name: repo_name.into(), branch: String::new(), start: head.into(),
        source: Some(source.to_path_buf()), detached: true,
    }).await;
    let wt = match made {
        Ok(wt) => wt,
        Err(e) => {
            if crate::worker::settled_err(&e) {
                ctx.worktree_intent = None;
                self.save_ctx(key, ctx)?;
            }
            return Err(e);
        }
    };
    let at = exec.head(&wt).await?;
    anyhow::ensure!(at == head, "{key}: the review checkout is at {at}, not {head}");
    // A checkout this serve prepared has nothing of a previous one to settle.
    self.settled.lock().unwrap().insert(key.to_string());
    ctx.worktree = Some(wt.clone());
    ctx.worktree_intent = None;
    self.save_ctx(key, ctx)?;
    Ok(wt)
}

/// Ends the run's recorded op, settled or not, without using it: its job gets its end, the
/// executor forgets it. Reviewers are read-only, so there's no work to discard.
pub(crate) async fn drop_stale_op(&self, key: &str, ctx: &mut Ctx, why: &str) -> Result<()> {
    let Some(r) = ctx.remote_op.clone() else { return Ok(()) };
    let exec: Arc<dyn Executor> = match &r.worker {
        Some(w) => self.remote(w)?,
        None => self.executor(ctx)?,
    };
    if r.outcome.is_none() {
        exec.cancel(&r.op).await?;
    }
    self.db(|c| db::event(c, Some(key), Some(&r.job), "job_finished",
        &json!({"role": r.role, "credential": r.credential, "error": why, "cost_usd": 0.0})))?;
    ctx.remote_op = None;
    self.save_ctx(key, ctx)?;
    exec.ack(&r.op)
}
```

In `settle_remote`, right after the `if ctx.worktree.is_none() { mark(); return Ok(()); }` block:

```rust
// A review checkout (spec §5.6): its reviewers are read-only and every pass's detached
// prepare forces it, so there is nothing to drop. A pending op was settled above.
if matches!(state, ReviewContext | ReviewLoop) {
    mark();
    return Ok(());
}
```

Then delete `git::checkout_pr` and its test (`checkout_pr_fetches_provider_head_refs`; `fetch_pr_pins_each_generation_apart` replaces it). The table in §5.6 needs no other code: `MY_REVIEW`, `REVIEW_WATCH` and `WAITING_HOST` are already in `worker_free`. Extend `laptop_only_states_never_need_the_worker` with a comment pointing at §5.6.

- [ ] **Step 4: run** `cargo test -p dat review` and `cargo test -p dat flow::`. Expected: pass. `closed_prs_finish_resumed_reviews_without_jobs_or_posts` still passes (`review_context` returns `Done` before pinning).
- [ ] **Step 5: commit** `feat(review): pinned pending passes, prepared detached on the run's machine`.

---

### Task 6: reviews go to workers (`REVIEWS_ON_WORKERS` goes)

**Files:**
- Modify: `crates/dat/src/host.rs`, `crates/dat/src/review.rs` (`enqueue_review_with_package`; `revisions` in inputs), `crates/dat/src/flow.rs` (`move_run`, `hosts_json`, `run_host`, `resolve_host`, `check_move`, the writable guard in `agent_job`, tests), `crates/dat/src/main.rs` (`Cmd::Review`, `Cmd::Hosts` doc), `crates/dat/src/config.rs`, `app/src/hosts.ts`, the four prompts, `docs/MANUAL.md`

**Interfaces:**
- Consumes: Tasks 2-5.
- Produces:
  - `host::default_for(profile, repo) -> (Host, &'static str)`: the review parameter goes, and so does the `reviews stay local` reason
  - `flow::hosts_json(profile, repo) -> Value`: every host has `"reviews": true`. The field stays for older apps and phones. `dat hosts --review` and `Host::hosts(…, review)` stay accepted and ignored.
  - `config::REVIEW_ROLES: [&str; 4]`; `load_agents` refuses any of them with `mode: rw` or a non-empty `writable`
  - Review inputs carry `"revisions": {"head", "merge_base", "since"}`

- [ ] **Step 1: write the failing tests.**
  - In `flow.rs`, rewrite `hosts_lists_this_machine_first_with_the_default`: every host has `reviews: true`, and `hosts_json(&p, Some("calc"))["default"] == {"host": "lab", "reason": "profile default"}`.
  - Rewrite the Plan 1 test at the old `reviews stay local` placement (search for `"reviews stay local"` near `K-4`): the review is placed on the worker with reason `profile default`.
  - In `config.rs` tests:

```rust
#[test]
fn pr_review_roles_are_never_writable() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("config")).unwrap();
    for ws in ["{mode: rw}", "{mode: ro, writable: [x]}"] {
        std::fs::write(tmp.path().join("config/agents.yaml"), format!("defaults: {{}}\nagents:\n  verifier: {{model: sonnet, workspace: {ws}}}\n")).unwrap();
        let e = load_agents(tmp.path()).unwrap_err().to_string();
        assert!(e.contains("verifier") && e.contains("read-only"), "{e}");
    }
}
```

  - In `flow.rs`, the first end-to-end worker review, with the `review_root` PR committed into `WorkerRun`'s `src`. Add `WorkerRun::with_pr(&self) -> String` (PR head), which writes branch `feature` and `data/local/prs/calc/1.json` as `review_root` does:

```rust
#[tokio::test]
async fn a_review_pass_on_a_worker_reviews_the_laptops_diff_and_drafts_its_findings() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let head = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    for _ in 0..40 {
        app.step(&key).await.unwrap();
        if app.load(&key).unwrap().0 == IssueState::MyReview { break; }
    }
    let (state, _, ctx) = app.load(&key).unwrap();
    assert_eq!(state, IssueState::MyReview);
    let wt = ctx.worktree.clone().unwrap();
    assert!(wt.starts_with(w.worker.path()), "the checkout is the worker's: {}", wt.display());
    assert!(!w.laptop.path().join("data/worktrees").join(&key).exists(), "no laptop worktree");
    assert_eq!(crate::worker::testing::git(&wt, &["rev-parse", "HEAD"]), head);
    // Every reviewer saw what this machine computes for the pinned pass: the same input, so
    // the same drafts as a local run.
    let snap = App::snapshot(&ctx).unwrap();
    let inputs: Vec<String> = app.db(|c| { let mut s = c.prepare("SELECT job_id FROM events WHERE kind='job_started' AND json_extract(json,'$.role')='code_reviewer'")?;
        let rows = s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?; Ok(rows) }).unwrap();
    for job in inputs {
        let input: Value = serde_json::from_str(&std::fs::read_to_string(w.laptop.path().join("data/jobs").join(job).join("input.json")).unwrap()).unwrap();
        assert_eq!(input["diff"].as_str(), Some(snap.pass().diff.as_str()));
        assert_eq!(input["revisions"]["head"].as_str(), Some(head.as_str()));
    }
    let r = ctx.review.unwrap();
    assert_eq!(r.findings.len(), 1, "one kept draft");
    assert_eq!(r.findings[0]["anchor"], "line");
}
```

- [ ] **Step 2: run** `cargo test -p dat hosts_lists review_roles a_review_pass_on_a_worker`. It fails (the review is refused on a worker; the writable check is missing).

- [ ] **Step 3: implement.**
  - **`host.rs`:** delete `REVIEWS_ON_WORKERS`, `REVIEWS_STAY_LOCAL` and `check_review_host`. `default_for(profile, repo)` becomes `profile.default_host(repo)`. Keep the function, so the callers keep one name. Update its doc.
  - **Callers:**
    - `review.rs` `enqueue_review_with_package`: delete the `check_review_host` block.
    - `main.rs` `Cmd::Review`: delete the "reviews first" block.
    - `flow.rs` `move_run`: delete the review query and the check.
    - `flow.rs` `check_move`: delete `if ctx.review.is_some() { … }`.
    - `flow.rs` `run_host` and `resolve_host`: `default_for(&self.profile, ctx.repo.as_deref())`.
    - `flow.rs` `hosts_json(profile, repo)`: `"reviews": true` on every host.
    - `main.rs` `Cmd::Hosts`: keep the `review` field (doc: "Accepted for older apps; reviews go anywhere now") and call `hosts_json(&profile, repo.as_deref())`. The `Cli` parse test stays.
  - **`app/src/hosts.ts`:** delete the `capability === "review" && !h.reviews` branch. Keep `reviews` in `HostRow`.
  - **`config.rs`:**

```rust
/// Roles of the PR review track: they read someone else's code and must never write to it
/// (the job path would commit for a writable role, spec §5.2).
pub const REVIEW_ROLES: [&str; 4] = ["code_reviewer", "gap_hunter", "verifier", "codex_reviewer"];
```

In `load_agents`, after building `agent`: `anyhow::ensure!(!REVIEW_ROLES.contains(&role.as_str()) || (agent.workspace.mode != "rw" && agent.workspace.writable.is_empty()), "{role}: PR review roles are read-only (workspace mode ro or none, no writable paths)");`.

  - **`flow.rs` `agent_job`, the run-time guard** (package roles bypass `load_agents`), right after `let writes = …`:

```rust
anyhow::ensure!(!(ctx.review.is_some() && writes), "role {role} would write to a PR under review; review roles are read-only");
```

  - **`review.rs` inputs:** add `"revisions": Self::revisions(&r)` to the inputs of `review_loop_rounds`, `verify_round` and `light_review`:

```rust
/// What the agent can diff against; a worker's checkout may lack older history (spec §5.7).
fn revisions(r: &Review) -> Value {
    json!({"head": r.head, "merge_base": r.merge_base, "since": r.since})
}
```

  - **Prompts:** in `prompts/code_reviewer.md`, `prompts/gap_hunter.md`, `prompts/verifier.md` and `packages/opus-light/review.md`, add to the Input paragraph: "`revisions`: the PR head, its merge base and, in an incremental pass, the head I reviewed last. The checkout may not have history older than those, so compare against them, not against earlier commits."
  - **`docs/MANUAL.md`** (the paragraph after "Say it per run with `--on`"): drop "PR reviews stay on this machine for now…". Write instead: "PR reviews go wherever `run_on` or `--on` says too. Their diffs are always computed on this machine from pinned commits, so posting your review and the Code review pane work while the worker is off."

- [ ] **Step 4: run** `cargo test -p dat`, `cargo test -p dat-api -p dat-remote -p dat-app`, then `cd app && pnpm check`. Expected: pass.
- [ ] **Step 5: commit** `feat(review): PR reviews run on any host`.

---

### Task 7: the Code review pane for worker runs

**Files:**
- Modify: `crates/core/src/git.rs`, `crates/api/src/review.rs`, `crates/dat/src/flow.rs` (`fetch_back` records `ctx.source`), `app/src/ReviewView.tsx`

**Interfaces:**
- Consumes: `Ctx.source` (Task 3, set by review passes in Task 5); `ctx.review.{head, merge_base, since}`; `ctx.synced_sha`.
- Produces:
  - `dat_core::git::range_diff_cmd(repo: &Path, extra: &[&str], base: &str, head: &str) -> io::Result<Command>`: hardened, `diff --no-ext-diff --no-textconv <extra…> base...head`, and both ends must be commit ids
  - `api::review::Review` gains:
    - `scope: String`, one of `"worktree"` (a local issue run), `"pr"` (the full PR diff at the pass's head) or `"checkpoint"` (a worker issue run's last fetched-back commit);
    - `head: Option<String>` (PR reviews: `ctx.review.head`, same field and meaning as #24's);
    - `since: Option<String>` (PR reviews: the incremental pass's start);
    - `checkpoint: Option<String>` (worker issue runs: `synced_sha`).
  - `flow::fetch_back` sets `ctx.source`

- [ ] **Step 1: write the failing tests** in `crates/api/src/review.rs` (replace `review_needs_a_local_worktree`):

```rust
#[tokio::test]
async fn a_worker_run_shows_its_last_checkpoint_from_this_machine() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{}'"#);
    let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
    let repo = t.dir.path().join("repo");
    ctx["source"] = repo.display().to_string().into();
    ctx["worker"] = "tower".into();
    ctx["worktree"] = "/on/the/worker/T-2".into();
    ctx["synced_sha"] = git(&repo, &["rev-parse", "feature"]).into();
    t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-2', 'CHUNKS', 1, 1, ?1)", [ctx.to_string()]).unwrap();
    let r = t.host.review("T-2".into()).await.unwrap();
    assert!(r.diff.contains("-one\n+two\n"), "{}", r.diff);
    assert_eq!((r.scope.as_str(), r.checkpoint.as_deref()), ("checkpoint", ctx["synced_sha"].as_str()));
    ctx["synced_sha"] = Value::Null;
    t.host.open().unwrap().execute("UPDATE issues SET ctx=?1 WHERE key='T-2'", [ctx.to_string()]).unwrap();
    assert!(t.host.review("T-2".into()).await.unwrap_err().starts_with("no code yet"));
}

#[tokio::test]
async fn a_pr_review_shows_the_pinned_pass_without_a_checkout_here() {
    let t = TestHost::new();
    t.fake_dat(r#"echo '{}'"#);
    let ctx0: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
    let repo = t.dir.path().join("repo");
    let head = git(&repo, &["rev-parse", "feature"]);
    let ctx = serde_json::json!({"source": repo, "worker": "tower", "worktree": "/on/the/worker/R-1", "repo": "app",
        "review": {"head": head, "merge_base": ctx0["base_sha"], "since": null, "findings": [{"id": "r1-1"}]}});
    t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('R-1', 'MY_REVIEW', 1, 1, ?1)", [ctx.to_string()]).unwrap();
    let r = t.host.review("R-1".into()).await.unwrap();
    assert!(r.diff.contains("-one\n+two\n"));
    assert_eq!((r.scope.as_str(), r.head.as_deref(), r.pr_review), ("pr", Some(head.as_str()), true));
}
```

Keep `review_shows_the_branch_diff` (`scope == "worktree"`), `after_a_push_review_shows_only_what_came_since` and `a_huge_diff_is_refused`. In `crates/core/src/git.rs` tests:

```rust
#[test]
fn range_diffs_take_commit_ids_only() {
    let p = std::path::Path::new("/tmp");
    assert!(range_diff_cmd(p, &[], "--output=/x", &"a".repeat(40)).is_err());
    assert!(range_diff_cmd(p, &[], &"a".repeat(40), "HEAD").is_err());
    assert!(range_diff_cmd(p, &["-U5"], &"a".repeat(40), &"b".repeat(40)).is_ok());
}
```

- [ ] **Step 2: run** `cargo test -p dat-core -p dat-api review`. It fails.

- [ ] **Step 3: implement** in `crates/core/src/git.rs`:

```rust
fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Hardened `git diff base...head` in `repo` (a checkout or bare clone, never a run's
/// worktree), without external drivers or textconv; `extra` before the range.
pub fn range_diff_cmd(repo: &Path, extra: &[&str], base: &str, head: &str) -> io::Result<Command> {
    if !is_sha(base) || !is_sha(head) {
        return Err(io::Error::other("a diff range takes two commit ids"));
    }
    let mut cmd = cmd_in(repo, None)?;
    cmd.args(["diff", "--no-ext-diff", "--no-textconv"]).args(extra).arg(format!("{base}...{head}"));
    Ok(cmd)
}
```

In `crates/api/src/review.rs`:
- Split `branch_diff` into `bounded(cmd: Command) -> Result<String, String>` (the spawn/read/`MAX_DIFF` part, unchanged) and `branch_diff(wt, base)`, which calls `bounded(pinned_cmd(wt)…args)`.
- In `review()`, replace the worker refusal with a choice inside `spawn_blocking`:

```rust
let extra = ["--no-color", "-U5"];
let pinned = |base: &str, head: &str| -> Result<String, String> {
    let src = ctx["source"].as_str().ok_or("this run's checkout on this machine isn't recorded yet; it is after its next step")?;
    bounded(dat_core::git::range_diff_cmd(std::path::Path::new(src), &extra, base, head).map_err(|e| e.to_string())?)
};
let r = &ctx["review"];
let (diff, scope) = if let (true, Some(head), Some(mb)) = (ctx["source"].is_string(), r["head"].as_str(), r["merge_base"].as_str()) {
    // A PR review (spec §5.5): the full PR diff at the current pass, from this machine.
    (pinned(mb, head)?, "pr")
} else if ctx["worker"].is_string() {
    let (Some(head), Some(base)) = (ctx["synced_sha"].as_str(), since(&ctx)) else {
        return Err("no code yet: the team hasn't checkpointed this run on its worker".into());
    };
    (pinned(base, head)?, "checkpoint")
} else {
    let (Some(wt), Some(base)) = (ctx["worktree"].as_str(), since(&ctx)) else {
        return Err("no code yet: the team hasn't started this issue's worktree".into());
    };
    (branch_diff(std::path::Path::new(wt), base)?, if r.is_object() { "pr" } else { "worktree" })
};
```

Return `scope` with `(ctx, diff)`, and fill the new fields:
- `head: r["head"].as_str().map(String::from)` for PR reviews only;
- `since: r["since"].as_str().map(String::from)`;
- `checkpoint: (scope == "checkpoint").then(|| ctx["synced_sha"]…)`;
- `base`: `r["merge_base"]` for `pr`, else `since(&ctx)`.

In `flow.rs` `fetch_back`, set `ctx.source = Some(spec.source.clone());` before the `save_ctx`.

`app/src/ReviewView.tsx`: add `scope: "worktree" | "pr" | "checkpoint"; head?: string | null; since?: string | null; checkpoint?: string | null;` to the `Review` interface. Replace the `{review.incremental && …}` fragment with:

```tsx
{review.scope === "pr" && <> (the full PR diff at {review.head?.slice(0, 8)}{review.since ? <>; the team's last pass looked only at commits since {review.since.slice(0, 8)}</> : null})</>}
{review.scope === "checkpoint" && <> (the last checkpoint fetched from the worker, {review.checkpoint?.slice(0, 8)})</>}
{review.scope === "worktree" && review.incremental && <> (only what came after the last push to the PR)</>}
```

- [ ] **Step 4: run** `cargo test -p dat-core -p dat-api -p dat-remote`, then `cd app && pnpm check && pnpm build`. Use the `dat-ui-screenshot` skill for the three labels (mock `review` with each `scope`).
- [ ] **Step 5: commit** `feat(app): Code review pane for worker runs, from this machine`.

---

### Task 8: the `cleanup` table and loop; key reuse

**Files:**
- Modify: `crates/core/src/schema.rs`, `crates/dat/src/db.rs`, `crates/dat/src/flow.rs` (`save`, `cleanup_intent`, `finish_cleanups`, `run_cleanups`, `serve`, `App.cleaning`, `App.cleanup_turns`), `crates/dat/src/review.rs` (`enqueue_review_with_package` carries `gen`; `review_context` finishes cleanup before preparing), `crates/dat/src/settings.rs` (`workers_save`)

**Interfaces:**
- Consumes: `git::drop_review_refs` (Task 4); `Review.gen` (Task 5).
- Produces:
  - Table `cleanup (key TEXT NOT NULL, gen INTEGER NOT NULL, host TEXT NOT NULL, root TEXT NOT NULL DEFAULT '', source TEXT, op TEXT, created_at INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0, error TEXT, next_at INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (key, gen))`
  - `db::Cleanup { key, gen: u32, host: String, root: String, source: Option<PathBuf>, op: Option<String> }`
  - `db::add_cleanup(c, &Cleanup) -> Result<()>`, `db::due_cleanups(c, now: i64) -> Result<Vec<Cleanup>>`, `db::cleanups_on(c, key: &str, host: Option<&str>) -> Result<Vec<Cleanup>>`, `db::last_review_gen(c, key) -> Result<u32>`
  - `App::finish_cleanups(&self, key: &str, host: Option<&Host>) -> Result<()>` (`None`: every host)
  - `App::run_cleanups(self: Arc<Self>)`: the loop pass, every 60 s from `serve`
  - New fields on `App`: `cleaning: Arc<AtomicBool>`, `cleanup_turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>`. Every `App { … }` literal in tests needs them (`Default::default()`).

- [ ] **Step 1: write the failing tests.**

In `flow.rs`:

```rust
#[test]
fn a_finished_review_leaves_its_cleanup_in_the_same_write() {
    let (tmp, src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let mut ctx = Ctx { repo: Some("calc".into()), source: Some(src.clone()), worktree: Some(tmp.path().join("data/worktrees/calc-pr1")),
        review: Some(crate::review::Review { gen: 3, ..Default::default() }), ..Default::default() };
    crate::host::set_host(&mut ctx, Host::Worker("w".into()));
    app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('calc-pr1','REVIEW_WATCH','{}',0,0)", [])?; Ok(()) }).unwrap();
    app.save("calc-pr1", IssueState::ReviewWatch, IssueState::Done, None, &ctx).unwrap();
    let rows = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].gen, rows[0].host.as_str(), rows[0].root.as_str(), rows[0].source.as_deref()), (3, "w", "/unused", Some(src.as_path())));
    // An issue run keeps its worktree: no row.
    let issue = Ctx { worktree: Some("/w".into()), ..Default::default() };
    app.db(|c| { c.execute("INSERT INTO issues (key, state, ctx, created_at, updated_at) VALUES ('T-1','PR_MONITOR','{}',0,0)", [])?; Ok(()) }).unwrap();
    app.save("T-1", IssueState::PrMonitor, IssueState::Done, None, &issue).unwrap();
    assert_eq!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().len(), 1);
}

#[tokio::test]
async fn a_reused_review_key_gets_a_new_generation() {
    let (tmp, _src, _head) = review_root();
    let app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), db::open(&tmp.path().join("data/state.db")).unwrap());
    let key = enqueue_pr(&app, &HostChoice::Default).await;
    let (_, _, mut ctx) = app.load(&key).unwrap();
    ctx.review.as_mut().unwrap().gen = 2;
    app.db(|c| db::add_cleanup(c, &db::Cleanup { key: key.clone(), gen: 4, host: "local".into(), root: String::new(), source: None, op: None })).unwrap();
    app.save(&key, IssueState::ReviewWatch, IssueState::Done, None, &ctx).unwrap();
    let again = enqueue_pr(&app, &HostChoice::Default).await;
    assert_eq!(again, key);
    assert_eq!(app.load(&key).unwrap().2.review.unwrap().gen, 4, "the next pass is generation 5");
}
```

In `settings.rs` tests, beside `worker desk has 1 unfinished run`: insert a `cleanup` row `('R-1', 1, 'desk', '~/w', 0)` and check that removing `desk` fails with `worker desk has 1 pending cleanup`.

The worker tests:

```rust
#[tokio::test]
async fn a_finished_review_is_cleaned_up_on_its_worker_even_after_an_outage() {
    let mut w = WorkerRun::new().await;
    w.with_pr();
    let app = Arc::new(w.app_giving_up_after(300));
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    while app.load(&key).unwrap().0 != IssueState::MyReview { app.step(&key).await.unwrap(); }
    let wt = app.load(&key).unwrap().2.worktree.unwrap();
    app.db(|c| { db::request_stop(c, &key)?; Ok(()) }).unwrap();
    app.step_cancellable(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::Done);
    w.daemon.take().unwrap().kill();
    app.clone().run_cleanups().await;
    let row = app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap();
    assert_eq!(row.len(), 1, "kept for the next pass");
    assert!(wt.exists());
    w.daemon = Some(WorkerRun::spawn_daemon(w.worker.path(), &w.dat).await);
    app.db(|c| { c.execute("UPDATE cleanup SET next_at = 0", [])?; Ok(()) }).unwrap();
    app.clone().run_cleanups().await;
    assert!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    assert!(!wt.exists(), "the worker's checkout is gone");
    assert!(crate::worker::testing::git(&w.src, &["for-each-ref", &format!("refs/dat/{key}/")]).is_empty(), "and the pinned refs");
}

#[tokio::test]
async fn a_key_reused_after_a_stop_finishes_the_old_cleanup_before_its_checkout() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    while app.load(&key).unwrap().0 != IssueState::MyReview { app.step(&key).await.unwrap(); }
    app.db(|c| { db::request_stop(c, &key)?; Ok(()) }).unwrap();
    app.step_cancellable(&key).await.unwrap(); // DONE, cleanup row for generation 1 pending
    let again = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    app.step(&again).await.unwrap();
    app.step(&again).await.unwrap(); // REVIEW_CONTEXT: the old cleanup first, then the checkout
    let (state, _, ctx) = app.load(&again).unwrap();
    assert_eq!(state, IssueState::ReviewLoop);
    assert_eq!(ctx.review.as_ref().unwrap().gen, 2);
    assert!(ctx.worktree.unwrap().exists(), "the old forget ran before, not after, the new checkout");
    assert!(app.db(|c| db::due_cleanups(c, i64::MAX)).unwrap().is_empty());
    assert!(crate::worker::testing::git(&w.src, &["for-each-ref", "--format=%(refname)", &format!("refs/dat/{key}/1/")]).is_empty());
}
```

`db::request_stop(c, key)` queues the stop, as `dat stop` does.

- [ ] **Step 2: run** `cargo test -p dat cleanup reused`. It fails.

- [ ] **Step 3: implement.**
  - **`schema.rs`:** the table, as in Interfaces.
  - **`db.rs`:** `Cleanup` and the helpers, plain `INSERT OR REPLACE` / `SELECT`. `last_review_gen`:

```rust
/// The highest generation key `key` used: its run's (a DONE run being replaced) or a pending cleanup's.
pub fn last_review_gen(c: &Connection, key: &str) -> Result<u32> {
    let run: Option<u32> = c.query_row("SELECT json_extract(ctx, '$.review.gen') FROM issues WHERE key = ?1", [key], |r| r.get(0)).optional()?.flatten();
    let pending: Option<u32> = c.query_row("SELECT MAX(gen) FROM cleanup WHERE key = ?1", [key], |r| r.get(0))?;
    Ok(run.unwrap_or(0).max(pending.unwrap_or(0)))
}
```

  - **`enqueue_review_with_package`:** it runs inside `start_run`'s IMMEDIATE transaction, so the read and the write are safe. Before building `ctx`: `let gen = db::last_review_gen(c, &key)?;`, then `review: Some(Review { info: info.clone(), gen, ..Default::default() })`.
  - **`flow.rs` `save`:** one IMMEDIATE transaction, with the intent:

```rust
fn save(&self, key: &str, from: IssueState, to: IssueState, prev: Option<IssueState>, ctx: &Ctx) -> Result<()> {
    let intent = if to == IssueState::Done && from != IssueState::Done { self.cleanup_intent(key, ctx) } else { None };
    self.db(|c| {
        let tx = rusqlite::Transaction::new_unchecked(c, rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE issues SET state=?2, prev_state=?3, ctx=?4, repo=?5, updated_at=?6 WHERE key=?1",
            params![key, state_str(to), prev.map(state_str), serde_json::to_string(ctx)?, ctx.repo, db::now()],
        )?;
        if from != to {
            db::event(&tx, Some(key), None, "state", &json!({"from": from, "to": to, "note": ctx.note}))?;
            tx.execute(
                "UPDATE inbox SET state='closed' WHERE team_id=?1 AND state='open'
                   AND id IS NOT ?2 AND (kind != 'pr_ready' OR ?3)",
                params![key, ctx.inbox, to == IssueState::Done],
            )?;
        }
        // Spec §5.6: the end state and the cleanup intent are one write; the state change never
        // waits for the worker.
        if let Some(i) = &intent {
            db::add_cleanup(&tx, i)?;
        }
        tx.commit()?;
        Ok(())
    })
}

/// A PR review that ends with a checkout (or one being made) or pinned refs: what removes them.
/// Issue runs keep their worktree at DONE (requested changes resume them).
fn cleanup_intent(&self, key: &str, ctx: &Ctx) -> Option<db::Cleanup> {
    let r = ctx.review.as_ref()?;
    if ctx.worktree.is_none() && ctx.worktree_intent.is_none() && ctx.source.is_none() {
        return None;
    }
    let host = ctx.worktree_intent.clone().unwrap_or_else(|| self.run_host(ctx));
    let root = host.worker().and_then(|w| self.profile.workers.get(w)).map(|w| w.root.clone()).unwrap_or_default();
    Some(db::Cleanup { key: key.into(), gen: r.pending.as_ref().map_or(r.gen, |p| p.gen.max(r.gen)), host: host.name().into(),
        root, source: ctx.source.clone(), op: ctx.remote_op.as_ref().map(|o| o.op.clone()) })
}
```

  - **The loop and key reuse:**

```rust
/// Runs the cleanups of `key` (on `host` only, when given): its op cancelled, its checkout
/// forgotten, its pinned refs dropped, then the row. Under the key's cleanup turn, so the loop
/// and a new run of the key never interleave.
pub(crate) async fn finish_cleanups(&self, key: &str, host: Option<&Host>) -> Result<()> {
    let turn = self.cleanup_turns.lock().unwrap().entry(key.to_string()).or_default().clone();
    let _turn = turn.lock().await;
    let rows = self.db(|c| db::cleanups_on(c, key, host.map(Host::name)))?;
    for row in rows {
        let exec: Arc<dyn Executor> = match Host::parse(&row.host) {
            Host::Local => Arc::new(LocalExecutor::new(&self.root, self.profile.boxes.clone())),
            Host::Worker(w) => self.remote(&w)?,
        };
        let done = async {
            if let Some(op) = &row.op {
                exec.cancel(op).await?;
                exec.ack(op)?;
            }
            exec.forget(key).await?;
            if let Some(src) = &row.source {
                git::drop_review_refs(src, key, row.gen + 1)?;
            }
            anyhow::Ok(())
        };
        match tokio::time::timeout(std::time::Duration::from_secs(60), done).await.unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within 60 s"))) {
            Ok(()) => self.db(|c| { c.execute("DELETE FROM cleanup WHERE key=?1 AND gen=?2", params![key, row.gen])?; Ok(()) })?,
            Err(e) => {
                let err = format!("{e:#}");
                self.db(|c| {
                    c.execute("UPDATE cleanup SET tries = tries + 1, error = ?3,
                               next_at = ?4 + 60 * MIN(30, 1 << MIN(tries, 5)) WHERE key = ?1 AND gen = ?2",
                        params![key, row.gen, err, db::now()])?;
                    Ok(())
                })?;
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Every minute from `serve`: due cleanups, each on its own machine; failures wait their backoff.
pub(crate) async fn run_cleanups(self: Arc<Self>) {
    use std::sync::atomic::Ordering;
    if self.cleaning.swap(true, Ordering::SeqCst) { return; }
    let _pass = ClearOnDrop(&self.cleaning);
    let keys: Vec<String> = match self.db(|c| db::due_cleanups(c, db::now())) {
        Ok(rows) => { let mut k: Vec<String> = rows.into_iter().map(|r| r.key).collect(); k.dedup(); k }
        Err(e) => return eprintln!("cleanup: {e:#}"),
    };
    for key in keys {
        if let Err(e) = self.finish_cleanups(&key, None).await {
            eprintln!("cleanup {key}: {e:#}");
        }
    }
}
```

`cleanups_on(c, key, None)` returns every due row of the key (`next_at <= now`). `cleanups_on(c, key, Some(host))` returns every row of the key on that host, due or not: a new run waits for nothing.

In `serve`, beside `next_reap`: `if db::now() >= next_cleanup { next_cleanup = db::now() + 60; tokio::spawn(self.clone().run_cleanups()); }`.

In `review_context`, before `self.prepare_review_checkout(…)`: `self.finish_cleanups(key, Some(&self.run_host(ctx))).await?;` (spec §5.6, key reuse). Its errors are the worker's errors (`WorkerLost` waits as `WAITING_HOST`).

  - **`settings.rs` `workers_save`:** in the per-worker loop, after the unfinished-run check:

```rust
let pending: u64 = conn.query_row("SELECT COUNT(*) FROM cleanup WHERE host = ?1", [&n], |r| r.get(0))?;
ensure!(pending == 0, "worker {n} has {pending} pending cleanup(s) of finished reviews: keep `dat serve` running until the worker answers, then try again");
```

- [ ] **Step 4: run** `cargo test -p dat` and `cargo clippy --workspace`. Expected: pass, no new warnings.
- [ ] **Step 5: commit** `feat(review): clean up finished reviews on their machine; reused keys wait for it`.

---

### Task 9: worker review tests from spec §9

**Files:**
- Modify: `crates/dat/src/flow.rs` (tests), `crates/dat/src/worker/testing.rs` (helpers only)

**Interfaces:**
- Consumes: `WorkerRun`, `WorkerRun::with_pr`, `enqueue_pr`, `SCRIPTED_FINDINGS`, `App::snapshot`.
- Produces: `WorkerRun::push_pr(&self, n: usize) -> String` (`n` commits on `feature`; the new head) and `WorkerRun::force_push_pr(&self) -> String` (rewrites `feature` from master; the new head). No production code changes. A test that fails here means a bug in Tasks 1-8: fix it in that task's code, and commit the fix separately.

- [ ] **Step 1: write the tests** in `flow.rs`. Each drives the run with `step` until a named state, with a bound of 40 steps, as Task 6 does.

```rust
/// Steps `key` until `want` (at most 40 steps).
async fn step_until(app: &App, key: &str, want: IssueState) {
    for _ in 0..40 {
        if app.load(key).unwrap().0 == want { return; }
        app.step(key).await.unwrap();
    }
    panic!("{key} never reached {want:?}: {:?}", app.load(key).unwrap().0);
}

#[tokio::test]
async fn a_force_push_after_round_one_starts_a_new_pass_on_the_new_head() {
    let w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let h1 = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    let h2 = w.force_push_pr();
    // Posting this pass (h1) still anchors to h1's diff; the watch then sees h2.
    app.db(|c| { c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES ('s1', ?1, 'review', 'answered', ?2, 0)",
        params![key, json!({"verdict": "comment", "head": h1, "comments": []}).to_string()])?; Ok(()) }).unwrap();
    step_until(&app, &key, IssueState::ReviewWatch).await;
    let (_, _, mut ctx) = app.load(&key).unwrap();
    ctx.next_check = 0;
    app.save_ctx(&key, &ctx).unwrap();
    step_until(&app, &key, IssueState::ReviewLoop).await;
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert_eq!((r.gen, r.head.as_str(), r.since.as_deref()), (2, h2.as_str(), None), "rewritten: a full pass, never mixed");
    assert_ne!(h1, h2);
}

#[tokio::test]
async fn an_incremental_pass_beyond_the_workers_depth_reviews_the_laptops_diff() {
    let w = WorkerRun::new().await;
    let h1 = w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    app.db(|c| { c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES ('s1', ?1, 'review', 'answered', ?2, 0)",
        params![key, json!({"verdict": "skip", "head": h1}).to_string()])?; Ok(()) }).unwrap();
    step_until(&app, &key, IssueState::ReviewWatch).await;
    let h2 = w.push_pr(25); // deeper than DEFAULT_HISTORY_DEPTH (20)
    let (_, _, mut ctx) = app.load(&key).unwrap();
    ctx.next_check = 0;
    app.save_ctx(&key, &ctx).unwrap();
    step_until(&app, &key, IssueState::MyReview).await;
    let ctx = app.load(&key).unwrap().2;
    let r = ctx.review.clone().unwrap();
    assert_eq!((r.head.as_str(), r.since.as_deref()), (h2.as_str(), Some(h1.as_str())));
    let snap = App::snapshot(&ctx).unwrap();
    assert_eq!(snap.pass().changed.len(), 1, "the 25 commits touch one file");
    assert_eq!(crate::worker::testing::git(ctx.worktree.as_ref().unwrap(), &["rev-parse", "HEAD"]), h2);
}

#[tokio::test]
async fn a_dropped_connection_and_a_daemon_restart_mid_pass_finish_the_same_pass() {
    let mut w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    app.step(&key).await.unwrap();
    app.step(&key).await.unwrap(); // REVIEW_CONTEXT done: generation 1
    app.remote("w").unwrap().drop_connection();
    w.daemon.take().unwrap().kill();
    w.daemon = Some(WorkerRun::spawn_daemon(w.worker.path(), &w.dat).await);
    step_until(&app, &key, IssueState::MyReview).await;
    let r = app.load(&key).unwrap().2.review.unwrap();
    assert_eq!(r.gen, 1, "no new pass for a lost connection");
    let lost: u32 = app.db(|c| Ok(c.query_row("SELECT COUNT(*) FROM events WHERE team_id=?1 AND kind='state' AND json_extract(json,'$.to')='ESCALATED'", [&key], |r| r.get(0))?)).unwrap();
    assert_eq!(lost, 0);
}

#[tokio::test]
async fn posting_and_watching_need_no_worker() {
    let mut w = WorkerRun::new().await;
    std::fs::write(w.worker.path().join(crate::worker::testing::SCRIPTED_FINDINGS), "").unwrap();
    let h1 = w.with_pr();
    let app = w.app_giving_up_after(300);
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::MyReview).await;
    w.daemon.take().unwrap().kill();
    std::fs::remove_file(w.socket()).ok();
    app.db(|c| { c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES ('s1', ?1, 'review', 'answered', ?2, 0)",
        params![key, json!({"verdict": "approve", "head": h1, "comments": [{"file": "f", "line": 1, "text": "nice", "source": "me"}]}).to_string()])?; Ok(()) }).unwrap();
    step_until(&app, &key, IssueState::ReviewWatch).await;
    let posted = std::fs::read_to_string(w.laptop.path().join("data/local/prs/calc/1.review.jsonl")).unwrap();
    assert!(posted.contains("nice"));
    let (_, _, mut ctx) = app.load(&key).unwrap();
    ctx.next_check = 0;
    app.save_ctx(&key, &ctx).unwrap();
    app.step(&key).await.unwrap();
    assert_eq!(app.load(&key).unwrap().0, IssueState::ReviewWatch, "watching never waits for the worker");
}

#[tokio::test]
async fn a_second_laptop_cannot_take_a_review_checkout_another_owns() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::ReviewLoop).await;
    let other = crate::worker::remote::RemoteExecutor::new("w", &w.laptop.path().join("other"), crate::worker::remote::Transport::Unix(w.socket()), 1).unwrap();
    let exec: &dyn Executor = &other;
    let e = exec.forget(&key).await.unwrap_err().to_string();
    assert!(e.contains("belongs to another laptop"), "{e}");
    assert!(app.load(&key).unwrap().2.worktree.unwrap().exists());
}

#[tokio::test]
async fn forgetting_a_workers_review_leaves_this_machines_checkout_of_the_same_key() {
    let w = WorkerRun::new().await;
    w.with_pr();
    let app = w.app();
    let mine = w.laptop.path().join("data/worktrees/calc-pr1");
    git::prepare_detached(&w.src, &mine, &w.base).unwrap();
    let key = enqueue_pr(&app, &HostChoice::Explicit(Host::Worker("w".into()))).await;
    step_until(&app, &key, IssueState::ReviewLoop).await;
    let exec: Arc<dyn Executor> = app.remote("w").unwrap();
    exec.forget(&key).await.unwrap();
    assert!(mine.exists(), "the worker root's forget never touches the laptop root");
}
```

The refusal is `check_owner_locked`'s ("box/run {key} belongs to another laptop"). The second `RemoteExecutor`'s laptop id differs because its root differs.

- [ ] **Step 2: run** `cargo test -p dat flow::tests::` with each new name. Expected: pass. A failure is a bug in Tasks 1-8 (see Produces).
- [ ] **Step 3: commit** `test(review): worker review passes, force-push, depth, outages, owners`.

---

### Task 10: end to end on a loopback worker; docs

**Files:**
- Create: `scripts/worker-review-loopback-e2e.sh`
- Modify: `.claude/skills/dat-sandbox-e2e/SKILL.md` (new section "PR review on a LAN worker loopback"), `docs/ARCHITECTURE.md` (review track section, §3.5: passes, pins, snapshot, cleanup; the worker RPC: blobs and version 2), `docs/MANUAL.md` (cleanup and `dat worker rm` refusal; blobs need both sides updated)

**Interfaces:**
- Consumes: everything above; the structure of `scripts/worker-loopback-e2e.sh` (`sql`, `die`, `wait_for`, `cleanup`, the `loop` worker block).
- Produces: `DAT_WORKER_REVIEW_E2E=1 scripts/worker-review-loopback-e2e.sh`. Without the variable it prints `skipped`.

- [ ] **Step 1: write the script.** Copy the preamble, helpers, cleanup trap and temp roots (`L=/tmp/dat-review-laptop.*`, `W=/tmp/dat-review-worker.*`) from `scripts/worker-loopback-e2e.sh`. Differences:
  - **Repository:** a clone of `data/sandbox/calc` (no stack: reviews need no box) as repo `calc` (`vcs: local`, `source: data/sandbox/calc`, `base: master`) in `$L/config/local/e2e/repos.yaml`. Worker `loop` as in the loopback script.
  - **PR:** in the clone, branch `CALC-90-div` from master. Add `div(a, b)` without a zero check, committed as `git -c user.name=Colleague -c user.email=c@example.invalid commit`, then switch back to master. `$L/data/local/prs/calc/1.json` gets `{"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "Add div", "body": "Adds div.", "branch": "CALC-90-div", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}`.
  - **Run:**

```bash
"$DAT" --root "$L" review calc 1 --on loop --package opus-light
KEY=calc-pr1
"$DAT" --root "$L" serve --model haiku > "$L/data/e2e-review.log" 2>&1 &
```

  - **Checks, in order** (each `wait_for` fails at once on `ESCALATED`):
    1. `placed` event: `machine = loop`, `reason = --on`.
    2. State `MY_REVIEW` within 15 min.
    3. `ctx.worktree` starts with `$W/data/worktrees/`; `$L/data/worktrees/$KEY` doesn't exist.
    4. `git -C $SRC rev-parse refs/dat/$KEY/1/head` equals `ctx.review.head` and `git -C $W/data/worktrees/$KEY rev-parse HEAD`.
    5. A `review_pass` event with `gen = 1`; every `job_started` of the run has a transcript under both `$L/data/jobs/<job>` and `$W/data/jobs/<job>`.
    6. No Claude token string from `.env` under `$W/data` (as the loopback script checks).
    7. Post: ``"$DAT" --root "$L" answer "$(sql "SELECT id FROM inbox WHERE team_id=? AND kind='pr_review' AND state='open'" "$KEY")" post``. Wait for `REVIEW_WATCH`; `$L/data/local/prs/calc/1.review.jsonl` exists. With #24 merged, each of its lines has `head = ctx.review.head`.
    8. Worker off, watch on: kill the daemon (`$W/data/worker/daemon.pid`, checked against `/proc/<pid>/cmdline` as in the loopback script). A step in `REVIEW_WATCH` must not enter `WAITING_HOST` (set `ctx.next_check = 0`, wait 30 s, state still `REVIEW_WATCH`).
    9. Incremental pass: commit `fix: guard div by zero` on the PR branch, set `next_check = 0`. The pipe restarts the daemon on the next connection. Expect `pr_updated`, then `review_pass` with `gen = 2` and `incremental = true`, then `MY_REVIEW`; `refs/dat/$KEY/1/*` are gone and `refs/dat/$KEY/2/since` = the gen 1 head.
    10. End: set `"state": "MERGED"` in `1.json`, set `next_check = 0`, and expect `DONE`. Within 2 min (one cleanup pass) the `cleanup` table has no `$KEY` row, `$W/data/worktrees/$KEY` is gone, and `git -C $SRC for-each-ref refs/dat/$KEY/` is empty.
  - **Pass line:** `PASS: review on loop: 2 passes, posted, cleaned up`. `KEEP=1` keeps the roots. On failure, the logs go to `/tmp/dat-review-loopback-$KEY` (mode 700).

- [ ] **Step 2: run it.** `cargo build -q && DAT_WORKER_REVIEW_E2E=1 scripts/worker-review-loopback-e2e.sh`. Expected: `PASS: …`, exit 0, and the leftover check prints nothing. It costs a few Haiku jobs.
- [ ] **Step 3: docs.**
  - **The skill:** a section "PR review on a LAN worker loopback" with the command, what it checks (the ten checks above, one line each) and its gotchas. It uses temp roots, so the app's `dat serve` can keep running. It needs no Sysbox (no stack).
  - **`ARCHITECTURE.md`:** in the review track section, the pass lifecycle (fetch and pin → record pending → settle → sync → detached prepare → activate), the rule that "diffs come from this machine", the `cleanup` table, and blobs in the worker RPC section.
  - **`MANUAL.md`:**
    - `dat worker rm` is also refused while finished reviews still have a checkout there;
    - a finished review's checkout is removed within a minute of `DONE` (later if its worker is off);
    - laptop and workers need the same dat version (protocol 2).
- [ ] **Step 4: commit** `test(e2e): PR review on a loopback worker; docs for reviews on workers`.

---

## Spec coverage

| Spec | Task |
|---|---|
| §4 upload, digest ack, partial deletion, idle timeout, 256 MiB cap | 1 |
| §4 download over 1 MiB as a blob reference | 1 |
| §4 job input uploaded before the op; a retry re-uploads, a resume doesn't | 1 |
| §4 no credentials in blob metadata or names | 1 (random ids; `meta` holds owner, size, digest) |
| §4 protocol bump | 1 |
| §5.1 one worktree on `ctx.host`; laptop-only PR diff reads | 3, 5, 6 |
| §5.2 steps 1-6, generation counter, retry finishes the same pass, no mixed heads | 4, 5 |
| §5.2 PR-review roles never writable | 6 |
| §5.3 `review_snapshot`, its callers, filtering per caller, no disk cache, existing runs | 3 (posting via #24 rebase notes), 7 (pane) |
| §5.4 `GitOp::ChangedFiles`, reads before `take`, large diffs | 2 |
| §5.5 Code review pane: PR from snapshot pins, worker issue runs from the checkpoint, size bound kept | 7 |
| §5.6 no gates or boxes for reviews (unchanged); `settle_remote` table | 5 |
| §5.6 cleanup intent in one transaction, separate loop, key reuse, issue runs keep their worktree | 8 |
| §5.7 shallow history: laptop never needs it; the prompt names the endpoints | 5 (laptop pins), 6 (prompts) |
| §3.1 worker removal refused with pending cleanup | 8 |
| §9 unit: `review_snapshot` vs triple dot (with and without origin, provider refs), `fetch_pr` per generation, detached prepare, blob digest and partial cleanup | 1, 3, 4 |
| §9 worker: same drafts, force-push, depth > 20, dropped connection and restart, posting with the worker gone, self-review once, diff > 4 MiB, key reuse, two laptops, local and worker on one machine | 2, 6, 8, 9 |
| §9 end to end: PR review track on a loopback worker | 10 |

Not here: §6 (MCP, Plan 3), and §9's MCP tests (grant expiry while queued, laptop restart with a live MCP job, a lost write reply).

## Open questions / decisions taken

1. **One protocol bump, in Task 1.** Tasks 2 (`ChangedFiles`) and 4 (`detached`) extend version 2 before any release. If a release (`v0.1.0-alpha.N`) is cut between Task 1 and Task 4, bump to 3 in Task 4. A v2 worker without `detached` would otherwise refuse with a confusing serde error. *Needs the user's call if releases are cut mid-plan.*
2. **Blob ops reuse the op and chunk framing instead of new `BlobPut` messages.** `blob_put` is an op whose args are the spec's `{id, size, sha256}`. Chunks follow, and the op's result is the ack. `blob_get` streams over a tunnel like `upload_pack`. No new `Msg` variants, so the wire-format test only changes the constant. The large-result wrapper `{"$blob": …}` is reserved: no op returns an object with only that key.
3. **Result blobs live in the op's dir** (`result.blob`) and go with the op (7 days). Upload blobs are taken once and deleted; unclaimed ones go after an hour. `blob_get` doesn't check who asks: op ids are random 32-hex keys, like the op results they already guard today.
4. **"Same drafts as locally" is tested through the inputs.** A local review can't run agents without Docker and Claude. The worker test instead asserts that every reviewer's input diff equals what `review_snapshot` gives on the laptop for the pinned pass, and that the scripted findings become the same drafts. Identical inputs and agents give identical drafts.
5. **The Code review pane shows the full PR diff for PR reviews**, labelled with the head and, after an incremental pass, "the team's last pass looked only at commits since …". Spec §5.5 says the pane labels "full or incremental". Posting anchors are full-diff, so a pane showing only the incremental diff couldn't place comments on older changed lines. *If the user wants an incremental view, it's a toggle on top of `since`, not a different source.*
6. **`dat-api` can't depend on `dat`**, so the pane doesn't call `review_snapshot` itself. Both share the pins (`ctx.review.head`, `merge_base`, `since`), the checkout (`ctx.source`) and one hardened diff command (`dat_core::git::range_diff_cmd`). The pane keeps its own `-U5` and 16 MiB bound.
7. **`Ctx.source` is recorded in the run** (set by review passes and every fetch-back), so the pane needs no profile or `dat` subprocess. Runs from before Plan 2 fall back to their local worktree (PR reviews) or say "isn't recorded yet; it is after its next step" (worker issue runs, until their next checkpoint).
8. **The generation counter survives key reuse.** `enqueue_review_with_package` starts from `max(old run's gen, pending cleanup gens)`, inside `start_run`'s IMMEDIATE transaction. So a pending cleanup's `drop_review_refs(…, gen + 1)` can never touch a new run's refs. The spec only says "a counter per run".
9. **Older generations' refs are dropped when a pass activates**, not only at the end. `since` is pinned under the new generation, and nothing reads older ones. The end-of-run cleanup drops the rest, including pre-Plan-2 flat `refs/dat/<key>/head|base`.
10. **`REVIEWS_ON_WORKERS` is deleted, not flipped**, with `check_review_host`, `REVIEWS_STAY_LOCAL` and the `reviews stay local` reason. `hosts_json` keeps `"reviews": true` and `dat hosts --review` stays accepted, so older desktop and phone builds keep working.
11. **Cleanup runs on its own loop every minute**, with a per-key turn shared with `review_context`, and a backoff of 1, 2, 4 … 30 min per row. A worker that never comes back keeps its rows. `dat worker rm` then refuses with "pending cleanup(s)" and says to keep `dat serve` running. *There is no "forget it anyway" command. If the user wants one (`dat worker rm --drop-cleanup`), it's a small addition.*
12. **`save` becomes one IMMEDIATE transaction** in Task 8 (it wrote state, event and inbox without one). After the #24 rebase, its `write_state` replaces it, and the cleanup insert moves there.
13. **Reviewer roles are refused at load if writable** (`config::load_agents`), plus a run-time guard in `agent_job` for package roles, which are built in code. The spec's "refused at package load" covers both: the team engine's roles come from `agents.yaml`, and `Package::agent` hardcodes `ro`.
14. **`settle_remote` marks a review checkout settled without resetting it.** Reviewers are read-only, and the next detached prepare forces the checkout anyway. A pending op is still followed first (the spec's `REVIEW_CONTEXT`/`REVIEW_LOOP` row).
15. **The e2e uses the plain `calc` sandbox and opus-light on Haiku.** Reviews need no stack, so no Sysbox. The team package would cost several Opus-configured roles (`--model haiku` overrides them, but rounds multiply jobs). *If the user wants the team engine covered end to end, add `--package team` as a second run in the same script.*
